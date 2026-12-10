//! Recording what was written through the mount as a commit.

use std::sync::Arc;

use jj_lib::ref_name::WorkspaceName;
use jj_lib::repo::Repo as _;

use crate::attachment::Shared;

/// The working-copy lock session of the daemon's own snapshots.
pub(crate) const SESSION: u64 = u64::MAX - 2;
/// The session of a snapshot taken because the workspace's heads were read.
pub(crate) const READ_SESSION: u64 = u64::MAX - 3;

/// Writes what changed in the mount to the store and returns the tree.
pub(crate) async fn tree(
    filesystem: Arc<crate::attachment::Filesystem>,
) -> garnet_core::Result<jj_lib::merged_tree::MergedTree> {
    // jj-lib's futures are not `Send`, so drive them on a blocking thread.
    tokio::task::spawn_blocking(move || {
        tokio::runtime::Handle::current().block_on(filesystem.snapshot())
    })
    .await?
    .map_err(Into::into)
}

/// Makes the mount show `tree`, keeping files with changes that are not in
/// a snapshot.
pub(crate) async fn check_out(
    filesystem: Arc<crate::attachment::Filesystem>,
    commit: jj_lib::commit::Commit,
) -> garnet_core::Result<garnet_fuse::CheckoutCounts> {
    // jj-lib's futures are not `Send`, so drive them on a blocking thread.
    tokio::task::spawn_blocking(move || {
        tokio::runtime::Handle::current().block_on(filesystem.check_out_commit(commit))
    })
    .await?
    .map_err(Into::into)
}

/// Snapshots the filesystem and amends the working-copy commit with the
/// result, keeping its primary author. The new commit is signed with the mounting
/// user's key. The caller holds the working-copy lock.
///
/// If the workspace has moved on from the operation the mount shows
/// (another mount changed it and the change has not been followed yet), the
/// mount is brought to the head first, keeping what was written locally,
/// and the snapshot goes on top.
pub(crate) async fn commit(shared: Arc<Shared>) -> garnet_core::Result<()> {
    // jj-lib's futures are not `Send`, so drive them on a blocking thread.
    tokio::task::spawn_blocking(move || {
        tokio::runtime::Handle::current().block_on(async move {
            let (name, shown) = shared.working_copy.current();
            let name = WorkspaceName::new(&name);
            let repo = shared.loader.load_at_head(Some(name)).await?;
            if repo.op_id() != &shown {
                if let Some(id) = repo.view().get_wc_commit_id(name) {
                    let commit = repo.store().get_commit_async(id).await?;
                    shared.filesystem.check_out_commit(commit).await?;
                }
                shared.working_copy.set_operation_id(repo.op_id().clone());
            }
            let Some(id) = repo.view().get_wc_commit_id(name) else {
                return Ok(());
            };
            let commit = repo.store().get_commit_async(id).await?;
            let tree = shared.filesystem.snapshot().await?;
            if tree.tree_ids() == commit.tree().tree_ids() {
                return Ok(());
            }
            let mut tx = repo.start_transaction();
            tx.set_workspace_name(name);
            let amended = tx
                .repo_mut()
                .rewrite_commit(&commit)
                .set_author(commit.author().clone())
                .set_tree(tree)
                .write()
                .await?;
            if !amended.is_signed() {
                return Err("Refusing to record an unsigned snapshot".into());
            }
            tx.repo_mut().rebase_descendants().await?;
            let repo = tx.commit("snapshot working copy").await?;
            shared.filesystem.set_history(amended);
            shared.working_copy.set_operation_id(repo.op_id().clone());
            Ok(())
        })
    })
    .await?
}
