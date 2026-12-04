//! Repository records accessed directly or over the mounted daemon connection.
use async_trait::async_trait;
use std::io;

pub type RecordId = [u8; 32];

/// Sorted byte-name and canonical value in a single logical directory.
#[derive(
    Debug,
    Clone,
    Eq,
    PartialEq,
    serde::Serialize,
    serde::Deserialize,
    rkyv::Archive,
    rkyv::Serialize,
    rkyv::Deserialize,
)]
pub struct DirectoryRow {
    pub name: Vec<u8>,
    pub value: Vec<u8>,
}
pub type DirectoryRows<'a> = futures::stream::BoxStream<'a, io::Result<DirectoryRow>>;
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
pub enum DirectoryIndex {
    Content,
    History,
}

/// Logical identity of a directory or sub-page. Length framing and the final
/// row count are independent of physical page boundaries and of input batches.
#[derive(Clone)]
pub struct DirectoryHasher {
    hash: blake3::Hasher,
    count: u64,
}
impl DirectoryHasher {
    pub fn new(index: DirectoryIndex) -> Self {
        let mut hash = blake3::Hasher::new();
        hash.update(match index {
            DirectoryIndex::Content => b"Garnet:directory:content:2\0" as &[u8],
            DirectoryIndex::History => b"Garnet:directory:history:2\0",
        });
        Self { hash, count: 0 }
    }
    pub fn update(&mut self, name: &[u8], value: &[u8]) {
        for field in [name, value] {
            self.hash.update(&(field.len() as u64).to_le_bytes());
            self.hash.update(field);
        }
        self.count += 1;
    }
    pub fn count(&self) -> u64 {
        self.count
    }
    pub fn finish(mut self) -> RecordId {
        self.hash.update(&self.count.to_le_bytes());
        self.hash.finalize().into()
    }
}
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub enum DirectoryQuery {
    /// Return zero or one matching entry (bytewise filename order).
    Name(Vec<u8>),
    /// At most `limit` entries, starting at zero-based ordinal `start`.
    Range { start: u64, limit: u32 },
}

#[async_trait]
pub trait NativeObjects: Send + Sync {
    async fn read_directory(
        &self,
        index: DirectoryIndex,
        id: RecordId,
        query: DirectoryQuery,
    ) -> io::Result<Vec<DirectoryRow>>;
    async fn write_history(
        &self,
        rows: DirectoryRows<'_>,
        base: Option<crate::native::HistoryId>,
    ) -> io::Result<crate::native::HistoryId>;
    async fn read_meta(&self, id: crate::native::MetaId) -> io::Result<crate::native::Metadata>;
}
#[async_trait]
pub trait CommitAliases: NativeObjects {
    async fn resolve(&self, ns: &str, fmt: &str, key: &str) -> io::Result<Option<RecordId>>;
    async fn register(&self, ns: &str, fmt: &str, key: &str, id: &RecordId) -> io::Result<()>;
    async fn cache_reverse(&self, ns: &str, fmt: &str, key: &str, id: &RecordId) -> io::Result<()>;
    async fn reverse(&self, ns: &str, fmt: &str, id: &RecordId) -> io::Result<Option<String>>;
}
