//! jj operation heads store that forwards to a mount daemon.

use std::sync::Arc;

use async_trait::async_trait;
use jj_lib::op_heads_store::OpHeadsStore;
use jj_lib::op_heads_store::OpHeadsStoreError;
use jj_lib::op_heads_store::OpHeadsStoreLock;
use jj_lib::op_store::OperationId;

use crate::STORE_NAME;
use crate::client::Connection;
use crate::wire::Id;

/// The operation heads of the mounted workspace's log, kept by its daemon.
#[derive(Debug)]
pub struct DaemonOpHeadsStore {
    id: garnet_repo::WorkspaceId,
    conn: Arc<Connection>,
    heads: garnet_repo::session::Heads,
}

/// The log is shared with other machines, which no local lock can exclude;
/// concurrent writers leave several heads and jj merges them.
struct NoLock;

impl OpHeadsStoreLock for NoLock {}

impl garnet_repo::WorkspaceHeads for DaemonOpHeadsStore {
    fn id(&self) -> &garnet_repo::WorkspaceId {
        &self.id
    }
}
#[async_trait]
impl garnet_repo::WatchableOpHeadsStore for DaemonOpHeadsStore {
    async fn subscribe(&self) -> garnet_repo::Result<Option<garnet_repo::HeadSubscription>> {
        Ok(None)
    }
}

impl DaemonOpHeadsStore {
    pub fn new(conn: Arc<Connection>, heads: garnet_repo::session::Heads) -> Self {
        let id = heads.id();
        Self {
            id,
            conn,
            heads: id.into(),
        }
    }
}

#[async_trait]
impl OpHeadsStore for DaemonOpHeadsStore {
    fn name(&self) -> &str {
        STORE_NAME
    }

    async fn update_op_heads(
        &self,
        old_ids: &[OperationId],
        new_id: &OperationId,
    ) -> Result<(), OpHeadsStoreError> {
        let (old, new) = (old_ids.iter().map(Id::of).collect(), Id::of(new_id));
        let heads = self.heads;
        self.conn
            .call(move |client, ctx| async move { client.update_op_heads(ctx, heads, old, new).await })
            .await
            .map_err(|err| OpHeadsStoreError::Write {
                new_op_id: new_id.clone(),
                source: err.into(),
            })
    }

    async fn get_op_heads(&self) -> Result<Vec<OperationId>, OpHeadsStoreError> {
        let heads = self.heads;
        let heads = self
            .conn
            .call(move |client, ctx| async move { client.get_op_heads(ctx, heads).await })
            .await
            .map_err(|err| OpHeadsStoreError::Read(err.into()))?;
        Ok(heads.iter().map(Id::operation).collect())
    }

    async fn lock(&self) -> Result<Box<dyn OpHeadsStoreLock + '_>, OpHeadsStoreError> {
        Ok(Box::new(NoLock))
    }
}
