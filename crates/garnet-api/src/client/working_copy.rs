//! A working copy behind a socket.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use garnet_core::{
    CheckoutStats, CheckoutTree, LockedWorkingCopy, Result, WorkingCopy, WorkingCopyState,
    WorkspaceId,
};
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
    source: Source,
    /// The server gives the lock to the connection. Callers sharing a
    /// connection take turns here.
    turn: Arc<tokio::sync::Mutex<()>>,
}

#[derive(Debug)]
enum Source {
    Shared(Arc<CheckoutConnection>),
    PerLock(PathBuf),
}

impl SocketWorkingCopy {
    /// A working copy on one connection for as long as it lives. A mount
    /// takes a connection that has held the lock for a command under way
    /// until the connection closes, and leaves the files alone meanwhile:
    /// this is for a process that is one command.
    pub fn new(conn: Arc<CheckoutConnection>) -> Self {
        Self {
            source: Source::Shared(conn),
            turn: Default::default(),
        }
    }

    /// A working copy that connects to `socket` anew for every lock, so that
    /// each is a command of its own to the mount. This is for a process that
    /// outlives what it does to the files.
    pub fn per_lock(socket: &Path) -> Self {
        Self {
            source: Source::PerLock(socket.to_owned()),
            turn: Default::default(),
        }
    }

    fn connect(&self) -> Result<Arc<CheckoutConnection>> {
        Ok(match &self.source {
            Source::Shared(conn) => conn.clone(),
            Source::PerLock(socket) => CheckoutConnection::connect(socket)?,
        })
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
        let conn = self.connect()?;
        state(
            conn.call(|rpc, ctx| async move { rpc.state(ctx).await })
                .await?,
        )
    }

    async fn lock(&self) -> Result<LockedSocketWorkingCopy> {
        let turn = self.turn.clone().lock_owned().await;
        let conn = self.connect()?;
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
