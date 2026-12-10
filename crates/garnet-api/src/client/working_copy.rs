//! A working copy behind a socket.

use std::sync::Arc;

use garnet_core::{
    CheckoutStats, CheckoutTree, LockedWorkingCopy, Result, WorkingCopy, WorkingCopyState,
};
use garnet_store::WorkspaceId;
use garnet_store::ids;

use crate::STORE_NAME;
use crate::client::CheckoutConnection;
use crate::wire;
use crate::wire::Id;

type State = WorkingCopyState<WorkspaceId, ids::OperationId, ids::TreeId>;

fn state(state: wire::WorkingCopyState) -> Result<State> {
    Ok(State {
        workspace: state.workspace,
        workspace_name: state.workspace_name,
        operation: state.operation_id.operation().into(),
        tree: state.tree.into_checkout()?,
        detached: state.detached,
    })
}

/// The working copy a checkout server holds: the files and the record of
/// what they correspond to are both on its side.
#[derive(Debug)]
pub struct SocketWorkingCopy {
    conn: Arc<CheckoutConnection>,
    /// The server gives the lock to the connection. Callers sharing this
    /// connection take turns here.
    turn: Arc<tokio::sync::Mutex<()>>,
}

impl SocketWorkingCopy {
    pub fn new(conn: Arc<CheckoutConnection>) -> Self {
        Self {
            conn,
            turn: Default::default(),
        }
    }

    pub fn connection(&self) -> &Arc<CheckoutConnection> {
        &self.conn
    }
}

impl WorkingCopy for SocketWorkingCopy {
    const NAME: &'static str = STORE_NAME;
    type WorkspaceId = WorkspaceId;
    type OperationId = ids::OperationId;
    type CommitId = ids::CommitId;
    type TreeId = ids::TreeId;
    type Locked = LockedSocketWorkingCopy;

    async fn state(&self) -> Result<State> {
        let conn = self.conn.clone();
        state(
            conn.call(|rpc, ctx| async move { rpc.state(ctx).await })
                .await?,
        )
    }

    async fn lock(&self) -> Result<LockedSocketWorkingCopy> {
        let turn = self.turn.clone().lock_owned().await;
        let conn = self.conn.clone();
        let locked = conn
            .call(|rpc, ctx| async move { rpc.lock(ctx).await })
            .await?;
        Ok(LockedSocketWorkingCopy {
            conn,
            state: state(locked)?,
            held: true,
            _turn: turn,
        })
    }
}

/// A socket working copy while this process holds its lock.
pub struct LockedSocketWorkingCopy {
    conn: Arc<CheckoutConnection>,
    state: State,
    held: bool,
    _turn: tokio::sync::OwnedMutexGuard<()>,
}

impl Drop for LockedSocketWorkingCopy {
    fn drop(&mut self) {
        if self.held {
            self.conn
                .send(|rpc, ctx| async move { rpc.unlock(ctx).await });
        }
    }
}

impl LockedWorkingCopy for LockedSocketWorkingCopy {
    type Unlocked = SocketWorkingCopy;

    fn state(&self) -> &State {
        &self.state
    }

    async fn snapshot(&mut self) -> Result<CheckoutTree<ids::TreeId>> {
        let tree = (self.conn)
            .call(|rpc, ctx| async move { rpc.snapshot(ctx).await })
            .await?;
        Ok(tree.into_checkout()?)
    }

    async fn check_out(&mut self, commit: &ids::CommitId) -> Result<CheckoutStats> {
        let commit = Id::of(commit);
        let counts = (self.conn)
            .call(move |rpc, ctx| async move { rpc.check_out(ctx, commit).await })
            .await?;
        Ok(CheckoutStats {
            updated_files: counts.updated_files,
            added_files: counts.added_files,
            removed_files: counts.removed_files,
            skipped_files: counts.skipped_files,
        })
    }

    async fn reset(&mut self, commit: &ids::CommitId) -> Result<()> {
        let commit = Id::of(commit);
        Ok((self.conn)
            .call(move |rpc, ctx| async move { rpc.reset(ctx, commit).await })
            .await?)
    }

    async fn rename_workspace(&mut self, name: &str) -> Result<()> {
        let name = name.to_owned();
        Ok((self.conn)
            .call(move |rpc, ctx| async move { rpc.rename_workspace(ctx, name).await })
            .await?)
    }

    async fn finish(mut self, operation: ids::OperationId) -> Result<()> {
        let operation = Id::of(&operation);
        (self.conn)
            .call(move |rpc, ctx| async move { rpc.finish(ctx, operation).await })
            .await?;
        self.held = false;
        Ok(())
    }
}
