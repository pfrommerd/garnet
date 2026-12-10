//! jj operation store that forwards to a mount daemon.

use std::sync::Arc;
use std::time::SystemTime;

use garnet_store::ids::{Operation, OperationId, ViewId};
use jj_lib::object_id::PrefixResolution;
use jj_lib::op_store::OpStoreResult;
use jj_lib::op_store::View;

use crate::STORE_NAME;
use crate::client::RepoConnection as Connection;
use crate::wire::Id;
use crate::wire::PrefixMatch;
use crate::wire::millis_since_epoch;

/// Operation store whose operations and views are kept by a mount daemon.
#[derive(Debug, Clone)]
pub struct DaemonOpStore {
    conn: Arc<Connection>,
    root_operation_id: OperationId,
}

impl DaemonOpStore {
    pub fn new(conn: Arc<Connection>) -> Self {
        Self {
            root_operation_id: conn.info().root_operation_id.operation().into(),
            conn,
        }
    }
}

impl garnet_core::OperationStore for DaemonOpStore {
    const NAME: &'static str = STORE_NAME;
    type OperationId = OperationId;
    type ViewId = ViewId;

    fn root_operation_id(&self) -> &OperationId {
        &self.root_operation_id
    }

    async fn read_view(&self, id: &ViewId) -> OpStoreResult<View> {
        let id = Id::of(id);
        let data = self
            .conn
            .call(move |client, ctx| async move { client.read_view(ctx, id).await })
            .await?;
        Ok(data.0)
    }

    async fn write_view(&self, contents: &View) -> OpStoreResult<ViewId> {
        let data = crate::wire::WireView(contents.clone());
        let id = self
            .conn
            .call(move |client, ctx| async move { client.write_view(ctx, data).await })
            .await?;
        Ok(id.view().into())
    }

    async fn read_operation(&self, id: &OperationId) -> OpStoreResult<Operation> {
        let id = Id::of(id);
        let data = self
            .conn
            .call(move |client, ctx| async move { client.read_operation(ctx, id).await })
            .await?;
        Ok(Operation::from_jj(data.0))
    }

    async fn write_operation(&self, contents: Operation) -> OpStoreResult<OperationId> {
        let data = crate::wire::WireOperation(contents.into_jj());
        let id = self
            .conn
            .call(move |client, ctx| async move { client.write_operation(ctx, data).await })
            .await?;
        Ok(id.operation().into())
    }

    async fn resolve_operation_id_prefix(
        &self,
        prefix: &<OperationId as garnet_core::Id>::Prefix,
    ) -> OpStoreResult<PrefixResolution<OperationId>> {
        let hex = crate::wire::WirePrefix::of(prefix);
        let found =
            self.conn
                .call(move |client, ctx| async move {
                    client.resolve_operation_id_prefix(ctx, hex).await
                })
                .await?;
        Ok(match found {
            PrefixMatch::None => PrefixResolution::NoMatch,
            PrefixMatch::Single(id) => PrefixResolution::SingleMatch(id.operation().into()),
            PrefixMatch::Ambiguous => PrefixResolution::AmbiguousMatch,
        })
    }

    async fn gc_operations(
        &self,
        head_ids: &[OperationId],
        keep_newer: SystemTime,
    ) -> OpStoreResult<()> {
        let head_ids = head_ids.iter().map(Id::of).collect();
        let keep_newer = millis_since_epoch(keep_newer);
        Ok(
            self.conn
                .call(move |client, ctx| async move {
                    client.op_store_gc(ctx, head_ids, keep_newer).await
                })
                .await?,
        )
    }
}
