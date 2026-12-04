//! Repository records accessed directly or over the mounted daemon connection.
use async_trait::async_trait;
use std::io;

pub type RecordId = [u8; 32];

#[async_trait]
pub trait NativeObjects: Send + Sync {
    async fn read_history(&self, id: crate::native::HistoryId) -> io::Result<Vec<u8>>;
    async fn write_history(&self, bytes: Vec<u8>) -> io::Result<crate::native::HistoryId>;
    async fn read_meta(&self, id: crate::native::MetaId) -> io::Result<crate::native::Metadata>;
}
#[async_trait]
pub trait CommitAliases: NativeObjects {
    async fn resolve(&self, ns: &str, fmt: &str, key: &str) -> io::Result<Option<RecordId>>;
    async fn register(&self, ns: &str, fmt: &str, key: &str, id: &RecordId) -> io::Result<()>;
    async fn cache_reverse(&self, ns: &str, fmt: &str, key: &str, id: &RecordId) -> io::Result<()>;
    async fn reverse(&self, ns: &str, fmt: &str, id: &RecordId) -> io::Result<Option<String>>;
}
