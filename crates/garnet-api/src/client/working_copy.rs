//! jj working copy whose files are a daemon's mount.

use std::sync::Arc;

use async_trait::async_trait;
use jj_lib::commit::Commit;
use jj_lib::merged_tree::MergedTree;
use jj_lib::op_store::OperationId;
use jj_lib::ref_name::WorkspaceName;
use jj_lib::ref_name::WorkspaceNameBuf;
use jj_lib::repo_path::RepoPathBuf;
use jj_lib::store::Store;
use jj_lib::working_copy::CheckoutError;
use jj_lib::working_copy::CheckoutStats;
use jj_lib::working_copy::LockedWorkingCopy;
use jj_lib::working_copy::ResetError;
use jj_lib::working_copy::SnapshotError;
use jj_lib::working_copy::SnapshotOptions;
use jj_lib::working_copy::SnapshotStats;
use jj_lib::working_copy::WorkingCopy;
use jj_lib::working_copy::WorkingCopyStateError;

use crate::STORE_NAME;
use crate::client::Connection;
use crate::wire::ApiError;
use crate::wire::Id;
use crate::wire::WorkingCopyState;

fn state_error(message: &str, err: ApiError) -> WorkingCopyStateError {
    WorkingCopyStateError {
        message: message.to_owned(),
        err: err.into(),
    }
}

/// The working copy of a mounted workspace. The daemon holds the state;
/// this is a snapshot of it taken when the workspace was loaded.
pub struct DaemonWorkingCopy {
    conn: Arc<Connection>,
    store: Arc<Store>,
    workspace_name: WorkspaceNameBuf,
    operation_id: OperationId,
    tree: MergedTree,
    /// A mount always shows the whole tree.
    sparse_patterns: Vec<RepoPathBuf>,
}

impl DaemonWorkingCopy {
    pub fn is_detached(&self) -> bool {
        self.conn.info().detached
    }
    /// Asks the daemon what its mount currently shows.
    pub fn load(conn: Arc<Connection>, store: Arc<Store>) -> Result<Self, WorkingCopyStateError> {
        let state = conn
            .call_blocking(|client, ctx| async move { client.wc_state(ctx).await })
            .map_err(|err| state_error("Failed to read the mount's state", err))?;
        Self::from_state(conn, store, state)
    }

    fn from_state(
        conn: Arc<Connection>,
        store: Arc<Store>,
        state: WorkingCopyState,
    ) -> Result<Self, WorkingCopyStateError> {
        let tree = state
            .tree
            .to_merged_tree(&store)
            .map_err(|err| state_error("The daemon reported an invalid tree", err))?;
        Ok(Self {
            conn,
            store,
            workspace_name: WorkspaceNameBuf::from(state.workspace_name),
            operation_id: state.operation_id.operation(),
            tree,
            sparse_patterns: vec![RepoPathBuf::root()],
        })
    }
}

#[async_trait(?Send)]
impl WorkingCopy for DaemonWorkingCopy {
    fn name(&self) -> &str {
        STORE_NAME
    }

    fn workspace_name(&self) -> &WorkspaceName {
        &self.workspace_name
    }

    fn operation_id(&self) -> &OperationId {
        &self.operation_id
    }

    fn tree(&self) -> Result<&MergedTree, WorkingCopyStateError> {
        Ok(&self.tree)
    }

    fn sparse_patterns(&self) -> Result<&[RepoPathBuf], WorkingCopyStateError> {
        Ok(&self.sparse_patterns)
    }

    async fn start_mutation(&self) -> Result<Box<dyn LockedWorkingCopy>, WorkingCopyStateError> {
        let state = self
            .conn
            .call(|client, ctx| async move { client.wc_lock(ctx).await })
            .await
            .map_err(|err| state_error("Failed to lock the mount", err))?;
        let current = Self::from_state(self.conn.clone(), self.store.clone(), state)?;
        Ok(Box::new(LockedDaemonWorkingCopy {
            old_operation_id: current.operation_id.clone(),
            old_tree: current.tree.clone(),
            wc: current,
            locked: true,
        }))
    }
}

/// A daemon working copy while this process holds its lock.
pub struct LockedDaemonWorkingCopy {
    wc: DaemonWorkingCopy,
    old_operation_id: OperationId,
    old_tree: MergedTree,
    locked: bool,
}

impl Drop for LockedDaemonWorkingCopy {
    fn drop(&mut self) {
        if self.locked {
            self.wc
                .conn
                .send(|client, ctx| async move { client.wc_unlock(ctx).await });
        }
    }
}

#[async_trait]
impl LockedWorkingCopy for LockedDaemonWorkingCopy {
    fn old_operation_id(&self) -> &OperationId {
        &self.old_operation_id
    }

    fn old_tree(&self) -> &MergedTree {
        &self.old_tree
    }

    async fn snapshot(
        &mut self,
        _options: &SnapshotOptions,
    ) -> Result<(MergedTree, SnapshotStats), SnapshotError> {
        // What to track and what to ignore is the mount's business, so the
        // options have no effect here.
        let state = self
            .wc
            .conn
            .call(|client, ctx| async move { client.wc_snapshot(ctx).await })
            .await
            .map_err(|err| SnapshotError::Other {
                message: "Failed to snapshot the mount".to_owned(),
                err: err.into(),
            })?;
        let tree = state
            .to_merged_tree(&self.wc.store)
            .map_err(|err| SnapshotError::Other {
                message: "The daemon reported an invalid tree".to_owned(),
                err: err.into(),
            })?;
        self.wc.tree = tree.clone();
        Ok((tree, SnapshotStats::default()))
    }

    async fn check_out(&mut self, commit: &Commit) -> Result<CheckoutStats, CheckoutError> {
        let id = Id::of(commit.id());
        let counts = self
            .wc
            .conn
            .call(move |client, ctx| async move { client.wc_check_out(ctx, id).await })
            .await
            .map_err(|err| CheckoutError::Other {
                message: "Failed to update the mount".to_owned(),
                err: err.into(),
            })?;
        self.wc.tree = commit.tree();
        Ok(CheckoutStats {
            updated_files: counts.updated_files,
            added_files: counts.added_files,
            removed_files: counts.removed_files,
            skipped_files: counts.skipped_files,
        })
    }

    fn rename_workspace(&mut self, new_workspace_name: WorkspaceNameBuf) {
        let name = new_workspace_name.as_str().to_owned();
        self.wc
            .conn
            .send(move |client, ctx| async move { client.wc_rename_workspace(ctx, name).await });
        self.wc.workspace_name = new_workspace_name;
    }

    async fn reset(&mut self, commit: &Commit) -> Result<(), ResetError> {
        let id = Id::of(commit.id());
        self.wc
            .conn
            .call(move |client, ctx| async move { client.wc_reset(ctx, id).await })
            .await
            .map_err(|err| ResetError::Other {
                message: "Failed to reset the mount".to_owned(),
                err: err.into(),
            })?;
        self.wc.tree = commit.tree();
        Ok(())
    }

    async fn recover(&mut self, commit: &Commit) -> Result<(), ResetError> {
        self.reset(commit).await
    }

    fn sparse_patterns(&self) -> Result<&[RepoPathBuf], WorkingCopyStateError> {
        Ok(&self.wc.sparse_patterns)
    }

    async fn set_sparse_patterns(
        &mut self,
        new_sparse_patterns: Vec<RepoPathBuf>,
    ) -> Result<CheckoutStats, CheckoutError> {
        if new_sparse_patterns == self.wc.sparse_patterns {
            return Ok(CheckoutStats::default());
        }
        Err(CheckoutError::Other {
            message: "A mount always shows the whole tree; sparse patterns are not supported"
                .to_owned(),
            err: ApiError::Unsupported("sparse patterns".to_owned()).into(),
        })
    }

    async fn finish(
        mut self: Box<Self>,
        operation_id: OperationId,
    ) -> Result<Box<dyn WorkingCopy>, WorkingCopyStateError> {
        let id = Id::of(&operation_id);
        self.wc
            .conn
            .call(move |client, ctx| async move { client.wc_finish(ctx, id).await })
            .await
            .map_err(|err| state_error("Failed to record the mount's operation", err))?;
        self.locked = false;
        Ok(Box::new(DaemonWorkingCopy {
            conn: self.wc.conn.clone(),
            store: self.wc.store.clone(),
            workspace_name: self.wc.workspace_name.clone(),
            operation_id,
            tree: self.wc.tree.clone(),
            sparse_patterns: self.wc.sparse_patterns.clone(),
        }))
    }
}
