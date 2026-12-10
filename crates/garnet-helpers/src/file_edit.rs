//! Amend the selected change with a single file edit.
use futures::{TryStreamExt as _, future::LocalBoxFuture};
use garnet_core::Result;
use jj_lib::{
    backend::{CommitId, CopyId, FileId, TreeValue},
    merged_tree_builder::MergedTreeBuilder,
    object_id::ObjectId as _,
    ref_name::WorkspaceName,
    repo::{ReadonlyRepo, Repo as _, RepoLoader},
    repo_path::RepoPathBuf,
    revset::ResolvedRevsetExpression,
};
use serde::{Deserialize, Serialize};

use crate::working_copy_commit;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum RelatedPath {
    RequireFile(String),
    RemoveDirectory(String),
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct FileEdit {
    pub path: String,
    pub create: bool,
    /// Commit whose file content was shown in the editor.
    pub base: String,
    pub content: String,
    pub reference: String,
    pub delete: bool,
    #[serde(default)]
    pub rename: Option<Rename>,
    #[serde(default)]
    pub related: Option<RelatedPath>,
    /// If supplied, do not publish an edit that rebases a different number of commits.
    #[serde(default)]
    pub expected_descendants: Option<usize>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Rename {
    /// Move the original tree value, including binary files and directories.
    Move(String),
    /// Save the edited text file under a new basename in the same change.
    Edit(String),
}
#[derive(Debug, Serialize, Deserialize)]
pub struct Saved {
    pub path: String,
    pub commit: String,
    pub checkout: Option<String>,
    pub operation: String,
}
impl FileEdit {
    /// Apply to the workspace `loader` reads, publishing one operation. New
    /// file content is stored through jj's object store.
    pub async fn apply(self, loader: &RepoLoader) -> Result<Saved> {
        save(loader, self, None).await
    }

    /// [`Self::apply`], storing new file content through `backend`, which
    /// may reuse the storage of the version it replaces.
    pub async fn apply_through<B: garnet_core::JjBackend>(
        self,
        loader: &RepoLoader,
        backend: &B,
    ) -> Result<Saved> {
        let write = |path: RepoPathBuf, like: Option<FileId>, content: Vec<u8>| {
            let stored: LocalBoxFuture<'_, Result<FileId>> = Box::pin(async move {
                use futures::AsyncWriteExt as _;
                use garnet_core::{FileWriter as _, JjId};
                let like = like.map(JjId::from_jj);
                let size = Some(content.len() as u64);
                let mut file = backend.write_file(&path, like.as_ref(), size).await?;
                file.write_all(&content).await?;
                Ok(file.finish().await?.into_jj())
            });
            stored
        };
        save(loader, self, Some(&write)).await
    }
}

pub const REBASE_COUNT_CHANGED: &str =
    "The number of commits to rebase changed. Review the new count before saving.";

pub async fn descendant_count(repo: &ReadonlyRepo, id: &CommitId) -> Result<usize> {
    let target = ResolvedRevsetExpression::commit(id.clone());
    Ok(target
        .descendants()
        .minus(&target)
        .evaluate(repo)?
        .stream()
        .try_fold(0, |count, _| std::future::ready(Ok(count + 1)))
        .await?)
}

pub async fn file_edit_rebase_count(
    repo: &ReadonlyRepo,
    base: &str,
    reference: &str,
) -> Result<usize> {
    let (current, _) = edit_target(repo, base, reference).await?;
    descendant_count(repo, current.id()).await
}

async fn edit_target(
    repo: &ReadonlyRepo,
    base: &str,
    reference: &str,
) -> Result<(jj_lib::commit::Commit, jj_lib::commit::Commit)> {
    let store = repo.store();
    let base_id = CommitId::try_from_hex(base)
        .filter(|i| i.as_bytes().len() == store.commit_id_length())
        .ok_or("invalid base commit")?;
    let working = matches!(reference, "" | "@");
    let bookmark = reference.strip_prefix("local:");
    let current_id = if working {
        working_copy_commit(repo.view().store_view())?
    } else if let Some(name) = bookmark {
        let id = repo
            .view()
            .get_local_bookmark(jj_lib::ref_name::RefName::new(name))
            .as_normal()
            .ok_or("bookmark missing or conflicted")?;
        if id != &base_id {
            return Err("bookmark moved; reload before saving".into());
        }
        id
    } else {
        &base_id
    };
    let current = store.get_commit_async(current_id).await?;
    if current.id() == store.root_commit_id() {
        return Err("cannot amend the root commit".into());
    }
    let base = store.get_commit_async(&base_id).await?;
    if current.change_id() != base.change_id() {
        return Err("selected change moved; reload before saving".into());
    }
    if !working
        && bookmark.is_none()
        && !repo
            .resolve_change_id(current.change_id())
            .await?
            .is_some_and(|targets| {
                targets
                    .visible_with_offsets()
                    .any(|(_, id)| id == current.id())
            })
    {
        return Err("selected revision is no longer visible; reload before saving".into());
    }
    Ok((current, base))
}

/// Stores a file's new content at a path, given the version it replaces.
type Write<'a> =
    dyn Fn(RepoPathBuf, Option<FileId>, Vec<u8>) -> LocalBoxFuture<'a, Result<FileId>> + 'a;

async fn save(loader: &RepoLoader, edit: FileEdit, writer: Option<&Write<'_>>) -> Result<Saved> {
    if edit.content.len() > 256 * 1024
        || (edit.delete && edit.create)
        || (edit.rename.is_some() && (edit.create || edit.delete))
    {
        return Err("invalid file edit".into());
    }
    let name = WorkspaceName::DEFAULT;
    let heads = loader.op_heads_store();
    let (_lock, repo) = if edit.expected_descendants.is_some() {
        // A confirmed edit must use the same head for validation and publication.
        let lock = heads.lock().await?;
        let ids = heads.get_op_heads().await?;
        let [head] = ids.as_slice() else {
            return Err(REBASE_COUNT_CHANGED.into());
        };
        let op = loader.load_operation(head).await?;
        (Some(lock), loader.load_at(&op).await?)
    } else {
        // Existing callers reconcile divergent heads on load, as jj normally does.
        (None, loader.load_at_head(Some(name)).await?)
    };
    let store = repo.store();
    let creating = edit.create;
    let mut path = RepoPathBuf::from_internal_string(&edit.path)?;
    let (current, base) = edit_target(&repo, &edit.base, &edit.reference).await?;
    if let Some(expected) = edit.expected_descendants
        && descendant_count(&repo, current.id()).await? != expected
    {
        return Err(REBASE_COUNT_CHANGED.into());
    }
    let shown = base.tree().path_value(&path).await?;
    let old = current.tree().path_value(&path).await?;
    let valid_source = if creating {
        old.is_absent()
    } else if edit.delete || matches!(edit.rename, Some(Rename::Move(_))) {
        matches!(old.as_resolved(), Some(Some(_)))
    } else {
        matches!(old.as_resolved(), Some(Some(TreeValue::File { .. })))
    };
    if old != shown || !valid_source {
        return Err("file changed since this editor was opened; reload before saving".into());
    }
    let folder = path.parent().ok_or("cannot edit repository root")?;
    let mut parent = Some(folder);
    while let Some(dir) = parent.filter(|dir| !dir.is_root()) {
        let v = current.tree().path_value(dir).await?;
        if creating && v.is_absent() && !base.tree().path_value(dir).await?.is_absent() {
            return Err("parent directory was removed; reload before saving".into());
        }
        if !matches!(v.as_resolved(), Some(None | Some(TreeValue::Tree(_)))) {
            return Err("parent is not a resolved directory".into());
        }
        parent = if creating { dir.parent() } else { None };
    }
    let destination = if let Some(Rename::Move(name) | Rename::Edit(name)) = &edit.rename {
        let component = jj_lib::repo_path::RepoPathComponent::new(name)?;
        if matches!(name.as_str(), "." | "..") || name.contains(['\\', '\0']) {
            return Err("invalid filename".into());
        }
        let target = folder.join(component);
        if !base.tree().path_value(&target).await?.is_absent()
            || !current.tree().path_value(&target).await?.is_absent()
        {
            return Err("destination already exists".into());
        }
        Some(target)
    } else {
        None
    };
    let value = if edit.delete {
        None
    } else if matches!(edit.rename, Some(Rename::Move(_))) {
        old.as_resolved().unwrap().clone()
    } else {
        Some(TreeValue::File {
            id: if let Some(write) = writer {
                let like = match old.as_resolved() {
                    Some(Some(TreeValue::File { id, .. })) => Some(id.clone()),
                    _ => None,
                };
                let target = destination.as_ref().unwrap_or(&path).clone();
                write(target, like, edit.content.clone().into_bytes()).await?
            } else {
                store
                    .write_file(
                        destination.as_ref().unwrap_or(&path),
                        &mut edit.content.as_bytes(),
                    )
                    .await?
            },
            executable: matches!(
                old.as_resolved(),
                Some(Some(TreeValue::File {
                    executable: true,
                    ..
                }))
            ),
            copy_id: match old.as_resolved() {
                Some(Some(TreeValue::File { copy_id, .. })) => copy_id.clone(),
                _ => CopyId::placeholder(),
            },
        })
    };
    let mut tree = MergedTreeBuilder::new(current.tree());
    match edit.related {
        Some(RelatedPath::RequireFile(required)) => {
            let required = RepoPathBuf::from_internal_string(required)?;
            if !matches!(
                current.tree().path_value(&required).await?.as_resolved(),
                Some(Some(TreeValue::File { .. }))
            ) {
                return Err("related file missing or conflicted; reload before saving".into());
            }
        }
        Some(RelatedPath::RemoveDirectory(dir)) => {
            let dir = RepoPathBuf::from_internal_string(dir)?;
            let containing = !folder.is_root() && &*dir == folder;
            if !edit.delete || (!containing && (dir.parent() != Some(folder) || dir == path)) {
                return Err("invalid related directory".into());
            }
            let existing = current.tree().path_value(&dir).await?;
            if existing != base.tree().path_value(&dir).await?
                || !matches!(
                    existing.as_resolved(),
                    Some(None | Some(TreeValue::Tree(_)))
                )
            {
                return Err("related directory changed; reload before saving".into());
            }
            if containing {
                // Delete the directory instead of also writing an override for its child.
                path = dir;
            } else if !existing.is_absent() {
                tree.set_or_remove(dir, None);
            }
        }
        None => {}
    }
    if let Some(target) = &destination {
        tree.set_or_remove(path, None);
        tree.set_or_remove(target.clone(), value);
    } else {
        tree.set_or_remove(path, value);
    }
    let mut tx = repo.start_transaction();
    tx.set_workspace_name(name);
    let message = format!(
        "{} {}",
        if destination.is_some() {
            "Rename"
        } else if edit.delete {
            "Delete"
        } else if creating {
            "Create"
        } else {
            "Edit"
        },
        edit.path
    );
    let amended = tx
        .repo_mut()
        .rewrite_commit(&current)
        .set_author(current.author().clone())
        .set_tree(tree.write_tree().await?)
        .write()
        .await?;
    let rebased = tx.repo_mut().rebase_descendants().await?;
    if edit
        .expected_descendants
        .is_some_and(|expected| rebased != expected)
    {
        return Err(REBASE_COUNT_CHANGED.into());
    }
    let checkout = tx
        .repo()
        .view()
        .get_wc_commit_id(name)
        .filter(|id| Some(*id) != repo.view().get_wc_commit_id(name))
        .map(|id| id.hex());
    // Replace exactly the head this edit was built on.
    let updated = tx.write(message).await?.leave_unpublished();
    if edit.expected_descendants.is_some() && heads.get_op_heads().await? != [repo.op_id().clone()]
    {
        return Err(REBASE_COUNT_CHANGED.into());
    }
    heads
        .update_op_heads(updated.operation().parent_ids(), updated.op_id())
        .await?;
    Ok(Saved {
        path: destination.map_or(edit.path, |p| p.as_internal_file_string().to_owned()),
        commit: amended.id().hex(),
        checkout,
        operation: updated.op_id().hex(),
    })
}
