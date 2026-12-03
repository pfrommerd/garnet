//! Repository search contracts. All returned locations refer to immutable commits.
use async_trait::async_trait;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub enum Scope {
    #[default]
    Checkout,
    Commit(String),
    /// Ancestors inclusive; None means the workspace's recorded checkout.
    History {
        from: Option<String>,
    },
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct FileQuery {
    pub scope: Scope,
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
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CommitQuery {
    /// Search the specified commit and all its ancestors, or the checkout's ancestry.
    pub from: Option<String>,
    pub description: String,
    pub commit_prefix: String,
    pub change_prefix: String,
    pub author: String,
    pub since_ms: Option<i64>,
    pub until_ms: Option<i64>,
    pub offset: u32,
    pub limit: u16,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FileHit {
    pub commit: String,
    pub path: String,
    pub line: Option<usize>,
    pub snippet: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CommitHit {
    pub commit: String,
    pub change: String,
    pub description: String,
    pub author: String,
    pub timestamp_ms: i64,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Page<T> {
    Indexing {
        root: String,
    },
    Ready {
        root: String,
        hits: Vec<T>,
        more: bool,
    },
}
#[derive(Clone, Debug)]
pub enum Event<T> {
    Snapshot { root: String },
    Indexing { root: String },
    Hit(T),
    Complete { root: String },
}
pub type Results<'a, T> = futures::stream::BoxStream<'a, crate::Result<Event<T>>>;
pub trait Search: Send + Sync {
    fn search_files(&self, query: FileQuery) -> Results<'_, FileHit>;
    fn search_commits(&self, query: CommitQuery) -> Results<'_, CommitHit>;
}
/// Bounded transport batches. Consumers use `Search`; the RPC need not hold a connection open.
#[async_trait]
pub trait Batches: Send + Sync {
    async fn file_batch(&self, query: FileQuery) -> crate::Result<Page<FileHit>>;
    async fn commit_batch(&self, query: CommitQuery) -> crate::Result<Page<CommitHit>>;
}
trait Cursor {
    fn pin(&mut self, root: &str);
    fn advance(&mut self, n: u32) -> crate::Result<()>;
}
impl Cursor for FileQuery {
    fn pin(&mut self, root: &str) {
        self.scope = match self.scope {
            Scope::History { .. } => Scope::History {
                from: Some(root.into()),
            },
            _ => Scope::Commit(root.into()),
        }
    }
    fn advance(&mut self, n: u32) -> crate::Result<()> {
        self.offset = self.offset.checked_add(n).ok_or("search offset overflow")?;
        Ok(())
    }
}
impl Cursor for CommitQuery {
    fn pin(&mut self, root: &str) {
        self.from = Some(root.into())
    }
    fn advance(&mut self, n: u32) -> crate::Result<()> {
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
    Fut: std::future::Future<Output = crate::Result<Page<T>>> + Send + 'a,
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
                        yield Event::Snapshot { root: root.clone() };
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
