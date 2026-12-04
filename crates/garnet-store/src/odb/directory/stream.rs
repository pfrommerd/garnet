use super::*;
use sha2::{Digest as _, Sha256};
use crate::odb::frontier::{Frontier, Group};

// Buzhash over the last eight filename tokens. A token incorporates the level
// so leaf and branch decisions are independent. Never include entry values or
// child IDs here. Resetting at a cut makes a page reproducible in isolation.
#[derive(Default)]
struct Cut {
    window: [u64; 8],
    cursor: usize,
    hash: u64,
    budget: usize,
}
impl Cut {
    fn observe(&mut self, name: &[u8], level: usize, cost: usize) {
        let mut h = Sha256::new();
        h.update(b"Garnet:directory-window:2\0");
        h.update((level as u64).to_le_bytes());
        h.update(name);
        let token = u64::from_le_bytes(h.finalize()[..8].try_into().unwrap());
        let outgoing = std::mem::replace(&mut self.window[self.cursor], token);
        self.cursor = (self.cursor + 1) % self.window.len();
        self.hash =
            self.hash.rotate_left(1) ^ outgoing.rotate_left(self.window.len() as u32) ^ token;
        self.budget += cost;
    }
    // One filename of lookahead enforces the same byte budget even at upper
    // levels: the next page will start with the next row's name. Branches
    // need at least two children to make progress for very long names.
    fn before(&self, n: usize, next_cost: usize, min_for_budget: usize) -> bool {
        n == MAX
            || (n >= MIN && self.hash & 31 == 0)
            || (n >= min_for_budget && self.budget + next_cost > BUDGET)
    }
}
#[derive(Clone)]
struct DigestState {
    hash: DirectoryHasher,
    bytes: u64,
}
impl DigestState {
    fn new(kind: Kind) -> Self {
        Self {
            hash: DirectoryHasher::new(index(kind)),
            bytes: if kind == Kind::History { 8 } else { 0 },
        }
    }
    fn update(&mut self, row: &Row, bytes: u64) -> OdbResult<()> {
        self.bytes = self
            .bytes
            .checked_add(bytes)
            .ok_or_else(|| std::io::Error::other("directory too large"))?;
        self.hash.update(&row.name, &row.value);
        Ok(())
    }
    fn edge(&self, first: Vec<u8>, height: u8) -> Edge {
        Edge {
            first,
            height,
            id: self.hash.clone().finish(),
            count: self.hash.count(),
        }
    }
}
struct Writer<'a> {
    db: &'a Odb,
    kind: Kind,
    base: Option<Oid>,
    leaf: Group<Row, DigestState, Cut>,
    parents: Frontier<Edge, DigestState, Cut>,
}
impl<'a> Writer<'a> {
    fn new(db: &'a Odb, kind: Kind, base: Option<Oid>) -> Self {
        let base = base.filter(|id| kind != Kind::Tree || *id != TreeRecord::empty().id());
        Self {
            db,
            kind,
            base,
            leaf: Group::new(DigestState::new(kind)),
            parents: Frontier::new(DigestState::new(kind)),
        }
    }
    async fn candidate(
        db: &Odb,
        kind: Kind,
        base: Option<Oid>,
        edge: &Edge,
    ) -> OdbResult<Option<Oid>> {
        if base == Some(edge.id) {
            return Ok(base);
        }
        match base {
            Some(root) => db.locate(kind, root, &edge.first, edge.height).await,
            None => Ok(None),
        }
    }
    async fn publish(
        db: &Odb,
        kind: Kind,
        edge: &Edge,
        size: u64,
        archive: Bytes,
    ) -> OdbResult<()> {
        let bytes = record(TAG, size, &archive);
        if bytes.len() > MAX_PAGE_BYTES {
            return Err(corrupt(&edge.id, "directory page exceeds cap"));
        }
        if !db
            .remote
            .put_if_absent(&kind.key(&edge.id), bytes.into())
            .await?
        {
            let actual = db.directory_page(kind, &edge.id).await?;
            let (n, h, _) = actual.stats();
            if (n, h) != (edge.count, edge.height) {
                return Err(corrupt(&edge.id, "inconsistent published directory"));
            }
        }
        Ok(())
    }
    async fn leaf(&mut self) -> OdbResult<Edge> {
        let leaf = std::mem::replace(&mut self.leaf, Group::new(DigestState::new(self.kind)));
        let edge = leaf.hash.edge(
            leaf.children
                .first()
                .map(|r| r.name.clone())
                .unwrap_or_default(),
            0,
        );
        if self.kind == Kind::Tree && edge.count == 0 {
            return Ok(edge);
        }
        let candidate = Self::candidate(self.db, self.kind, self.base, &edge).await?;
        if candidate != Some(edge.id) {
            let bytes = self
                .db
                .encode_leaf(self.kind, &leaf.children, self.base, candidate)
                .await?;
            Self::publish(self.db, self.kind, &edge, leaf.hash.bytes, bytes).await?;
        }
        Ok(edge)
    }
    async fn branch(
        db: &Odb,
        kind: Kind,
        base: Option<Oid>,
        mut group: Group<Edge, DigestState, Cut>,
    ) -> OdbResult<Edge> {
        if group.children.len() == 1 {
            return Ok(group.children.pop().unwrap());
        }
        let height = 1 + group
            .children
            .iter()
            .map(|e| e.height)
            .max()
            .expect("nonempty branch");
        if height > 32 {
            return Err(std::io::Error::other("directory too deep").into());
        }
        let edge = group.hash.edge(group.children[0].first.clone(), height);
        if Self::candidate(db, kind, base, &edge).await? != Some(edge.id) {
            let bytes = Page::Branch(group.children).encode_record()?;
            Self::publish(db, kind, &edge, group.hash.bytes, bytes).await?;
        }
        Ok(edge)
    }
    async fn row(&mut self, row: Row) -> OdbResult<()> {
        if self
            .leaf
            .children
            .last()
            .is_some_and(|prev| prev.name >= row.name)
            || row.name.is_empty()
            || row.name.len() > BUDGET - 256
            || row.name.contains(&b'/')
            || row.name.contains(&0)
            || row.value.len() > 256
            || self.kind == Kind::Tree && !matches!(row.value.len(), 36 | 44)
        {
            return Err(
                std::io::Error::other("invalid, unsorted or oversized directory entry").into(),
            );
        }
        let cost = row.name.len() + 256;
        if self.leaf.state.before(self.leaf.children.len(), cost, 1) {
            let mut edge = self.leaf().await?;
            for level in 0.. {
                let finished = self.parents.offer(
                    level,
                    edge,
                    |children, state| {
                        let name = &children.last().unwrap().first;
                        state.observe(name, level + 1, name.len() + 64);
                        state.before(children.len(), row.name.len() + 64, 2)
                    },
                    || DigestState::new(self.kind),
                );
                let Some(group) = finished else { break };
                edge = Self::branch(self.db, self.kind, self.base, group).await?;
            }
        }
        let bytes = match self.kind {
            Kind::Tree => {
                let mode = u32::from_le_bytes(row.value[..4].try_into().unwrap());
                u64::from((32 - mode.leading_zeros()).div_ceil(3).max(1))
                    + 34
                    + row.name.len() as u64
            }
            Kind::History => 8 + (row.name.len() + row.value.len()) as u64,
            _ => unreachable!(),
        };
        self.leaf.hash.update(&row, bytes)?;
        for g in &mut self.parents.levels {
            g.hash.update(&row, bytes)?;
        }
        self.leaf.state.observe(&row.name, 0, cost);
        self.leaf.children.push(row);
        #[cfg(test)]
        self.sample_heap();
        Ok(())
    }
    #[cfg(test)]
    fn sample_heap(&self) {
        let leaf = self.leaf.children.capacity() * size_of::<Row>()
            + self
                .leaf
                .children
                .iter()
                .map(|r| r.name.capacity() + r.value.capacity())
                .sum::<usize>();
        let branches = self.parents.levels.capacity() * size_of::<Group<Edge, DigestState, Cut>>()
            + self
                .parents
                .levels
                .iter()
                .map(|g| {
                    g.children.capacity() * size_of::<Edge>()
                        + g.children.iter().map(|e| e.first.capacity()).sum::<usize>()
                })
                .sum::<usize>();
        self.db
            .page_cache(self.kind)
            .peak_group_heap
            .fetch_max(leaf + branches, std::sync::atomic::Ordering::Relaxed);
    }
    async fn finish(mut self) -> OdbResult<Oid> {
        let leaf = self.leaf().await?;
        let edge = self
            .parents
            .finish(Some(leaf), |g| {
                Self::branch(self.db, self.kind, self.base, g)
            })
            .await?
            .unwrap();
        Ok(edge.id)
    }
}
impl Odb {
    /// Consume sorted rows once. No size hint, rewind, or whole-directory
    /// buffering is required. Only a successfully returned root is published
    /// to the caller; any pages sent before a stream error are immutable.
    pub async fn write_directory_stream(
        &self,
        index: DirectoryIndex,
        rows: impl futures::Stream<Item = OdbResult<Row>> + Send,
        base: Option<Oid>,
    ) -> OdbResult<Oid> {
        let kind = match index {
            DirectoryIndex::Content => Kind::Tree,
            DirectoryIndex::History => Kind::History,
        };
        let mut writer = Writer::new(self, kind, base);
        futures::pin_mut!(rows);
        while let Some(row) = rows.try_next().await? {
            writer.row(row).await?;
        }
        writer.finish().await
    }
}
