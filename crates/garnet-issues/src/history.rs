//! Attribute each rendered section to the commits that introduced and last edited it.
//! At a merge prefer a parent containing the unchanged section over the first parent.
use crate::IssueDocument;
use futures::{StreamExt as _, TryStreamExt as _};
use garnet_repo::Result;
use jj_lib::backend::{CommitId, FileId, Signature, TreeValue};
use jj_lib::repo::ReadonlyRepo;
use jj_lib::{
    commit::Commit,
    repo_path::{RepoPath, RepoPathBuf},
};
use std::{collections::HashMap, sync::Arc};

pub struct Attribution {
    pub claimed_author: String,
    pub introduced: RevisionAuthor,
    /// Commits that changed this section, oldest first.
    pub edits: Vec<RevisionAuthor>,
}
#[derive(Clone)]
pub struct RevisionAuthor {
    pub commit: CommitId,
    pub signature: Signature,
}
impl RevisionAuthor {
    fn new(c: &Commit) -> Self {
        Self {
            commit: c.id().clone(),
            signature: c.committer().clone(),
        }
    }
}
fn identity(sig: &Signature, claimed: &str) -> String {
    let display = format!("{} <{}>", sig.name, sig.email);
    if [display.as_str(), sig.email.as_str(), sig.name.as_str()]
        .iter()
        .any(|s| s.eq_ignore_ascii_case(claimed.trim()))
    {
        String::new()
    } else {
        display
    }
}
struct History<'a> {
    repo: &'a ReadonlyRepo,
    parents: HashMap<CommitId, Vec<Commit>>,
    issue_versions: HashMap<FileId, Arc<IssueDocument>>,
}
impl History<'_> {
    async fn parents(&mut self, commit: &Commit) -> Result<Vec<Commit>> {
        // Attribute edits within a change before crossing into its parent changes.
        if !self.parents.contains_key(commit.id()) {
            let mut entries =
                jj_lib::evolution::walk_predecessors(self.repo, std::slice::from_ref(commit.id()))
                    .boxed_local();
            while let Some(entry) = entries.try_next().await? {
                let prior = entry
                    .predecessors()
                    .await?
                    .into_iter()
                    .filter(|c| c.change_id() == entry.commit.change_id())
                    .collect();
                self.parents.insert(entry.commit.id().clone(), prior);
            }
        }
        Ok(match self.parents.get(commit.id()) {
            Some(prior) if !prior.is_empty() => prior.clone(),
            _ => commit.parents().await?,
        })
    }
    async fn issue_version(
        &mut self,
        commit: &Commit,
        path: &RepoPath,
        id: &FileId,
    ) -> Result<Arc<IssueDocument>> {
        if !self.issue_versions.contains_key(id) {
            let text = crate::read_blob(commit, path, id).await?;
            self.issue_versions
                .insert(id.clone(), Arc::new(IssueDocument::parse(&text)));
        }
        Ok(self.issue_versions[id].clone())
    }
}
async fn file_id(commit: &Commit, path: &RepoPath) -> Result<Option<FileId>> {
    let value = commit.tree().path_value(path).await?;
    Ok(match value.as_resolved() {
        Some(Some(TreeValue::File { id, .. })) => Some(id.clone()),
        _ => None,
    })
}
pub async fn attribution(
    repo: &ReadonlyRepo,
    commit: &Commit,
    id: &str,
    doc: Arc<IssueDocument>,
) -> Result<Vec<Attribution>> {
    let mut results = vec![];
    let mut history = History {
        repo,
        parents: HashMap::new(),
        issue_versions: HashMap::new(),
    };
    let issue_path = crate::path(id).ok_or("Invalid issue ID")?;
    for comment in std::iter::once(None).chain(doc.comments.iter().map(Some)) {
        let path = RepoPathBuf::from_internal_string(comment.map_or_else(
            || issue_path.clone(),
            |c| format!(".issues/{id}/{}.md", c.id),
        ))?;
        let mut current = file_id(commit, &path)
            .await?
            .ok_or("Issue file missing or conflicted")?;
        if comment.is_none() {
            history.issue_versions.insert(current.clone(), doc.clone());
        }
        let claimed = comment.map_or(&doc.author, |c| &c.author).clone();
        let mut at = commit.clone();
        let mut edits = Vec::new();
        let introduced = loop {
            let mut predecessor = None;
            for parent in history.parents(&at).await? {
                let Some(prior) = file_id(&parent, &path).await? else {
                    continue;
                };
                let unchanged = if prior == current {
                    true
                } else if comment.is_some() {
                    false
                } else {
                    // Status and tag changes are not edits to the issue description.
                    let before = history.issue_version(&parent, &path, &prior).await?;
                    let after = history.issue_version(&at, &path, &current).await?;
                    before.title == after.title
                        && before.description == after.description
                        && before.author == after.author
                };
                if unchanged || predecessor.is_none() {
                    predecessor = Some((parent, prior, unchanged));
                }
                if unchanged {
                    break;
                }
            }
            if let Some((parent, prior, unchanged)) = predecessor {
                if !unchanged {
                    edits.push(RevisionAuthor::new(&at));
                }
                at = parent;
                current = prior;
            } else {
                break RevisionAuthor::new(&at);
            }
        };
        edits.reverse();
        results.push(Attribution {
            claimed_author: claimed,
            introduced,
            edits,
        });
    }
    Ok(results)
}
impl Attribution {
    pub fn label(&self) -> String {
        let mut text = String::new();
        let added = identity(&self.introduced.signature, &self.claimed_author);
        if !added.is_empty() {
            text.push_str(&format!(" · committed by {}", added));
        }
        if let Some(editor) = self.edits.last() {
            text.push_str(" (edited)");
            let editor = identity(&editor.signature, &self.claimed_author);
            if !editor.is_empty() {
                text.push_str(&format!(" · edited by {editor}"));
            }
        }
        text
    }
}
