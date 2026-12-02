//! The daemon's implementation of the `garnet-api` service.

use std::sync::Arc;
use std::sync::Mutex;

use futures::AsyncReadExt as _;
use futures::io::Cursor;
use garnet_api::ApiError;
use garnet_api::ApiResult;
use garnet_api::Daemon;
use garnet_api::PROTOCOL_VERSION;
use garnet_api::wire;
use garnet_api::wire::CheckoutCounts;
use garnet_api::wire::DaemonInfo;
use garnet_api::wire::Id;
use garnet_api::wire::PrefixMatch;
use garnet_api::wire::TreeState;
use garnet_api::wire::WireCommit;
use garnet_api::wire::WireTree;
use garnet_api::wire::WorkingCopyState;
use jj_lib::backend;
use jj_lib::backend::Backend;
use jj_lib::object_id::HexPrefix;
use jj_lib::object_id::PrefixResolution;
use jj_lib::op_heads_store::OpHeadsStore;
use jj_lib::op_store::OpStore;
use jj_lib::signing::SignError;
use jj_lib::store::Store;
use serde_bytes::ByteBuf;
use tarpc::context::Context;
use tokio::sync::watch;

use crate::working_copy::WorkingCopy;

/// State shared by every connection.
pub struct Shared {
    pub info: DaemonInfo,
    pub store: Arc<Store>,
    pub op_store: Arc<dyn OpStore>,
    pub op_heads_store: Arc<dyn OpHeadsStore>,
    pub filesystem: Arc<garnet_fuse::Filesystem>,
    pub working_copy: WorkingCopy,
    pub shutdown: watch::Sender<bool>,
}

/// One client connection.
#[derive(Clone)]
pub struct Session {
    shared: Arc<Shared>,
    id: u64,
}

impl Session {
    pub fn new(shared: Arc<Shared>, id: u64) -> Self {
        Self { shared, id }
    }

    /// Called when the connection closes.
    pub fn disconnected(&self) {
        self.shared.working_copy.unlock(self.id);
    }

    fn backend(&self) -> &dyn Backend {
        self.shared.store.backend()
    }

    fn working_copy_state(&self) -> WorkingCopyState {
        let (workspace_name, operation_id) = self.shared.working_copy.current();
        WorkingCopyState {
            workspace_name,
            operation_id: Id::of(&operation_id),
            tree: TreeState::from(&self.shared.filesystem.tree()),
        }
    }
}

/// The error a placeholder signer returns to stop a commit from being
/// written once the bytes to sign are known.
#[derive(Debug, thiserror::Error)]
#[error("signing data captured")]
struct SigningDataCaptured;

impl Daemon for Session {
    async fn hello(self, _: Context, protocol_version: u32) -> ApiResult<DaemonInfo> {
        if protocol_version != PROTOCOL_VERSION {
            return Err(ApiError::ProtocolMismatch {
                daemon: PROTOCOL_VERSION,
                client: protocol_version,
            });
        }
        Ok(self.shared.info.clone())
    }

    async fn read_file(self, _: Context, path: String, id: Id) -> ApiResult<ByteBuf> {
        let path = wire::path_from_wire(&path)?;
        let mut reader = self.backend().read_file(&path, &id.file()).await?;
        let mut contents = Vec::new();
        reader
            .read_to_end(&mut contents)
            .await
            .map_err(ApiError::other)?;
        Ok(ByteBuf::from(contents))
    }

    async fn write_file(self, _: Context, path: String, contents: ByteBuf) -> ApiResult<Id> {
        let path = wire::path_from_wire(&path)?;
        let mut reader = Cursor::new(contents.into_vec());
        let id = self.backend().write_file(&path, &mut reader).await?;
        Ok(Id::of(&id))
    }

    async fn read_symlink(self, _: Context, path: String, id: Id) -> ApiResult<String> {
        let path = wire::path_from_wire(&path)?;
        Ok(self.backend().read_symlink(&path, &id.symlink()).await?)
    }

    async fn write_symlink(self, _: Context, path: String, target: String) -> ApiResult<Id> {
        let path = wire::path_from_wire(&path)?;
        let id = self.backend().write_symlink(&path, &target).await?;
        Ok(Id::of(&id))
    }

    async fn read_tree(self, _: Context, path: String, id: Id) -> ApiResult<WireTree> {
        let path = wire::path_from_wire(&path)?;
        let tree = self.backend().read_tree(&path, &id.tree()).await?;
        Ok(WireTree::from(&tree))
    }

    async fn write_tree(self, _: Context, path: String, tree: WireTree) -> ApiResult<Id> {
        let path = wire::path_from_wire(&path)?;
        let tree = backend::Tree::try_from(tree)?;
        let id = self.backend().write_tree(&path, &tree).await?;
        Ok(Id::of(&id))
    }

    async fn read_commit(self, _: Context, id: Id) -> ApiResult<WireCommit> {
        let commit = self.backend().read_commit(&id.commit()).await?;
        Ok(WireCommit::from(&commit))
    }

    async fn commit_signing_data(self, _: Context, commit: WireCommit) -> ApiResult<ByteBuf> {
        // jj's backend interface only reveals the bytes to sign by calling
        // the signer, so run the write with a signer that records its input
        // and refuses to sign. Nothing but objects the real write needs
        // anyway (the trees of a conflicted commit) is stored.
        let commit = backend::Commit::try_from(commit)?;
        let captured = Mutex::new(None);
        let mut capture = |data: &[u8]| {
            *captured.lock().unwrap() = Some(data.to_vec());
            Err(SignError::Backend(Box::new(SigningDataCaptured)))
        };
        let result = self
            .backend()
            .write_commit(commit, Some(&mut capture))
            .await;
        match (captured.into_inner().unwrap(), result) {
            (Some(data), _) => Ok(ByteBuf::from(data)),
            (None, Err(err)) => Err(err.into()),
            (None, Ok(_)) => Err(ApiError::Unsupported(
                "The store's backend does not sign commits".to_owned(),
            )),
        }
    }

    async fn write_commit(
        self,
        _: Context,
        commit: WireCommit,
        signature: Option<ByteBuf>,
    ) -> ApiResult<(Id, WireCommit)> {
        let commit = backend::Commit::try_from(commit)?;
        let (id, stored) = match signature {
            Some(signature) => {
                let mut sign = |_data: &[u8]| Ok(signature.to_vec());
                self.backend().write_commit(commit, Some(&mut sign)).await?
            }
            None => self.backend().write_commit(commit, None).await?,
        };
        Ok((Id::of(&id), WireCommit::from(&stored)))
    }

    async fn backend_gc(self, _: Context, heads: Vec<Id>, keep_newer_millis: u64) -> ApiResult<()> {
        let heads: Vec<_> = heads.iter().map(Id::commit).collect();
        let keep_newer = wire::time_from_millis(keep_newer_millis);
        Ok(self.backend().gc(&heads, keep_newer).await?)
    }

    async fn read_view(self, _: Context, id: Id) -> ApiResult<ByteBuf> {
        let view = self.shared.op_store.read_view(&id.view()).await?;
        Ok(wire::view_to_wire(&view))
    }

    async fn write_view(self, _: Context, view: ByteBuf) -> ApiResult<Id> {
        let view = wire::view_from_wire(&view)?;
        Ok(Id::of(&self.shared.op_store.write_view(&view).await?))
    }

    async fn read_operation(self, _: Context, id: Id) -> ApiResult<ByteBuf> {
        let operation = self.shared.op_store.read_operation(&id.operation()).await?;
        Ok(wire::operation_to_wire(&operation))
    }

    async fn write_operation(self, _: Context, operation: ByteBuf) -> ApiResult<Id> {
        let operation = wire::operation_from_wire(&operation)?;
        Ok(Id::of(
            &self.shared.op_store.write_operation(&operation).await?,
        ))
    }

    async fn resolve_operation_id_prefix(
        self,
        _: Context,
        hex_prefix: String,
    ) -> ApiResult<PrefixMatch> {
        let prefix = HexPrefix::try_from_hex(&hex_prefix)
            .ok_or_else(|| ApiError::Malformed(format!("invalid hex prefix '{hex_prefix}'")))?;
        let resolution = self
            .shared
            .op_store
            .resolve_operation_id_prefix(&prefix)
            .await?;
        Ok(match resolution {
            PrefixResolution::NoMatch => PrefixMatch::None,
            PrefixResolution::SingleMatch(id) => PrefixMatch::Single(Id::of(&id)),
            PrefixResolution::AmbiguousMatch => PrefixMatch::Ambiguous,
        })
    }

    async fn op_store_gc(
        self,
        _: Context,
        head_ids: Vec<Id>,
        keep_newer_millis: u64,
    ) -> ApiResult<()> {
        let head_ids: Vec<_> = head_ids.iter().map(Id::operation).collect();
        let keep_newer = wire::time_from_millis(keep_newer_millis);
        Ok(self.shared.op_store.gc(&head_ids, keep_newer).await?)
    }

    async fn get_op_heads(self, _: Context) -> ApiResult<Vec<Id>> {
        let heads = self
            .shared
            .op_heads_store
            .get_op_heads()
            .await
            .map_err(ApiError::other)?;
        Ok(heads.iter().map(Id::of).collect())
    }

    async fn update_op_heads(self, _: Context, old_ids: Vec<Id>, new_id: Id) -> ApiResult<()> {
        let old_ids: Vec<_> = old_ids.iter().map(Id::operation).collect();
        self.shared
            .op_heads_store
            .update_op_heads(&old_ids, &new_id.operation())
            .await
            .map_err(ApiError::other)
    }

    async fn wc_state(self, _: Context) -> ApiResult<WorkingCopyState> {
        Ok(self.working_copy_state())
    }

    async fn wc_lock(self, _: Context) -> ApiResult<WorkingCopyState> {
        self.shared.working_copy.lock(self.id).await;
        Ok(self.working_copy_state())
    }

    async fn wc_snapshot(self, _: Context) -> ApiResult<TreeState> {
        self.shared.working_copy.require_lock(self.id)?;
        let tree = self.shared.filesystem.snapshot().await?;
        Ok(TreeState::from(&tree))
    }

    async fn wc_check_out(self, _: Context, commit_id: Id) -> ApiResult<CheckoutCounts> {
        self.shared.working_copy.require_lock(self.id)?;
        let commit = self
            .shared
            .store
            .get_commit_async(&commit_id.commit())
            .await?;
        let counts = self.shared.filesystem.check_out(commit.tree()).await?;
        Ok(CheckoutCounts {
            updated_files: counts.updated_files,
            added_files: counts.added_files,
            removed_files: counts.removed_files,
            skipped_files: 0,
        })
    }

    async fn wc_reset(self, _: Context, commit_id: Id) -> ApiResult<()> {
        self.shared.working_copy.require_lock(self.id)?;
        let commit = self
            .shared
            .store
            .get_commit_async(&commit_id.commit())
            .await?;
        self.shared.filesystem.reset(commit.tree());
        Ok(())
    }

    async fn wc_rename_workspace(self, _: Context, name: String) -> ApiResult<()> {
        self.shared.working_copy.require_lock(self.id)?;
        self.shared.working_copy.set_workspace_name(name);
        Ok(())
    }

    async fn wc_finish(self, _: Context, operation_id: Id) -> ApiResult<()> {
        self.shared.working_copy.require_lock(self.id)?;
        self.shared
            .working_copy
            .set_operation_id(operation_id.operation());
        self.shared.working_copy.unlock(self.id);
        Ok(())
    }

    async fn wc_unlock(self, _: Context) -> ApiResult<()> {
        self.shared.working_copy.unlock(self.id);
        Ok(())
    }

    async fn shutdown(self, _: Context) -> ApiResult<()> {
        self.shared.filesystem.snapshot().await?;
        self.shared.shutdown.send_replace(true);
        Ok(())
    }
}
