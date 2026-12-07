//! jj commit backend that forwards to a mount daemon.

use std::pin::Pin;
use std::sync::Arc;
use std::time::SystemTime;

use futures::io::Cursor;
use futures::{AsyncRead, AsyncWrite};
use garnet_core::{FileReader, FileWriter, MappedFile};
use garnet_store::ids::{ChangeId, Commit, CommitId, FileId, SymlinkId, Tree, TreeId};
use garnet_store::native::Metadata;
use jj_lib::backend::BackendError;
use jj_lib::backend::BackendResult;
use jj_lib::backend::SigningFn;
use jj_lib::repo_path::RepoPath;
use serde_bytes::ByteBuf;
use std::task::{Context, Poll};

use crate::STORE_NAME;
use crate::client::RepoConnection as Connection;
use crate::wire::Id;
use crate::wire::WireCommit;
use crate::wire::WireTree;
use crate::wire::millis_since_epoch;
use crate::wire::path_to_wire;

/// Commit backend whose objects are read and written by a mount daemon.
#[derive(Debug, Clone)]
pub struct DaemonBackend {
    importing: bool,
    conn: Arc<Connection>,
    root_commit_id: CommitId,
    root_change_id: ChangeId,
    empty_tree_id: TreeId,
}

impl DaemonBackend {
    pub(super) fn for_import(conn: Arc<Connection>) -> Self {
        Self {
            importing: true,
            ..Self::new(conn)
        }
    }
    pub fn new(conn: Arc<Connection>) -> Self {
        let info = conn.info();
        Self {
            importing: false,
            root_commit_id: info.root_commit_id.commit().into(),
            root_change_id: info.root_change_id.change().into(),
            empty_tree_id: info.empty_tree_id.tree().into(),
            conn,
        }
    }

    /// The connection this backend sends its requests on.
    pub fn connection(&self) -> &Arc<Connection> {
        &self.conn
    }
}

impl garnet_core::Backend for DaemonBackend {
    const NAME: &'static str = STORE_NAME;
    type CommitId = CommitId;
    type ChangeId = ChangeId;
    type TreeId = TreeId;
    type FileId = FileId;
    type SymlinkId = SymlinkId;
    type Reader = FetchedFile;
    type Mapped = SocketMappedFile;
    type Writer = BufferedFile;

    fn root_commit_id(&self) -> &CommitId {
        &self.root_commit_id
    }

    fn root_change_id(&self) -> &ChangeId {
        &self.root_change_id
    }

    fn empty_tree_id(&self) -> &TreeId {
        &self.empty_tree_id
    }

    fn concurrency(&self) -> usize {
        self.conn.info().concurrency
    }

    fn file_size(&self, id: &FileId) -> Option<u64> {
        Some(garnet_store::gitfmt::split_file_id(id).ok()?.1)
    }

    async fn read_file(&self, path: &RepoPath, id: &FileId) -> BackendResult<FetchedFile> {
        let (path, id) = (path_to_wire(path), Id::of(id));
        let contents = self
            .conn
            .call(move |client, ctx| async move { client.read_file(ctx, path, id).await })
            .await?;
        Ok(FetchedFile(Cursor::new(contents.into_vec())))
    }

    async fn map_file(&self, path: &RepoPath, id: &FileId) -> BackendResult<SocketMappedFile> {
        let size = garnet_core::Backend::file_size(self, id)
            .ok_or_else(|| BackendError::Other("invalid file ID".into()))?;
        let path = path_to_wire(path);
        let id = Id::of(id);
        let (p, i) = (path.clone(), id.clone());
        self.conn
            .call(move |rpc, ctx| async move { rpc.read_file_range(ctx, p, i, 0, 0).await })
            .await?;
        Ok(SocketMappedFile {
            conn: self.conn.clone(),
            path,
            id,
            size,
        })
    }

    async fn write_file(
        &self,
        path: &RepoPath,
        like: Option<&FileId>,
        size: Option<u64>,
    ) -> BackendResult<BufferedFile> {
        Ok(BufferedFile {
            conn: self.conn.clone(),
            path: path_to_wire(path),
            like: like.map(Id::of),
            size,
            bytes: Vec::new(),
        })
    }

    async fn read_symlink(&self, path: &RepoPath, id: &SymlinkId) -> BackendResult<String> {
        let (path, id) = (path_to_wire(path), Id::of(id));
        Ok(self
            .conn
            .call(move |client, ctx| async move { client.read_symlink(ctx, path, id).await })
            .await?)
    }

    async fn write_symlink(&self, path: &RepoPath, target: &str) -> BackendResult<SymlinkId> {
        let (path, target) = (path_to_wire(path), target.to_owned());
        let id = self
            .conn
            .call(move |client, ctx| async move { client.write_symlink(ctx, path, target).await })
            .await?;
        Ok(id.symlink().into())
    }

    async fn read_tree(&self, path: &RepoPath, id: &TreeId) -> BackendResult<Tree> {
        let (path, id) = (path_to_wire(path), Id::of(id));
        let tree = self
            .conn
            .call(move |client, ctx| async move { client.read_tree(ctx, path, id).await })
            .await?;
        Ok(Tree::from_jj(&jj_lib::backend::Tree::try_from(tree)?))
    }

    async fn write_tree(
        &self,
        path: &RepoPath,
        contents: Tree,
        like: Option<&TreeId>,
    ) -> BackendResult<TreeId> {
        let (path, tree) = (path_to_wire(path), WireTree::from(&contents.into_jj()));
        let like = like.map(Id::of);
        let id = self
            .conn
            .call(move |client, ctx| async move { client.write_tree(ctx, path, tree, like).await })
            .await?;
        Ok(id.tree().into())
    }

    async fn read_commit(&self, id: &CommitId) -> BackendResult<Commit> {
        let id = Id::of(id);
        let commit = self
            .conn
            .call(move |client, ctx| async move { client.read_commit(ctx, id).await })
            .await?;
        Ok(Commit::from_jj(commit.try_into()?))
    }

    async fn write_commit(
        &self,
        contents: Commit,
        sign_with: Option<&mut SigningFn<'_>>,
    ) -> BackendResult<(CommitId, Commit)> {
        let contents = contents.into_jj();
        let commit = WireCommit::from(&contents);
        if self.importing && sign_with.is_none() {
            let (id, stored) = self
                .conn
                .call(move |c, ctx| async move { c.import_commit(ctx, commit).await })
                .await?;
            return Ok((id.commit().into(), Commit::from_jj(stored.try_into()?)));
        }
        assert!(contents.secure_sig.is_none(), "commit.secure_sig was set");
        // The signing key stays in this process: ask the daemon what to
        // sign, sign it here, and send the signature along with the commit.
        let signature = match sign_with {
            Some(sign) => {
                let to_sign = commit.clone();
                let data = self
                    .conn
                    .call(move |client, ctx| async move {
                        client.commit_signing_data(ctx, to_sign).await
                    })
                    .await?;
                let signature = sign(&data).map_err(|err| BackendError::WriteObject {
                    object_type: "commit",
                    source: err.into(),
                })?;
                Some(ByteBuf::from(signature))
            }
            None => None,
        };
        let (id, stored) = self
            .conn
            .call(
                move |client, ctx| async move { client.write_commit(ctx, commit, signature).await },
            )
            .await?;
        Ok((id.commit().into(), Commit::from_jj(stored.try_into()?)))
    }

    async fn gc_objects(&self, heads: &[CommitId], keep_newer: SystemTime) -> BackendResult<()> {
        let heads = heads.iter().map(Id::of).collect();
        let keep_newer = millis_since_epoch(keep_newer);
        Ok(self
            .conn
            .call(move |client, ctx| async move { client.backend_gc(ctx, heads, keep_newer).await })
            .await?)
    }

    async fn read_metadata(&self, id: &CommitId) -> BackendResult<Option<Metadata>> {
        let id = Id::of(id);
        Ok(self
            .conn
            .call(move |rpc, ctx| async move { rpc.read_metadata(ctx, id).await })
            .await?)
    }
}

/// A file as the daemon returned it, whole.
pub struct FetchedFile(Cursor<Vec<u8>>);
impl AsyncRead for FetchedFile {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.0).poll_read(cx, buf)
    }
}
impl FileReader for FetchedFile {
    fn size(&self) -> u64 {
        self.0.get_ref().len() as u64
    }
    fn position(&self) -> u64 {
        self.0.position()
    }
}

/// Ranged reads over the socket. Each reply is bounded independently.
pub struct SocketMappedFile {
    conn: Arc<Connection>,
    path: String,
    id: Id,
    size: u64,
}
impl MappedFile for SocketMappedFile {
    fn size(&self) -> u64 {
        self.size
    }
    async fn map(&self, range: std::ops::Range<u64>) -> std::io::Result<Vec<bytes::Bytes>> {
        if range.start > range.end || range.end > self.size {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "invalid file range",
            ));
        }
        let mut parts = vec![];
        let mut start = range.start;
        while start < range.end {
            let len = (range.end - start).min(1024 * 1024) as u32;
            let (path, id) = (self.path.clone(), self.id.clone());
            let contents = self
                .conn
                .call(move |rpc, ctx| async move {
                    rpc.read_file_range(ctx, path, id, start, len).await
                })
                .await
                .map_err(std::io::Error::other)?;
            if contents.len() != len as usize {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "short file range from daemon",
                ));
            }
            parts.push(contents.into_vec().into());
            start += u64::from(len);
        }
        Ok(parts)
    }
}

/// A file held here until it is complete; the protocol takes one in a single
/// message.
pub struct BufferedFile {
    conn: Arc<Connection>,
    path: String,
    like: Option<Id>,
    size: Option<u64>,
    bytes: Vec<u8>,
}
impl AsyncWrite for BufferedFile {
    fn poll_write(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        self.bytes.extend_from_slice(buf);
        Poll::Ready(Ok(buf.len()))
    }
    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
    fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}
impl FileWriter for BufferedFile {
    type Id = FileId;

    fn position(&self) -> u64 {
        self.bytes.len() as u64
    }
    async fn finish(self) -> BackendResult<FileId> {
        if self
            .size
            .is_some_and(|size| size != self.bytes.len() as u64)
        {
            return Err(BackendError::WriteObject {
                object_type: "file",
                source: "file length differs from the one announced".into(),
            });
        }
        let (path, like, data) = (self.path, self.like, ByteBuf::from(self.bytes));
        let id = self
            .conn
            .call(move |rpc, ctx| async move { rpc.write_file(ctx, path, like, data).await })
            .await?;
        Ok(id.file().into())
    }
}
