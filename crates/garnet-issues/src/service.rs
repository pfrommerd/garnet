use crate::{IssueDocument, query::Query};
use futures::{AsyncReadExt as _, StreamExt as _};
use garnet_core::data_index::{DataIndexStore, Event, SearchHit, SearchQuery};
use garnet_core::{Id, Result, Revset};
use garnet_helpers::FileEdit;
use jj_lib::tree::TreeMergeExt as _;
use jj_lib::{
    backend::{FileId, Timestamp, TreeValue},
    commit::Commit,
    object_id::ObjectId as _,
    repo_path::{RepoPath, RepoPathBuf, RepoPathComponent},
    settings::UserSettings,
};
use std::collections::BTreeSet;

pub(crate) async fn read_blob(commit: &Commit, path: &RepoPath, id: &FileId) -> Result<String> {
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
    Ok(text)
}
pub async fn document(commit: &Commit, id: &str) -> Result<IssueDocument> {
    find_document(commit, id)
        .await?
        .ok_or_else(|| "Issue not found or conflicted".into())
}
pub async fn issue_description(commit: &Commit, id: &str) -> Result<Option<IssueDocument>> {
    let path = RepoPathBuf::from_internal_string(crate::path(id).ok_or("Invalid issue ID")?)?;
    let value = commit.tree().path_value(&path).await?;
    let Some(Some(TreeValue::File { id: blob, .. })) = value.as_resolved() else {
        return Ok(None);
    };
    Ok(Some(IssueDocument::parse(
        &read_blob(commit, &path, blob).await?,
    )))
}

pub async fn find_document(commit: &Commit, id: &str) -> Result<Option<IssueDocument>> {
    let Some(mut doc) = issue_description(commit, id).await? else {
        return Ok(None);
    };
    let folder = RepoPathBuf::from_internal_string(format!(".issues/{id}"))?;
    if let Some(dir) = commit
        .tree()
        .trees()
        .await?
        .sub_tree_recursive(&folder)
        .await?
    {
        let names: BTreeSet<_> = dir
            .iter()
            .flat_map(|t| t.entries_non_recursive().map(|e| e.name().to_owned()))
            .collect();
        for name in names {
            let Some(comment) = name
                .as_internal_str()
                .strip_suffix(".md")
                .filter(|s| s.parse::<crate::CommentId>().is_ok())
            else {
                continue;
            };
            let value = dir.value(&name);
            let Some(Some(TreeValue::File { id: blob, .. })) = value.as_resolved() else {
                return Err("Comment missing or conflicted".into());
            };
            let text = read_blob(commit, &folder.join(&name), blob).await?;
            doc.comments
                .push(crate::Comment::parse(comment.into(), &text));
        }
    }
    Ok(Some(doc))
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
        let names: BTreeSet<_> = dir
            .iter()
            .flat_map(|t| t.entries_non_recursive().map(|e| e.name()))
            .collect();
        let info = RepoPathComponent::new(crate::INFO_FILE)?;
        for name in names {
            let id = name.as_internal_str();
            if id.parse::<crate::IssueId>().is_ok()
                && let Some(issue) = dir.sub_tree(name).await?
                && matches!(
                    issue.value(info).as_resolved(),
                    Some(Some(TreeValue::File { .. }))
                )
            {
                ids.insert(id.to_owned());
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
/// The issues of `revision` that `query` matches, found through the data
/// index of the repository `workspace` belongs to.
pub async fn matching_ids<W, O: Id, C: Id, G: Id>(
    index: &(impl DataIndexStore<W, O, C, G> + ?Sized),
    workspace: W,
    revision: C,
    query: &Query,
) -> Result<BTreeSet<String>> {
    let files = SearchQuery {
        revisions: Revset::Commit(revision),
        search_commits: false,
        ..Default::default()
    };
    let mut stream = index.search(workspace, None, query.search(files, true));
    let mut ids = BTreeSet::new();
    while let Some(event) = stream.next().await {
        if let Event::Hit(SearchHit::File(hit)) = event?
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
    } else if matches!(action, Action::EditComment(..)) {
        document(commit, &id).await?
    } else {
        issue_description(commit, &id)
            .await?
            .ok_or("Issue not found or conflicted")?
    };
    let author =
        format!("{} <{}>", settings.user_name(), settings.user_email()).replace(['\r', '\n'], " ");
    let now = Timestamp::now()
        .to_zoned()?
        .strftime("%Y-%m-%d %H:%M %:z")
        .to_string();
    let mut edit = FileEdit {
        path,
        create,
        delete,
        reference: reference.into(),
        base: commit.id().hex(),
        ..Default::default()
    };
    match action {
        Action::Create { title, body, tags } | Action::Edit { title, body, tags } => {
            doc.edit(&title, &body, &tags)?;
            if create {
                doc.author = author;
                doc.created = now;
            }
        }
        Action::SetClosed(closed) => doc.closed = closed,
        Action::Comment(body) => {
            if body.trim().is_empty() {
                return Err("Enter a comment".into());
            }
            edit.related = Some(garnet_helpers::RelatedPath::RequireFile(edit.path));
            edit.path = format!(".issues/{id}/{}.md", crate::CommentId::new());
            edit.create = true;
            edit.content = format!("---\nauthor: {author}\ncreated: {now}\n---\n\n{body}");
            return Ok(Prepared { id, edit });
        }
        Action::EditComment(index, body) => {
            if body.trim().is_empty() {
                return Err("Enter a comment".into());
            }
            let comment = doc.comments.get_mut(index).ok_or("Unknown comment")?;
            comment.body = body;
            edit.related = Some(garnet_helpers::RelatedPath::RequireFile(edit.path));
            edit.path = format!(".issues/{id}/{}.md", comment.id);
            edit.content = comment.serialize();
            return Ok(Prepared { id, edit });
        }
        Action::Delete => {
            edit.related = Some(garnet_helpers::RelatedPath::RemoveDirectory(format!(
                ".issues/{id}"
            )));
        }
    }
    if !delete {
        edit.content = doc.serialize();
    }
    Ok(Prepared { id, edit })
}
