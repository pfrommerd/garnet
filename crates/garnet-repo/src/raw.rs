//! Content-addressed access to immutable blob bytes.
use std::{io, ops::Range, sync::Arc};

use async_trait::async_trait;
use bytes::Bytes;

/// BLAKE3 object ID of a blob, independent of any checkout or path.
pub type BlobId = [u8; 32];

#[async_trait]
pub trait BaseObjectWriter: Send + Sync {
    /// Publish a logical directory with optional storage reuse from its parent version.
    async fn write_tree_from_base(
        &self,
        tree: &jj_lib::backend::Tree,
        base: &jj_lib::backend::TreeId,
    ) -> io::Result<jj_lib::backend::TreeId>;
    /// Choose CDC once from the full length; reuse chunks from the base if supplied.
    async fn write_sized_blob(
        &self,
        input: &mut (dyn futures::AsyncRead + Send + Unpin),
        size: u64,
        base: Option<&BlobId>,
    ) -> io::Result<jj_lib::backend::FileId>;
}

#[async_trait]
pub trait RawBackend: crate::records::NativeObjects + BaseObjectWriter {
    async fn open_blob(&self, id: &BlobId) -> io::Result<Arc<dyn RawBlob>>;
}

#[async_trait]
pub trait RawBlob: Send + Sync {
    fn size(&self) -> u64;
    /// Borrow the requested bytes through owning slices of immutable storage.
    /// A range can span several mappings; callers need not concatenate them.
    async fn map_range(&self, range: Range<u64>) -> io::Result<Vec<Bytes>>;
}
