//! Moving the working-copy commit of a workspace.
use crate::working_copy_commit;
use garnet_core::Result;
use jj_lib::{
    backend::CommitId,
    object_id::ObjectId as _,
    ref_name::WorkspaceName,
    repo::{Repo as _, RepoLoader},
};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
/// What to do with the commit an edit targets.
pub enum CheckoutAction {
    Switch,
    New,
    Rebase,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
/// Move a workspace's working copy to, onto or on top of another commit.
pub struct CheckoutEdit {
    pub action: CheckoutAction,
    /// The commit to act on, in hex.
    pub target: String,
    /// The working-copy commit its author was looking at, in hex.
    pub expected: String,
}

/// Where a [`CheckoutEdit`] left the workspace.
#[derive(Debug, Deserialize, Serialize)]
pub struct Updated {
    pub checkout: String,
    pub operation: String,
}

impl CheckoutEdit {
    /// Apply to the workspace `loader` reads, publishing one operation.
    pub async fn apply(self, loader: &RepoLoader) -> Result<Updated> {
        let edit = self;
        let heads = loader.op_heads_store();
        // A workspace left with several heads is merged first, as jj does on any load.
        let repo = loader.load_at_head(Some(WorkspaceName::DEFAULT)).await?;
        let current = working_copy_commit(repo.view().store_view())?;
        if current.hex() != edit.expected {
            return Err("Working copy changed; reload before continuing".into());
        }
        let target_id = CommitId::try_from_hex(&edit.target)
            .filter(|id| id.as_bytes().len() == repo.store().commit_id_length())
            .ok_or("Invalid target commit")?;
        if *current == target_id && !matches!(edit.action, CheckoutAction::New) {
            return Err("Already viewing the working copy".into());
        }
        let target = repo.store().get_commit_async(&target_id).await?;
        let name = WorkspaceName::DEFAULT;
        let mut tx = repo.start_transaction();
        tx.set_workspace_name(name);
        match edit.action {
            CheckoutAction::Switch => {
                if &target_id == repo.store().root_commit_id() {
                    return Err("Cannot edit the root commit; use New Commit instead".into());
                }
                tx.repo_mut().edit(name.to_owned(), &target).await?;
            }
            CheckoutAction::New => {
                tx.repo_mut().check_out(name.to_owned(), &target).await?;
            }
            CheckoutAction::Rebase => {
                if current == repo.store().root_commit_id()
                    || repo.index().is_ancestor(current, &target_id).await?
                {
                    return Err("Cannot rebase the working copy onto its descendant".into());
                }
                let old = repo.store().get_commit_async(current).await?;
                jj_lib::rewrite::rebase_commit(tx.repo_mut(), old, vec![target_id]).await?;
            }
        }
        // Switch and New can also abandon an empty, unreferenced working copy.
        tx.repo_mut().rebase_descendants().await?;
        let saved = tx
            .write(format!("{:?} working copy at {}", edit.action, edit.target))
            .await?
            .leave_unpublished();
        heads
            .update_op_heads(saved.operation().parent_ids(), saved.op_id())
            .await?;
        Ok(Updated {
            checkout: working_copy_commit(saved.view().store_view())?.hex(),
            operation: saved.op_id().hex(),
        })
    }
}
