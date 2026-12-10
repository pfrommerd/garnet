//! A working copy served to one connection.

use std::sync::Arc;

use garnet_core::{JjCheckout, JjId, LockedWorkingCopy as _, StateOf};
use garnet_store::WorkspaceId;
use garnet_store::{WorkspaceFilter, WorkspaceInfo};
use tarpc::context::Context;

use super::{Mount, other};
use crate::PROTOCOL_VERSION;
use crate::service::CheckoutApi;
use crate::wire::{ApiError, ApiResult, CheckoutCounts, Id, TreeState, WorkingCopyState};

pub(super) struct Session<W: JjCheckout, M> {
    copy: Arc<W>,
    mount: Arc<M>,
    /// The lock, while this connection holds it. Dropped with the connection.
    locked: Arc<tokio::sync::Mutex<Option<W::Locked>>>,
}

impl<W: JjCheckout, M> Clone for Session<W, M> {
    fn clone(&self) -> Self {
        Self {
            copy: self.copy.clone(),
            mount: self.mount.clone(),
            locked: self.locked.clone(),
        }
    }
}

fn state<W: JjCheckout<WorkspaceId = WorkspaceId>>(state: StateOf<W>) -> WorkingCopyState {
    WorkingCopyState {
        workspace: state.workspace,
        workspace_name: state.workspace_name,
        operation_id: Id::of(state.operation.as_jj()),
        tree: state.tree.into(),
        detached: state.detached,
    }
}

impl<W: JjCheckout<WorkspaceId = WorkspaceId>, M: Mount> Session<W, M> {
    pub fn new(copy: Arc<W>, mount: Arc<M>) -> Self {
        Self {
            copy,
            mount,
            locked: Default::default(),
        }
    }
}

impl<W: JjCheckout<WorkspaceId = WorkspaceId>, M: Mount> CheckoutApi for Session<W, M> {
    async fn hello(self, _: Context, protocol_version: u32) -> ApiResult<()> {
        if protocol_version != PROTOCOL_VERSION {
            return Err(ApiError::ProtocolMismatch {
                daemon: PROTOCOL_VERSION,
                client: protocol_version,
            });
        }
        Ok(())
    }

    async fn state(self, _: Context) -> ApiResult<WorkingCopyState> {
        Ok(state::<W>(self.copy.state().await.map_err(other)?))
    }

    async fn lock(self, _: Context) -> ApiResult<WorkingCopyState> {
        let mut slot = self.locked.lock().await;
        if slot.is_some() {
            return Err(ApiError::Malformed(
                "this connection already holds the working-copy lock".into(),
            ));
        }
        let locked = W::lock(&self.copy).await.map_err(other)?;
        let current = state::<W>(locked.state().clone());
        *slot = Some(locked);
        Ok(current)
    }

    async fn snapshot(self, _: Context) -> ApiResult<TreeState> {
        let mut slot = self.locked.lock().await;
        let locked = slot.as_mut().ok_or(ApiError::LockNotHeld)?;
        Ok(locked.snapshot().await.map_err(other)?.into())
    }

    async fn check_out(self, _: Context, commit: Id) -> ApiResult<CheckoutCounts> {
        let mut slot = self.locked.lock().await;
        let locked = slot.as_mut().ok_or(ApiError::LockNotHeld)?;
        let commit = JjId::from_jj(commit.commit());
        let stats = locked.check_out(&commit).await.map_err(other)?;
        Ok(CheckoutCounts {
            updated_files: stats.updated_files,
            added_files: stats.added_files,
            removed_files: stats.removed_files,
            skipped_files: stats.skipped_files,
        })
    }

    async fn reset(self, _: Context, commit: Id) -> ApiResult<()> {
        let mut slot = self.locked.lock().await;
        let locked = slot.as_mut().ok_or(ApiError::LockNotHeld)?;
        let commit = JjId::from_jj(commit.commit());
        locked.reset(&commit).await.map_err(other)
    }

    async fn rename_workspace(self, _: Context, name: String) -> ApiResult<()> {
        let mut slot = self.locked.lock().await;
        let locked = slot.as_mut().ok_or(ApiError::LockNotHeld)?;
        locked.rename_workspace(&name).await.map_err(other)
    }

    async fn finish(self, _: Context, operation: Id) -> ApiResult<()> {
        let locked = (self.locked.lock().await.take()).ok_or(ApiError::LockNotHeld)?;
        let operation = JjId::from_jj(operation.operation());
        locked.finish(operation).await.map_err(other)
    }

    async fn unlock(self, _: Context) -> ApiResult<()> {
        self.locked.lock().await.take();
        Ok(())
    }

    async fn list_workspaces(
        self,
        _: Context,
        store: String,
        filter: WorkspaceFilter,
    ) -> ApiResult<Vec<WorkspaceInfo>> {
        self.mount.list_workspaces(store, filter).await
    }

    async fn switch_workspace(
        self,
        _: Context,
        id: WorkspaceId,
        store: Option<String>,
        revision: Option<String>,
    ) -> ApiResult<WorkspaceInfo> {
        self.mount.switch_workspace(id, store, revision).await
    }

    async fn shutdown(self, _: Context) -> ApiResult<()> {
        self.mount.shutdown().await
    }
}
