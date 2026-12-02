//! Git IDs with Garnet-native records, bounded packs, and file shards.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{Read as _, Seek as _, Write as _};
use std::ops::Range;
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use futures::{AsyncRead, AsyncReadExt as _, StreamExt as _, TryStreamExt as _};
use sha2::{Digest as _, Sha256};
use thiserror::Error;

use crate::archive;
use crate::content_archive::{
    BlobManifest, BytesOrVec, CommitRecord, MappedTree, PackIndex, PackedRecord, TreeRecord,
};
use crate::gitfmt::{self, FormatError, Oid, StoredTree};
use crate::remote::{Remote, RemoteError};

#[derive(Debug, Error)]
pub enum OdbError {
    #[error(transparent)]
    Remote(#[from] RemoteError),
    #[error(transparent)]
    Format(#[from] FormatError),
    #[error(transparent)]
    Archive(#[from] std::io::Error),
    #[error("Corrupt stored object {id}: {reason}")]
    Corrupt { id: String, reason: &'static str },
    #[error("Object {id} is a {actual:?}, expected a {expected:?}")]
    WrongKind {
        id: String,
        expected: Kind,
        actual: Kind,
    },
}

pub type OdbResult<T> = Result<T, OdbError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Commit = 1,
    Tree = 2,
    Blob = 3,
}

impl Kind {
    pub fn git_name(self) -> &'static str {
        match self {
            Self::Commit => "commit",
            Self::Tree => "tree",
            Self::Blob => "blob",
        }
    }
    fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            1 => Some(Self::Commit),
            2 => Some(Self::Tree),
            3 => Some(Self::Blob),
            _ => None,
        }
    }
}

const HEADER: usize = 16;
const RAW: u8 = 0;
const SHARDED: u8 = 1;
const DEFAULT_CAP: usize = 4 * 1024 * 1024;
const MIN_CAP: usize = 64 * 1024;
const MAX_CAP: usize = 128 * 1024 * 1024;

fn corrupt(id: &Oid, reason: &'static str) -> OdbError {
    OdbError::Corrupt {
        id: gitfmt::hex(id),
        reason,
    }
}

fn check_kind(id: &Oid, actual: Kind, expected: Kind) -> OdbResult<()> {
    if actual == expected {
        Ok(())
    } else {
        Err(OdbError::WrongKind {
            id: gitfmt::hex(id),
            expected,
            actual,
        })
    }
}

fn record(kind: Kind, encoding: u8, git_size: u64, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER + payload.len());
    out.extend_from_slice(b"GNCT");
    out.extend_from_slice(&[1, kind as u8, encoding, 0]);
    out.extend_from_slice(&git_size.to_le_bytes());
    out.extend_from_slice(payload);
    out
}

fn header(id: &Oid, data: &[u8]) -> OdbResult<(Kind, u8, u64)> {
    if data.len() < HEADER
        || &data[..5] != b"GNCT\x01"
        || data[7] != 0
        || !matches!(data[6], RAW | SHARDED)
    {
        return Err(corrupt(id, "invalid content header"));
    }
    let kind = Kind::from_byte(data[5]).ok_or_else(|| corrupt(id, "unknown object kind"))?;
    Ok((
        kind,
        data[6],
        u64::from_le_bytes(data[8..HEADER].try_into().unwrap()),
    ))
}

fn key(dir: &str, id: &Oid) -> String {
    let hex = gitfmt::hex(id);
    format!("{dir}/{}/{}", &hex[..2], &hex[2..])
}

fn digest(bytes: &[u8]) -> Oid {
    Sha256::digest(bytes).into()
}

#[derive(Clone, Debug)]
struct Location {
    pack: Oid,
    offset: usize,
    length: usize,
    kind: Kind,
    git_size: u64,
}

#[derive(Debug, Default)]
struct Index {
    loaded: HashSet<String>,
    records: HashMap<Oid, Location>,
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
    cap: usize,
    known: Mutex<HashSet<Oid>>,
    index: Mutex<Index>,
    refresh: [tokio::sync::Mutex<()>; 16],
    packs: Mutex<Recent<Bytes>>,
    trees: Mutex<Recent<MappedTree>>,
    chunks: Arc<Mutex<Recent<Bytes>>>,
}

/// A single opened blob. A sharded blob holds only its descriptor until read.
#[derive(Debug)]
pub struct BlobReader {
    remote: Arc<Remote>,
    chunks: Arc<Mutex<Recent<Bytes>>>,
    id: Oid,
    size: u64,
    data: Payload,
}

#[derive(Debug)]
enum Payload {
    Raw(Bytes),
    Sharded {
        archive: Bytes,
        shard_size: u64,
        length: u64,
    },
}

fn sharded(id: &Oid, archive: Bytes) -> OdbResult<Payload> {
    let archive = archive::aligned(archive);
    let manifest = BlobManifest::access_record(&archive)?;
    let shard_size = u64::from(manifest.shard_size.to_native());
    let length = manifest.length.to_native();
    if shard_size == 0
        || shard_size > MAX_CAP as u64
        || length == 0
        || length.div_ceil(shard_size) != manifest.chunks.len() as u64
    {
        return Err(corrupt(id, "invalid shard manifest"));
    }
    Ok(Payload::Sharded {
        archive,
        shard_size,
        length,
    })
}

impl BlobReader {
    pub fn size(&self) -> u64 {
        self.size
    }

    pub fn read_unit(&self) -> u64 {
        match &self.data {
            Payload::Raw(_) => self.size.max(1),
            Payload::Sharded { shard_size, .. } => *shard_size,
        }
    }

    /// Returns owning slices, without concatenating data across shards.
    pub async fn read_range(&self, range: Range<u64>) -> OdbResult<Vec<Bytes>> {
        if range.start > range.end || range.end > self.size {
            return Err(corrupt(&self.id, "invalid blob range"));
        }
        self.data
            .range(&self.remote, &self.chunks, &self.id, range)
            .await
    }
}

impl Payload {
    async fn range(
        &self,
        remote: &Remote,
        chunks: &Mutex<Recent<Bytes>>,
        id: &Oid,
        range: Range<u64>,
    ) -> OdbResult<Vec<Bytes>> {
        if range.is_empty() {
            return Ok(Vec::new());
        }
        match self {
            Self::Raw(data) => Ok(vec![data.slice(range.start as usize..range.end as usize)]),
            Self::Sharded {
                archive,
                shard_size,
                length,
            } => {
                let manifest = BlobManifest::access_record(archive)?;
                let indices = range.start / shard_size..=(range.end - 1) / shard_size;
                futures::stream::iter(indices.map(|i| {
                    let shard = manifest.chunks[i as usize];
                    let start = i * shard_size;
                    let size = (*length - start).min(*shard_size);
                    let begin = range.start.saturating_sub(start) as usize;
                    let end = (range.end - start).min(size) as usize;
                    async move {
                        let cached = chunks.lock().unwrap().get(&shard);
                        let bytes = match cached {
                            Some(data) => data,
                            None => {
                                let data = remote
                                    .get_immutable(&key("chunks", &shard))
                                    .await?
                                    .ok_or_else(|| corrupt(id, "missing shard"))?;
                                if data.len() as u64 == size {
                                    chunks
                                        .lock()
                                        .unwrap()
                                        .insert(shard, data.len(), data.clone());
                                }
                                data
                            }
                        };
                        if bytes.len() as u64 != size {
                            return Err(corrupt(id, "wrong shard size"));
                        }
                        Ok(bytes.slice(begin..end))
                    }
                }))
                .buffered(8)
                .try_collect()
                .await
            }
        }
    }

    async fn full(
        self,
        remote: &Remote,
        chunks: &Mutex<Recent<Bytes>>,
        id: &Oid,
    ) -> OdbResult<Bytes> {
        match self {
            Self::Raw(data) => Ok(data),
            Self::Sharded { length, .. } => {
                let capacity = usize::try_from(length)
                    .map_err(|_| corrupt(id, "object too large for address space"))?;
                let mut data = Vec::new();
                data.try_reserve_exact(capacity)
                    .map_err(std::io::Error::other)?;
                // Bound the number of live mappings even for very large blobs.
                let mut offset = 0;
                while offset < length {
                    let end = (offset + DEFAULT_CAP as u64).min(length);
                    for bytes in self.range(remote, chunks, id, offset..end).await? {
                        data.extend_from_slice(&bytes);
                    }
                    offset = end;
                }
                Ok(Bytes::from(data))
            }
        }
    }
}

impl Odb {
    pub fn new(remote: Arc<Remote>) -> Self {
        let cap = std::env::var("GARNET_OBJECT_CAP_BYTES")
            .ok()
            .and_then(|v| v.parse().ok())
            .filter(|v| (MIN_CAP..=MAX_CAP).contains(v))
            .unwrap_or(DEFAULT_CAP);
        Self {
            remote,
            cap,
            known: Mutex::default(),
            index: Mutex::default(),
            refresh: std::array::from_fn(|_| tokio::sync::Mutex::new(())),
            packs: Mutex::new(Recent::new()),
            trees: Mutex::new(Recent::new()),
            chunks: Arc::new(Mutex::new(Recent::new())),
        }
    }

    pub fn remote(&self) -> &Arc<Remote> {
        &self.remote
    }

    fn location(&self, id: &Oid) -> Option<Location> {
        self.index.lock().unwrap().records.get(id).cloned()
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
                || offset.saturating_add(length) > MAX_CAP
            {
                return Err(corrupt(&entry.oid, "invalid pack index range"));
            }
            records.push((
                entry.oid,
                Location {
                    pack: entry.pack,
                    offset,
                    length,
                    kind,
                    git_size: entry.git_size.to_native(),
                },
            ));
        }
        let mut index = self.index.lock().unwrap();
        index.records.extend(records);
        index.loaded.insert(name);
        Ok(())
    }

    async fn refresh_index(&self, id: &Oid) -> OdbResult<()> {
        let shard = usize::from(id[0] >> 4);
        let _refresh = self.refresh[shard].lock().await;
        if self.location(id).is_some() {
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
        let (kind, encoding, size) = header(id, &data)?;
        if kind != location.kind || size != location.git_size || encoding != RAW {
            return Err(corrupt(id, "pack index does not match record"));
        }
        Ok(data)
    }

    async fn load(&self, id: &Oid) -> OdbResult<Option<Bytes>> {
        if let Some(location) = self.location(id) {
            return self.from_pack(id, location).await.map(Some);
        }
        if let Some(data) = self.remote.get_immutable(&key("content", id)).await? {
            return Ok(Some(data));
        }
        self.refresh_index(id).await?;
        match self.location(id) {
            Some(location) => self.from_pack(id, location).await.map(Some),
            None => Ok(None),
        }
    }

    async fn read_payload(&self, id: &Oid) -> OdbResult<Option<(Kind, u64, Payload)>> {
        let Some(data) = self.load(id).await? else {
            return Ok(None);
        };
        let (kind, encoding, git_size) = header(id, &data)?;
        let data = data.slice(HEADER..);
        let payload = match encoding {
            RAW => Payload::Raw(data),
            SHARDED => sharded(id, data)?,
            _ => unreachable!(),
        };
        if kind == Kind::Blob {
            let size = match &payload {
                Payload::Raw(data) => data.len() as u64,
                Payload::Sharded { length, .. } => *length,
            };
            if size != git_size {
                return Err(corrupt(id, "wrong blob size"));
            }
        }
        self.known.lock().unwrap().insert(*id);
        Ok(Some((kind, git_size, payload)))
    }

    pub async fn read(&self, id: &Oid) -> OdbResult<Option<(Kind, Bytes)>> {
        let Some((kind, _, payload)) = self.read_payload(id).await? else {
            return Ok(None);
        };
        Ok(Some((
            kind,
            payload.full(&self.remote, &self.chunks, id).await?,
        )))
    }

    pub async fn read_header(&self, id: &Oid) -> OdbResult<Option<(Kind, u64)>> {
        if *id == gitfmt::empty_tree_oid() {
            return Ok(Some((Kind::Tree, 0)));
        }
        if let Some(location) = self.location(id) {
            return Ok(Some((location.kind, location.git_size)));
        }
        match self
            .remote
            .get_range(&key("content", id), 0..HEADER as u64)
            .await
        {
            Ok(data) => {
                let (kind, _, size) = header(id, &data)?;
                self.known.lock().unwrap().insert(*id);
                Ok(Some((kind, size)))
            }
            Err(err) if err.is_not_found() => {
                self.refresh_index(id).await?;
                Ok(self.location(id).map(|loc| (loc.kind, loc.git_size)))
            }
            Err(err) => Err(err.into()),
        }
    }

    pub async fn contains(&self, id: &Oid) -> OdbResult<bool> {
        if self.known.lock().unwrap().contains(id) || self.location(id).is_some() {
            return Ok(true);
        }
        Ok(self.read_header(id).await?.is_some())
    }

    pub async fn read_kind(&self, id: &Oid, expected: Kind) -> OdbResult<Option<Bytes>> {
        let Some((kind, data)) = self.read(id).await? else {
            return Ok(None);
        };
        check_kind(id, kind, expected)?;
        Ok(Some(data))
    }

    pub async fn open_blob(&self, id: &Oid) -> OdbResult<Option<BlobReader>> {
        let Some((kind, size, data)) = self.read_payload(id).await? else {
            return Ok(None);
        };
        check_kind(id, kind, Kind::Blob)?;
        Ok(Some(BlobReader {
            remote: self.remote.clone(),
            chunks: self.chunks.clone(),
            id: *id,
            size,
            data,
        }))
    }

    pub async fn map_tree(&self, id: &Oid) -> OdbResult<Option<Bytes>> {
        if *id == gitfmt::empty_tree_oid() {
            return Ok(Some(TreeRecord::empty().encode_record()?));
        }
        Ok(self.read_kind(id, Kind::Tree).await?.map(archive::aligned))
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

    pub async fn read_git(&self, id: &Oid) -> OdbResult<Option<(Kind, Bytes)>> {
        if *id == gitfmt::empty_tree_oid() {
            return Ok(Some((Kind::Tree, Bytes::new())));
        }
        let Some((kind, data)) = self.read(id).await? else {
            return Ok(None);
        };
        let bytes = match kind {
            Kind::Blob => data,
            Kind::Tree => Bytes::from(TreeRecord::checked(&archive::aligned(data))?.to_git()?.git),
            Kind::Commit => {
                let data = archive::aligned(data);
                match CommitRecord::access_record(&data)?.git_bytes() {
                    BytesOrVec::Borrowed(body) => data.slice_ref(body),
                    BytesOrVec::Owned(body) => Bytes::from(body),
                }
            }
        };
        Ok(Some((kind, bytes)))
    }

    async fn put(&self, key: &str, bytes: Bytes) -> OdbResult<()> {
        if bytes.len() > self.cap {
            return Err(
                std::io::Error::other("record exceeds configured physical object cap").into(),
            );
        }
        self.remote.put_if_absent(key, bytes).await?;
        Ok(())
    }

    fn encode_import(kind: Kind, payload: Vec<u8>) -> OdbResult<Bytes> {
        match kind {
            Kind::Commit => Ok(CommitRecord::from_git(&payload)?.encode_record()?),
            // Tree data is already a Garnet record; import supplies the file sizes.
            Kind::Tree | Kind::Blob => Ok(Bytes::from(payload)),
        }
    }

    async fn write_payload(
        &self,
        kind: Kind,
        id: &Oid,
        git_size: u64,
        data: Bytes,
    ) -> OdbResult<()> {
        let (encoding, payload) = if data.len() <= self.cap - HEADER {
            (RAW, data)
        } else {
            let chunks = (0..data.len()).step_by(self.cap).map(|start| {
                let chunk = data.slice(start..(start + self.cap).min(data.len()));
                self.upload_chunk(chunk)
            });
            let manifest = BlobManifest {
                length: data.len() as u64,
                shard_size: self.cap as u32,
                chunks: futures::stream::iter(chunks)
                    .buffered(8)
                    .try_collect()
                    .await?,
            };
            (SHARDED, manifest.encode_record()?)
        };
        self.put(
            &key("content", id),
            Bytes::from(record(kind, encoding, git_size, &payload)),
        )
        .await?;
        self.known.lock().unwrap().insert(*id);
        Ok(())
    }

    async fn upload_chunk(&self, chunk: Bytes) -> OdbResult<Oid> {
        let id = digest(&chunk);
        let key = key("chunks", &id);
        // Reused chunks should not send their bytes even to a conditional PUT.
        if !self.remote.exists(&key).await? {
            self.put(&key, chunk).await?;
        }
        Ok(id)
    }

    /// Bulk imports pack small records in caller order. Large records are
    /// standalone or sharded. Every pack exists before its index is published.
    pub async fn write_batch(&self, batch: Vec<(Kind, Oid, u64, Vec<u8>)>) -> OdbResult<()> {
        let mut pack = Vec::new();
        let mut pending = Vec::<PackedRecord>::new();
        let mut index = Vec::new();
        let mut standalone = Vec::new();
        let mut seen = HashSet::new();
        for (kind, oid, git_size, payload) in batch {
            if !seen.insert(oid)
                || self.known.lock().unwrap().contains(&oid)
                || self.location(&oid).is_some()
            {
                continue;
            }
            let data = Self::encode_import(kind, payload)?;
            if data.len() + HEADER > self.cap / 8 {
                standalone.push((kind, oid, git_size, data));
                continue;
            }
            if pack.len().next_multiple_of(16) + HEADER + data.len() > self.cap {
                self.flush_pack(&mut pack, &mut pending, &mut index).await?;
            }
            pack.resize(pack.len().next_multiple_of(16), 0);
            let offset = pack.len();
            pack.extend_from_slice(&record(kind, RAW, git_size, &data));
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
        let per_run = (self.cap / 128).max(1);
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
        if self.known.lock().unwrap().contains(id) || self.location(id).is_some() {
            return Ok(());
        }
        self.write_payload(
            kind,
            id,
            git_size,
            Self::encode_import(kind, payload.to_vec())?,
        )
        .await
    }

    pub async fn write_blob(&self, content: &[u8]) -> OdbResult<Oid> {
        let id = gitfmt::hash_object("blob", content);
        self.write(Kind::Blob, &id, content.len() as u64, content)
            .await?;
        Ok(id)
    }

    /// Stage large streams locally so the Git header can include their final
    /// length, then hash and upload with a bounded number of buffers.
    pub async fn write_blob_stream(
        &self,
        input: &mut (dyn AsyncRead + Send + Unpin),
    ) -> OdbResult<(Oid, u64)> {
        let cutoff = self.cap - HEADER;
        let mut first = Vec::new();
        (&mut *input)
            .take((cutoff + 1) as u64)
            .read_to_end(&mut first)
            .await?;
        if first.len() <= cutoff {
            return Ok((self.write_blob(&first).await?, first.len() as u64));
        }

        let mut size = first.len() as u64;
        let runtime = crate::remote::runtime();
        let mut file = runtime
            .spawn_blocking(move || -> std::io::Result<_> {
                let mut file = tempfile::tempfile()?;
                file.write_all(&first)?;
                Ok(file)
            })
            .await
            .map_err(std::io::Error::other)??;

        loop {
            let mut block = Vec::new();
            (&mut *input)
                .take(self.cap as u64)
                .read_to_end(&mut block)
                .await?;
            if block.is_empty() {
                break;
            }
            size = size
                .checked_add(block.len() as u64)
                .ok_or_else(|| std::io::Error::other("blob size overflow"))?;
            file = runtime
                .spawn_blocking(move || -> std::io::Result<_> {
                    file.write_all(&block)?;
                    Ok(file)
                })
                .await
                .map_err(std::io::Error::other)??;
        }

        file = runtime
            .spawn_blocking(move || -> std::io::Result<_> {
                file.rewind()?;
                Ok(file)
            })
            .await
            .map_err(std::io::Error::other)??;
        let mut hash = Sha256::new();
        hash.update(format!("blob {size}\0"));
        let mut chunks = Vec::new();
        let mut offset = 0;
        while offset < size {
            let count = (size - offset).div_ceil(self.cap as u64).min(4);
            let cap = self.cap;
            let (next_file, next_offset, buffers) = runtime
                .spawn_blocking(move || -> std::io::Result<_> {
                    let mut buffers = Vec::new();
                    for _ in 0..count {
                        let len = (size - offset).min(cap as u64) as usize;
                        let mut block = vec![0; len];
                        file.read_exact(&mut block)?;
                        offset += len as u64;
                        hash.update(&block);
                        buffers.push(Bytes::from(block));
                    }
                    Ok(((file, hash), offset, buffers))
                })
                .await
                .map_err(std::io::Error::other)??;
            (file, hash) = next_file;
            offset = next_offset;
            let ids =
                futures::stream::iter(buffers.into_iter().map(|block| self.upload_chunk(block)))
                    .buffered(4)
                    .try_collect::<Vec<_>>()
                    .await?;
            chunks.extend(ids);
        }
        let id: Oid = hash.finalize().into();
        let manifest = BlobManifest {
            length: size,
            shard_size: self.cap as u32,
            chunks,
        }
        .encode_record()?;
        self.put(
            &key("content", &id),
            Bytes::from(record(Kind::Blob, SHARDED, size, &manifest)),
        )
        .await?;
        self.known.lock().unwrap().insert(id);
        Ok((id, size))
    }

    pub async fn write_tree(&self, tree: &StoredTree) -> OdbResult<Oid> {
        let id = tree.oid();
        if id != gitfmt::empty_tree_oid() {
            let data = TreeRecord::from_git(tree)?.encode_record()?;
            self.write_payload(Kind::Tree, &id, tree.git.len() as u64, data)
                .await?;
        }
        Ok(id)
    }

    pub async fn read_tree(&self, id: &Oid) -> OdbResult<Option<StoredTree>> {
        let Some(data) = self.map_tree(id).await? else {
            return Ok(None);
        };
        Ok(Some(TreeRecord::checked(&data)?.to_git()?))
    }

    pub async fn write_commit(&self, data: &[u8]) -> OdbResult<Oid> {
        let id = gitfmt::hash_object("commit", data);
        self.write(Kind::Commit, &id, data.len() as u64, data)
            .await?;
        Ok(id)
    }
}
