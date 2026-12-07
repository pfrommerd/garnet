//! Head logs and the workspace catalog, both kept by the repository's server.

use std::sync::Arc;

use futures::StreamExt as _;
use garnet_core::{
    CreateMode, HeadSubscription, WorkspaceFilter, WorkspaceId, WorkspaceInfo, WorkspaceManager,
    WorkspaceStream,
};
use jj_lib::op_heads_store::OpHeadsStoreError;
use jj_lib::op_heads_store::OpHeadsStoreLock;

use crate::STORE_NAME;
use crate::client::RepoConnection;
use crate::wire::Id;
use garnet_store::ids;

/// The operation heads of one workspace's log.
#[derive(Debug, Clone)]
pub struct DaemonOpHeadsStore {
    conn: Arc<RepoConnection>,
    workspace: WorkspaceId,
}

/// The server holds the log's lock for this connection until told otherwise.
struct RemoteLock {
    conn: Arc<RepoConnection>,
    token: u64,
}

impl OpHeadsStoreLock for RemoteLock {}

impl Drop for RemoteLock {
    fn drop(&mut self) {
        let token = self.token;
        self.conn
            .send(move |client, ctx| async move { client.unlock_op_heads(ctx, token).await });
    }
}

impl DaemonOpHeadsStore {
    pub fn new(conn: Arc<RepoConnection>, workspace: WorkspaceId) -> Self {
        Self { conn, workspace }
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
        let workspace = self.workspace;
        self.conn
            .call(move |client, ctx| async move {
                client.update_op_heads(ctx, workspace, old, new).await
            })
            .await
            .map_err(|err| OpHeadsStoreError::Write {
                new_op_id: new_id.0.clone(),
                source: err.into(),
            })
    }

    async fn heads(&self) -> Result<Vec<ids::OperationId>, OpHeadsStoreError> {
        let workspace = self.workspace;
        let heads = self
            .conn
            .call(move |client, ctx| async move { client.get_op_heads(ctx, workspace).await })
            .await
            .map_err(|err| OpHeadsStoreError::Read(err.into()))?;
        Ok(heads.iter().map(|id| id.operation().into()).collect())
    }

    async fn lock(&self) -> Result<Box<dyn OpHeadsStoreLock + '_>, OpHeadsStoreError> {
        let workspace = self.workspace;
        let token = self
            .conn
            .call(move |client, ctx| async move { client.lock_op_heads(ctx, workspace).await })
            .await
            .map_err(|err| OpHeadsStoreError::Lock(err.into()))?;
        Ok(Box::new(RemoteLock {
            conn: self.conn.clone(),
            token,
        }))
    }

    async fn subscribe(&self) -> garnet_core::Result<Option<HeadSubscription>> {
        Ok(None)
    }
}

/// The repository's workspace catalog.
#[derive(Debug, Clone)]
pub struct DaemonWorkspaces {
    conn: Arc<RepoConnection>,
}

impl DaemonWorkspaces {
    pub fn new(conn: Arc<RepoConnection>) -> Self {
        Self { conn }
    }
}

impl WorkspaceManager for DaemonWorkspaces {
    type WorkspaceId = WorkspaceId;
    type Heads = DaemonOpHeadsStore;

    fn list_workspaces(&self, filter: WorkspaceFilter) -> WorkspaceStream<'_> {
        // The protocol answers a listing in one message.
        futures::stream::once(async move {
            let entries: Vec<WorkspaceInfo> = self
                .conn
                .call(move |c, x| async move { c.list_workspaces(x, filter).await })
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
        Ok(Arc::new(DaemonOpHeadsStore::new(self.conn.clone(), id)))
    }

    async fn abandon_workspace(&self, id: WorkspaceId) -> garnet_core::Result<()> {
        Ok(self
            .conn
            .call(move |c, x| async move { c.abandon_workspace(x, id).await })
            .await?)
    }

    async fn create_workspace(
        &self,
        name: &str,
        bases: &[ids::OperationId],
        mode: CreateMode,
    ) -> garnet_core::Result<WorkspaceInfo> {
        let name = name.to_owned();
        let bases = bases.iter().map(Id::of).collect();
        let open_existing = mode == CreateMode::OpenOrCreate;
        Ok(self
            .conn
            .call(
                move |c, x| async move { c.create_workspace(x, name, bases, open_existing).await },
            )
            .await?)
    }

    /// One request, so the heads are read where the catalog lives.
    async fn fork_workspace(
        &self,
        name: &str,
        source: WorkspaceId,
    ) -> garnet_core::Result<WorkspaceInfo> {
        let name = name.to_owned();
        Ok(self
            .conn
            .call(move |c, x| async move { c.fork_workspace(x, name, source).await })
            .await?)
    }
}
