//! Object ids and the objects they name, in each store's own id types.
use std::collections::BTreeMap;
use std::fmt::Debug;
use std::hash::Hash;

use jj_lib::backend::{self, CopyId, MillisSinceEpoch, SecureSig, Signature, Timestamp};
use jj_lib::merge::Merge;
use jj_lib::op_store::{self, OperationMetadata};
use jj_lib::repo_path::RepoPathComponentBuf;
use serde::{Deserialize, Serialize};

use crate::jj::JjId;
use crate::{Backend, OperationStore};

fn ids<A, B>(ids: Vec<A>, f: impl FnMut(A) -> B) -> Vec<B> {
    ids.into_iter().map(f).collect()
}

/// A commit of backend `B`.
pub type Commit<B> =
    CommitData<<B as Backend>::CommitId, <B as Backend>::ChangeId, <B as Backend>::TreeId>;
/// A directory of backend `B`.
pub type Tree<B> = TreeData<
    <B as Backend>::FileId,
    <B as Backend>::SymlinkId,
    <B as Backend>::TreeId,
    <B as Backend>::CommitId,
>;
/// An operation of store `P`.
pub type Operation<P> =
    OperationData<<P as OperationStore>::OperationId, <P as OperationStore>::ViewId>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitData<C, G, T> {
    pub parents: Vec<C>,
    /// What this commit replaced, when the writer still records it here
    /// rather than in the operation.
    pub predecessors: Vec<C>,
    pub root_tree: Merge<T>,
    /// Empty when resolved, otherwise one label per term of `root_tree`.
    pub conflict_labels: Merge<String>,
    pub change_id: G,
    pub description: String,
    pub author: Signature,
    pub committer: Signature,
    pub secure_sig: Option<SecureSig>,
}

impl<C, G, T> CommitData<C, G, T>
where
    C: JjId<backend::CommitId>,
    G: JjId<backend::ChangeId>,
    T: JjId<backend::TreeId>,
{
    pub fn from_jj(commit: backend::Commit) -> Self {
        Self {
            parents: ids(commit.parents, C::from_jj),
            predecessors: ids(commit.predecessors, C::from_jj),
            root_tree: commit.root_tree.into_map(T::from_jj),
            conflict_labels: commit.conflict_labels,
            change_id: G::from_jj(commit.change_id),
            description: commit.description,
            author: commit.author,
            committer: commit.committer,
            secure_sig: commit.secure_sig,
        }
    }
    pub fn into_jj(self) -> backend::Commit {
        backend::Commit {
            parents: ids(self.parents, C::into_jj),
            predecessors: ids(self.predecessors, C::into_jj),
            root_tree: self.root_tree.into_map(T::into_jj),
            conflict_labels: self.conflict_labels,
            change_id: self.change_id.into_jj(),
            description: self.description,
            author: self.author,
            committer: self.committer,
            secure_sig: self.secure_sig,
        }
    }
}

/// What a directory holds under one name.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum TreeValue<F, S, T, C> {
    File {
        id: F,
        executable: bool,
    },
    Symlink(S),
    Tree(T),
    /// Another repository's commit, pinned at this path.
    Submodule(C),
}

impl<F, S, T, C> TreeValue<F, S, T, C>
where
    F: JjId<backend::FileId>,
    S: JjId<backend::SymlinkId>,
    T: JjId<backend::TreeId>,
    C: JjId<backend::CommitId>,
{
    pub fn from_jj(value: backend::TreeValue) -> Self {
        match value {
            backend::TreeValue::File { id, executable, .. } => Self::File {
                id: F::from_jj(id),
                executable,
            },
            backend::TreeValue::Symlink(id) => Self::Symlink(S::from_jj(id)),
            backend::TreeValue::Tree(id) => Self::Tree(T::from_jj(id)),
            backend::TreeValue::GitSubmodule(id) => Self::Submodule(C::from_jj(id)),
        }
    }
    pub fn into_jj(self) -> backend::TreeValue {
        match self {
            Self::File { id, executable } => backend::TreeValue::File {
                id: id.into_jj(),
                executable,
                copy_id: CopyId::placeholder(),
            },
            Self::Symlink(id) => backend::TreeValue::Symlink(id.into_jj()),
            Self::Tree(id) => backend::TreeValue::Tree(id.into_jj()),
            Self::Submodule(id) => backend::TreeValue::GitSubmodule(id.into_jj()),
        }
    }
}

/// The entries of one directory, in name order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeData<F, S, T, C> {
    pub entries: Vec<(RepoPathComponentBuf, TreeValue<F, S, T, C>)>,
}

impl<F, S, T, C> Default for TreeData<F, S, T, C> {
    fn default() -> Self {
        Self { entries: vec![] }
    }
}

impl<F, S, T, C> TreeData<F, S, T, C>
where
    F: JjId<backend::FileId>,
    S: JjId<backend::SymlinkId>,
    T: JjId<backend::TreeId>,
    C: JjId<backend::CommitId>,
{
    /// jj does not give up a tree's entries, so they are copied.
    pub fn from_jj(tree: &backend::Tree) -> Self {
        Self::from_jj_entries(
            tree.entries()
                .map(|entry| (entry.name().to_owned(), entry.value().clone())),
        )
    }
    /// `entries` in name order.
    pub fn from_jj_entries(
        entries: impl IntoIterator<Item = (RepoPathComponentBuf, backend::TreeValue)>,
    ) -> Self {
        Self {
            entries: (entries.into_iter())
                .map(|(name, value)| (name, TreeValue::from_jj(value)))
                .collect(),
        }
    }
    pub fn into_jj(self) -> backend::Tree {
        backend::Tree::from_sorted_entries(
            (self.entries.into_iter())
                .map(|(name, value)| (name, value.into_jj()))
                .collect(),
        )
    }
}

/// One step of the operation log. The commits it names are jj's: the
/// operation store is independent of any backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperationData<O, V> {
    pub view_id: V,
    pub parents: Vec<O>,
    pub metadata: OperationMetadata,
    /// What each commit written by this operation replaced, if recorded.
    pub commit_predecessors: Option<BTreeMap<backend::CommitId, Vec<backend::CommitId>>>,
}

impl<O: JjId<op_store::OperationId>, V: JjId<op_store::ViewId>> OperationData<O, V> {
    pub fn from_jj(operation: op_store::Operation) -> Self {
        Self {
            view_id: V::from_jj(operation.view_id),
            parents: ids(operation.parents, O::from_jj),
            metadata: operation.metadata,
            commit_predecessors: operation.commit_predecessors,
        }
    }
    pub fn into_jj(self) -> op_store::Operation {
        op_store::Operation {
            view_id: self.view_id.into_jj(),
            parents: ids(self.parents, O::into_jj),
            metadata: self.metadata,
            commit_predecessors: self.commit_predecessors,
        }
    }
}

/// Authorship recorded beside a commit rather than inside it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Person {
    pub name: Vec<u8>,
    pub email: Vec<u8>,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    pub name: Vec<u8>,
    pub email: Vec<u8>,
    pub millis: i64,
    pub tz_minutes: i32,
}
impl From<&Signature> for Identity {
    fn from(s: &Signature) -> Self {
        Self {
            name: s.name.as_bytes().into(),
            email: s.email.as_bytes().into(),
            millis: s.timestamp.timestamp.0,
            tz_minutes: s.timestamp.tz_offset,
        }
    }
}
impl Identity {
    pub fn person(&self) -> Person {
        Person {
            name: self.name.clone(),
            email: self.email.clone(),
        }
    }
    pub fn to_jj(&self) -> Signature {
        Signature {
            name: String::from_utf8_lossy(&self.name).into_owned(),
            email: String::from_utf8_lossy(&self.email).into_owned(),
            timestamp: Timestamp {
                timestamp: MillisSinceEpoch(self.millis),
                tz_offset: self.tz_minutes,
            },
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Metadata {
    pub author: Identity,
    pub additional_authors: Vec<Person>,
    pub message: Vec<u8>,
}
impl Metadata {
    /// Add `person` to the authors unless already credited.
    pub fn credit(&mut self, person: Person) {
        if person != self.author.person() && !self.additional_authors.contains(&person) {
            self.additional_authors.push(person)
        }
    }
}
impl From<&backend::Commit> for Metadata {
    fn from(c: &backend::Commit) -> Self {
        Self {
            message: c.description.as_bytes().into(),
            author: (&c.author).into(),
            additional_authors: vec![],
        }
    }
}
