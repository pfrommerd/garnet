//! Name-anchored pages for directory contents and provenance. A root is just
//! a page. IDs hash the resolved sorted rows, never a patch or its base ID.
use super::*;
use garnet_repo::records::{DirectoryIndex, DirectoryQuery, DirectoryRow as Row};
use rkyv::{Archive, Deserialize, Serialize};
mod stream;
use garnet_repo::records::DirectoryHasher;
#[cfg(test)]
mod tests;

pub(super) const TAG: u8 = 8;
const MIN: usize = 16;
const MAX: usize = 64;
const BUDGET: usize = 16 * 1024;
const MAX_PAGE_BYTES: usize = 64 * 1024;
const DEPTH: u8 = 8;

#[derive(Debug, Clone, Archive, Serialize, Deserialize)]
struct Edge {
    first: Vec<u8>,
    id: Oid,
    count: u64,
    height: u8,
}
#[derive(Debug, Clone, Archive, Serialize, Deserialize)]
struct Extent {
    id: Oid,
    start: u8,
    len: u8,
    before: u8,
    depth: u8,
}
#[derive(Debug, Archive, Serialize, Deserialize)]
enum Page {
    Leaf { insert: Vec<Row>, copy: Vec<Extent> },
    Branch(Vec<Edge>),
}
archive::record!(Page, ArchivedPage, b"GND2");
impl Page {
    fn stats(&self) -> (u64, u8, u8) {
        match self {
            Self::Leaf { insert, copy } => (
                (insert.len() + copy.iter().map(|c| c.len as usize).sum::<usize>()) as u64,
                0,
                copy.iter().map(|c| c.depth + 1).max().unwrap_or(0),
            ),
            Self::Branch(edges) => (
                edges.iter().map(|e| e.count).sum(),
                1 + edges.iter().map(|e| e.height).max().unwrap(),
                0,
            ),
        }
    }
    fn validate(&self, id: &Oid) -> OdbResult<()> {
        let bad = || corrupt(id, "invalid directory page");
        match self {
            Self::Leaf { insert, copy } => {
                if insert.len() > MAX
                    || copy.len() > MAX
                    || copy.iter().any(|c| {
                        c.len == 0
                            || c.id == *id
                            || c.depth >= DEPTH
                            || c.start as usize + c.len as usize > MAX
                    })
                    || copy.iter().map(|c| c.before as usize).sum::<usize>() > insert.len()
                    || self.stats().0 > MAX as u64
                {
                    return Err(bad());
                }
            }
            Self::Branch(e) => {
                if !(2..=MAX).contains(&e.len())
                    || e.windows(2).any(|w| w[0].first >= w[1].first)
                    || e.iter().any(|v| {
                        v.first.is_empty() || v.id == *id || v.count == 0 || v.height >= 32
                    })
                    || e.iter()
                        .try_fold(0u64, |n, v| n.checked_add(v.count))
                        .is_none()
                {
                    return Err(bad());
                }
            }
        }
        Ok(())
    }
}

#[derive(Debug)]
pub(super) struct Cache {
    #[cfg(test)]
    reads: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    peak_group_heap: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    leaf_reads: std::sync::atomic::AtomicUsize,
    pages: Mutex<Recent<Arc<Page>>>,
    leaves: Mutex<Recent<Arc<Vec<Row>>>>,
}
impl Cache {
    pub fn new() -> Self {
        Self {
            pages: Mutex::new(Recent::new()),
            leaves: Mutex::new(Recent::new()),
            #[cfg(test)]
            reads: Default::default(),
            #[cfg(test)]
            peak_group_heap: Default::default(),
            #[cfg(test)]
            leaf_reads: Default::default(),
        }
    }
}

impl Odb {
    fn page_cache(&self, kind: Kind) -> &Cache {
        match kind {
            Kind::Tree => &self.dirs[0],
            Kind::History => &self.dirs[1],
            _ => unreachable!(),
        }
    }
    async fn directory_page(&self, kind: Kind, id: &Oid) -> OdbResult<Arc<Page>> {
        let cache = self.page_cache(kind);
        if let Some(p) = cache.pages.lock().unwrap().get(id) {
            return Ok(p);
        }
        #[cfg(test)]
        cache
            .reads
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let b = self
            .remote
            .get_immutable(&kind.key(id))
            .await?
            .ok_or_else(|| corrupt(id, "missing directory page"))?;
        let (tag, _) = header(id, &b)?;
        if tag != TAG || b.len() > MAX_PAGE_BYTES {
            return Err(corrupt(id, "invalid directory envelope"));
        }
        let aligned = archive::aligned(b.slice(HEADER..));
        let p: Page = rkyv::deserialize::<_, rkyv::rancor::Error>(Page::access_record(&aligned)?)
            .map_err(std::io::Error::other)?;
        p.validate(id)?;
        #[cfg(test)]
        if matches!(p, Page::Leaf { .. }) {
            cache
                .leaf_reads
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        let p = Arc::new(p);
        cache.pages.lock().unwrap().insert(*id, b.len(), p.clone());
        Ok(p)
    }
    fn leaf_rows<'a>(
        &'a self,
        kind: Kind,
        id: Oid,
        p: Arc<Page>,
    ) -> futures::future::BoxFuture<'a, OdbResult<Arc<Vec<Row>>>> {
        Box::pin(async move {
            let cache = self.page_cache(kind);
            if let Some(rows) = cache.leaves.lock().unwrap().get(&id) {
                return Ok(rows);
            }
            let Page::Leaf { insert, copy } = p.as_ref() else {
                return Err(corrupt(&id, "expected leaf"));
            };
            let mut rows = Vec::with_capacity(p.stats().0 as usize);
            let mut literals = insert.iter();
            for c in copy {
                rows.extend(literals.by_ref().take(c.before as usize).cloned());
                let old = self.directory_page(kind, &c.id).await?;
                let (n, height, depth) = old.stats();
                if height != 0 || depth != c.depth || u64::from(c.start) + u64::from(c.len) > n {
                    return Err(corrupt(&id, "invalid directory extent"));
                }
                let parent = self.leaf_rows(kind, c.id, old).await?;
                rows.extend_from_slice(
                    &parent[c.start as usize..c.start as usize + c.len as usize],
                );
            }
            rows.extend(literals.cloned());
            let mut hash = DirectoryHasher::new(index(kind));
            for row in &rows {
                hash.update(&row.name, &row.value);
            }
            if rows.windows(2).any(|w| w[0].name >= w[1].name) || hash.finish() != id {
                return Err(corrupt(&id, "directory leaf identity or order mismatch"));
            }
            let size = rows.iter().map(|r| r.name.len() + r.value.len() + 48).sum();
            let rows = Arc::new(rows);
            cache.leaves.lock().unwrap().insert(id, size, rows.clone());
            Ok(rows)
        })
    }
    async fn child_page(&self, kind: Kind, e: &Edge) -> OdbResult<Arc<Page>> {
        let p = self.directory_page(kind, &e.id).await?;
        let (n, h, _) = p.stats();
        if n != e.count || h != e.height {
            return Err(corrupt(&e.id, "directory link mismatch"));
        }
        let first = match p.as_ref() {
            Page::Branch(edges) => edges[0].first.clone(),
            Page::Leaf { .. } => self
                .leaf_rows(kind, e.id, p.clone())
                .await?
                .first()
                .ok_or_else(|| corrupt(&e.id, "empty child page"))?
                .name
                .clone(),
        };
        if first != e.first {
            return Err(corrupt(&e.id, "directory separator mismatch"));
        }
        Ok(p)
    }
    async fn locate(
        &self,
        kind: Kind,
        root: Oid,
        name: &[u8],
        height: u8,
    ) -> OdbResult<Option<Oid>> {
        let mut id = root;
        let mut p = self.directory_page(kind, &id).await?;
        loop {
            let h = p.stats().1;
            if h <= height {
                return Ok((h == height).then_some(id));
            }
            let Page::Branch(edges) = p.as_ref() else {
                unreachable!()
            };
            let i = edges
                .partition_point(|e| e.first.as_slice() <= name)
                .saturating_sub(1);
            let e = &edges[i];
            id = e.id;
            if e.height == height {
                return Ok(Some(id));
            }
            p = self.child_page(kind, e).await?;
        }
    }
    pub async fn directory_rows(
        &self,
        index: DirectoryIndex,
        id: Oid,
        query: DirectoryQuery,
    ) -> OdbResult<Vec<Row>> {
        let kind = match index {
            DirectoryIndex::Content => Kind::Tree,
            DirectoryIndex::History => Kind::History,
        };
        if kind == Kind::Tree && id == TreeRecord::empty().id() {
            return Ok(vec![]);
        }
        match query {
            DirectoryQuery::Name(name) => {
                let mut leaf = id;
                let mut page = self.directory_page(kind, &id).await?;
                while let Page::Branch(edges) = page.as_ref() {
                    let Some(i) = edges.partition_point(|e| e.first <= name).checked_sub(1) else {
                        return Ok(vec![]);
                    };
                    let e = &edges[i];
                    leaf = e.id;
                    page = self.child_page(kind, e).await?;
                }
                let rows = self.leaf_rows(kind, leaf, page).await?;
                Ok(rows
                    .binary_search_by(|r| r.name.cmp(&name))
                    .ok()
                    .map(|i| rows[i].clone())
                    .into_iter()
                    .collect())
            }
            DirectoryQuery::Range { start, limit } => {
                if limit == 0 {
                    return Ok(vec![]);
                }
                let end = start.saturating_add(u64::from(limit));
                let mut out = vec![];
                let mut stack = vec![(0, id, self.directory_page(kind, &id).await?)];
                while let Some((at, id, p)) = stack.pop() {
                    let stop = at + p.stats().0;
                    if stop <= start || at >= end {
                        continue;
                    }
                    match p.as_ref() {
                        Page::Leaf { .. } => {
                            let rows = self.leaf_rows(kind, id, p).await?;
                            out.extend_from_slice(
                                &rows[(start.saturating_sub(at)) as usize
                                    ..(stop.min(end) - at) as usize],
                            );
                        }
                        Page::Branch(edges) => {
                            let mut offset = stop;
                            for e in edges.iter().rev() {
                                let last = offset;
                                offset -= e.count;
                                if last > start && offset < end {
                                    stack.push((offset, e.id, self.child_page(kind, e).await?));
                                }
                            }
                        }
                    }
                }
                Ok(out)
            }
        }
    }
    async fn encode_leaf(
        &self,
        kind: Kind,
        slice: &[Row],
        base: Option<Oid>,
        candidate: Option<Oid>,
    ) -> OdbResult<Bytes> {
        let mut best = Page::Leaf {
            insert: slice.to_vec(),
            copy: vec![],
        }
        .encode_record()?;
        if let Some(first) = candidate {
            let mut parents = vec![first];
            if let (Some(root), Some(last)) = (base, slice.last())
                && let Some(other) = self.locate(kind, root, &last.name, 0).await?
                && other != first
            {
                parents.push(other);
            }
            let mut candidates = vec![];
            for parent in parents {
                let p = self.directory_page(kind, &parent).await?;
                let depth = p.stats().2;
                if depth < DEPTH {
                    candidates.push((parent, depth, self.leaf_rows(kind, parent, p).await?));
                }
            }
            let mut insert = vec![];
            let mut copy = vec![];
            let mut before = 0;
            let mut i = 0;
            while i < slice.len() {
                let mut best_run = None;
                for (id, depth, v) in &candidates {
                    if let Ok(j) = v.binary_search_by(|r| r.name.cmp(&slice[i].name)) {
                        let len = slice[i..]
                            .iter()
                            .zip(&v[j..])
                            .take_while(|(a, b)| a == b)
                            .count();
                        if len > 0 && best_run.is_none_or(|(_, _, _, n)| len > n) {
                            best_run = Some((*id, *depth, j, len));
                        }
                    }
                }
                if let Some((id, depth, start, len)) = best_run {
                    copy.push(Extent {
                        id,
                        start: start as u8,
                        len: len as u8,
                        before,
                        depth,
                    });
                    before = 0;
                    i += len;
                } else {
                    insert.push(slice[i].clone());
                    before += 1;
                    i += 1;
                }
            }
            if !copy.is_empty() {
                let patch = Page::Leaf { insert, copy }.encode_record()?;
                if patch.len() < best.len() {
                    best = patch;
                }
            }
        }
        Ok(best)
    }
}

fn index(kind: Kind) -> DirectoryIndex {
    match kind {
        Kind::Tree => DirectoryIndex::Content,
        Kind::History => DirectoryIndex::History,
        _ => unreachable!(),
    }
}
