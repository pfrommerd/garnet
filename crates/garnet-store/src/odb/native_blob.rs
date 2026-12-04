//! CDC chooses logical leaves first. Every leaf and every index is interned by
//! the hash of its resolved bytes, not by the encoding chosen on this write.
use super::*;
use composite::{Composite, CopySpan, Link, Node};
use fastcdc::v2020::AsyncStreamCDC;
use futures::{AsyncRead, AsyncReadExt as _};

mod matcher;

const SMALL: usize = 65536;
const MIB: u32 = 1 << 20;
const TOP_TIER: u64 = 256 << 20;
fn chunk_sizes(size: u64) -> (u32, u32, u32) {
    let target = if size <= SMALL as u64 {
        4096
    } else if size < 8 << 20 {
        32768
    } else if size < TOP_TIER {
        MIB
    } else {
        4 * MIB
    };
    ((target / 2).min(MIB), target, target * 2)
}
const MAX_REWRITE_PERCENT: usize = 25;

#[derive(Default)]
struct Base {
    leaves: Vec<Link>,
    by_id: HashMap<Oid, usize>,
}
impl Base {
    async fn inspect(db: &Odb, id: &Oid) -> OdbResult<Self> {
        let mut base = Self::default();
        let reader = db
            .open_blob(id)
            .await?
            .ok_or_else(|| corrupt(id, "missing edit base"))?;
        let mut stack = vec![reader.node.link];
        while let Some(l) = stack.pop() {
            if l.height == 0 {
                base.by_id.entry(l.id).or_insert(base.leaves.len());
                base.leaves.push(l);
            } else {
                let n = Node::fetch(&db.remote, &db.chunks, l).await?;
                stack.extend(n.refs.iter().rev().map(|r| r.source));
            }
        }
        Ok(base)
    }
}

// Compare the new leaf against a bounded window of old leaves. Anchoring the
// two ends separately also handles a boundary moving across an old leaf.
fn patch(bytes: &[u8], old: &[u8], sources: &[(usize, Link)]) -> Option<Composite> {
    const ANCHOR: usize = 16;
    if bytes.len() < ANCHOR {
        return None;
    }
    let p = old.windows(ANCHOR).position(|w| w == &bytes[..ANCHOR]);
    let prefix = p.map_or(0, |p| {
        old[p..]
            .iter()
            .zip(bytes)
            .take_while(|(a, b)| a == b)
            .count()
    });
    let s = old
        .windows(ANCHOR)
        .rposition(|w| w == &bytes[bytes.len() - ANCHOR..])
        .map(|i| i + ANCHOR);
    let suffix = s.map_or(0, |end| {
        old[..end]
            .iter()
            .rev()
            .zip(bytes.iter().rev())
            .take(bytes.len() - prefix)
            .take_while(|(a, b)| a == b)
            .count()
    });
    let kept = prefix + suffix;
    let inserted = bytes.len() - kept;
    if kept == 0 || inserted * 100 > MAX_REWRITE_PERCENT * bytes.len() {
        return None;
    }
    if let (Some(p), Some(s)) = (p, s)
        && suffix > 0
        && p + prefix > s - suffix
    {
        return None;
    }
    let mut refs = vec![];
    let mut old_len = 0;
    let mut used = HashSet::new();
    for (range, mut before) in [
        (p.unwrap_or(0)..p.unwrap_or(0) + prefix, 0),
        (s.unwrap_or(0) - suffix..s.unwrap_or(0), inserted),
    ] {
        for &(at, l) in sources {
            let lo = at.max(range.start);
            let hi = (at + l.len as usize).min(range.end);
            if lo >= hi {
                continue;
            }
            if l.depth >= composite::MAX_DEPTH {
                return None;
            }
            if used.insert(at) {
                old_len += l.len as usize;
            }
            refs.push(CopySpan {
                source: l,
                start: (lo - at) as u64,
                len: (hi - lo) as u64,
                before: before as u32,
            });
            before = 0;
        }
    }
    let changed = inserted.max(old_len - kept);
    if changed * 100 > MAX_REWRITE_PERCENT * old_len.max(bytes.len()) {
        return None;
    }
    Some(Composite {
        refs,
        literals: bytes[prefix..bytes.len() - suffix].into(),
    })
}

type Group = frontier::Group<Link, blake3::Hasher>;
impl Odb {
    /// Content ID shared by every representation of these bytes.
    pub fn blob_id(bytes: &[u8]) -> Oid {
        composite::id(bytes)
    }
    pub(super) async fn existing_node(&self, id: &Oid) -> OdbResult<Option<Arc<Node>>> {
        if let Some(n) = self.chunks.lock().unwrap().get(id) {
            return Ok(Some(n));
        }
        let Some(b) = self.remote.get_immutable(&Kind::Blob.key(id)).await? else {
            return Ok(None);
        };
        let (tag, len) = header(id, &b)?;
        if tag != composite::TAG {
            return Err(corrupt(id, "expected composite"));
        }
        let n = Arc::new(Node::decode(id, b.slice(HEADER..))?);
        if n.link.len != len {
            return Err(corrupt(id, "wrong blob length"));
        }
        self.chunks.lock().unwrap().insert(*id, b.len(), n.clone());
        Ok(Some(n))
    }
    async fn intern(&self, id: Oid, len: u64, archive: Bytes) -> OdbResult<Link> {
        let n = Arc::new(Node::decode(&id, archive.clone())?);
        if n.link.len != len {
            return Err(corrupt(&id, "writer length mismatch"));
        }
        let b = record(composite::TAG, len, &archive);
        if self
            .remote
            .put_if_absent(&Kind::Blob.key(&id), b.into())
            .await?
        {
            self.chunks
                .lock()
                .unwrap()
                .insert(id, archive.len(), n.clone());
            Ok(n.link)
        } else {
            // Another representation may already have won. Use its actual depth.
            Ok(self
                .existing_node(&id)
                .await?
                .ok_or_else(|| corrupt(&id, "missing published blob"))?
                .link)
        }
    }
    async fn group(&self, g: Group) -> OdbResult<Link> {
        if g.children.len() == 1 {
            return Ok(g.children[0]);
        }
        let id = g.hash.finalize().into();
        if let Some(n) = self.existing_node(&id).await? {
            return Ok(n.link);
        }
        self.intern(
            id,
            g.children.iter().map(|c| c.len).sum(),
            Composite::index(&g.children).encode_record()?,
        )
        .await
    }
    async fn leaf(&self, id: Oid, bytes: &[u8], candidates: &[Link]) -> OdbResult<Link> {
        if let Some(n) = self.existing_node(&id).await? {
            return Ok(n.link);
        }
        let mut best = Composite::literal(bytes).encode_record()?;
        let mut window = vec![];
        let mut sources = vec![];
        for &l in candidates {
            if l.depth >= composite::MAX_DEPTH || l.len > SMALL as u64 {
                break;
            }
            let n = Node::fetch(&self.remote, &self.chunks, l).await?;
            let old = n
                .range(&self.remote, &self.chunks, 0..l.len)
                .await?
                .concat();
            sources.push((window.len(), l));
            window.extend(old);
            let original_cost = best.len();
            // Compare actual archived sizes. A two-ended match can be cheaper
            // than describing several small interior runs on a simple edit.
            for delta in [
                patch(bytes, &window, &sources),
                matcher::multi_region(bytes, &window, &sources),
            ]
            .into_iter()
            .flatten()
            {
                let enc = delta.encode_record()?;
                if enc.len() < best.len() {
                    best = enc;
                }
            }
            if best.len() < original_cost {
                break;
            }
        }
        self.intern(id, bytes.len() as u64, best).await
    }
    pub async fn write_blob(&self, mut content: &[u8]) -> OdbResult<Oid> {
        let size = content.len() as u64;
        Ok(self.write_sized_blob(&mut content, size, None).await?.0)
    }
    pub async fn write_blob_stream(
        &self,
        input: &mut (dyn AsyncRead + Send + Unpin),
    ) -> OdbResult<(Oid, u64)> {
        self.write_blob_from_base(input, None).await
    }
    pub async fn write_blob_from_base(
        &self,
        input: &mut (dyn AsyncRead + Send + Unpin),
        base: Option<&Oid>,
    ) -> OdbResult<(Oid, u64)> {
        // jj also accepts non-seekable readers with no length. Replay only the
        // prefix needed to determine the tier, spilling it to disk if needed.
        use std::io::Seek as _;
        let mut prefix = futures::io::AllowStdIo::new(tempfile::spooled_tempfile(1 << 20));
        let n = futures::io::copy((&mut *input).take(TOP_TIER), &mut prefix).await?;
        prefix.get_mut().rewind()?;
        self.write_chunked_blob(
            &mut prefix.chain(input),
            n,
            (n < TOP_TIER).then_some(n),
            base,
        )
        .await
    }
    pub async fn write_sized_blob(
        &self,
        input: &mut (dyn AsyncRead + Send + Unpin),
        size: u64,
        base: Option<&Oid>,
    ) -> OdbResult<(Oid, u64)> {
        self.write_chunked_blob(input, size, Some(size), base).await
    }
    async fn write_chunked_blob(
        &self,
        input: &mut (dyn AsyncRead + Send + Unpin),
        tier_size: u64,
        expected: Option<u64>,
        base: Option<&Oid>,
    ) -> OdbResult<(Oid, u64)> {
        let (min, target, max) = chunk_sizes(tier_size);
        let mut small;
        let input: &mut (dyn AsyncRead + Send + Unpin) = if tier_size <= SMALL as u64 {
            let mut bytes = Vec::with_capacity(tier_size as usize);
            (&mut *input)
                .take(tier_size + 1)
                .read_to_end(&mut bytes)
                .await?;
            if bytes.len() as u64 != tier_size {
                return Err(std::io::Error::other("blob length mismatch").into());
            }
            if let Some(n) = self.existing_node(&composite::id(&bytes)).await? {
                return Ok((n.link.id, n.link.len));
            }
            small = futures::io::Cursor::new(bytes);
            &mut small
        } else {
            input
        };
        let base = match base {
            Some(id) => Base::inspect(self, id).await?,
            None => Base::default(),
        };
        let mut cursor: usize = 0;
        let mut frontier = frontier::Frontier::new(composite::hasher());
        let mut size = 0u64;
        let mut cdc = AsyncStreamCDC::new(input, min, target, max);
        let stream = cdc
            .as_stream()
            .map_err(|e| OdbError::Archive(std::io::Error::other(e)))
            .map_ok(|c| {
                let id = composite::id(&c.data);
                let start = cursor.min(base.leaves.len());
                let candidates = &base.leaves[start..(start + 2).min(base.leaves.len())];
                let reused = base.by_id.get(&id).map(|&i| {
                    cursor = i;
                    base.leaves[i]
                });
                cursor = cursor.saturating_add(1);
                async move {
                    let link = match reused {
                        Some(l) => l,
                        None => self.leaf(id, &c.data, candidates).await?,
                    };
                    Ok::<_, OdbError>((link, c.data))
                }
            })
            .try_buffered((8 * MIB / max).min(8) as usize);
        futures::pin_mut!(stream);
        while let Some((mut link, bytes)) = stream.try_next().await? {
            size = size
                .checked_add(bytes.len() as u64)
                .ok_or_else(|| std::io::Error::other("blob too large"))?;
            for g in &mut frontier.levels {
                g.hash.update(&bytes);
            }
            for i in 0.. {
                let Some(group) = frontier.offer(
                    i,
                    link,
                    |v, _| v.len() == composite::FANOUT || (v.len() >= 16 && link.id[0] & 31 == 0),
                    composite::hasher,
                ) else {
                    break;
                };
                link = self.group(group).await?;
            }
        }
        if expected.is_some_and(|n| n != size) {
            return Err(std::io::Error::other("blob length mismatch").into());
        }
        let carry = frontier.finish(None, |g| self.group(g)).await?;
        let root = match carry {
            Some(l) => l,
            None => self.leaf(composite::id(&[]), &[], &[]).await?,
        };
        Ok((root.id, size))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selects_one_tier_from_total_length() {
        for (n, t) in [
            (0, 4096),
            (65536, 4096),
            (65537, 32768),
            ((8 << 20) - 1, 32768),
            (8 << 20, MIB),
            (TOP_TIER - 1, MIB),
            (TOP_TIER, 4 * MIB),
            (u64::MAX, 4 * MIB),
        ] {
            assert_eq!(chunk_sizes(n), ((t / 2).min(MIB), t, t * 2));
        }
    }

    #[tokio::test]
    async fn a_resegmented_leaf_can_patch_two_base_leaves() {
        let remote = Remote::with_store(
            "memory://two",
            Arc::new(object_store::memory::InMemory::new()),
            "repo",
        );
        let db = Odb::new(remote);
        let left = vec![7; 1900];
        let right = vec![31; 1800];
        let l = db.write_blob(&left).await.unwrap();
        let r = db.write_blob(&right).await.unwrap();
        let sources = [
            (0, db.existing_node(&l).await.unwrap().unwrap().link),
            (1900, db.existing_node(&r).await.unwrap().unwrap().link),
        ];
        let original = [left, right].concat();
        let mut new = original.clone();
        new.splice(1800..2000, [42; 500]);
        let delta = patch(&new, &original, &sources).unwrap();
        assert_eq!(delta.refs.len(), 2);
        assert_eq!(delta.literals, vec![42; 500]);
        let link = db
            .intern(
                composite::id(&new),
                new.len() as u64,
                delta.encode_record().unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(link.depth, 1);
        assert_eq!(
            &db.read_kind(&link.id, Kind::Blob).await.unwrap().unwrap()[..],
            new
        );
    }
}
