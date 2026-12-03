//! External names of jj commits. Object contents are accessed through jj's Store.
use async_trait::async_trait;
use std::io;

pub type RecordId = [u8; 32];

#[async_trait]
pub trait CommitAliases: Send + Sync {
    /// Git-only (unsigned Git bytes, opaque signature), never a native attestation.
    async fn git_signature(&self, id: &RecordId) -> io::Result<Option<(Vec<u8>, Vec<u8>)>>;
    async fn resolve(&self, ns: &str, fmt: &str, key: &str) -> io::Result<Option<RecordId>>;
    async fn register(&self, ns: &str, fmt: &str, key: &str, id: &RecordId) -> io::Result<()>;
    async fn cache_reverse(&self, ns: &str, fmt: &str, key: &str, id: &RecordId) -> io::Result<()>;
    async fn reverse(&self, ns: &str, fmt: &str, id: &RecordId) -> io::Result<Option<String>>;
}
