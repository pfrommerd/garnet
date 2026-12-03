//! Commit a single file edit at a selected revision without including unrelated checkout changes.
use crate::Result;
use jj_lib::{
    backend::{CommitId, CopyId, TreeValue},
    merged_tree_builder::MergedTreeBuilder,
    object_id::ObjectId as _,
    ref_name::WorkspaceName,
    repo::{Repo as _, RepoLoader},
    repo_path::RepoPathBuf,
};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct FileEdit {
    pub path: String,
    pub create: bool,
    /// Commit whose file content was shown in the editor.
    pub base: String,
    pub content: String,
    pub reference: String,
    pub delete: bool,
}
#[derive(Debug, Serialize, Deserialize)]
pub struct Saved {
    pub path: String,
    pub commit: String,
    pub checkout: Option<String>,
    pub operation: String,
}
pub async fn save(
    loader: &RepoLoader,
    workspace: crate::WorkspaceId,
    edit: FileEdit,
) -> Result<Saved> {
    let trunk = workspace == crate::WorkspaceId::TRUNK;
    if edit.content.len() > 256 * 1024 || (edit.delete && edit.create) {
        return Err("invalid file edit".into());
    }
    let name = WorkspaceName::DEFAULT;
    let _guard = loader.op_heads_store().lock().await?;
    let heads = loader.op_heads_store().get_op_heads().await?;
    let [head] = heads.as_slice() else {
        return Err("resolve divergent workspace heads before editing".into());
    };
    let repo = loader.load_at(&loader.load_operation(head).await?).await?;
    let store = repo.store();
    let creating = edit.create;
    let path = RepoPathBuf::from_internal_string(&edit.path)?;
    let base_id = CommitId::try_from_hex(&edit.base)
        .filter(|i| i.as_bytes().len() == store.commit_id_length())
        .ok_or("invalid base commit")?;
    let working = !trunk && matches!(edit.reference.as_str(), "" | "@");
    let bookmark = edit
        .reference
        .strip_prefix("local:")
        .or_else(|| (trunk && edit.reference.is_empty()).then_some("main"));
    let current_id = if working {
        workspace.default_commit(repo.view().store_view())?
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
    let shown = store
        .get_commit_async(&base_id)
        .await?
        .tree()
        .path_value(&path)
        .await?;
    let old = current.tree().path_value(&path).await?;
    if old != shown
        || (creating && !old.is_absent())
        || (!creating && !matches!(old.as_resolved(), Some(Some(TreeValue::File { .. }))))
    {
        return Err("file changed since this editor was opened; reload before saving".into());
    }
    let folder = path.parent().ok_or("cannot edit repository root")?;
    let base = if !working {
        current.tree()
    } else {
        current.parent_tree(repo.index()).await?
    };
    for tree in [&base, &current.tree()] {
        if folder.is_root() {
            continue;
        }
        let v = tree.path_value(folder).await?;
        if !matches!(v.as_resolved(), Some(None | Some(TreeValue::Tree(_)))) {
            return Err("parent is not a resolved directory".into());
        }
    }
    let value = if edit.delete {
        None
    } else {
        Some(TreeValue::File {
            id: store
                .write_file(&path, &mut edit.content.as_bytes())
                .await?,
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
    let mut parent = MergedTreeBuilder::new(base);
    parent.set_or_remove(path.clone(), value.clone());
    let mut tx = repo.start_transaction();
    if working {
        tx.set_workspace_name(name);
    }
    let parents = if !working {
        vec![current.id().clone()]
    } else {
        current.parent_ids().to_vec()
    };
    let message = format!(
        "{} {}",
        if edit.delete {
            "Delete"
        } else if creating {
            "Create"
        } else {
            "Edit"
        },
        edit.path
    );
    let generated = tx
        .repo_mut()
        .new_commit(parents, parent.write_tree().await?)
        .set_description(&message)
        .write()
        .await?;
    let checkout = if !working {
        if let Some(name) = bookmark {
            tx.repo_mut().set_local_bookmark_target(
                jj_lib::ref_name::RefName::new(name),
                jj_lib::op_store::RefTarget::normal(generated.id().clone()),
            );
        }
        None
    } else {
        let mut checkout = MergedTreeBuilder::new(current.tree());
        checkout.set_or_remove(path, value);
        let rewritten = tx
            .repo_mut()
            .rewrite_commit(&current)
            .set_parents(vec![generated.id().clone()])
            .set_tree(checkout.write_tree().await?)
            .write()
            .await?;
        tx.repo_mut().rebase_descendants().await?;
        Some(rewritten.id().hex())
    };
    // Publish under the lock already held since reading the head; publish() would acquire it again.
    let repo = tx.write(message).await?.leave_unpublished();
    loader
        .op_heads_store()
        .update_op_heads(repo.operation().parent_ids(), repo.op_id())
        .await?;
    Ok(Saved {
        path: edit.path,
        commit: generated.id().hex(),
        checkout,
        operation: repo.op_id().hex(),
    })
}
