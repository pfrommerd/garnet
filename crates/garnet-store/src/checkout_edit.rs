//! Operations on the recorded working-copy commit of one workspace.
use garnet_core::{Result, WorkspaceId};
use jj_lib::{
    backend::CommitId,
    object_id::ObjectId as _,
    ref_name::WorkspaceName,
    repo::{Repo as _, RepoLoader},
};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    Switch,
    New,
    Rebase,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Edit {
    pub action: Action,
    pub target: String,
    pub expected: String,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Updated {
    pub checkout: String,
    pub operation: String,
}

pub async fn apply(loader: &RepoLoader, workspace: WorkspaceId, edit: Edit) -> Result<Updated> {
    let heads = loader.op_heads_store();
    let _lock = heads.lock().await?;
    let ids = heads.get_op_heads().await?;
    let [head] = ids.as_slice() else {
        return Err("Resolve divergent workspace heads first".into());
    };
    let repo = loader.load_at(&loader.load_operation(head).await?).await?;
    let current = workspace.default_commit(repo.view().store_view())?;
    if current.hex() != edit.expected {
        return Err("Working copy changed; reload before continuing".into());
    }
    let target_id = CommitId::try_from_hex(&edit.target)
        .filter(|id| id.as_bytes().len() == repo.store().commit_id_length())
        .ok_or("Invalid target commit")?;
    if *current == target_id {
        return Err("Already viewing the working copy".into());
    }
    let target = repo.store().get_commit_async(&target_id).await?;
    let name = WorkspaceName::DEFAULT;
    let mut tx = repo.start_transaction();
    tx.set_workspace_name(name);
    match edit.action {
        Action::Switch => {
            if &target_id == repo.store().root_commit_id() {
                return Err("Cannot edit the root commit; use New instead".into());
            }
            tx.repo_mut().edit(name.to_owned(), &target).await?;
        }
        Action::New => {
            tx.repo_mut().check_out(name.to_owned(), &target).await?;
        }
        Action::Rebase => {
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
        checkout: workspace.default_commit(saved.view().store_view())?.hex(),
        operation: saved.op_id().hex(),
    })
}
