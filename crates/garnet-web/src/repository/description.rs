use jj_lib::ref_name::WorkspaceName;

use super::*;

const HEAD_CHANGED: &str =
    "The workspace changed while you were saving. Review your draft before retrying.";
const HEAD_CONFLICT: &str = "Resolve the workspace’s operation heads before editing a description.";

// Some hosts have a no-op jj lock. Serialize description edits within this web server too.
static DESCRIPTION_WRITES: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub(crate) type DescriptionEdit<T> = std::result::Result<T, &'static str>;

impl Repository {
    pub async fn description_edit(
        &self,
        current: Option<&Arc<ReadonlyRepo>>,
        commit: &Commit,
        count_descendants: bool,
    ) -> Result<(DescriptionEdit<usize>, bool)> {
        if commit.id() == commit.store().root_commit_id() {
            return Ok((Err("The root commit cannot be edited."), false));
        }
        let Some(repo) = current.cloned() else {
            return Ok((Err(HEAD_CONFLICT), false));
        };
        let commit = commit.clone();
        local_query(move || async move {
            let (status, outdated) = current_version(&repo, &commit).await?;
            if let Err(reason) = status {
                return Ok((Err(reason), outdated));
            }
            let count = if count_descendants {
                descendant_count(repo.as_ref(), commit.id()).await?
            } else {
                0
            };
            Ok((Ok(count), false))
        })
        .await
    }

    pub async fn amend_description(
        &self,
        commit: Commit,
        description: String,
        expected_descendants: usize,
    ) -> Result<DescriptionEdit<String>> {
        if description.len() > 256 * 1024 {
            return Ok(Err("The description must be at most 256 KiB."));
        }
        let loader = self.loader.clone();
        local_query(move || async move {
            let _write = DESCRIPTION_WRITES.lock().await;
            let heads = loader.op_heads_store();
            let _lock = heads.lock().await.map_err(read_error)?;
            let ids = heads.get_op_heads().await.map_err(read_error)?;
            let [head] = ids.as_slice() else {
                return Ok(Err(HEAD_CONFLICT));
            };
            let op = loader.load_operation(head).await.map_err(read_error)?;
            let repo = loader.load_at(&op).await.map_err(read_error)?;
            if let Err(reason) = current_version(&repo, &commit).await?.0 {
                return Ok(Err(reason));
            }
            if description == commit.description().replace("\r\n", "\n") {
                return Ok(Ok(commit.id().hex()));
            }
            const DESCENDANTS_CHANGED: &str =
                "The number of commits to rebase changed. Review the new count before saving.";
            if descendant_count(repo.as_ref(), commit.id()).await? != expected_descendants {
                return Ok(Err(DESCENDANTS_CHANGED));
            }
            let mut tx = repo.start_transaction();
            tx.set_workspace_name(WorkspaceName::DEFAULT);
            let amended = tx
                .repo_mut()
                .rewrite_commit(&commit)
                .set_author(commit.author().clone())
                .set_description(description)
                .write()
                .await
                .map_err(read_error)?;
            if tx
                .repo_mut()
                .rebase_descendants()
                .await
                .map_err(read_error)?
                != expected_descendants
            {
                return Ok(Err(DESCENDANTS_CHANGED));
            }
            let new = tx
                .write(format!("edit description of commit {}", commit.id().hex()))
                .await
                .map_err(read_error)?
                .leave_unpublished();
            if heads.get_op_heads().await.map_err(read_error)? != ids {
                return Ok(Err(HEAD_CHANGED));
            }
            heads
                .update_op_heads(&ids, new.op_id())
                .await
                .map_err(read_error)?;
            Ok(Ok(amended.id().hex()))
        })
        .await
    }
}

async fn current_version(
    repo: &ReadonlyRepo,
    commit: &Commit,
) -> Result<(DescriptionEdit<()>, bool)> {
    if commit.id() == commit.store().root_commit_id() {
        return Ok((Err("The root commit cannot be edited."), false));
    }
    let mut outdated = false;
    if let Some(targets) = repo
        .resolve_change_id(commit.change_id())
        .await
        .map_err(read_error)?
    {
        let mut visible = targets.visible_with_offsets().map(|(_, id)| id);
        let first = visible.next();
        if let Some(second) = visible.next() {
            outdated = first != Some(commit.id())
                && second != commit.id()
                && !visible.any(|id| id == commit.id());
            return Ok((
                Err("Resolve the divergent versions of this change before editing."),
                outdated,
            ));
        }
        if first == Some(commit.id()) {
            return Ok((Ok(()), false));
        }
        outdated = first.is_some();
    }
    Ok((
        Err("Only the current version of this change can be edited."),
        outdated,
    ))
}

async fn descendant_count(repo: &ReadonlyRepo, id: &CommitId) -> Result<usize> {
    // Count descendant IDs without loading their commit objects just to display the form.
    let root = ResolvedRevsetExpression::commit(id.clone());
    root.descendants()
        .minus(&root)
        .evaluate(repo)
        .map_err(read_error)?
        .stream()
        .try_fold(0, |count, _| std::future::ready(Ok(count + 1)))
        .await
        .map_err(read_error)
}
