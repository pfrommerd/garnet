//! Native records, bounded packs, and content-addressed file chunks.

mod composite;
#[cfg(test)]
mod composite_tests;
mod directory;
mod frontier;
mod native_blob;

use std::collections::{HashMap, HashSet, VecDeque};
use std::ops::Range;
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use futures::{StreamExt as _, TryStreamExt as _};
use thiserror::Error;

use crate::archive;
use crate::content_archive::{MappedTree, PackIndex, PackedRecord, TreeRecord};
use crate::gitfmt::{self, FormatError, Oid, StoredTree};
use crate::remote::{Remote, RemoteError};

#[derive(Debug, Error)]
pub enum OdbError {
    #[error("Missing revision")]
    MissingRevision,
    #[error(transparent)]
    Remote(#[from] RemoteError),
    #[error(transparent)]
    Format(#[from] FormatError),
    #[error(transparent)]
    Archive(#[from] std::io::Error),
    #[error("Corrupt stored object {id}: {reason}")]
    Corrupt { id: String, reason: &'static str },
}

pub type OdbResult<T> = Result<T, OdbError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    Commit = 1,
    Tree = 2,
    Blob = 3,
    Meta = 4,
    History = 5,
}

impl Kind {
    fn key(self, id: &Oid) -> String {
        key(&format!("content/{}", self.name()), id)
    }
    pub fn name(self) -> &'static str {
        match self {
            Self::Commit => "commit",
            Self::Tree => "tree",
            Self::Blob => "blob",
            Self::Meta => "meta",
            Self::History => "history",
        }
    }
    fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            1 => Some(Self::Commit),
            2 => Some(Self::Tree),
            3 => Some(Self::Blob),
            4 => Some(Self::Meta),
            5 => Some(Self::History),
            _ => None,
        }
    }
}

const HEADER: usize = 16;
const RAW: u8 = 0;
// Metadata pack policy, independent of blob chunking. Older packs could be
// written with a target as large as 128 MiB.
const PACK_TARGET: usize = 4 * 1024 * 1024;
const MAX_PACK_RANGE: usize = 128 * 1024 * 1024;

fn corrupt(id: &Oid, reason: &'static str) -> OdbError {
    OdbError::Corrupt {
        id: gitfmt::hex(id),
        reason,
    }
}

fn record(encoding: u8, git_size: u64, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER + payload.len());
    out.extend_from_slice(b"GNCT");
    out.extend_from_slice(&[2, 0, encoding, 0]);
    out.extend_from_slice(&git_size.to_le_bytes());
    out.extend_from_slice(payload);
    out
}

fn header(id: &Oid, data: &[u8]) -> OdbResult<(u8, u64)> {
    if data.len() < HEADER
        || &data[..5] != b"GNCT\x02"
        || data[5] != 0
        || data[7] != 0
        || !matches!(data[6], RAW | composite::TAG | directory::TAG)
    {
        return Err(corrupt(id, "invalid content header"));
    }

    Ok((
        data[6],
        u64::from_le_bytes(data[8..HEADER].try_into().unwrap()),
    ))
}

fn key(dir: &str, id: &Oid) -> String {
    let hex = gitfmt::hex(id);
    format!("{dir}/{}/{}", &hex[..2], &hex[2..])
}

fn digest(bytes: &[u8]) -> Oid {
    blake3::hash(bytes).into()
}

#[derive(Clone, Debug)]
struct Location {
    pack: Oid,
    offset: usize,
    length: usize,
    git_size: u64,
}

#[derive(Debug, Default)]
struct Index {
    loaded: HashSet<String>,
    records: HashMap<(Kind, Oid), Location>,
}

#[derive(Debug)]
struct Recent<T> {
    bytes: usize,
    entries: VecDeque<(Oid, usize, T)>,
}

impl<T: Clone> Recent<T> {
    fn new() -> Self {
        Self {
            bytes: 0,
            entries: VecDeque::new(),
        }
    }

    fn get(&mut self, id: &Oid) -> Option<T> {
        let position = self.entries.iter().position(|(key, _, _)| key == id)?;
        let entry = self.entries.remove(position).unwrap();
        let value = entry.2.clone();
        self.entries.push_back(entry);
        Some(value)
    }

    fn insert(&mut self, id: Oid, size: usize, value: T) {
        const LIMIT: usize = 32 * 1024 * 1024;
        if size > LIMIT || self.get(&id).is_some() {
            return;
        }
        while self.bytes + size > LIMIT || self.entries.len() >= 64 {
            self.bytes -= self.entries.pop_front().unwrap().1;
        }
        self.bytes += size;
        self.entries.push_back((id, size, value));
    }
}

#[derive(Debug)]
pub struct Odb {
    remote: Arc<Remote>,
    known: Mutex<HashSet<(Kind, Oid)>>,
    index: Mutex<Index>,
    refresh: [tokio::sync::Mutex<()>; 16],
    meta: Mutex<Recent<Arc<crate::native::Metadata>>>,
    revisions: Mutex<Recent<crate::native::Revision>>,
    packs: Mutex<Recent<Bytes>>,
    trees: Mutex<Recent<MappedTree>>,
    dirs: [directory::Cache; 2],
    chunks: Arc<composite::Cache>,
}

/// A single opened blob. A sharded blob holds only its descriptor until read.
#[derive(Debug)]
pub struct BlobReader {
    remote: Arc<Remote>,
    chunks: Arc<composite::Cache>,
    id: Oid,
    size: u64,
    node: Arc<composite::Node>,
}

#[derive(Debug)]
enum Payload {
    Raw(Bytes),
    Composite(Arc<composite::Node>),
}

impl BlobReader {
    pub fn size(&self) -> u64 {
        self.size
    }

    /// Bound the working set of a sequential read across composite descendants.
    pub(crate) fn batch_end(&self, offset: u64) -> u64 {
        offset.saturating_add(256 * 1024).min(self.size)
    }

    /// Returns owning slices, without concatenating data across shards.
    pub async fn read_range(&self, range: Range<u64>) -> OdbResult<Vec<Bytes>> {
        if range.start > range.end || range.end > self.size {
            return Err(corrupt(&self.id, "invalid blob range"));
        }
        self.node.range(&self.remote, &self.chunks, range).await
    }
}

impl Odb {
    pub fn new(remote: Arc<Remote>) -> Self {
        Self {
            remote,
            known: Mutex::default(),
            index: Mutex::default(),
            refresh: std::array::from_fn(|_| tokio::sync::Mutex::new(())),
            meta: Mutex::new(Recent::new()),
            revisions: Mutex::new(Recent::new()),
            packs: Mutex::new(Recent::new()),
            trees: Mutex::new(Recent::new()),
            dirs: std::array::from_fn(|_| directory::Cache::new()),
            chunks: Arc::new(Mutex::new(Recent::new())),
        }
    }

    pub fn remote(&self) -> &Arc<Remote> {
        &self.remote
    }

    fn location(&self, kind: Kind, id: &Oid) -> Option<Location> {
        self.index
            .lock()
            .unwrap()
            .records
            .get(&(kind, *id))
            .cloned()
    }

    fn add_index(&self, shard: usize, name: String, bytes: &Bytes) -> OdbResult<()> {
        let bytes = archive::aligned(bytes.clone());
        let run = PackIndex::access_record(&bytes)?;
        let mut records = Vec::with_capacity(run.records.len());
        for entry in run.records.iter() {
            let offset = entry.offset.to_native() as usize;
            let length = entry.length.to_native() as usize;
            let kind = Kind::from_byte(entry.kind)
                .ok_or_else(|| corrupt(&entry.oid, "invalid pack index kind"))?;
            if usize::from(entry.oid[0] >> 4) != shard
                || !offset.is_multiple_of(16)
                || length < HEADER
                || offset.saturating_add(length) > MAX_PACK_RANGE
            {
                return Err(corrupt(&entry.oid, "invalid pack index range"));
            }
            records.push((
                (kind, entry.oid),
                Location {
                    pack: entry.pack,
                    offset,
                    length,
                    git_size: entry.git_size.to_native(),
                },
            ));
        }
        let mut index = self.index.lock().unwrap();
        index.records.extend(records);
        index.loaded.insert(name);
        Ok(())
    }

    async fn refresh_index(&self, kind: Kind, id: &Oid) -> OdbResult<()> {
        let shard = usize::from(id[0] >> 4);
        let _refresh = self.refresh[shard].lock().await;
        if self.location(kind, id).is_some() {
            return Ok(());
        }
        let prefix = format!("packs/index/{shard:x}");
        let names = self.remote.list(&prefix).await?;
        let pending: Vec<_> = {
            let index = self.index.lock().unwrap();
            names
                .into_iter()
                .filter(|name| {
                    name.len() == 64
                        && name.bytes().all(|b| b.is_ascii_hexdigit())
                        && !index.loaded.contains(name)
                })
                .collect()
        };
        futures::stream::iter(pending.into_iter().map(|name| {
            let key = format!("{prefix}/{name}");
            async move {
                if let Some(data) = self.remote.get_immutable(&key).await? {
                    self.add_index(shard, name, &data)?;
                }
                Ok::<_, OdbError>(())
            }
        }))
        .buffer_unordered(16)
        .try_collect::<Vec<()>>()
        .await?;
        Ok(())
    }

    async fn from_pack(&self, id: &Oid, location: Location) -> OdbResult<Bytes> {
        let cached = self.packs.lock().unwrap().get(&location.pack);
        let pack = match cached {
            Some(pack) => pack,
            None => {
                let pack = self
                    .remote
                    .get_immutable(&key("packs/data", &location.pack))
                    .await?
                    .ok_or_else(|| corrupt(id, "missing pack"))?;
                self.packs
                    .lock()
                    .unwrap()
                    .insert(location.pack, pack.len(), pack.clone());
                pack
            }
        };
        let end = location.offset + location.length;
        if end > pack.len() {
            return Err(corrupt(id, "truncated pack"));
        }
        let data = pack.slice(location.offset..end);
        let (encoding, size) = header(id, &data)?;
        if size != location.git_size || encoding != RAW {
            return Err(corrupt(id, "pack index does not match record"));
        }
        Ok(data)
    }

    async fn load(&self, id: &Oid, kind: Kind) -> OdbResult<Option<Bytes>> {
        if let Some(loc) = self.location(kind, id) {
            return self.from_pack(id, loc).await.map(Some);
        }
        if let Some(data) = self.remote.get_immutable(&kind.key(id)).await? {
            return Ok(Some(data));
        }
        self.refresh_index(kind, id).await?;
        if let Some(loc) = self.location(kind, id) {
            return self.from_pack(id, loc).await.map(Some);
        }
        Ok(None)
    }
    async fn read_payload(&self, id: &Oid, kind: Kind) -> OdbResult<Option<(u64, Payload)>> {
        let Some(data) = self.load(id, kind).await? else {
            return Ok(None);
        };
        let (encoding, git_size) = header(id, &data)?;
        let data = data.slice(HEADER..);
        let payload = match encoding {
            RAW if kind != Kind::Blob => Payload::Raw(data),
            composite::TAG => Payload::Composite(Arc::new(composite::Node::decode(id, data)?)),
            _ => return Err(corrupt(id, "invalid object encoding")),
        };
        if kind == Kind::Blob {
            let size = match &payload {
                Payload::Raw(data) => data.len() as u64,
                Payload::Composite(node) => node.link.len,
            };
            if size != git_size {
                return Err(corrupt(id, "wrong blob size"));
            }
        }
        self.known.lock().unwrap().insert((kind, *id));
        Ok(Some((git_size, payload)))
    }

    pub async fn read_size(&self, id: &Oid, kind: Kind) -> OdbResult<Option<u64>> {
        if kind == Kind::Tree && *id == TreeRecord::empty().id() {
            return Ok(Some(0));
        }
        if let Some(loc) = self.location(kind, id) {
            return Ok(Some(loc.git_size));
        }
        match self.remote.get_range(&kind.key(id), 0..HEADER as u64).await {
            Ok(data) => {
                let (tag, size) = header(id, &data)?;
                if kind == Kind::Blob && tag != composite::TAG {
                    return Err(corrupt(id, "expected composite"));
                }
                Ok(Some(size))
            }
            Err(e) if e.is_not_found() => {
                self.refresh_index(kind, id).await?;
                Ok(self.location(kind, id).map(|loc| loc.git_size))
            }
            Err(e) => Err(e.into()),
        }
    }
    pub async fn read_kind(&self, id: &Oid, expected: Kind) -> OdbResult<Option<Bytes>> {
        if expected == Kind::Tree {
            return self.map_tree(id).await;
        }
        if expected == Kind::History {
            use garnet_repo::records::{DirectoryIndex, DirectoryQuery};
            if !self.remote.exists(&expected.key(id)).await? {
                return Ok(None);
            }
            let mut bytes = vec![0; 8];
            let mut hash = garnet_repo::records::DirectoryHasher::new(DirectoryIndex::History);
            let mut start = 0u64;
            loop {
                let rows = self
                    .directory_rows(
                        DirectoryIndex::History,
                        *id,
                        DirectoryQuery::Range { start, limit: 1024 },
                    )
                    .await?;
                let n = rows.len();
                for r in rows {
                    hash.update(&r.name, &r.value);
                    bytes.extend((r.name.len() as u64).to_le_bytes());
                    bytes.extend(r.name);
                    bytes.extend(r.value);
                }
                start += n as u64;
                if n < 1024 {
                    break;
                }
            }
            bytes[..8].copy_from_slice(&start.to_le_bytes());
            if hash.finish() != *id {
                return Err(corrupt(id, "history directory identity mismatch"));
            }
            return Ok(Some(bytes.into()));
        }
        let Some((_, payload)) = self.read_payload(id, expected).await? else {
            return Ok(None);
        };
        match payload {
            Payload::Raw(b) => Ok(Some(b)),
            Payload::Composite(n) => Ok(Some(n.full(&self.remote, &self.chunks).await?)),
        }
    }
    pub async fn open_blob(&self, id: &Oid) -> OdbResult<Option<BlobReader>> {
        let Some(node) = self.existing_node(id).await? else {
            return Ok(None);
        };
        Ok(Some(BlobReader {
            remote: self.remote.clone(),
            chunks: self.chunks.clone(),
            id: *id,
            size: node.link.len,
            node,
        }))
    }

    pub async fn map_tree(&self, id: &Oid) -> OdbResult<Option<Bytes>> {
        Ok(self
            .tree_record(id)
            .await?
            .map(|t| t.encode_record())
            .transpose()?)
    }

    /// Adapter for jj's full-listing API; no flat archive size limit applies
    /// to the directory assembled from pages.
    pub(crate) async fn tree_record(&self, id: &Oid) -> OdbResult<Option<TreeRecord>> {
        if *id == TreeRecord::empty().id() {
            return Ok(Some(TreeRecord::empty()));
        }
        use garnet_repo::records::{DirectoryIndex, DirectoryQuery};
        if !self.remote.exists(&Kind::Tree.key(id)).await? {
            return Ok(None);
        }
        let mut entries = vec![];
        loop {
            let rows = self
                .directory_rows(
                    DirectoryIndex::Content,
                    *id,
                    DirectoryQuery::Range {
                        start: entries.len() as u64,
                        limit: 1024,
                    },
                )
                .await?;
            let done = rows.len() < 1024;
            for row in rows {
                entries.push(crate::content_archive::TreeEntry::from_row(row)?);
            }
            if done {
                break;
            }
        }
        let tree = TreeRecord::from_entries(entries);
        if tree.id() != *id {
            return Err(corrupt(id, "content directory identity mismatch"));
        }
        Ok(Some(tree))
    }

    pub async fn map_commit(&self, id: &Oid) -> OdbResult<Option<Bytes>> {
        Ok(self
            .read_kind(id, Kind::Commit)
            .await?
            .map(archive::aligned))
    }

    pub async fn tree_archive(&self, id: &Oid) -> OdbResult<Option<MappedTree>> {
        if let Some(tree) = self.trees.lock().unwrap().get(id) {
            return Ok(Some(tree));
        }
        let Some(bytes) = self.map_tree(id).await? else {
            return Ok(None);
        };
        let tree = MappedTree::new(bytes)?;
        self.trees
            .lock()
            .unwrap()
            .insert(*id, tree.len(), tree.clone());
        Ok(Some(tree))
    }

    async fn put(&self, key: &str, bytes: Bytes) -> OdbResult<()> {
        self.remote.put_if_absent(key, bytes).await?;
        Ok(())
    }

    async fn write_payload(
        &self,
        kind: Kind,
        id: &Oid,
        git_size: u64,
        data: Bytes,
    ) -> OdbResult<()> {
        if kind == Kind::Blob {
            if git_size != data.len() as u64 || *id != composite::id(&data) {
                return Err(corrupt(id, "blob identity mismatch"));
            }
            self.write_blob(&data).await?;
            return Ok(());
        }
        if data.len() > PACK_TARGET - HEADER {
            let file = self.write_blob(&data).await?;
            let root = self
                .remote
                .get_immutable(&Kind::Blob.key(&file))
                .await?
                .ok_or_else(|| corrupt(&file, "missing archive root"))?;
            self.put(
                &kind.key(id),
                record(composite::TAG, git_size, &root[HEADER..]).into(),
            )
            .await?;
            return Ok(());
        }
        self.put(&kind.key(id), Bytes::from(record(RAW, git_size, &data)))
            .await?;
        self.known.lock().unwrap().insert((kind, *id));
        Ok(())
    }

    /// Pack small metadata records in caller order. Blobs use the native
    /// per-ID conditional write so a reference always sees the representation
    /// (and rewrite depth) that won publication. Publish packs before indexes.
    pub async fn write_batch(&self, batch: Vec<(Kind, Oid, u64, Vec<u8>)>) -> OdbResult<()> {
        let mut pack = Vec::new();
        let mut pending = Vec::<PackedRecord>::new();
        let mut index = Vec::new();
        let mut standalone = Vec::new();
        let mut seen = HashSet::new();
        for (kind, oid, git_size, payload) in batch {
            if matches!(kind, Kind::Tree | Kind::History) {
                return Err(std::io::Error::other(
                    "use the directory writer for directory records",
                )
                .into());
            }
            if !seen.insert((kind, oid))
                || self.known.lock().unwrap().contains(&(kind, oid))
                || self.location(kind, &oid).is_some()
            {
                continue;
            }
            let data = Bytes::from(payload);
            if kind == Kind::Blob || data.len() + HEADER > PACK_TARGET / 8 {
                standalone.push((kind, oid, git_size, data));
                continue;
            }
            if pack.len().next_multiple_of(16) + HEADER + data.len() > PACK_TARGET {
                self.flush_pack(&mut pack, &mut pending, &mut index).await?;
            }
            pack.resize(pack.len().next_multiple_of(16), 0);
            let offset = pack.len();
            pack.extend_from_slice(&record(RAW, git_size, &data));
            pending.push(PackedRecord {
                oid,
                pack: [0; 32],
                offset: offset as u32,
                length: (pack.len() - offset) as u32,
                kind: kind as u8,
                git_size,
            });
        }
        futures::stream::iter(
            standalone
                .into_iter()
                .map(|(kind, id, size, data)| async move {
                    self.write_payload(kind, &id, size, data).await
                }),
        )
        .buffer_unordered(8)
        .try_collect::<Vec<()>>()
        .await?;
        self.flush_pack(&mut pack, &mut pending, &mut index).await?;
        // Leave enough headroom for the archive envelope and record metadata.
        let per_run = PACK_TARGET / 128;
        let mut shards: [Vec<_>; 16] = std::array::from_fn(|_| Vec::new());
        for entry in index {
            shards[usize::from(entry.oid[0] >> 4)].push(entry);
        }
        futures::stream::iter(shards.into_iter().enumerate().map(
            |(shard, mut records)| async move {
                records.sort_unstable_by_key(|entry| entry.oid);
                let mut records = records.into_iter();
                loop {
                    let batch: Vec<_> = records.by_ref().take(per_run).collect();
                    if batch.is_empty() {
                        break;
                    }
                    let run = PackIndex { records: batch }.encode_record()?;
                    let name = gitfmt::hex(&digest(&run));
                    self.put(&format!("packs/index/{shard:x}/{name}"), run.clone())
                        .await?;
                    self.add_index(shard, name, &run)?;
                }
                Ok::<_, OdbError>(())
            },
        ))
        .buffer_unordered(8)
        .try_collect::<Vec<()>>()
        .await?;
        Ok(())
    }

    async fn flush_pack(
        &self,
        pack: &mut Vec<u8>,
        pending: &mut Vec<PackedRecord>,
        index: &mut Vec<PackedRecord>,
    ) -> OdbResult<()> {
        if pack.is_empty() {
            return Ok(());
        }
        let id = digest(pack);
        self.put(&key("packs/data", &id), Bytes::from(std::mem::take(pack)))
            .await?;
        index.extend(pending.drain(..).map(|mut record| {
            record.pack = id;
            record
        }));
        Ok(())
    }

    pub async fn write(
        &self,
        kind: Kind,
        id: &Oid,
        git_size: u64,
        payload: &[u8],
    ) -> OdbResult<()> {
        if matches!(kind, Kind::Tree | Kind::History) {
            return Err(
                std::io::Error::other("use the directory writer for directory records").into(),
            );
        }
        if self.known.lock().unwrap().contains(&(kind, *id)) || self.location(kind, id).is_some() {
            return Ok(());
        }
        self.write_payload(kind, id, git_size, Bytes::copy_from_slice(payload))
            .await
    }

    pub(crate) async fn write_jj_tree(
        &self,
        tree: &jj_lib::backend::Tree,
        base: Option<Oid>,
    ) -> OdbResult<Oid> {
        fn row(e: jj_lib::backend::TreeEntry<'_>) -> OdbResult<garnet_repo::records::DirectoryRow> {
            let (e, size) = StoredTree::jj_entry(e)?;
            Ok(crate::content_archive::TreeEntry {
                mode: e.mode,
                oid: e.oid,
                name: e.name,
                size,
            }
            .into_row())
        }
        self.write_directory_stream(
            garnet_repo::records::DirectoryIndex::Content,
            futures::stream::iter(tree.entries().map(row)),
            base,
        )
        .await
    }
    pub async fn write_tree(&self, tree: &StoredTree) -> OdbResult<Oid> {
        self.write_tree_from_base(tree, None).await
    }
    pub async fn write_tree_from_base(
        &self,
        tree: &StoredTree,
        base: Option<Oid>,
    ) -> OdbResult<Oid> {
        let record = TreeRecord::from_git(tree)?;
        if record.entries.is_empty() {
            return Ok(record.id());
        }
        let rows = record.into_rows()?;
        self.write_directory_stream(
            garnet_repo::records::DirectoryIndex::Content,
            futures::stream::iter(rows.map(Ok)),
            base,
        )
        .await
    }

    pub async fn read_tree(&self, id: &Oid) -> OdbResult<Option<StoredTree>> {
        let Some(data) = self.map_tree(id).await? else {
            return Ok(None);
        };
        Ok(Some(TreeRecord::checked(&data)?.to_git()?))
    }

    pub async fn revision(&self, id: &Oid) -> OdbResult<crate::native::Revision> {
        if let Some(r) = self.revisions.lock().unwrap().get(id) {
            return Ok(r);
        }
        let bytes = self
            .map_commit(id)
            .await?
            .ok_or(OdbError::MissingRevision)?;
        if crate::native::Revision::id(&bytes) != *id {
            return Err(corrupt(id, "revision hash mismatch"));
        }
        let r = crate::native::Revision::decode(&bytes)?;
        if r.signature.as_ref().is_none_or(Vec::is_empty) {
            return Err(corrupt(id, "unsigned revision"));
        }
        self.revisions
            .lock()
            .unwrap()
            .insert(*id, bytes.len(), r.clone());
        Ok(r)
    }
    pub async fn metadata(
        &self,
        id: crate::native::MetaId,
    ) -> OdbResult<Arc<crate::native::Metadata>> {
        if let Some(m) = self.meta.lock().unwrap().get(&id.0) {
            return Ok(m);
        }
        let bytes = self
            .read_kind(&id.0, Kind::Meta)
            .await?
            .ok_or_else(|| corrupt(&id.0, "missing metadata"))?;
        let m = Arc::new(crate::native::Metadata::decode(id, &bytes)?);
        self.meta
            .lock()
            .unwrap()
            .insert(id.0, bytes.len(), m.clone());
        Ok(m)
    }
    pub(super) async fn publish_metadata(&self, prepared: PreparedMetadata) -> OdbResult<()> {
        if let Some((metadata, bytes)) = prepared.new_object {
            let id = prepared.id;
            self.write(Kind::Meta, &id.0, bytes.len() as u64, &bytes)
                .await?;
            self.meta
                .lock()
                .unwrap()
                .insert(id.0, bytes.len(), Arc::new(metadata));
        }
        Ok(())
    }
    pub async fn write_native(&self, commit: &crate::native::Revision) -> OdbResult<Oid> {
        if commit.signature.as_ref().is_none_or(Vec::is_empty) {
            return Err(std::io::Error::other("new commits require signed history roots").into());
        }
        let data = commit.encode()?;
        let id = crate::native::Revision::id(&data);
        let size = data.len();
        self.write_payload(Kind::Commit, &id, size as u64, data.into())
            .await?;
        self.revisions
            .lock()
            .unwrap()
            .insert(id, size, commit.clone());
        Ok(id)
    }
}

/// Only newly interned metadata needs to be published before the signed revision.
pub(super) struct PreparedMetadata {
    pub id: crate::native::MetaId,
    new_object: Option<(crate::native::Metadata, Vec<u8>)>,
}
impl PreparedMetadata {
    pub fn reuse(id: crate::native::MetaId) -> Self {
        Self {
            id,
            new_object: None,
        }
    }
    pub fn new(metadata: crate::native::Metadata) -> std::io::Result<Self> {
        let bytes = metadata.encode()?;
        Ok(Self {
            id: crate::native::Metadata::id(&bytes),
            new_object: Some((metadata, bytes)),
        })
    }
}
