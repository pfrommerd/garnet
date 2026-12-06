//! Which commits each commit replaced, and the operation that recorded it.
//!
//! jj keeps this on operations, so answering it means walking the operation
//! log. The table stores it by commit. Every indexed operation names a chain
//! of immutable segments holding the records of that operation and all its
//! ancestors; a new operation adds a segment on top of its parent's chain, and
//! small segments are folded into their parents so chains stay logarithmic.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// The table holds ids as jj wrote them.
type Evolution = garnet_core::graph_index::Evolution<CommitId, OperationId>;
use jj_lib::backend::CommitId;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::OperationId;
use jj_lib::operation::Operation;

const MAGIC: &[u8; 4] = b"GEVO";

#[derive(Debug, Clone)]
struct Record {
    order: u64,
    operation: OperationId,
    predecessors: Vec<CommitId>,
}

type Records = BTreeMap<CommitId, Record>;

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.to_owned())
}

/// Records sorted by commit ID, read in place.
#[derive(Debug)]
struct Segment {
    data: Vec<u8>,
    parent: String,
    commit_len: usize,
    operation_len: usize,
    count: usize,
    /// Where the sorted `(commit, offset)` table starts.
    table: usize,
    records: usize,
}

impl Segment {
    fn encode(parent: &str, records: &Records) -> io::Result<Vec<u8>> {
        let (first_commit, first) = records.iter().next().ok_or_else(|| invalid("empty"))?;
        let commit_len = first_commit.as_bytes().len();
        let operation_len = first.operation.as_bytes().len();
        let lengths = || invalid("evolution record has an unexpected ID length");
        let mut out = MAGIC.to_vec();
        out.push(u8::try_from(commit_len).map_err(|_| lengths())?);
        out.push(u8::try_from(operation_len).map_err(|_| lengths())?);
        out.extend(
            u16::try_from(parent.len())
                .map_err(|_| lengths())?
                .to_le_bytes(),
        );
        out.extend(parent.as_bytes());
        out.extend(
            u32::try_from(records.len())
                .map_err(|_| lengths())?
                .to_le_bytes(),
        );
        let mut body = vec![];
        for (commit, record) in records {
            if commit.as_bytes().len() != commit_len
                || record.operation.as_bytes().len() != operation_len
                || record
                    .predecessors
                    .iter()
                    .any(|p| p.as_bytes().len() != commit_len)
            {
                return Err(lengths());
            }
            out.extend(commit.as_bytes());
            out.extend(
                u32::try_from(body.len())
                    .map_err(|_| lengths())?
                    .to_le_bytes(),
            );
            body.extend(record.order.to_le_bytes());
            body.extend(record.operation.as_bytes());
            body.extend(
                u16::try_from(record.predecessors.len())
                    .map_err(|_| lengths())?
                    .to_le_bytes(),
            );
            for predecessor in &record.predecessors {
                body.extend(predecessor.as_bytes());
            }
        }
        out.extend(body);
        Ok(out)
    }

    fn decode(data: Vec<u8>) -> io::Result<Self> {
        let bad = || invalid("malformed evolution segment");
        if data.len() < 8 || &data[..4] != MAGIC {
            return Err(bad());
        }
        let (commit_len, operation_len) = (data[4] as usize, data[5] as usize);
        let parent_len = u16::from_le_bytes([data[6], data[7]]) as usize;
        let table = 8 + parent_len + 4;
        let header = data.get(8..table).ok_or_else(bad)?;
        let parent = std::str::from_utf8(&header[..parent_len])
            .map_err(|_| bad())?
            .to_owned();
        let count = u32::from_le_bytes(header[parent_len..].try_into().unwrap()) as usize;
        let records = table + count * (commit_len + 4);
        if commit_len == 0 || data.len() < records {
            return Err(bad());
        }
        Ok(Self {
            data,
            parent,
            commit_len,
            operation_len,
            count,
            table,
            records,
        })
    }

    fn key(&self, i: usize) -> &[u8] {
        let at = self.table + i * (self.commit_len + 4);
        &self.data[at..at + self.commit_len]
    }

    fn at(&self, i: usize) -> io::Result<(CommitId, Record)> {
        let bad = || invalid("malformed evolution record");
        let slot = self.table + i * (self.commit_len + 4) + self.commit_len;
        let offset = u32::from_le_bytes(self.data[slot..slot + 4].try_into().unwrap()) as usize;
        let mut rest = self.data.get(self.records + offset..).ok_or_else(bad)?;
        let mut take = |n: usize| {
            let (head, tail) = rest.split_at_checked(n).ok_or_else(bad)?;
            rest = tail;
            Ok::<_, io::Error>(head)
        };
        let order = u64::from_le_bytes(take(8)?.try_into().unwrap());
        let operation = OperationId::from_bytes(take(self.operation_len)?);
        let n = u16::from_le_bytes(take(2)?.try_into().unwrap());
        let predecessors = (0..n)
            .map(|_| Ok(CommitId::from_bytes(take(self.commit_len)?)))
            .collect::<io::Result<_>>()?;
        Ok((
            CommitId::from_bytes(self.key(i)),
            Record {
                order,
                operation,
                predecessors,
            },
        ))
    }

    fn get(&self, commit: &CommitId) -> io::Result<Option<Record>> {
        let (mut low, mut high) = (0, self.count);
        while low < high {
            let mid = low + (high - low) / 2;
            match self.key(mid).cmp(commit.as_bytes()) {
                std::cmp::Ordering::Less => low = mid + 1,
                std::cmp::Ordering::Greater => high = mid,
                std::cmp::Ordering::Equal => return Ok(Some(self.at(mid)?.1)),
            }
        }
        Ok(None)
    }

    /// Add this segment's records to `records`, keeping the earlier recording
    /// of a commit that is already there.
    fn merge_into(&self, records: &mut Records) -> io::Result<()> {
        for i in 0..self.count {
            let (commit, record) = self.at(i)?;
            match records.entry(commit) {
                std::collections::btree_map::Entry::Vacant(slot) => {
                    slot.insert(record);
                }
                std::collections::btree_map::Entry::Occupied(mut slot) => {
                    if record.order < slot.get().order {
                        slot.insert(record);
                    }
                }
            }
        }
        Ok(())
    }
}

/// The records visible at one operation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Head {
    order: u64,
    /// Newest segment of the chain; empty when there are no records.
    segment: String,
}

#[derive(Debug)]
pub(crate) struct Table {
    dir: PathBuf,
    loaded: Mutex<HashMap<String, Arc<Segment>>>,
}

fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(|b| b.is_ascii_hexdigit())
}

impl Table {
    pub fn open(index_dir: &Path) -> io::Result<Self> {
        let dir = index_dir.join("evolution");
        std::fs::create_dir_all(dir.join("segments"))?;
        std::fs::create_dir_all(dir.join("ops"))?;
        Ok(Self {
            dir,
            loaded: Default::default(),
        })
    }

    /// Forget everything; operations are indexed again when next asked for.
    pub fn clear(&self) -> io::Result<()> {
        self.loaded.lock().unwrap().clear();
        for sub in ["ops", "segments"] {
            let dir = self.dir.join(sub);
            std::fs::remove_dir_all(&dir)?;
            std::fs::create_dir_all(dir)?;
        }
        Ok(())
    }

    fn put(&self, sub: &str, name: &str, data: &[u8]) -> io::Result<()> {
        let dir = self.dir.join(sub);
        // Readers in other processes must never see a partial file.
        let scratch = dir.join(format!(".{name}.{:016x}", rand::random::<u64>()));
        std::fs::write(&scratch, data)?;
        std::fs::rename(scratch, dir.join(name))
    }

    pub fn head(&self, op: &OperationId) -> io::Result<Option<Head>> {
        let text = match std::fs::read_to_string(self.dir.join("ops").join(op.hex())) {
            Ok(text) => text,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err),
        };
        let (order, segment) = text
            .split_once('\n')
            .ok_or_else(|| invalid("malformed evolution association"))?;
        if !segment.is_empty() && !valid_name(segment) {
            return Err(invalid("malformed evolution association"));
        }
        Ok(Some(Head {
            order: order
                .parse()
                .map_err(|_| invalid("malformed evolution association"))?,
            segment: segment.to_owned(),
        }))
    }

    fn set_head(&self, op: &OperationId, head: &Head) -> io::Result<()> {
        let text = format!("{}\n{}", head.order, head.segment);
        self.put("ops", &op.hex(), text.as_bytes())
    }

    fn segment(&self, name: &str) -> io::Result<Arc<Segment>> {
        if let Some(segment) = self.loaded.lock().unwrap().get(name) {
            return Ok(segment.clone());
        }
        let data = std::fs::read(self.dir.join("segments").join(name))?;
        let segment = Arc::new(Segment::decode(data)?);
        self.loaded
            .lock()
            .unwrap()
            .insert(name.to_owned(), segment.clone());
        Ok(segment)
    }

    fn chain(&self, head: &str) -> impl Iterator<Item = io::Result<(String, Arc<Segment>)>> + '_ {
        let mut next = head.to_owned();
        std::iter::from_fn(move || {
            if next.is_empty() {
                return None;
            }
            Some(self.segment(&next).map(|segment| {
                let name = std::mem::replace(&mut next, segment.parent.clone());
                (name, segment)
            }))
        })
    }

    pub fn lookup(&self, head: &Head, commit: &CommitId) -> io::Result<Option<Evolution>> {
        for segment in self.chain(&head.segment) {
            if let Some(record) = segment?.1.get(commit)? {
                return Ok(Some(Evolution {
                    commit: commit.clone(),
                    predecessors: record.predecessors,
                    operation: Some(record.operation),
                    order: record.order,
                }));
            }
        }
        Ok(None)
    }

    /// Publish `records` on top of the chains in `bases` as the state at `op`.
    fn publish(
        &self,
        op: &OperationId,
        order: u64,
        mut records: Records,
        bases: &[String],
    ) -> io::Result<Head> {
        let mut bases = bases.iter().filter(|name| !name.is_empty());
        let mut base = bases.next().cloned().unwrap_or_default();
        let kept: HashSet<String> = self
            .chain(&base)
            .map(|segment| Ok(segment?.0))
            .collect::<io::Result<_>>()?;
        // Concurrent operations share a prefix of their chains.
        for other in bases {
            for segment in self.chain(other) {
                let (name, segment) = segment?;
                if kept.contains(&name) {
                    break;
                }
                segment.merge_into(&mut records)?;
            }
        }
        if !records.is_empty() {
            while !base.is_empty() {
                let parent = self.segment(&base)?;
                if parent.count > 2 * records.len() {
                    break;
                }
                parent.merge_into(&mut records)?;
                base = parent.parent.clone();
            }
            let data = Segment::encode(&base, &records)?;
            base = blake3::hash(&data).to_hex().to_string();
            self.put("segments", &base, &data)?;
        }
        let head = Head {
            order,
            segment: base,
        };
        self.set_head(op, &head)?;
        Ok(head)
    }

    fn collect(op: &Operation, order: u64, records: &mut Records) {
        // Operations written before jj recorded predecessors contribute nothing.
        let Some(recorded) = &op.store_operation().commit_predecessors else {
            return;
        };
        for (commit, predecessors) in recorded {
            let record = Record {
                order,
                operation: op.id().clone(),
                predecessors: predecessors.clone(),
            };
            match records.get(commit) {
                Some(existing) if existing.order <= order => {}
                _ => drop(records.insert(commit.clone(), record)),
            }
        }
    }

    /// Index an operation whose parents are indexed. Returns `None` if they
    /// are not; [`Self::ensure`] then catches up from the operation log.
    pub fn record(&self, op: &Operation) -> io::Result<Option<Head>> {
        let mut parents = vec![];
        for parent in op.parent_ids() {
            let Some(head) = self.head(parent)? else {
                return Ok(None);
            };
            parents.push(head);
        }
        let order = parents.iter().map(|p| p.order + 1).max().unwrap_or(0);
        let mut records = Records::new();
        Self::collect(op, order, &mut records);
        let bases: Vec<_> = parents.into_iter().map(|p| p.segment).collect();
        self.publish(op.id(), order, records, &bases).map(Some)
    }

    /// The records at `op`, reading the operation log back to the nearest
    /// indexed ancestors if `op` is not indexed yet.
    pub async fn ensure(&self, op: &Operation) -> garnet_core::Result<Head> {
        if let Some(head) = self.head(op.id())? {
            return Ok(head);
        }
        let mut orders: HashMap<OperationId, u64> = HashMap::new();
        let mut bases: Vec<String> = vec![];
        let mut records = Records::new();
        let mut pending = vec![(op.clone(), false)];
        while let Some((current, parents_done)) = pending.pop() {
            if orders.contains_key(current.id()) {
                continue;
            }
            if parents_done {
                let order = current
                    .parent_ids()
                    .iter()
                    .map(|parent| orders[parent] + 1)
                    .max()
                    .unwrap_or(0);
                Self::collect(&current, order, &mut records);
                orders.insert(current.id().clone(), order);
            } else if let Some(head) = self.head(current.id())? {
                orders.insert(current.id().clone(), head.order);
                if !bases.contains(&head.segment) {
                    bases.push(head.segment);
                }
            } else {
                let parents = current.parents().await?;
                pending.push((current, true));
                pending.extend(parents.into_iter().map(|parent| (parent, false)));
            }
        }
        Ok(self.publish(op.id(), orders[op.id()], records, &bases)?)
    }

    /// Names of the segments held locally.
    pub fn held(&self) -> io::Result<Vec<String>> {
        let mut names = vec![];
        for entry in std::fs::read_dir(self.dir.join("segments"))? {
            let name = entry?.file_name().to_string_lossy().into_owned();
            if valid_name(&name) {
                names.push(name);
            }
        }
        Ok(names)
    }

    /// The association for an indexed operation and the segments of its chain
    /// that `held` lacks.
    pub fn export(
        &self,
        head: &Head,
        held: &HashSet<&str>,
    ) -> io::Result<(Vec<u8>, Vec<(String, Vec<u8>)>)> {
        let mut segments = vec![];
        for segment in self.chain(&head.segment) {
            let (name, segment) = segment?;
            if !held.contains(name.as_str()) {
                segments.push((name, segment.data.clone()));
            }
        }
        let association = format!("{}\n{}", head.order, head.segment).into_bytes();
        Ok((association, segments))
    }

    pub fn import_segment(&self, name: &str, data: &[u8]) -> io::Result<()> {
        if !valid_name(name) {
            return Err(invalid("invalid evolution segment name"));
        }
        self.put("segments", name, data)
    }

    pub fn import_head(&self, op: &OperationId, association: &[u8]) -> io::Result<()> {
        self.put("ops", &op.hex(), association)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use garnet_core::graph_index::Walk;

    fn commit(n: u8) -> CommitId {
        CommitId::new(vec![n; 4])
    }
    fn operation(n: u8) -> OperationId {
        OperationId::new(vec![n; 8])
    }
    fn records(order: u64, entries: &[(u8, &[u8])]) -> Records {
        entries
            .iter()
            .map(|(id, predecessors)| {
                let record = Record {
                    order,
                    operation: operation(order as u8),
                    predecessors: predecessors.iter().map(|p| commit(*p)).collect(),
                };
                (commit(*id), record)
            })
            .collect()
    }
    fn scratch() -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("garnet-evolution-{:016x}", rand::random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn chains_fold_and_concurrent_operations_merge() {
        let dir = scratch();
        let table = Table::open(&dir).unwrap();
        let root = table
            .publish(&operation(0), 0, Records::new(), &[])
            .unwrap();
        assert_eq!(root.segment, "");
        let a = table
            .publish(
                &operation(1),
                1,
                records(1, &[(1, &[]), (2, &[]), (3, &[])]),
                &[root.segment],
            )
            .unwrap();
        // Too small to fold its three-record parent in.
        let b = table
            .publish(
                &operation(2),
                2,
                records(2, &[(4, &[1])]),
                std::slice::from_ref(&a.segment),
            )
            .unwrap();
        assert_eq!(table.chain(&b.segment).count(), 2);
        let c = table
            .publish(
                &operation(3),
                2,
                records(2, &[(5, &[2])]),
                std::slice::from_ref(&a.segment),
            )
            .unwrap();
        let merged = table
            .publish(
                &operation(4),
                3,
                records(3, &[(6, &[4, 5])]),
                &[b.segment.clone(), c.segment],
            )
            .unwrap();
        // Reopening reads the files rather than the cache.
        let table = Table::open(&dir).unwrap();
        assert_eq!(table.head(&operation(4)).unwrap(), Some(merged.clone()));
        assert!(table.lookup(&b, &commit(5)).unwrap().is_none());
        use futures::StreamExt as _;
        let read_count = std::cell::Cell::new(0);
        let lookup = async |id: &CommitId| {
            read_count.set(read_count.get() + 1);
            table
                .lookup(&merged, id)
                .map_err(|e| jj_lib::index::IndexError::Other(e.into()))
        };
        let mut stream = std::pin::pin!(Walk::new(lookup, &[commit(6)]).into_stream());
        assert_eq!(read_count.get(), 0);
        let first = pollster::block_on(stream.next()).unwrap().unwrap();
        assert_eq!(read_count.get(), 1);
        assert_eq!(first.operation, Some(operation(3)));
        assert_eq!(first.predecessors, [commit(4), commit(5)]);
        let rest = pollster::block_on(
            stream
                .map(|entry| entry.unwrap().commit)
                .collect::<Vec<_>>(),
        );
        let order: Vec<_> = std::iter::once(first.commit).chain(rest).collect();
        assert_eq!(
            order,
            [commit(6), commit(5), commit(4), commit(2), commit(1)]
        );
        // A commit no operation recorded ends its line.
        let unknown = pollster::block_on(
            Walk::new(lookup, &[commit(9)])
                .into_stream()
                .map(Result::unwrap)
                .collect::<Vec<_>>(),
        );
        assert_eq!(unknown, [Evolution::unrecorded(commit(9))]);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
