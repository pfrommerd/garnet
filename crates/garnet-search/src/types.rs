//! Repository search contracts. All returned locations refer to immutable commits.
use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::{SearchChangeId, SearchCommitId};
pub type Scope = garnet_core::data_index::Scope<SearchCommitId>;
pub type FileQuery = garnet_core::data_index::FileQuery<SearchCommitId>;
pub type CommitQuery = garnet_core::data_index::CommitQuery<SearchCommitId, SearchChangeId>;
pub type FileHit = garnet_core::data_index::FileHit<SearchCommitId>;
pub type CommitHit = garnet_core::data_index::CommitHit<SearchCommitId, SearchChangeId>;
pub type Event<T> = garnet_core::data_index::Event<T, SearchCommitId>;
pub type Results<'a, T> = garnet_core::data_index::Results<'a, T, SearchCommitId>;
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Page<T> {
    Indexing {
        root: SearchCommitId,
    },
    Ready {
        root: SearchCommitId,
        hits: Vec<T>,
        more: bool,
    },
}
pub trait Search: Send + Sync {
    fn search_files(&self, query: FileQuery) -> Results<'_, FileHit>;
    fn search_commits(&self, query: CommitQuery) -> Results<'_, CommitHit>;
}
/// Bounded transport batches. Consumers use `Search`; the RPC need not hold a connection open.
#[async_trait]
pub trait Batches: Send + Sync {
    async fn file_batch(&self, query: FileQuery) -> garnet_core::Result<Page<FileHit>>;
    async fn commit_batch(&self, query: CommitQuery) -> garnet_core::Result<Page<CommitHit>>;
}
trait Cursor {
    fn pin(&mut self, root: &SearchCommitId);
    fn advance(&mut self, n: u32) -> garnet_core::Result<()>;
}
impl Cursor for FileQuery {
    fn pin(&mut self, root: &SearchCommitId) {
        self.scope = match self.scope {
            Scope::History { .. } => Scope::History { from: Some(*root) },
            _ => Scope::Commit(*root),
        }
    }
    fn advance(&mut self, n: u32) -> garnet_core::Result<()> {
        self.offset = self.offset.checked_add(n).ok_or("search offset overflow")?;
        Ok(())
    }
}
impl Cursor for CommitQuery {
    fn pin(&mut self, root: &SearchCommitId) {
        self.from = Some(*root)
    }
    fn advance(&mut self, n: u32) -> garnet_core::Result<()> {
        self.offset = self.offset.checked_add(n).ok_or("search offset overflow")?;
        Ok(())
    }
}
fn stream<'a, Q: Cursor + Clone + Send + 'a, T: Send + 'a, F, Fut>(
    mut q: Q,
    fetch: F,
) -> Results<'a, T>
where
    F: Fn(Q) -> Fut + Send + 'a,
    Fut: std::future::Future<Output = garnet_core::Result<Page<T>>> + Send + 'a,
{
    Box::pin(async_stream::try_stream! {
        let mut announced = false;
        let mut waiting = false;
        loop {
            match fetch(q.clone()).await? {
                Page::Indexing { root } => {
                    q.pin(&root);
                    if !waiting {
                        waiting = true;
                        announced = true;
                        yield Event::Indexing { root };
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(350)).await;
                }
                Page::Ready { root, hits, more } => {
                    q.pin(&root);
                    waiting = false;
                    if !announced {
                        announced = true;
                        yield Event::Snapshot { root };
                    }
                    q.advance(hits.len() as u32)?;
                    for hit in hits { yield Event::Hit(hit); }
                    if !more {
                        yield Event::Complete { root };
                        break;
                    }
                }
            }
        }
    })
}
impl<B: Batches> Search for B {
    fn search_files(&self, q: FileQuery) -> Results<'_, FileHit> {
        stream(q, |q| self.file_batch(q))
    }
    fn search_commits(&self, q: CommitQuery) -> Results<'_, CommitHit> {
        stream(q, |q| self.commit_batch(q))
    }
}

use garnet_core::WorkspaceId;
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
pub enum Heads {
    Workspace(WorkspaceId),
}

impl From<WorkspaceId> for Heads {
    fn from(id: WorkspaceId) -> Self {
        Self::Workspace(id)
    }
}
impl Heads {
    pub fn id(self) -> WorkspaceId {
        match self {
            Self::Workspace(id) => id,
        }
    }
}
