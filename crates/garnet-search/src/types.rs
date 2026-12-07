//! Repository search contracts. All returned locations refer to immutable commits.
use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::{SearchChangeId, SearchCommitId, SearchOperationId};
pub use garnet_core::data_index::FileFilter;
pub type RevsetQuery = garnet_core::RevsetQuery<SearchCommitId>;
pub type SearchQuery = garnet_core::data_index::SearchQuery<SearchCommitId>;
pub type FileHit = garnet_core::data_index::FileHit<SearchCommitId>;
pub type CommitHit = garnet_core::data_index::CommitHit<SearchCommitId, SearchChangeId>;
pub type SearchHit = garnet_core::data_index::SearchHit<SearchCommitId, SearchChangeId>;
pub type Event = garnet_core::data_index::Event<SearchHit, SearchOperationId>;
pub type Results<'a> =
    garnet_core::data_index::Results<'a, SearchCommitId, SearchChangeId, SearchOperationId>;
/// `operation` is the one the revset was resolved at.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Page {
    Indexing {
        operation: SearchOperationId,
    },
    Ready {
        operation: SearchOperationId,
        hits: Vec<SearchHit>,
        more: bool,
    },
}
/// Search one workspace. Without `operation`, the revset is resolved at the
/// workspace's head when the stream is first polled.
pub trait Search: Send + Sync {
    fn search(&self, operation: Option<SearchOperationId>, query: SearchQuery) -> Results<'_>;
}
/// Bounded transport batches. Consumers use `Search`; the RPC need not hold a connection open.
#[async_trait]
pub trait Batches: Send + Sync {
    async fn batch(
        &self,
        operation: Option<SearchOperationId>,
        query: SearchQuery,
    ) -> garnet_core::Result<Page>;
}
impl<B: Batches> Search for B {
    fn search(&self, mut operation: Option<SearchOperationId>, mut q: SearchQuery) -> Results<'_> {
        Box::pin(async_stream::try_stream! {
            let mut announced = false;
            let mut waiting = false;
            loop {
                // Every batch after the first is resolved where the first was.
                match self.batch(operation, q.clone()).await? {
                    Page::Indexing { operation: at } => {
                        operation = Some(at);
                        if !waiting {
                            waiting = true;
                            announced = true;
                            yield Event::Indexing { operation: at };
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(350)).await;
                    }
                    Page::Ready { operation: at, hits, more } => {
                        operation = Some(at);
                        waiting = false;
                        if !announced {
                            announced = true;
                            yield Event::Snapshot { operation: at };
                        }
                        q.offset = (q.offset.checked_add(hits.len() as u32))
                            .ok_or("search offset overflow")?;
                        for hit in hits { yield Event::Hit(hit); }
                        if !more {
                            yield Event::Complete { operation: at };
                            break;
                        }
                    }
                }
            }
        })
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
