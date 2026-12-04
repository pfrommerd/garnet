//! One archive for every blob. `before` consumes bytes from the literal pool
//! before copying a source range; any remaining literals follow the last copy.
use super::*;
use rkyv::{Archive, Deserialize, Serialize};

pub(super) const TAG: u8 = 6;
pub(super) const FANOUT: usize = 64;
pub(super) const MAX_DEPTH: u8 = 8;
pub(super) fn hasher() -> blake3::Hasher {
    let mut h = blake3::Hasher::new();
    h.update(b"Garnet:resolved-blob:1\0");
    h
}
pub(super) fn id(bytes: &[u8]) -> Oid {
    let mut h = hasher();
    h.update(bytes);
    h.finalize().into()
}

#[derive(Archive, Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Link {
    pub id: Oid,
    pub len: u64,
    pub depth: u8,
    pub height: u8,
}
#[derive(Archive, Serialize, Deserialize, Clone, Copy, Debug)]
pub(super) struct CopySpan {
    pub source: Link,
    pub start: u64,
    pub len: u64,
    pub before: u32,
}
impl Link {
    pub fn whole(self) -> CopySpan {
        CopySpan {
            source: self,
            start: 0,
            len: self.len,
            before: 0,
        }
    }
}
#[derive(Archive, Serialize, Deserialize)]
pub(super) struct Composite {
    pub refs: Vec<CopySpan>,
    pub literals: Vec<u8>,
}
archive::record!(Composite, ArchivedComposite, b"GNCB");
impl Composite {
    pub fn literal(b: &[u8]) -> Self {
        Self {
            refs: vec![],
            literals: b.into(),
        }
    }
    pub fn index(children: &[Link]) -> Self {
        Self {
            refs: children.iter().map(|c| c.whole()).collect(),
            literals: vec![],
        }
    }
}
#[derive(Debug)]
pub(super) struct Node {
    pub link: Link,
    pub refs: Vec<CopySpan>,
    literals: Bytes,
}
pub(super) type Cache = Mutex<Recent<Arc<Node>>>;
impl Node {
    pub fn decode(id: &Oid, data: Bytes) -> OdbResult<Self> {
        let data = archive::aligned(data);
        let a = Composite::access_record(&data)?;
        if a.refs.len() > FANOUT {
            return Err(corrupt(id, "composite fanout"));
        }
        let literals = data.slice_ref(a.literals.as_slice());
        let mut refs = Vec::with_capacity(a.refs.len());
        let mut len = literals.len() as u64;
        let mut consumed = 0u64;
        let mut depth = 0;
        let mut height = 0;
        let mut index = !a.refs.is_empty() && literals.is_empty();
        for r in a.refs.iter() {
            let source = Link {
                id: r.source.id,
                len: r.source.len.to_native(),
                height: r.source.height,
                depth: r.source.depth,
            };
            let (start, n, before) = (r.start.to_native(), r.len.to_native(), r.before.to_native());
            if source.id == *id
                || source.height > 32
                || source.depth > MAX_DEPTH
                || n == 0
                || n > source.len
                || start > source.len - n
            {
                return Err(corrupt(id, "invalid composite reference"));
            }
            consumed += u64::from(before);
            len = len
                .checked_add(n)
                .ok_or_else(|| corrupt(id, "composite length overflow"))?;
            depth = depth.max(source.depth);
            height = height.max(source.height);
            index &= start == 0 && n == source.len;
            refs.push(CopySpan {
                source,
                start,
                len: n,
                before,
            });
        }
        if consumed > literals.len() as u64 {
            return Err(corrupt(id, "invalid literal range"));
        }
        if index {
            height += 1;
        } else {
            height = 0;
            if !refs.is_empty() {
                depth += 1;
            }
        }
        if depth > MAX_DEPTH || height > 32 {
            return Err(corrupt(id, "composite nesting limit"));
        }
        Ok(Self {
            link: Link {
                id: *id,
                len,
                height,
                depth,
            },
            refs,
            literals,
        })
    }
    pub async fn fetch(remote: &Remote, cache: &Cache, l: Link) -> OdbResult<Arc<Self>> {
        let hit = cache.lock().unwrap().get(&l.id);
        let node = if let Some(n) = hit {
            n
        } else {
            let b = remote
                .get_immutable(&Kind::Blob.key(&l.id))
                .await?
                .ok_or_else(|| corrupt(&l.id, "missing child blob"))?;
            if header(&l.id, &b)? != (TAG, l.len) {
                return Err(corrupt(&l.id, "wrong child header"));
            }
            let n = Arc::new(Self::decode(&l.id, b.slice(HEADER..))?);
            cache.lock().unwrap().insert(l.id, b.len(), n.clone());
            n
        };
        if node.link != l {
            return Err(corrupt(&l.id, "inconsistent composite summary"));
        }
        Ok(node)
    }
    pub async fn range(
        &self,
        remote: &Remote,
        cache: &Cache,
        r: Range<u64>,
    ) -> OdbResult<Vec<Bytes>> {
        enum Work {
            Data(Bytes),
            Ref(Link, Range<u64>),
        }
        fn expand(n: &Node, r: Range<u64>, stack: &mut Vec<Work>) -> OdbResult<()> {
            if r.start > r.end || r.end > n.link.len {
                return Err(corrupt(&n.link.id, "invalid composite range"));
            }
            if r.is_empty() {
                return Ok(());
            }
            let mut at = 0u64;
            let mut lit = 0usize;
            for span in &n.refs {
                let end = at + u64::from(span.before);
                if at < r.end && r.start < end && at < end {
                    stack.push(Work::Data(n.literals.slice(
                        lit + r.start.saturating_sub(at) as usize
                            ..lit + (end.min(r.end) - at) as usize,
                    )));
                }
                lit += span.before as usize;
                at = end;
                let end = at + span.len;
                if at < r.end && r.start < end {
                    stack.push(Work::Ref(
                        span.source,
                        span.start + r.start.saturating_sub(at)..span.start + (end.min(r.end) - at),
                    ));
                }
                at = end;
            }
            if at < r.end {
                stack.push(Work::Data(n.literals.slice(
                    lit + r.start.saturating_sub(at) as usize..lit + (r.end - at) as usize,
                )));
            }
            Ok(())
        }
        let mut stack = vec![];
        expand(self, r, &mut stack)?;
        loop {
            // Fetch only intersecting children, concurrently, once per level.
            // Two sides of a patch often reference the same base leaf.
            let mut seen = HashSet::new();
            let wanted: Vec<_> = stack
                .iter()
                .filter_map(|w| match w {
                    Work::Ref(l, _) if seen.insert(l.id) => Some(*l),
                    _ => None,
                })
                .collect();
            if wanted.is_empty() {
                return Ok(stack
                    .into_iter()
                    .map(|w| match w {
                        Work::Data(b) => b,
                        _ => unreachable!(),
                    })
                    .collect());
            }
            let nodes: HashMap<_, _> =
                futures::stream::iter(wanted.into_iter().map(|l| async move {
                    Ok::<_, OdbError>((l.id, Self::fetch(remote, cache, l).await?))
                }))
                .buffer_unordered(8)
                .try_collect()
                .await?;
            let mut next = Vec::with_capacity(stack.len());
            for w in stack {
                match w {
                    Work::Data(_) => next.push(w),
                    Work::Ref(l, r) => {
                        let n = &nodes[&l.id];
                        if n.link != l {
                            return Err(corrupt(&l.id, "inconsistent composite summary"));
                        }
                        expand(n, r, &mut next)?;
                    }
                }
            }
            stack = next;
        }
    }

    pub async fn full(&self, remote: &Remote, cache: &Cache) -> OdbResult<Bytes> {
        if self.refs.is_empty() {
            return Ok(self.literals.clone());
        }
        let capacity = usize::try_from(self.link.len)
            .map_err(|_| corrupt(&self.link.id, "blob too large for address space"))?;
        let mut out = Vec::new();
        out.try_reserve_exact(capacity)
            .map_err(std::io::Error::other)?;
        let mut start = 0;
        while start < self.link.len {
            const READ_BATCH: u64 = 4 << 20;
            let end = start.saturating_add(READ_BATCH).min(self.link.len);
            for part in self.range(remote, cache, start..end).await? {
                out.extend_from_slice(&part);
            }
            start = end;
        }
        Ok(out.into())
    }
}
