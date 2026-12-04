//! Immutable AVL rope over chunk references. Lengths are relative to each
//! node: moving a subtree does not change its encoding. The blob ID identifies
//! the canonical CDC sequence, not the (edit-history-dependent) rope shape.
use super::*;

pub(super) const ENCODING: u8 = 4;
const LEAF: usize = 64;
pub(super) type Chunk = (u64, Oid); // byte length, chunk ID
const MAGIC: &[u8] = b"GNRI\x01";

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub(super) struct Link {
    pub len: u64,
    height: u8,
    id: Oid,
}
impl Link {
    fn encode(self, out: &mut Vec<u8>) {
        out.push(self.height);
        out.extend(self.len.to_le_bytes());
        out.extend(self.id);
    }
    fn decode(b: &[u8]) -> Option<Self> {
        if b.len() != 41 || b[0] > 92 {
            return None;
        }
        let len = u64::from_le_bytes(b[1..9].try_into().ok()?);
        (len != 0).then(|| Self {
            height: b[0],
            len,
            id: b[9..].try_into().unwrap(),
        })
    }
}
#[derive(Debug)]
enum Node {
    Leaf(Vec<Chunk>),
    Branch(Link, Link),
}
impl Node {
    fn bytes(&self) -> Vec<u8> {
        let mut b = MAGIC.to_vec();
        match self {
            Self::Leaf(items) => {
                b.push(0);
                for (len, id) in items {
                    b.extend(len.to_le_bytes());
                    b.extend(id);
                }
            }
            Self::Branch(a, c) => {
                b.push(1);
                a.encode(&mut b);
                c.encode(&mut b);
            }
        }
        b
    }
    fn summary(&self) -> Option<(u64, u8)> {
        match self {
            Self::Leaf(items) => Some((items.iter().map(|c| c.0).sum(), 0)),
            Self::Branch(a, b) => Some((a.len.checked_add(b.len)?, 1 + a.height.max(b.height))),
        }
    }
    fn decode(link: Link, bytes: &[u8]) -> Option<Self> {
        if digest(bytes) != link.id {
            return None;
        }
        let (&tag, b) = bytes.strip_prefix(MAGIC)?.split_first()?;
        let n = match tag {
            0 if !b.is_empty() && b.len() <= 40 * LEAF && b.len() % 40 == 0 => {
                let mut v = Vec::new();
                for item in b.chunks_exact(40) {
                    let len = u64::from_le_bytes(item[..8].try_into().ok()?);
                    if !(1..=65536).contains(&len) {
                        return None;
                    }
                    v.push((len, item[8..].try_into().ok()?));
                }
                Self::Leaf(v)
            }
            1 if b.len() == 82 => {
                let a = Link::decode(&b[..41])?;
                let c = Link::decode(&b[41..])?;
                if a.height.abs_diff(c.height) > 1 {
                    return None;
                }
                Self::Branch(a, c)
            }
            _ => return None,
        };
        (n.summary()? == (link.len, link.height)).then_some(n)
    }
}
#[derive(Debug)]
pub(super) struct Tree {
    root: Link,
    cache: Mutex<Recent<Arc<Node>>>,
}
impl Tree {
    pub fn decode(id: &Oid, b: &[u8]) -> OdbResult<Self> {
        Ok(Self {
            root: Link::decode(b).ok_or_else(|| corrupt(id, "invalid rope root"))?,
            cache: Mutex::new(Recent::new()),
        })
    }
    pub fn len(&self) -> u64 {
        self.root.len
    }
    async fn load(&self, remote: &Remote, l: Link) -> OdbResult<Arc<Node>> {
        if let Some(n) = self.cache.lock().unwrap().get(&l.id)
            && n.summary() == Some((l.len, l.height))
        {
            return Ok(n);
        }
        let b = remote
            .get_immutable(&key("blob-index", &l.id))
            .await?
            .ok_or_else(|| corrupt(&l.id, "missing rope node"))?;
        let n = Arc::new(Node::decode(l, &b).ok_or_else(|| corrupt(&l.id, "invalid rope node"))?);
        self.cache.lock().unwrap().insert(l.id, b.len(), n.clone());
        Ok(n)
    }
    /// Return only intersecting chunks, annotated with their file offsets.
    pub async fn range(&self, remote: &Remote, r: Range<u64>) -> OdbResult<Vec<(u64, Chunk)>> {
        let mut out = Vec::new();
        let mut stack = vec![(0, self.root)];
        while let Some((mut at, l)) = stack.pop() {
            if at >= r.end || at + l.len <= r.start {
                continue;
            }
            match self.load(remote, l).await?.as_ref() {
                Node::Branch(a, b) => {
                    stack.push((at + a.len, *b));
                    stack.push((at, *a));
                }
                Node::Leaf(items) => {
                    for &c in items {
                        if at < r.end && at + c.0 > r.start {
                            out.push((at, c));
                        }
                        at += c.0;
                    }
                }
            }
        }
        Ok(out)
    }
}

/// Base inspection belongs to the linear snapshot scan. Editing uses only the
/// paths at the splice boundaries; flushing stops at every persisted node.
#[derive(Default)]
pub(super) struct Editor {
    nodes: HashMap<Oid, Arc<Node>>,
    pending: HashSet<Oid>,
    base: Option<Link>,
    pub old: Vec<Chunk>,
}
impl Editor {
    pub async fn inspect(&mut self, tree: &Tree, remote: &Remote) -> OdbResult<()> {
        self.base = Some(tree.root);
        // A cold scan needs all base references. Fetch siblings concurrently
        // and fetch shared nodes only once, before walking them in file order.
        let mut seen = HashSet::from([tree.root.id]);
        let mut level = vec![tree.root];
        while !level.is_empty() {
            let mut loads = futures::stream::iter(
                std::mem::take(&mut level)
                    .into_iter()
                    .map(|l| async move { Ok::<_, OdbError>((l, tree.load(remote, l).await?)) }),
            )
            .buffer_unordered(8);
            while let Some((l, n)) = loads.try_next().await? {
                if let Node::Branch(a, b) = n.as_ref() {
                    for child in [a, b] {
                        if seen.insert(child.id) {
                            level.push(*child);
                        }
                    }
                }
                self.nodes.insert(l.id, n);
            }
        }
        let mut stack = vec![tree.root];
        while let Some(l) = stack.pop() {
            let n = &self.nodes[&l.id];
            if n.summary() != Some((l.len, l.height)) {
                return Err(corrupt(&l.id, "inconsistent rope link"));
            }
            match n.as_ref() {
                Node::Leaf(v) => self.old.extend_from_slice(v),
                Node::Branch(a, b) => {
                    stack.push(*b);
                    stack.push(*a);
                }
            }
        }
        Ok(())
    }
    fn make(&mut self, n: Node) -> Link {
        let (len, height) = n.summary().expect("subsequence of a checked file length");
        let id = digest(&n.bytes());
        self.nodes.entry(id).or_insert_with(|| {
            self.pending.insert(id);
            Arc::new(n)
        });
        Link { len, height, id }
    }
    fn pair(&mut self, a: Link, b: Link) -> Link {
        self.make(Node::Branch(a, b))
    }
    fn children(&self, l: Link) -> (Link, Link) {
        match *self.nodes[&l.id] {
            Node::Branch(a, b) => (a, b),
            _ => unreachable!("non-leaf AVL spine"),
        }
    }
    fn balance(&mut self, a: Link, b: Link) -> Link {
        if a.height > b.height + 1 {
            let (l, r) = self.children(a);
            if l.height >= r.height {
                let t = self.pair(r, b);
                self.pair(l, t)
            } else {
                let (x, y) = self.children(r);
                let p = self.pair(l, x);
                let q = self.pair(y, b);
                self.pair(p, q)
            }
        } else if b.height > a.height + 1 {
            let (l, r) = self.children(b);
            if r.height >= l.height {
                let t = self.pair(a, l);
                self.pair(t, r)
            } else {
                let (x, y) = self.children(l);
                let p = self.pair(a, x);
                let q = self.pair(y, r);
                self.pair(p, q)
            }
        } else {
            self.pair(a, b)
        }
    }
    fn join(&mut self, a: Link, b: Link) -> Link {
        // Keep repeated small edits from fragmenting the rope into tiny leaves.
        if let (Node::Leaf(l), Node::Leaf(r)) =
            (self.nodes[&a.id].as_ref(), self.nodes[&b.id].as_ref())
            && l.len() + r.len() <= LEAF
        {
            let merged = l.iter().chain(r).copied().collect();
            return self.make(Node::Leaf(merged));
        }
        if a.height > b.height + 1 {
            let (l, r) = self.children(a);
            let t = self.join(r, b);
            self.balance(l, t)
        } else if b.height > a.height + 1 {
            let (l, r) = self.children(b);
            let t = self.join(a, l);
            self.balance(t, r)
        } else {
            self.pair(a, b)
        }
    }
    fn concat(&mut self, a: Option<Link>, b: Option<Link>) -> Option<Link> {
        match (a, b) {
            (Some(a), Some(b)) => Some(self.join(a, b)),
            _ => a.or(b),
        }
    }
    fn build(&mut self, v: &[Chunk]) -> Option<Link> {
        if v.is_empty() {
            return None;
        }
        if v.len() <= LEAF {
            return Some(self.make(Node::Leaf(v.to_vec())));
        }
        let (a, b) = v.split_at(v.len() / 2);
        let p = self.build(a).unwrap();
        let q = self.build(b).unwrap();
        Some(self.pair(p, q))
    }
    /// Retain a contiguous interval. Whole subtrees are returned by reference.
    fn slice(&mut self, l: Link, r: Range<u64>) -> Option<Link> {
        if r.is_empty() {
            return None;
        }
        if r == (0..l.len) {
            return Some(l);
        }
        let n = self.nodes[&l.id].clone();
        match n.as_ref() {
            Node::Leaf(v) => {
                let mut at = 0;
                let mut keep = Vec::new();
                for &c in v {
                    if r.contains(&at) {
                        keep.push(c);
                    }
                    at += c.0;
                }
                self.build(&keep)
            }
            Node::Branch(a, b) => {
                let p = self.slice(*a, r.start.min(a.len)..r.end.min(a.len));
                let q = self.slice(
                    *b,
                    r.start.saturating_sub(a.len)..r.end.saturating_sub(a.len),
                );
                self.concat(p, q)
            }
        }
    }
    pub async fn publish(mut self, db: &Odb, id: Oid, chunks: &[Chunk]) -> OdbResult<()> {
        let (mut prefix, mut prefix_bytes) = (0, 0);
        for (a, b) in chunks.iter().zip(&self.old) {
            if a != b {
                break;
            }
            prefix += 1;
            prefix_bytes += a.0;
        }
        let (mut suffix, mut suffix_bytes) = (0, 0);
        for (a, b) in chunks[prefix..]
            .iter()
            .rev()
            .zip(self.old[prefix..].iter().rev())
        {
            if a != b {
                break;
            }
            suffix += 1;
            suffix_bytes += a.0;
        }
        let mid = self.build(&chunks[prefix..chunks.len() - suffix]);
        let root = if let Some(base) = self.base {
            let left = self.slice(base, 0..prefix_bytes);
            let right = self.slice(base, base.len - suffix_bytes..base.len);
            let p = self.concat(left, mid);
            self.concat(p, right)
        } else {
            mid
        }
        .expect("nonempty sharded file");
        let mut stack = vec![root];
        let mut uploads = Vec::new();
        while let Some(l) = stack.pop() {
            if self.pending.remove(&l.id) {
                let n = &self.nodes[&l.id];
                if let Node::Branch(a, b) = n.as_ref() {
                    stack.extend([*a, *b]);
                }
                uploads.push((l.id, n.bytes()));
            }
        }
        futures::stream::iter(
            uploads
                .into_iter()
                .map(|(id, b)| async move { db.put(&key("blob-index", &id), b.into()).await }),
        )
        .buffer_unordered(8)
        .try_collect::<Vec<_>>()
        .await?;
        let mut link = Vec::new();
        root.encode(&mut link);
        db.put(
            &Kind::Blob.key(&id),
            record(ENCODING, root.len, &link).into(),
        )
        .await?;
        db.known.lock().unwrap().insert((Kind::Blob, id));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(i: u64) -> Chunk {
        (16_384 + i % 512, digest(&i.to_le_bytes()))
    }

    #[tokio::test]
    async fn splices_share_subtrees_and_ranges_skip_unrelated_index_nodes() {
        let remote = Remote::with_store(
            "memory://rope",
            Arc::new(object_store::memory::InMemory::new()),
            "repo",
        );
        let db = Odb::new(remote.clone());
        // Logical data is never fetched by index construction or navigation.
        let mut items: Vec<_> = (0..16384).map(chunk).collect();
        let mut editor = Editor::default();
        let mut previous_count = 0;
        for revision in 0..12u64 {
            let at = match revision % 4 {
                0 => 0,
                1 => items.len() / 3,
                2 => items.len() - 1,
                _ => items.len() / 2,
            };
            if revision > 0 {
                if revision % 2 == 0 {
                    items.drain(at..(at + 75).min(items.len()));
                } else {
                    items.splice(at..at, (0..3).map(|i| chunk(1_000_000 + revision * 3 + i)));
                }
            }
            let id = digest(&revision.to_le_bytes());
            editor.publish(&db, id, &items).await.unwrap();
            let reader = db.open_blob(&id).await.unwrap().unwrap();
            let Payload::Tree(t) = reader.data else {
                panic!("expected tree")
            };
            let keys = remote.list("blob-index").await.unwrap().len();
            if revision > 0 {
                assert!(
                    keys - previous_count <= 6 * (1 + t.root.height as usize),
                    "a local edit rewrote too many nodes"
                );
            }
            previous_count = keys;
            if revision == 0 {
                let root = t.load(&remote, t.root).await.unwrap();
                let Node::Branch(_, right) = root.as_ref() else {
                    panic!()
                };
                let k = key("blob-index", &right.id);
                let bytes = remote.get(&k).await.unwrap().unwrap();
                remote.delete(&k).await.unwrap();
                assert_eq!(t.range(&remote, 0..1).await.unwrap(), vec![(0, items[0])]);
                assert!(t.range(&remote, t.len() - 1..t.len()).await.is_err());
                remote.put(&k, bytes).await.unwrap();
            }
            editor = Editor::default();
            editor.inspect(&t, &remote).await.unwrap();
            assert_eq!(editor.old, items);
        }
    }
}
