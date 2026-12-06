//! Operation heads and the workspace catalog, both kept by a mount daemon.

use std::sync::Arc;

use futures::StreamExt as _;
use garnet_core::{
    HeadSubscription, WorkspaceFilter, WorkspaceId, WorkspaceInfo, WorkspaceManager,
    WorkspaceStream,
};
use jj_lib::op_heads_store::OpHeadsStoreError;
use jj_lib::op_heads_store::OpHeadsStoreLock;

use crate::STORE_NAME;
use crate::client::Connection;
use crate::wire::Id;
use garnet_store::ids;

/// The operation heads of one workspace's log, kept by the daemon.
#[derive(Debug, Clone)]
pub struct DaemonOpHeadsStore {
    conn: Arc<Connection>,
    heads: garnet_search::Heads,
}

/// The log is shared with other machines, which no local lock can exclude;
/// concurrent writers leave several heads and jj merges them.
struct NoLock;

impl OpHeadsStoreLock for NoLock {}

impl DaemonOpHeadsStore {
    pub fn new(conn: Arc<Connection>, heads: garnet_search::Heads) -> Self {
        Self { conn, heads }
    }
}

impl garnet_core::HeadLog for DaemonOpHeadsStore {
    const NAME: &'static str = STORE_NAME;
    type OperationId = ids::OperationId;

    async fn update_heads(
        &self,
        old_ids: &[ids::OperationId],
        new_id: &ids::OperationId,
    ) -> Result<(), OpHeadsStoreError> {
        let (old, new) = (old_ids.iter().map(Id::of).collect(), Id::of(new_id));
        let heads = self.heads;
        self.conn
            .call(move |client, ctx| async move { client.update_op_heads(ctx, heads, old, new).await })
            .await
            .map_err(|err| OpHeadsStoreError::Write {
                new_op_id: new_id.0.clone(),
                source: err.into(),
            })
    }

    async fn heads(&self) -> Result<Vec<ids::OperationId>, OpHeadsStoreError> {
        let heads = self.heads;
        let heads = self
            .conn
            .call(move |client, ctx| async move { client.get_op_heads(ctx, heads).await })
            .await
            .map_err(|err| OpHeadsStoreError::Read(err.into()))?;
        Ok(heads.iter().map(|id| id.operation().into()).collect())
    }

    async fn lock(&self) -> Result<Box<dyn OpHeadsStoreLock + '_>, OpHeadsStoreError> {
        Ok(Box::new(NoLock))
    }

    async fn subscribe(&self) -> garnet_core::Result<Option<HeadSubscription>> {
        Ok(None)
    }
}

/// The daemon's catalog. It cannot publish a workspace at heads of the
/// caller's choosing; the daemon picks the base when asked to create or fork.
#[derive(Debug, Clone)]
pub struct DaemonWorkspaces {
    conn: Arc<Connection>,
    selected: Option<WorkspaceId>,
}

impl DaemonWorkspaces {
    pub fn new(conn: Arc<Connection>) -> Self {
        Self {
            conn,
            selected: None,
        }
    }
    /// The same catalog, opened on workspace `id` rather than the mounted one.
    pub fn select(mut self, id: WorkspaceId) -> Self {
        self.selected = Some(id);
        self
    }
}

impl WorkspaceManager for DaemonWorkspaces {
    type WorkspaceId = WorkspaceId;
    type Heads = DaemonOpHeadsStore;

    fn current_workspace(&self) -> Option<WorkspaceId> {
        self.selected.or(self.conn.info().workspace_id)
    }

    fn list_workspaces(&self, filter: WorkspaceFilter) -> WorkspaceStream<'_> {
        // The protocol answers a listing in one message.
        futures::stream::once(async move {
            let entries: Vec<WorkspaceInfo> = self
                .conn
                .call(move |c, x| async move { c.list_workspaces(x, None, filter).await })
                .await?;
            Ok::<_, garnet_core::Error>(futures::stream::iter(entries.into_iter().map(Ok)))
        })
        .flat_map(|entries| match entries {
            Ok(entries) => entries.left_stream(),
            Err(err) => futures::stream::once(std::future::ready(Err(err))).right_stream(),
        })
        .boxed()
    }

    async fn open_workspace(
        &self,
        id: WorkspaceId,
    ) -> garnet_core::Result<Arc<DaemonOpHeadsStore>> {
        Ok(Arc::new(DaemonOpHeadsStore::new(
            self.conn.clone(),
            id.into(),
        )))
    }

    async fn abandon_workspace(&self, id: WorkspaceId) -> garnet_core::Result<()> {
        Ok(self
            .conn
            .call(move |c, x| async move { c.abandon_workspace(x, id).await })
            .await?)
    }
}
