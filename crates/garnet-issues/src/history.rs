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
    versions: HashMap<CommitId, Vec<Commit>>,
    path: &'a RepoPath,
    documents: HashMap<FileId, Arc<IssueDocument>>,
    parents: HashMap<CommitId, Vec<(Commit, Arc<IssueDocument>)>>,
}
impl History<'_> {
    async fn parents(&mut self, commit: &Commit) -> Result<&[(Commit, Arc<IssueDocument>)]> {
        if !self.parents.contains_key(commit.id()) {
            let mut result = vec![];
            // Attribute edits within a change before crossing into its parent changes.
            if !self.versions.contains_key(commit.id()) {
                let mut entries = jj_lib::evolution::walk_predecessors(
                    self.repo,
                    std::slice::from_ref(commit.id()),
                )
                .boxed_local();
                while let Some(entry) = entries.try_next().await? {
                    let prior = entry
                        .predecessors()
                        .await?
                        .into_iter()
                        .filter(|c| c.change_id() == entry.commit.change_id())
                        .collect();
                    self.versions.insert(entry.commit.id().clone(), prior);
                }
            }
            let parents = match self.versions.get(commit.id()) {
                Some(prior) if !prior.is_empty() => prior.clone(),
                _ => commit.parents().await?,
            };
            for parent in parents {
                let value = parent.tree().path_value(self.path).await?;
                if let Some(Some(TreeValue::File { id, .. })) = value.as_resolved() {
                    if !self.documents.contains_key(id) {
                        self.documents.insert(
                            id.clone(),
                            Arc::new(crate::read_blob(&parent, self.path, id).await?),
                        );
                    }
                    result.push((parent, self.documents[id].clone()));
                }
            }
            self.parents.insert(commit.id().clone(), result);
        }
        Ok(&self.parents[commit.id()])
    }
}
pub async fn attribution(
    repo: &ReadonlyRepo,
    commit: &Commit,
    id: &str,
    doc: Arc<IssueDocument>,
) -> Result<Vec<Attribution>> {
    let path = RepoPathBuf::from_internal_string(crate::path(id).ok_or("Invalid issue ID")?)?;
    let mut history = History {
        repo,
        versions: HashMap::new(),
        path: &path,
        documents: HashMap::new(),
        parents: HashMap::new(),
    };
    let mut results = vec![];
    for section in std::iter::once(None).chain((0..doc.comments.len()).map(Some)) {
        let claimed = section.map_or(doc.author.as_str(), |i| doc.comments[i].0.as_str());
        let mut at = commit.clone();
        let mut current = doc.clone();
        let mut index = section;
        let mut edits = Vec::new();
        let introduced = loop {
            let mut predecessor = None;
            for (parent, prior) in history.parents(&at).await? {
                let (unchanged, old_index) = if let Some(i) = index {
                    let Some(j) = current.prior_comment(i, prior) else {
                        continue;
                    };
                    (current.comments[i] == prior.comments[j], Some(j))
                } else {
                    (
                        current.description == prior.description
                            && current.title == prior.title
                            && current.author == prior.author,
                        None,
                    )
                };
                if unchanged || predecessor.is_none() {
                    predecessor = Some((parent.clone(), prior.clone(), old_index, unchanged));
                }
                if unchanged {
                    break;
                }
            }
            if let Some((parent, prior, i, unchanged)) = predecessor {
                if !unchanged {
                    edits.push(RevisionAuthor::new(&at));
                }
                at = parent;
                current = prior;
                index = i;
            } else {
                break RevisionAuthor::new(&at);
            }
        };
        edits.reverse();
        results.push(Attribution {
            claimed_author: claimed.into(),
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
