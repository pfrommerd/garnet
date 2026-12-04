use crate::{IssueDocument, query::Query};
use futures::{AsyncReadExt as _, StreamExt as _};
use garnet_repo::{
    Result,
    file_edit::FileEdit,
    search::{Event, FileQuery, Scope},
};
use jj_lib::tree::TreeMergeExt as _;
use jj_lib::{
    backend::{FileId, Timestamp, TreeValue},
    commit::Commit,
    object_id::ObjectId as _,
    repo_path::{RepoPath, RepoPathBuf},
    settings::UserSettings,
};
use std::collections::BTreeSet;

pub(crate) async fn read_blob(
    commit: &Commit,
    path: &RepoPath,
    id: &FileId,
) -> Result<IssueDocument> {
    let mut text = String::new();
    commit
        .store()
        .read_file(path, id)
        .await?
        .take(256 * 1024 + 1)
        .read_to_string(&mut text)
        .await?;
    if text.len() > 256 * 1024 {
        return Err("Issue document exceeds 256 KiB".into());
    }
    Ok(IssueDocument::parse(&text))
}
pub async fn document(commit: &Commit, id: &str) -> Result<IssueDocument> {
    find_document(commit, id)
        .await?
        .ok_or_else(|| "Issue not found or conflicted".into())
}
pub async fn find_document(commit: &Commit, id: &str) -> Result<Option<IssueDocument>> {
    let path = RepoPathBuf::from_internal_string(crate::path(id).ok_or("Invalid issue ID")?)?;
    let value = commit.tree().path_value(&path).await?;
    let Some(Some(TreeValue::File { id, .. })) = value.as_resolved() else {
        return Ok(None);
    };
    read_blob(commit, &path, id).await.map(Some)
}
pub async fn ids(commit: &Commit) -> Result<BTreeSet<String>> {
    let path = RepoPath::from_internal_string(".issues")?;
    let mut ids = BTreeSet::new();
    if let Some(dir) = commit
        .tree()
        .trees()
        .await?
        .sub_tree_recursive(path)
        .await?
    {
        for tree in dir.iter() {
            for entry in tree.entries_non_recursive() {
                if let Some(id) = entry.name().as_internal_str().strip_suffix(".md")
                    && crate::path(id).is_some()
                    && matches!(
                        dir.value(entry.name()).as_resolved(),
                        Some(Some(TreeValue::File { .. }))
                    )
                {
                    ids.insert(id.to_owned());
                }
            }
        }
    }
    Ok(ids)
}
pub async fn resolve_id(commit: &Commit, prefix: &str) -> Result<String> {
    if prefix.is_empty() {
        return Err("Enter an issue ID".into());
    }
    if crate::path(prefix).is_some() {
        return Ok(prefix.into());
    }
    let mut matches = ids(commit)
        .await?
        .into_iter()
        .filter(|id| id.starts_with(prefix));
    let id = matches.next().ok_or("No issue matches that ID")?;
    if matches.next().is_some() {
        return Err("Ambiguous issue ID; use a longer prefix".into());
    }
    Ok(id)
}
pub async fn matching_ids(
    engine: &dyn garnet_repo::Workspace,
    revision: &str,
    query: &Query,
) -> Result<BTreeSet<String>> {
    let mut stream = engine.search_files(query.files(
        FileQuery {
            scope: Scope::Commit(revision.into()),
            ..Default::default()
        },
        true,
    ));
    let mut ids = BTreeSet::new();
    while let Some(event) = stream.next().await {
        if let Event::Hit(hit) = event?
            && let Some(id) = crate::id_from_path(&hit.path)
        {
            ids.insert(id.into());
        }
    }
    Ok(ids)
}
pub enum Action {
    Create {
        title: String,
        body: String,
        tags: String,
    },
    Edit {
        title: String,
        body: String,
        tags: String,
    },
    Comment(String),
    EditComment(usize, String),
    SetClosed(bool),
    Delete,
}
pub struct Prepared {
    pub id: String,
    pub edit: FileEdit,
}
pub async fn prepare(
    commit: &Commit,
    reference: &str,
    id: &str,
    settings: &UserSettings,
    action: Action,
) -> Result<Prepared> {
    let create = matches!(action, Action::Create { .. });
    let delete = matches!(action, Action::Delete);
    let id = if create { crate::new_id() } else { id.into() };
    let path = crate::path(&id).ok_or("Invalid issue ID")?;
    let mut doc = if create {
        IssueDocument::default()
    } else {
        document(commit, &id).await?
    };
    let author =
        format!("{} <{}>", settings.user_name(), settings.user_email()).replace(['\r', '\n'], " ");
    let now = Timestamp::now()
        .to_zoned()?
        .strftime("%Y-%m-%d %H:%M %:z")
        .to_string();
    match action {
        Action::Create { title, body, tags } | Action::Edit { title, body, tags } => {
            doc.edit(&title, &body, &tags)?;
            if create {
                doc.author = author;
                doc.created = now;
            }
        }
        Action::SetClosed(closed) => doc.closed = closed,
        Action::Comment(body) => doc.comment(author, now, body)?,
        Action::EditComment(index, body) => doc.edit_comment(index, body)?,
        Action::Delete => {}
    }
    Ok(Prepared {
        id,
        edit: FileEdit {
            path,
            create,
            delete,
            content: doc.serialize(),
            reference: reference.into(),
            base: commit.id().hex(),
        },
    })
}
