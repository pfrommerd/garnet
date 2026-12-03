//! jj commit backend that forwards to a mount daemon.

use std::pin::Pin;
use std::sync::Arc;
use std::time::SystemTime;

use async_trait::async_trait;
use futures::AsyncRead;
use futures::AsyncReadExt as _;
use futures::io::Cursor;
use futures::stream;
use futures::stream::BoxStream;
use jj_lib::backend::Backend;
use jj_lib::backend::BackendError;
use jj_lib::backend::BackendResult;
use jj_lib::backend::ChangeId;
use jj_lib::backend::Commit;
use jj_lib::backend::CommitId;
use jj_lib::backend::CopyHistory;
use jj_lib::backend::CopyId;
use jj_lib::backend::CopyRecord;
use jj_lib::backend::FileId;
use jj_lib::backend::RelatedCopy;
use jj_lib::backend::SigningFn;
use jj_lib::backend::SymlinkId;
use jj_lib::backend::Tree;
use jj_lib::backend::TreeId;
use jj_lib::repo_path::RepoPath;
use jj_lib::repo_path::RepoPathBuf;
use serde_bytes::ByteBuf;

use crate::STORE_NAME;
use crate::client::Connection;
use crate::wire::Id;
use crate::wire::WireCommit;
use crate::wire::WireTree;
use crate::wire::millis_since_epoch;
use crate::wire::path_to_wire;

/// Commit backend whose objects are read and written by a mount daemon.
#[derive(Debug)]
pub struct DaemonBackend {
    importing: bool,
    conn: Arc<Connection>,
    root_commit_id: CommitId,
    root_change_id: ChangeId,
    empty_tree_id: TreeId,
}

fn no_copy_tracking() -> BackendError {
    BackendError::Unsupported("The daemon protocol doesn't carry copy tracking".to_owned())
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
            root_commit_id: info.root_commit_id.commit(),
            root_change_id: info.root_change_id.change(),
            empty_tree_id: info.empty_tree_id.tree(),
            conn,
        }
    }

    /// The connection this backend sends its requests on.
    pub fn connection(&self) -> &Arc<Connection> {
        &self.conn
    }
}

#[async_trait]
impl Backend for DaemonBackend {
    fn name(&self) -> &str {
        STORE_NAME
    }

    fn commit_id_length(&self) -> usize {
        self.conn.info().commit_id_length
    }

    fn change_id_length(&self) -> usize {
        self.conn.info().change_id_length
    }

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

    async fn read_file(
        &self,
        path: &RepoPath,
        id: &FileId,
    ) -> BackendResult<Pin<Box<dyn AsyncRead + Send>>> {
        let (path, id) = (path_to_wire(path), Id::of(id));
        let contents = self
            .conn
            .call(move |client, ctx| async move { client.read_file(ctx, path, id).await })
            .await?;
        Ok(Box::pin(Cursor::new(contents.into_vec())))
    }

    async fn write_file(
        &self,
        path: &RepoPath,
        contents: &mut (dyn AsyncRead + Send + Unpin),
    ) -> BackendResult<FileId> {
        let mut data = Vec::new();
        contents
            .read_to_end(&mut data)
            .await
            .map_err(|err| BackendError::WriteObject {
                object_type: "file",
                source: err.into(),
            })?;
        let (path, data) = (path_to_wire(path), ByteBuf::from(data));
        let id = self
            .conn
            .call(move |client, ctx| async move { client.write_file(ctx, path, data).await })
            .await?;
        Ok(id.file())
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
        Ok(id.symlink())
    }

    async fn read_copy(&self, _id: &CopyId) -> BackendResult<CopyHistory> {
        Err(no_copy_tracking())
    }

    async fn write_copy(&self, _copy: &CopyHistory) -> BackendResult<CopyId> {
        Err(no_copy_tracking())
    }

    async fn get_related_copies(&self, _copy_id: &CopyId) -> BackendResult<Vec<RelatedCopy>> {
        Err(no_copy_tracking())
    }

    async fn read_tree(&self, path: &RepoPath, id: &TreeId) -> BackendResult<Tree> {
        let (path, id) = (path_to_wire(path), Id::of(id));
        let tree = self
            .conn
            .call(move |client, ctx| async move { client.read_tree(ctx, path, id).await })
            .await?;
        Ok(tree.try_into()?)
    }

    async fn write_tree(&self, path: &RepoPath, contents: &Tree) -> BackendResult<TreeId> {
        let (path, tree) = (path_to_wire(path), WireTree::from(contents));
        let id = self
            .conn
            .call(move |client, ctx| async move { client.write_tree(ctx, path, tree).await })
            .await?;
        Ok(id.tree())
    }

    async fn read_commit(&self, id: &CommitId) -> BackendResult<Commit> {
        let id = Id::of(id);
        let commit = self
            .conn
            .call(move |client, ctx| async move { client.read_commit(ctx, id).await })
            .await?;
        Ok(commit.try_into()?)
    }

    async fn write_commit(
        &self,
        contents: Commit,
        sign_with: Option<&mut SigningFn>,
    ) -> BackendResult<(CommitId, Commit)> {
        let commit = WireCommit::from(&contents);
        if self.importing && sign_with.is_none() {
            let (id, stored) = self
                .conn
                .call(move |c, ctx| async move { c.import_commit(ctx, commit).await })
                .await?;
            return Ok((id.commit(), stored.try_into()?));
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
        Ok((id.commit(), stored.try_into()?))
    }

    fn get_copy_records(
        &self,
        _paths: Option<&[RepoPathBuf]>,
        _root: &CommitId,
        _head: &CommitId,
    ) -> BackendResult<BoxStream<'_, BackendResult<CopyRecord>>> {
        Ok(Box::pin(stream::empty()))
    }

    async fn gc(&self, heads: &[CommitId], keep_newer: SystemTime) -> BackendResult<()> {
        let heads = heads.iter().map(Id::of).collect();
        let keep_newer = millis_since_epoch(keep_newer);
        Ok(self
            .conn
            .call(move |client, ctx| async move { client.backend_gc(ctx, heads, keep_newer).await })
            .await?)
    }
}
