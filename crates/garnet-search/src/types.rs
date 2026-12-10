//! Repository search contracts. All returned locations refer to immutable commits.
use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::{SearchChangeId, SearchCommitId, SearchOperationId};
pub use garnet_core::data_index::FileFilter;
pub type Revset = garnet_core::Revset<SearchCommitId>;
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
/// A search answered in bounded pages, so that a transport need not hold a
/// request open. [`stream`] turns the pages into events.
#[async_trait]
pub trait Batches: Send + Sync {
    async fn batch(
        &self,
        operation: Option<SearchOperationId>,
        query: SearchQuery,
    ) -> garnet_core::Result<Page>;
}
/// The event stream of a search answered a page at a time. Without
/// `operation`, the revset is resolved where the first page was, and every
/// later page at the same place.
pub fn stream<'a, B: Batches + ?Sized>(
    batches: &'a B,
    mut operation: Option<SearchOperationId>,
    mut q: SearchQuery,
) -> Results<'a> {
    Box::pin(async_stream::try_stream! {
        let mut announced = false;
        let mut waiting = false;
        loop {
            // Every batch after the first is resolved where the first was.
            match batches.batch(operation, q.clone()).await? {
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
