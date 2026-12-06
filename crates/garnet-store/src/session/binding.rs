//! Bind a head log and a repository-owned search engine at session construction.
use async_trait::async_trait;
use garnet_core::{HeadSubscription, HeadsHandle, Result, WatchableOpHeadsStore};
use garnet_search::{CommitHit, CommitQuery, FileHit, FileQuery, Heads, Results, Search};
use jj_lib::{
    op_heads_store::{OpHeadsStore, OpHeadsStoreError, OpHeadsStoreLock},
    op_store::OperationId,
};
use std::sync::Arc;

impl BoundWorkspace {
    pub fn new(scope: Heads, heads: HeadsHandle, search: Arc<dyn Search>) -> Self {
        Self {
            heads,
            scope,
            search,
        }
    }
    pub fn scope(&self) -> Heads {
        self.scope
    }
}
/// One workspace's head log together with the search engine scoped to it.
pub struct BoundWorkspace {
    heads: HeadsHandle,
    scope: Heads,
    search: Arc<dyn Search>,
}
impl std::fmt::Debug for BoundWorkspace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BoundWorkspace")
            .field("scope", &self.scope)
            .finish_non_exhaustive()
    }
}
#[async_trait]
impl WatchableOpHeadsStore for BoundWorkspace {
    async fn subscribe(&self) -> Result<Option<HeadSubscription>> {
        self.heads.subscribe().await
    }
}
#[async_trait]
impl OpHeadsStore for BoundWorkspace {
    fn name(&self) -> &str {
        self.heads.name()
    }
    async fn get_op_heads(&self) -> std::result::Result<Vec<OperationId>, OpHeadsStoreError> {
        self.heads.get_op_heads().await
    }
    async fn update_op_heads(
        &self,
        old: &[OperationId],
        new: &OperationId,
    ) -> std::result::Result<(), OpHeadsStoreError> {
        self.heads.update_op_heads(old, new).await
    }
    async fn lock(&self) -> std::result::Result<Box<dyn OpHeadsStoreLock + '_>, OpHeadsStoreError> {
        self.heads.lock().await
    }
}
impl Search for BoundWorkspace {
    fn search_files(&self, q: FileQuery) -> Results<'_, FileHit> {
        self.search.search_files(q)
    }
    fn search_commits(&self, q: CommitQuery) -> Results<'_, CommitHit> {
        self.search.search_commits(q)
    }
}
