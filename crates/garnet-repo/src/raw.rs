//! Content-addressed access to immutable blob bytes.
use std::{io, ops::Range, sync::Arc};

use async_trait::async_trait;
use bytes::Bytes;

/// SHA-256 object ID of a blob, independent of any checkout or path.
pub type BlobId = [u8; 32];

#[async_trait]
pub trait RawBackend: crate::records::NativeObjects {
    /// Write an edited file, reusing chunks known to exist in its committed base.
    async fn write_blob_from_base(
        &self,
        input: &mut (dyn futures::AsyncRead + Send + Unpin),
        base: &BlobId,
    ) -> io::Result<jj_lib::backend::FileId>;
    async fn open_blob(&self, id: &BlobId) -> io::Result<Arc<dyn RawBlob>>;
}

#[async_trait]
pub trait RawBlob: Send + Sync {
    fn size(&self) -> u64;
    /// Borrow the requested bytes through owning slices of immutable storage.
    /// A range can span several mappings; callers need not concatenate them.
    async fn map_range(&self, range: Range<u64>) -> io::Result<Vec<Bytes>>;
}
