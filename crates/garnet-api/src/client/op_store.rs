//! jj operation store that forwards to a mount daemon.

use std::sync::Arc;
use std::time::SystemTime;

use async_trait::async_trait;
use jj_lib::object_id::HexPrefix;
use jj_lib::object_id::PrefixResolution;
use jj_lib::op_store::OpStore;
use jj_lib::op_store::OpStoreResult;
use jj_lib::op_store::Operation;
use jj_lib::op_store::OperationId;
use jj_lib::op_store::View;
use jj_lib::op_store::ViewId;

use crate::STORE_NAME;
use crate::client::Connection;
use crate::wire::Id;
use crate::wire::PrefixMatch;
use crate::wire::millis_since_epoch;
use crate::wire::operation_from_wire;
use crate::wire::operation_to_wire;
use crate::wire::view_from_wire;
use crate::wire::view_to_wire;

/// Operation store whose operations and views are kept by a mount daemon.
#[derive(Debug)]
pub struct DaemonOpStore {
    conn: Arc<Connection>,
    root_operation_id: OperationId,
}

impl DaemonOpStore {
    pub fn new(conn: Arc<Connection>) -> Self {
        Self {
            root_operation_id: conn.info().root_operation_id.operation(),
            conn,
        }
    }
}

#[async_trait]
impl OpStore for DaemonOpStore {
    fn name(&self) -> &str {
        STORE_NAME
    }

    fn root_operation_id(&self) -> &OperationId {
        &self.root_operation_id
    }

    async fn read_view(&self, id: &ViewId) -> OpStoreResult<View> {
        let id = Id::of(id);
        let data = self
            .conn
            .call(move |client, ctx| async move { client.read_view(ctx, id).await })
            .await?;
        Ok(view_from_wire(&data)?)
    }

    async fn write_view(&self, contents: &View) -> OpStoreResult<ViewId> {
        let data = view_to_wire(contents);
        let id = self
            .conn
            .call(move |client, ctx| async move { client.write_view(ctx, data).await })
            .await?;
        Ok(id.view())
    }

    async fn read_operation(&self, id: &OperationId) -> OpStoreResult<Operation> {
        let id = Id::of(id);
        let data = self
            .conn
            .call(move |client, ctx| async move { client.read_operation(ctx, id).await })
            .await?;
        Ok(operation_from_wire(&data)?)
    }

    async fn write_operation(&self, contents: &Operation) -> OpStoreResult<OperationId> {
        let data = operation_to_wire(contents);
        let id = self
            .conn
            .call(move |client, ctx| async move { client.write_operation(ctx, data).await })
            .await?;
        Ok(id.operation())
    }

    async fn resolve_operation_id_prefix(
        &self,
        prefix: &HexPrefix,
    ) -> OpStoreResult<PrefixResolution<OperationId>> {
        let hex = prefix.hex();
        let found =
            self.conn
                .call(move |client, ctx| async move {
                    client.resolve_operation_id_prefix(ctx, hex).await
                })
                .await?;
        Ok(match found {
            PrefixMatch::None => PrefixResolution::NoMatch,
            PrefixMatch::Single(id) => PrefixResolution::SingleMatch(id.operation()),
            PrefixMatch::Ambiguous => PrefixResolution::AmbiguousMatch,
        })
    }

    async fn gc(&self, head_ids: &[OperationId], keep_newer: SystemTime) -> OpStoreResult<()> {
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
