//! The engine as the data index of a repository: it resolves a workspace to
//! its head log, reads through the repository's own stores, and speaks the
//! repository's ids.
use std::sync::Arc;

use futures::{StreamExt as _, TryStreamExt as _};
use garnet_core::data_index::{self, DataIndexStore};
use garnet_core::{
    HeadLog, Id, Jj, JjBackend, JjGraphIndexStore, JjId, JjOperationStore, Result, WorkspaceManager,
};
use jj_lib::backend::{ChangeId, CommitId};
use jj_lib::op_store::OperationId;
use jj_lib::settings::UserSettings;

use crate::{Bound, Index, SearchChangeId, SearchCommitId, SearchOperationId};

/// Search over backend `B`, operations `P` and graph index `G`, for the
/// workspaces of catalog `W`.
pub struct SearchIndex<B, P, G, W> {
    engine: Arc<Index>,
    workspaces: W,
    backend: Arc<B>,
    operations: Arc<P>,
    graph: Arc<G>,
    /// Where revset aliases and the searching user are read from.
    settings: UserSettings,
}

impl<B, P, G, W> std::fmt::Debug for SearchIndex<B, P, G, W> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SearchIndex")
            .field("engine", &self.engine)
            .finish_non_exhaustive()
    }
}

impl<B, P, G, W> SearchIndex<B, P, G, W> {
    pub fn new(
        engine: Arc<Index>,
        workspaces: W,
        backend: B,
        operations: P,
        graph: Arc<G>,
        settings: UserSettings,
    ) -> Self {
        Self {
            engine,
            workspaces,
            backend: Arc::new(backend),
            operations: Arc::new(operations),
            graph,
            settings,
        }
    }

    /// The same index, for the workspaces of another catalog.
    pub fn with_catalog<V>(&self, workspaces: V) -> SearchIndex<B, P, G, V> {
        SearchIndex {
            engine: self.engine.clone(),
            workspaces,
            backend: self.backend.clone(),
            operations: self.operations.clone(),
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

impl<B, P, G, W> SearchIndex<B, P, G, W>
where
    B: JjBackend,
    P: JjOperationStore,
    G: JjGraphIndexStore,
    W: WorkspaceManager<Heads: HeadLog<OperationId: JjId<OperationId>>>,
{
    /// The engine on one workspace's head log.
    pub async fn bind(&self, workspace: W::WorkspaceId) -> Result<Arc<Bound>> {
        let heads = self.workspaces.open_workspace(workspace).await?;
        let loader = garnet_core::jj_loader(
            &self.settings,
            self.backend.clone(),
            self.operations.clone(),
            self.graph.clone(),
            heads.clone(),
            None,
        )?;
        Ok(self.engine.bind(Arc::new(Jj(heads)), loader))
    }
}

impl<B, P, G, W> DataIndexStore<W::WorkspaceId, P::OperationId, B::CommitId, B::ChangeId>
    for SearchIndex<B, P, G, W>
where
    B: JjBackend,
    P: JjOperationStore,
    G: JjGraphIndexStore,
    W: WorkspaceManager<Heads: HeadLog<OperationId: JjId<OperationId>>>,
{
    fn search(
        &self,
        workspace: W::WorkspaceId,
        operation: Option<P::OperationId>,
        query: data_index::SearchQuery<B::CommitId>,
    ) -> data_index::Results<'_, B::CommitId, B::ChangeId, P::OperationId> {
        Box::pin(async_stream::try_stream! {
            let bound = self.bind(workspace).await?;
            let (operation, query) = untyped(operation, query)?;
            let mut entries = typed(bound.search(operation, query));
            while let Some(entry) = entries.next().await { yield entry?; }
        })
    }
}

/// A request in a repository's ids, as the engine and a socket carry it.
pub fn untyped<O: JjId<OperationId>, C: JjId<CommitId>>(
    operation: Option<O>,
    query: data_index::SearchQuery<C>,
) -> Result<(Option<SearchOperationId>, crate::SearchQuery)> {
    Ok((
        operation
            .map(|id| SearchOperationId::try_from(id.as_jj()))
            .transpose()?,
        query.try_map_commit(|id| SearchCommitId::try_from(id.as_jj()))?,
    ))
}

/// The engine's results in a repository's ids.
pub fn typed<'a, C, G, O>(results: crate::Results<'a>) -> data_index::Results<'a, C, G, O>
where
    C: Id + JjId<CommitId>,
    G: Id + JjId<ChangeId>,
    O: Id + JjId<OperationId>,
{
    results
        .and_then(|event| async move {
            event.try_map(
                |hit| {
                    hit.try_map(
                        |commit: SearchCommitId| Ok(C::from_jj(commit.into_jj())),
                        |change: SearchChangeId| Ok(G::from_jj(change.into_jj())),
                    )
                },
                |operation: SearchOperationId| Ok(O::from_jj(operation.into_jj())),
            )
        })
        .boxed()
}
