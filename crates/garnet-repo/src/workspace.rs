//! Bind a head log and a repository-owned search engine at session construction.
use super::{
    HeadSubscription, Result, WatchableOpHeadsStore, Workspace, WorkspaceHandle, WorkspaceHeads,
    WorkspaceHeadsHandle, WorkspaceId, search::*, session::Heads,
};
use async_trait::async_trait;
use jj_lib::{
    op_heads_store::{OpHeadsStore, OpHeadsStoreError, OpHeadsStoreLock},
    op_store::OperationId,
};
use std::sync::Arc;

pub fn bind_workspace(
    scope: Heads,
    heads: WorkspaceHeadsHandle,
    search: Arc<dyn Search>,
) -> WorkspaceHandle {
    Arc::new(Binding {
        heads,
        scope,
        search,
    })
}
struct Binding {
    heads: WorkspaceHeadsHandle,
    scope: Heads,
    search: Arc<dyn Search>,
}
impl std::fmt::Debug for Binding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Binding")
            .field("scope", &self.scope)
            .finish_non_exhaustive()
    }
}
impl Workspace for Binding {
    fn scope(&self) -> Heads {
        self.scope
    }
}
impl WorkspaceHeads for Binding {
    fn id(&self) -> &WorkspaceId {
        self.heads.id()
    }
}
#[async_trait]
impl WatchableOpHeadsStore for Binding {
    async fn subscribe(&self) -> Result<Option<HeadSubscription>> {
        self.heads.subscribe().await
    }
}
#[async_trait]
impl OpHeadsStore for Binding {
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
impl Search for Binding {
    fn search_files(&self, q: FileQuery) -> Results<'_, FileHit> {
        self.search.search_files(q)
    }
    fn search_commits(&self, q: CommitQuery) -> Results<'_, CommitHit> {
        self.search.search_commits(q)
    }
}
