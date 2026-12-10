//! Typed repository search: one query over the revisions a revset selects.
use crate::revset::Revset;
use crate::{Id, Result};
use futures::stream::BoxStream;
use serde::{Deserialize, Serialize};

/// What to look for in the revisions `revisions` selects.
///
/// File contents are searched as they stand in each selected revision, not as
/// diffs; a version of a file that many revisions share is reported once, at
/// the newest of them. Commits are matched on their descriptions. Narrow
/// commits by author, date or id in the revset itself.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SearchQuery<C> {
    /// Evaluated where the index lives, against the pinned operation.
    pub revisions: Revset<C>,
    /// Matched case-sensitively against each line of a file and anywhere in a
    /// description. Empty matches every file path and every commit.
    pub text: String,
    /// Read `text` as a regular expression rather than literally.
    pub regex: bool,
    /// Report file hits.
    pub search_files: bool,
    /// Report commits whose description matches.
    pub search_commits: bool,
    /// Which files are searched within the selected revisions.
    pub files: FileFilter,
    /// Give file snippets a line of context on either side.
    pub context: bool,
    /// Hits to skip. Commit hits come first, newest first; file hits follow.
    pub offset: u32,
    /// Batch size, not the length of the stream; zero means the default.
    pub limit: u16,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct FileFilter {
    pub subtree: Option<String>,
    pub exclude_subtree: Option<String>,
    /// Common language name, e.g. "rust", "python", "typescript" or "markdown".
    pub language: Option<String>,
    pub include: Option<String>,
    pub exclude: Option<String>,
}

/// Files and commits throughout the history of the working copy.
impl<C> Default for SearchQuery<C> {
    fn default() -> Self {
        Self {
            revisions: Revset::default(),
            text: String::new(),
            regex: false,
            search_files: true,
            search_commits: true,
            files: FileFilter::default(),
            context: false,
            offset: 0,
            limit: 0,
        }
    }
}

impl<C> SearchQuery<C> {
    pub fn try_map_commit<D, E>(
        self,
        mut f: impl FnMut(C) -> std::result::Result<D, E>,
    ) -> std::result::Result<SearchQuery<D>, E> {
        Ok(SearchQuery {
            revisions: self.revisions.try_map_commit(&mut f)?,
            text: self.text,
            regex: self.regex,
            search_files: self.search_files,
            search_commits: self.search_commits,
            files: self.files,
            context: self.context,
            offset: self.offset,
            limit: self.limit,
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FileHit<C> {
    pub commit: C,
    pub path: String,
    pub line: Option<usize>,
    pub snippet: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CommitHit<C, G> {
    pub commit: C,
    pub change: G,
    pub description: String,
    pub author: String,
    pub timestamp_ms: i64,
}
/// Every location is in an immutable commit.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum SearchHit<C, G> {
    File(FileHit<C>),
    Commit(CommitHit<C, G>),
}

impl<C, G> SearchHit<C, G> {
    pub fn commit(&self) -> &C {
        match self {
            Self::File(hit) => &hit.commit,
            Self::Commit(hit) => &hit.commit,
        }
    }
    pub fn try_map<D, H, E>(
        self,
        commit: impl FnOnce(C) -> std::result::Result<D, E>,
        change: impl FnOnce(G) -> std::result::Result<H, E>,
    ) -> std::result::Result<SearchHit<D, H>, E> {
        Ok(match self {
            Self::File(hit) => SearchHit::File(FileHit {
                commit: commit(hit.commit)?,
                path: hit.path,
                line: hit.line,
                snippet: hit.snippet,
            }),
            Self::Commit(hit) => SearchHit::Commit(CommitHit {
                commit: commit(hit.commit)?,
                change: change(hit.change)?,
                description: hit.description,
                author: hit.author,
                timestamp_ms: hit.timestamp_ms,
            }),
        })
    }
}

/// `operation` is the one the revset was resolved at, for the whole stream.
#[derive(Clone, Debug)]
pub enum Event<T, O> {
    Snapshot {
        operation: O,
    },
    /// Results are pending, not absent: await the next event.
    Indexing {
        operation: O,
    },
    Hit(T),
    Complete {
        operation: O,
    },
}

impl<T, O> Event<T, O> {
    pub fn try_map<U, P, E>(
        self,
        hit: impl FnOnce(T) -> std::result::Result<U, E>,
        operation: impl FnOnce(O) -> std::result::Result<P, E>,
    ) -> std::result::Result<Event<U, P>, E> {
        Ok(match self {
            Self::Snapshot { operation: o } => Event::Snapshot {
                operation: operation(o)?,
            },
            Self::Indexing { operation: o } => Event::Indexing {
                operation: operation(o)?,
            },
            Self::Hit(entry) => Event::Hit(hit(entry)?),
            Self::Complete { operation: o } => Event::Complete {
                operation: operation(o)?,
            },
        })
    }
}

pub type Results<'a, C, G, O> = BoxStream<'a, Result<Event<SearchHit<C, G>, O>>>;

/// Repository search.
///
/// The revset is resolved in `workspace`'s view at `operation`, or at the
/// workspace's head when none is given; a workspace with several heads has no
/// one view, and the caller must choose. Every event of a stream refers to
/// that operation, however the workspace moves meanwhile. Pass it back to
/// search the same view again.
pub trait DataIndexStore<W, O: Id, C: Id, G: Id>: Send + Sync {
    fn search(
        &self,
        workspace: W,
        operation: Option<O>,
        query: SearchQuery<C>,
    ) -> Results<'_, C, G, O>;
}

/// The data index of a repository assembled without one. Every search fails.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoDataIndex;

impl<W, O: Id, C: Id, G: Id> DataIndexStore<W, O, C, G> for NoDataIndex {
    fn search(&self, _: W, _: Option<O>, _: SearchQuery<C>) -> Results<'_, C, G, O> {
        Box::pin(futures::stream::once(std::future::ready(Err(
            "Search is not available for this repository".into(),
        ))))
    }
}
