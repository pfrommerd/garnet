//! Local search over an object store and a workspace catalog.
use std::sync::Arc;

use futures::{StreamExt as _, TryStreamExt as _};
use garnet_core::data_index::{DataIndexStore, Results, SearchQuery};
use garnet_core::{Jj, JjId as _, Result, WorkspaceId, WorkspaceManager};
use garnet_search::{Bound, Heads, Search as _, SearchCommitId, SearchOperationId};
use jj_lib::settings::UserSettings;

use crate::index::LocalGraphIndexStore;
use crate::{S3Backend, S3OpStore, ids};

#[derive(Debug)]
pub struct LocalDataIndexStore<W> {
    engine: Arc<garnet_search::Index>,
    workspaces: W,
    backend: Arc<S3Backend>,
    ops: Arc<S3OpStore>,
    graph: Arc<LocalGraphIndexStore>,
    /// Where revset aliases and the searching user are read from.
    settings: UserSettings,
}

impl<W> LocalDataIndexStore<W> {
    pub fn new(
        engine: Arc<garnet_search::Index>,
        workspaces: W,
        backend: S3Backend,
        ops: S3OpStore,
        graph: Arc<LocalGraphIndexStore>,
        settings: UserSettings,
    ) -> Self {
        Self {
            engine,
            workspaces,
            backend: Arc::new(backend),
            ops: Arc::new(ops),
            graph,
            settings,
        }
    }

    pub fn with_catalog<V>(&self, workspaces: V) -> LocalDataIndexStore<V> {
        LocalDataIndexStore {
            engine: self.engine.clone(),
            workspaces,
            backend: self.backend.clone(),
            ops: self.ops.clone(),
            graph: self.graph.clone(),
            settings: self.settings.clone(),
        }
    }

    /// The same index, resolving revsets as `settings` configure them.
    pub fn with_settings(&self, settings: &UserSettings) -> Self
    where
        W: Clone,
    {
        Self {
            settings: settings.clone(),
            ..self.with_catalog(self.workspaces.clone())
        }
    }
}

impl<W: WorkspaceManager<WorkspaceId = WorkspaceId, Heads = crate::S3OpHeadsStore>>
    LocalDataIndexStore<W>
{
    async fn bind(&self, workspace: WorkspaceId) -> Result<Arc<Bound>> {
        let heads = self.workspaces.open_workspace(workspace).await?;
        let loader = garnet_core::jj_loader(
            &self.settings,
            self.backend.clone(),
            self.ops.clone(),
            self.graph.clone(),
            heads.clone(),
            None,
        )?;
        Ok(self
            .engine
            .bind(Heads::Workspace(workspace), Arc::new(Jj(heads)), loader))
    }
}

impl<W: WorkspaceManager<WorkspaceId = WorkspaceId, Heads = crate::S3OpHeadsStore>>
    DataIndexStore<WorkspaceId, ids::OperationId, ids::CommitId, ids::ChangeId>
    for LocalDataIndexStore<W>
{
    fn search(
        &self,
        workspace: WorkspaceId,
        operation: Option<ids::OperationId>,
        query: SearchQuery<ids::CommitId>,
    ) -> Results<'_, ids::CommitId, ids::ChangeId, ids::OperationId> {
        Box::pin(async_stream::try_stream! {
            let bound = self.bind(workspace).await?;
            let (operation, query) = untyped(operation, query)?;
            let mut entries = typed(bound.search(operation, query));
            while let Some(entry) = entries.next().await { yield entry?; }
        })
    }
}

/// A typed request as the search engine and the socket carry it.
pub fn untyped(
    operation: Option<ids::OperationId>,
    query: SearchQuery<ids::CommitId>,
) -> Result<(Option<SearchOperationId>, garnet_search::SearchQuery)> {
    Ok((
        operation
            .map(|id| SearchOperationId::try_from(id.as_jj()))
            .transpose()?,
        query.try_map_commit(|id| SearchCommitId::try_from(id.as_jj()))?,
    ))
}

/// Adapt the search engine's serialized results to repository IDs.
pub fn typed(
    results: garnet_search::Results<'_>,
) -> Results<'_, ids::CommitId, ids::ChangeId, ids::OperationId> {
    results
        .and_then(|event| async move {
            event.try_map(
                |hit| {
                    hit.try_map(
                        |commit| Ok(commit.into_jj().into()),
                        |change| Ok(change.into_jj().into()),
                    )
                },
                |operation| Ok(operation.into_jj().into()),
            )
        })
        .boxed()
}
