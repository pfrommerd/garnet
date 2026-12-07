//! Changing a workspace whose files are checked out: what was written to the
//! files is committed first, and the files follow the change afterwards.
use std::sync::Arc;

use garnet_core::{
    CheckoutStats, CheckoutTree, JjCheckout, JjId, LockedWorkingCopy, Result, StateOf, WorkingCopy,
    WorkspaceId,
};
use jj_lib::backend::CommitId;
use jj_lib::op_store::OperationId;
use jj_lib::ref_name::WorkspaceNameBuf;
use jj_lib::repo::{Repo as _, RepoLoader};

use crate::ids;

/// The working copy of a session that has no files checked out.
pub enum NoWorkingCopy {}
pub enum NoLockedWorkingCopy {}

impl WorkingCopy for NoWorkingCopy {
    const NAME: &'static str = "garnet-direct";
    type WorkspaceId = WorkspaceId;
    type OperationId = ids::OperationId;
    type CommitId = ids::CommitId;
    type TreeId = ids::TreeId;
    type Locked = NoLockedWorkingCopy;

    async fn state(&self) -> Result<StateOf<Self>> {
        match *self {}
    }
    async fn lock(&self) -> Result<NoLockedWorkingCopy> {
        match *self {}
    }
}
impl LockedWorkingCopy for NoLockedWorkingCopy {
    type Unlocked = NoWorkingCopy;

    fn state(&self) -> &StateOf<NoWorkingCopy> {
        match *self {}
    }
    async fn snapshot(&mut self) -> Result<CheckoutTree<ids::TreeId>> {
        match *self {}
    }
    async fn check_out(&mut self, _: &ids::CommitId) -> Result<CheckoutStats> {
        match *self {}
    }
    async fn reset(&mut self, _: &ids::CommitId) -> Result<()> {
        match *self {}
    }
    async fn rename_workspace(&mut self, _: &str) -> Result<()> {
        match *self {}
    }
    async fn finish(self, _: ids::OperationId) -> Result<()> {
        match self {}
    }
}

/// Amends the working-copy commit with what was written to the files and
/// returns the operation the files then correspond to.
///
/// If the workspace has moved on from the operation the files show, they are
/// brought to the head first, keeping what was written, and the snapshot goes
/// on top.
pub async fn snapshot<L>(loader: &RepoLoader, locked: &mut L) -> Result<OperationId>
where
    L: LockedWorkingCopy<Unlocked: JjCheckout>,
{
    let name = WorkspaceNameBuf::from(locked.state().workspace_name.clone());
    let repo = loader.load_at_head(Some(&name)).await?;
    let Some(id) = repo.view().get_wc_commit_id(&name).cloned() else {
        return Ok(repo.op_id().clone());
    };
    if repo.op_id() != locked.state().operation.as_jj() {
        locked.check_out(&JjId::from_jj(id.clone())).await?;
    }
    let commit = repo.store().get_commit_async(&id).await?;
    let tree = locked.snapshot().await?.into_jj(repo.store());
    if tree.tree_ids() == commit.tree().tree_ids() {
        return Ok(repo.op_id().clone());
    }
    let mut tx = repo.start_transaction();
    tx.set_workspace_name(&name);
    let amended = tx
        .repo_mut()
        .rewrite_commit(&commit)
        .set_author(commit.author().clone())
        .set_tree(tree)
        .write()
        .await?;
    tx.repo_mut().rebase_descendants().await?;
    let repo = tx.commit("snapshot working copy").await?;
    locked.reset(&JjId::from_jj(amended.id().clone())).await?;
    Ok(repo.op_id().clone())
}

/// The lock of `copy` if it shows `workspace`, with its files committed.
async fn lock_for<W>(
    copy: Option<&Arc<W>>,
    loader: &RepoLoader,
    workspace: WorkspaceId,
    writes: bool,
) -> Result<Option<(W::Locked, OperationId)>>
where
    W: JjCheckout<WorkspaceId = WorkspaceId>,
{
    let Some(copy) = copy else { return Ok(None) };
    let state = copy.state().await?;
    if state.workspace != Some(workspace) {
        return Ok(None);
    }
    if state.detached && !writes {
        return Ok(None);
    }
    if state.detached {
        return Err("The checkout is detached and read-only".into());
    }
    let mut locked = W::lock(copy).await?;
    let operation = snapshot(loader, &mut locked).await?;
    Ok(Some((locked, operation)))
}

/// Commits the files of `copy` if it shows `workspace`, so that the heads of
/// the workspace include everything written there.
pub async fn record<W>(
    copy: Option<&Arc<W>>,
    loader: &RepoLoader,
    workspace: WorkspaceId,
) -> Result<()>
where
    W: JjCheckout<WorkspaceId = WorkspaceId>,
{
    if let Some((locked, operation)) = lock_for(copy, loader, workspace, false).await? {
        locked.finish(JjId::from_jj(operation)).await?;
    }
    Ok(())
}

/// Runs `edit` on `workspace`. `edit` reports the commit to check out, if the
/// working-copy commit changed, and the operation it published, both in hex.
pub async fn edit<W, T>(
    copy: Option<&Arc<W>>,
    loader: &RepoLoader,
    workspace: WorkspaceId,
    edit: impl AsyncFnOnce() -> Result<(T, Option<String>, String)>,
) -> Result<T>
where
    W: JjCheckout<WorkspaceId = WorkspaceId>,
{
    let Some((mut locked, recorded)) = lock_for(copy, loader, workspace, true).await? else {
        return Ok(edit().await?.0);
    };
    let (done, checkout, operation) = match edit().await {
        Ok(done) => done,
        Err(err) => {
            // The snapshot was published whether or not the edit applied.
            locked.finish(JjId::from_jj(recorded)).await?;
            return Err(err);
        }
    };
    if let Some(checkout) = checkout {
        let id = CommitId::try_from_hex(&checkout).ok_or("invalid saved commit")?;
        locked.check_out(&JjId::from_jj(id)).await?;
    }
    let operation = OperationId::try_from_hex(&operation).ok_or("invalid saved operation")?;
    locked.finish(JjId::from_jj(operation)).await?;
    Ok(done)
}
