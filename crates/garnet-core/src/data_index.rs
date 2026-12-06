//! Typed repository search contracts and their streamed results.
use crate::{Id, Prefix, Result};
use futures::stream::BoxStream;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Scope<C: Id> {
    /// The working-copy commit recorded for the workspace ID passed to the search.
    Workspace,
    Commit(C),
    /// Ancestors inclusive; None means the workspace's recorded working-copy commit.
    History {
        from: Option<C>,
    },
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FileQuery<C: Id> {
    pub scope: Scope<C>,
    /// Empty for a path-only search. Patterns match individual lines.
    pub pattern: String,
    pub regex: bool,
    pub subtree: Option<String>,
    pub exclude_subtree: Option<String>,
    pub context: bool,
    /// Common language name, e.g. "rust", "python", "typescript" or "markdown".
    pub language: Option<String>,
    pub include: Option<String>,
    pub exclude: Option<String>,
    pub offset: u32,
    pub limit: u16,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CommitQuery<C: Id, G: Id> {
    /// Search the specified commit and all its ancestors, or the workspace's ancestry.
    pub from: Option<C>,
    pub description: String,
    pub commit_prefix: Option<C::Prefix>,
    pub change_prefix: Option<G::Prefix>,
    pub author: String,
    pub since_ms: Option<i64>,
    pub until_ms: Option<i64>,
    pub offset: u32,
    pub limit: u16,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FileHit<C: Id> {
    pub commit: C,
    pub path: String,
    pub line: Option<usize>,
    pub snippet: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CommitHit<C: Id, G: Id> {
    pub commit: C,
    pub change: G,
    pub description: String,
    pub author: String,
    pub timestamp_ms: i64,
}
#[derive(Clone, Debug)]
pub enum Event<T, C: Id> {
    Snapshot { root: C },
    Indexing { root: C },
    Hit(T),
    Complete { root: C },
}

impl<C: Id> Default for Scope<C> {
    fn default() -> Self {
        Self::Workspace
    }
}
impl<C: Id> Default for FileQuery<C> {
    fn default() -> Self {
        Self {
            scope: Scope::Workspace,
            pattern: String::new(),
            regex: false,
            subtree: None,
            exclude_subtree: None,
            context: false,
            language: None,
            include: None,
            exclude: None,
            offset: 0,
            limit: 0,
        }
    }
}
impl<C: Id, G: Id> Default for CommitQuery<C, G> {
    fn default() -> Self {
        Self {
            from: None,
            description: String::new(),
            commit_prefix: None,
            change_prefix: None,
            author: String::new(),
            since_ms: None,
            until_ms: None,
            offset: 0,
            limit: 0,
        }
    }
}
impl<C: Id> FileQuery<C> {
    pub fn map_commit<D: Id>(self, f: impl FnOnce(C) -> D) -> FileQuery<D> {
        self.try_map_commit(|id| Ok::<_, std::convert::Infallible>(f(id)))
            .unwrap()
    }
    pub fn try_map_commit<D: Id, E>(
        self,
        f: impl FnOnce(C) -> std::result::Result<D, E>,
    ) -> std::result::Result<FileQuery<D>, E> {
        let Self {
            scope,
            pattern,
            regex,
            subtree,
            exclude_subtree,
            context,
            language,
            include,
            exclude,
            offset,
            limit,
        } = self;
        let scope = match scope {
            Scope::Workspace => Scope::Workspace,
            Scope::Commit(c) => Scope::Commit(f(c)?),
            Scope::History { from } => Scope::History {
                from: from.map(f).transpose()?,
            },
        };
        Ok(FileQuery {
            scope,
            pattern,
            regex,
            subtree,
            exclude_subtree,
            context,
            language,
            include,
            exclude,
            offset,
            limit,
        })
    }
}
impl<C: Id, G: Id> CommitQuery<C, G> {
    /// Convert identifiers without formatting or reparsing their prefixes.
    pub fn try_map_ids<D: Id, H: Id>(
        self,
        f: impl FnOnce(C) -> Result<D>,
    ) -> Result<CommitQuery<D, H>> {
        let Self {
            from,
            description,
            commit_prefix,
            change_prefix,
            author,
            since_ms,
            until_ms,
            offset,
            limit,
        } = self;
        Ok(CommitQuery {
            from: from.map(f).transpose()?,
            description,
            commit_prefix: commit_prefix
                .map(|p| D::Prefix::from_bytes(p.bytes(), p.digits()))
                .transpose()?,
            change_prefix: change_prefix
                .map(|p| H::Prefix::from_bytes(p.bytes(), p.digits()))
                .transpose()?,
            author,
            since_ms,
            until_ms,
            offset,
            limit,
        })
    }
}

pub type Results<'a, T, C> = BoxStream<'a, Result<Event<T, C>>>;

/// Repository search. Implementations pin the starting commit for the stream.
pub trait DataIndexStore<W, C: Id, G: Id>: Send + Sync {
    fn search_files(&self, workspace: W, query: FileQuery<C>) -> Results<'_, FileHit<C>, C>;
    fn search_commits(
        &self,
        workspace: W,
        query: CommitQuery<C, G>,
    ) -> Results<'_, CommitHit<C, G>, C>;
}

impl<T, C: Id> Event<T, C> {
    pub fn try_map<U, D: Id, E>(
        self,
        hit: impl FnOnce(T) -> std::result::Result<U, E>,
        root: impl FnOnce(C) -> std::result::Result<D, E>,
    ) -> std::result::Result<Event<U, D>, E> {
        Ok(match self {
            Self::Snapshot { root: c } => Event::Snapshot { root: root(c)? },
            Self::Indexing { root: c } => Event::Indexing { root: root(c)? },
            Self::Hit(entry) => Event::Hit(hit(entry)?),
            Self::Complete { root: c } => Event::Complete { root: root(c)? },
        })
    }
}
