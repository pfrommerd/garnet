//! Local search over an object store and a workspace catalog.
use std::sync::Arc;

use futures::{StreamExt as _, TryStreamExt as _};
use garnet_core::data_index::{
    CommitHit, CommitQuery, DataIndexStore, FileHit, FileQuery, Results,
};
use garnet_core::{Jj, JjId as _, Result, WorkspaceId, WorkspaceManager};
use garnet_search::{Bound, Heads, Search as _, SearchCommitId};
use jj_lib::{
    files::{FileMergeHunkLevel, MergeOptions},
    merge::SameChange,
    signing::Signer,
    store::Store,
};

use crate::{S3Backend, S3OpStore, ids};

#[derive(Debug)]
pub struct LocalDataIndexStore<W> {
    engine: Arc<garnet_search::Index>,
    workspaces: W,
    ops: Arc<Jj<S3OpStore>>,
    store: Arc<Store>,
}

impl<W> LocalDataIndexStore<W> {
    pub fn new(
        engine: Arc<garnet_search::Index>,
        workspaces: W,
        backend: S3Backend,
        ops: S3OpStore,
    ) -> Self {
        let store = Store::new(
            Box::new(Jj(Arc::new(backend))),
            Signer::new(None, vec![]),
            MergeOptions {
                hunk_level: FileMergeHunkLevel::Line,
                same_change: SameChange::Accept,
            },
        );
        Self {
            engine,
            workspaces,
            ops: Arc::new(Jj(Arc::new(ops))),
            store,
        }
    }

    pub fn with_catalog<V>(&self, workspaces: V) -> LocalDataIndexStore<V> {
        LocalDataIndexStore {
            engine: self.engine.clone(),
            workspaces,
            ops: self.ops.clone(),
            store: self.store.clone(),
        }
    }
}

impl<W: WorkspaceManager<WorkspaceId = WorkspaceId, Heads = crate::S3OpHeadsStore>>
    LocalDataIndexStore<W>
{
    async fn bind(&self, workspace: WorkspaceId) -> Result<Arc<Bound>> {
        let heads = Arc::new(Jj(self.workspaces.open_workspace(workspace).await?));
        Ok(self.engine.bind(
            Heads::Workspace(workspace),
            heads,
            self.ops.clone(),
            self.store.clone(),
        ))
    }
}

impl<W: WorkspaceManager<WorkspaceId = WorkspaceId, Heads = crate::S3OpHeadsStore>>
    DataIndexStore<WorkspaceId, ids::CommitId, ids::ChangeId> for LocalDataIndexStore<W>
{
    fn search_files(
        &self,
        workspace: WorkspaceId,
        query: FileQuery<ids::CommitId>,
    ) -> Results<'_, FileHit<ids::CommitId>, ids::CommitId> {
        Box::pin(async_stream::try_stream! {
            let bound = self.bind(workspace).await?;
            let mut entries = FileResults::typed(bound.search_files(query.try_map_commit(|id| SearchCommitId::try_from(id.as_jj()))?));
            while let Some(entry) = entries.next().await { yield entry?; }
        })
    }
    fn search_commits(
        &self,
        workspace: WorkspaceId,
        query: CommitQuery<ids::CommitId, ids::ChangeId>,
    ) -> Results<'_, CommitHit<ids::CommitId, ids::ChangeId>, ids::CommitId> {
        Box::pin(async_stream::try_stream! {
            let bound = self.bind(workspace).await?;
            let mut entries = CommitResults::typed(bound.search_commits(query.try_map_ids(|id| SearchCommitId::try_from(id.as_jj()))?));
            while let Some(entry) = entries.next().await { yield entry?; }
        })
    }
}

fn commit_id(id: SearchCommitId) -> Result<ids::CommitId> {
    Ok(id.into_jj().into())
}
/// Adapt the search engine's serialized file results to repository IDs.
pub struct FileResults;
impl FileResults {
    pub fn typed(
        results: garnet_search::Results<'_, garnet_search::FileHit>,
    ) -> Results<'_, FileHit<ids::CommitId>, ids::CommitId> {
        results
            .and_then(|event| async move {
                event.try_map(
                    |hit| {
                        Ok(FileHit {
                            commit: commit_id(hit.commit)?,
                            path: hit.path,
                            line: hit.line,
                            snippet: hit.snippet,
                        })
                    },
                    commit_id,
                )
            })
            .boxed()
    }
}

/// Adapt the search engine's serialized commit results to repository IDs.
pub struct CommitResults;
impl CommitResults {
    pub fn typed(
        results: garnet_search::Results<'_, garnet_search::CommitHit>,
    ) -> Results<'_, CommitHit<ids::CommitId, ids::ChangeId>, ids::CommitId> {
        results
            .and_then(|event| async move {
                event.try_map(
                    |hit| {
                        Ok(CommitHit {
                            commit: commit_id(hit.commit)?,
                            change: hit.change.into_jj().into(),
                            description: hit.description,
                            author: hit.author,
                            timestamp_ms: hit.timestamp_ms,
                        })
                    },
                    commit_id,
                )
            })
            .boxed()
    }
}
