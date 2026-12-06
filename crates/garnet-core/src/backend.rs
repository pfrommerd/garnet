//! Garnet's commit backend contract. jj sees it through [`crate::Jj`].
use std::fmt::Debug;
use std::future::Future;
use std::io;
use std::ops::Range;
use std::time::SystemTime;

use bytes::Bytes;
use futures::{AsyncRead, AsyncWrite};
use jj_lib::backend::{BackendResult, SigningFn};
use jj_lib::repo_path::RepoPath;

use crate::ids::Id;
use crate::objects::{Commit, Metadata, Tree};

/// Content-addressed files, symlinks, trees and commits. Copy tracking is not
/// part of the contract.
pub trait Backend: Sized + Send + Sync + Debug + 'static {
    /// The name jj reports for this backend.
    const NAME: &'static str;
    type CommitId: Id;
    type ChangeId: Id;
    type TreeId: Id;
    type FileId: Id;
    type SymlinkId: Id;
    /// A file being read from its start.
    type Reader: FileReader;
    /// A file open for reads at any offset.
    type Mapped: MappedFile;
    /// A file being written.
    type Writer: FileWriter<Id = Self::FileId>;

    fn root_commit_id(&self) -> &Self::CommitId;
    fn root_change_id(&self) -> &Self::ChangeId;
    fn empty_tree_id(&self) -> &Self::TreeId;
    /// How many reads a caller may usefully issue at once.
    fn concurrency(&self) -> usize;

    /// The length of the file `id` names, or `None` for an id this backend
    /// could not have issued. Answered without reading anything.
    fn file_size(&self, id: &Self::FileId) -> Option<u64>;
    /// Read a file from its start.
    fn read_file(
        &self,
        path: &RepoPath,
        id: &Self::FileId,
    ) -> impl Future<Output = BackendResult<Self::Reader>> + Send;
    /// Open a file for reads at any offset.
    fn map_file(
        &self,
        path: &RepoPath,
        id: &Self::FileId,
    ) -> impl Future<Output = BackendResult<Self::Mapped>> + Send;
    /// Start a file. `like` names an earlier version whose storage may be
    /// reused where the two agree; `size` is the length to be written, when
    /// the caller knows it.
    fn write_file(
        &self,
        path: &RepoPath,
        like: Option<&Self::FileId>,
        size: Option<u64>,
    ) -> impl Future<Output = BackendResult<Self::Writer>> + Send;
    fn read_symlink(
        &self,
        path: &RepoPath,
        id: &Self::SymlinkId,
    ) -> impl Future<Output = BackendResult<String>> + Send;
    fn write_symlink(
        &self,
        path: &RepoPath,
        target: &str,
    ) -> impl Future<Output = BackendResult<Self::SymlinkId>> + Send;
    fn read_tree(
        &self,
        path: &RepoPath,
        id: &Self::TreeId,
    ) -> impl Future<Output = BackendResult<Tree<Self>>> + Send;
    /// `like` names an earlier version of the directory whose storage may be
    /// reused where the two agree.
    fn write_tree(
        &self,
        path: &RepoPath,
        contents: Tree<Self>,
        like: Option<&Self::TreeId>,
    ) -> impl Future<Output = BackendResult<Self::TreeId>> + Send;
    fn read_commit(
        &self,
        id: &Self::CommitId,
    ) -> impl Future<Output = BackendResult<Commit<Self>>> + Send;
    /// A commit that already carries a signature is stored as it is; otherwise
    /// `sign` signs the canonical bytes, if given.
    fn write_commit(
        &self,
        contents: Commit<Self>,
        sign: Option<&mut SigningFn>,
    ) -> impl Future<Output = BackendResult<(Self::CommitId, Commit<Self>)>> + Send;
    fn gc_objects(
        &self,
        heads: &[Self::CommitId],
        keep_newer: SystemTime,
    ) -> impl Future<Output = BackendResult<()>> + Send;

    /// Authorship recorded beside commit `id` rather than inside it; `None`
    /// if the commit carries none.
    fn read_metadata(
        &self,
        id: &Self::CommitId,
    ) -> impl Future<Output = BackendResult<Option<Metadata>>> + Send;
}

/// A cursor over a file's bytes.
pub trait FileReader: AsyncRead + Send + Unpin + 'static {
    /// The length of the whole file.
    fn size(&self) -> u64;
    /// How many bytes have been read.
    fn position(&self) -> u64;
}

/// A file whose bytes can be borrowed at any offset.
pub trait MappedFile: Send + Sync + 'static {
    fn size(&self) -> u64;
    /// The requested bytes as owning slices of immutable storage. A range can
    /// span several of them; callers need not concatenate.
    fn map(&self, range: Range<u64>) -> impl Future<Output = io::Result<Vec<Bytes>>> + Send;
}

/// A file being written. Nothing is stored until [`Self::finish`].
pub trait FileWriter: AsyncWrite + Send + Unpin {
    type Id;
    /// How many bytes have been written.
    fn position(&self) -> u64;
    fn finish(self) -> impl Future<Output = BackendResult<Self::Id>> + Send;
}
