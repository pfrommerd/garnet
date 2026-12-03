//! Attribute each rendered section to the commits that introduced and last edited it.
//! At a merge prefer a parent containing the unchanged section over the first parent.
use super::{Commit, Content, RepoPath, Result, bad_request, parse_path, repository};
use garnet_issues::IssueDocument;
use jj_lib::backend::{CommitId, FileId, Signature, TreeValue};
use std::{collections::HashMap, sync::Arc};

#[derive(Default)]
pub(super) struct Attribution {
    pub added: String,
    pub edited: Option<String>,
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
    path: &'a RepoPath,
    documents: HashMap<FileId, Arc<IssueDocument>>,
    parents: HashMap<CommitId, Vec<(Commit, Arc<IssueDocument>)>>,
}
impl History<'_> {
    async fn parents(&mut self, commit: &Commit) -> Result<&[(Commit, Arc<IssueDocument>)]> {
        if !self.parents.contains_key(commit.id()) {
            let mut result = vec![];
            for parent in commit
                .parents()
                .await
                .map_err(|e| bad_request(e.to_string()))?
            {
                let value = parent
                    .tree()
                    .path_value(self.path)
                    .await
                    .map_err(|e| bad_request(e.to_string()))?;
                if let Some(Some(TreeValue::File { id, .. })) = value.as_resolved() {
                    if !self.documents.contains_key(id) {
                        let Content::Text(text) = repository::content(&parent, self.path).await?
                        else {
                            continue;
                        };
                        self.documents
                            .insert(id.clone(), Arc::new(IssueDocument::parse(&text)));
                    }
                    result.push((parent, self.documents[id].clone()));
                }
            }
            self.parents.insert(commit.id().clone(), result);
        }
        Ok(&self.parents[commit.id()])
    }
}
pub(super) async fn attribution(
    commit: &Commit,
    id: &str,
    doc: Arc<IssueDocument>,
) -> Result<Vec<Attribution>> {
    let path = parse_path(garnet_issues::path(id).ok_or_else(|| bad_request("Invalid issue ID"))?)?;
    let mut history = History {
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
        let mut result = Attribution::default();
        loop {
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
                if !unchanged && result.edited.is_none() {
                    result.edited = Some(identity(at.committer(), claimed));
                }
                at = parent;
                current = prior;
                index = i;
            } else {
                result.added = identity(at.committer(), claimed);
                break;
            }
        }
        results.push(result);
    }
    Ok(results)
}
impl Attribution {
    pub(super) fn label(&self) -> String {
        let mut text = String::new();
        if !self.added.is_empty() {
            text.push_str(&format!(" · committed by {}", self.added));
        }
        if let Some(editor) = &self.edited {
            text.push_str(" (edited)");
            if !editor.is_empty() {
                text.push_str(&format!(" · edited by {editor}"));
            }
        }
        text
    }
}
