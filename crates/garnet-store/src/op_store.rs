//! jj operation store kept in an object store.
//!
//! Operations and views are content-addressed and shared by every workspace
//! of a repository; only the operation heads are per workspace.

use std::sync::Arc;
use std::time::SystemTime;

use crate::archive;
use crate::ids;
use crate::op_archive::{OPERATION_ID_LENGTH, StoredOperation, StoredView, VIEW_ID_LENGTH};
use crate::remote::Remote;
use bytes::Bytes;
use jj_lib::content_hash::blake2b_hash;
use jj_lib::object_id::ObjectId;
use jj_lib::object_id::PrefixResolution;
use jj_lib::op_store::OpStoreError;
use jj_lib::op_store::OpStoreResult;
use jj_lib::op_store::Operation;
use jj_lib::op_store::OperationId;
use jj_lib::op_store::RootOperationData;
use jj_lib::op_store::View;
use jj_lib::op_store::ViewId;

#[derive(Debug, Clone)]
pub struct S3OpStore {
    remote: Arc<Remote>,
    root_data: RootOperationData,
    root_operation_id: ids::OperationId,
    root_view_id: ids::ViewId,
}

fn not_found(id: &impl ObjectId) -> OpStoreError {
    OpStoreError::ObjectNotFound {
        object_type: id.object_type(),
        hash: id.hex(),
        source: None,
    }
}

fn read_err(
    id: &impl ObjectId,
    err: impl Into<Box<dyn std::error::Error + Send + Sync>>,
) -> OpStoreError {
    OpStoreError::ReadObject {
        object_type: id.object_type(),
        hash: id.hex(),
        source: err.into(),
    }
}

fn write_err(
    object_type: &'static str,
    err: impl Into<Box<dyn std::error::Error + Send + Sync>>,
) -> OpStoreError {
    OpStoreError::WriteObject {
        object_type,
        source: err.into(),
    }
}

fn key(dir: &str, hex: &str) -> String {
    format!("ops/{dir}/{}/{}", &hex[..2], &hex[2..])
}

impl S3OpStore {
    pub const NAME: &str = "garnet_op_store";

    pub fn new(remote: Arc<Remote>, root_data: RootOperationData) -> Self {
        Self {
            remote,
            root_data,
            root_operation_id: Self::root_operation_id_value(),
            root_view_id: ids::ViewId::from_bytes(&[0; VIEW_ID_LENGTH]),
        }
    }

    pub fn root_operation_id_value() -> ids::OperationId {
        ids::OperationId::from_bytes(&[0; OPERATION_ID_LENGTH])
    }

    async fn map_record(&self, dir: &str, id: &impl ObjectId) -> OpStoreResult<Bytes> {
        self.remote
            .get_immutable(&key(dir, &id.hex()))
            .await
            .map_err(|err| read_err(id, err))?
            .map(archive::aligned)
            .ok_or_else(|| not_found(id))
    }

    /// Fetches the archived view bytes. The synthetic root has no record.
    pub async fn map_view(&self, id: &ViewId) -> OpStoreResult<Option<Bytes>> {
        if *id == self.root_view_id.0 {
            return Ok(None);
        }
        self.map_record("views", id).await.map(Some)
    }

    /// Fetches the archived operation bytes. The synthetic root has no record.
    pub async fn map_operation(&self, id: &OperationId) -> OpStoreResult<Option<Bytes>> {
        if *id == self.root_operation_id.0 {
            return Ok(None);
        }
        self.map_record("operations", id).await.map(Some)
    }
}

impl garnet_core::OperationStore for S3OpStore {
    type OperationId = ids::OperationId;
    type ViewId = ids::ViewId;
    const NAME: &'static str = S3OpStore::NAME;

    fn root_operation_id(&self) -> &ids::OperationId {
        &self.root_operation_id
    }

    async fn read_view(&self, id: &ids::ViewId) -> OpStoreResult<View> {
        let Some(data) = self.map_view(id).await? else {
            return Ok(View::make_root(self.root_data.root_commit_id.clone()));
        };
        let value = StoredView::access_record(&data).map_err(|err| read_err(id, err))?;
        let value = rkyv::deserialize::<StoredView, rkyv::rancor::Error>(value)
            .map_err(|err| read_err(id, err))?;
        View::try_from(value).map_err(|err| read_err(id, err))
    }

    async fn write_view(&self, view: &View) -> OpStoreResult<ids::ViewId> {
        let id = ids::ViewId(ViewId::new(blake2b_hash(view).to_vec()));
        let data = StoredView::from(view)
            .encode_record()
            .map_err(|err| write_err("view", err))?;
        self.remote
            .put_if_absent(&key("views", &id.hex()), data)
            .await
            .map_err(|err| write_err("view", err))?;
        Ok(id)
    }

    async fn read_operation(&self, id: &ids::OperationId) -> OpStoreResult<ids::Operation> {
        let Some(data) = self.map_operation(id).await? else {
            return Ok(ids::Operation::from_jj(Operation::make_root(
                self.root_view_id.0.clone(),
            )));
        };
        let value = StoredOperation::access_record(&data).map_err(|err| read_err(id, err))?;
        rkyv::deserialize::<StoredOperation, rkyv::rancor::Error>(value)
            .map(|stored| ids::Operation::from_jj(stored.into()))
            .map_err(|err| read_err(id, err))
    }

    async fn write_operation(&self, operation: ids::Operation) -> OpStoreResult<ids::OperationId> {
        let operation = &operation.into_jj();
        assert!(!operation.parents.is_empty());
        let id = ids::OperationId(OperationId::new(blake2b_hash(operation).to_vec()));
        let data = StoredOperation::from(operation)
            .encode_record()
            .map_err(|err| write_err("operation", err))?;
        self.remote
            .put_if_absent(&key("operations", &id.hex()), data)
            .await
            .map_err(|err| write_err("operation", err))?;
        Ok(id)
    }

    async fn resolve_operation_id_prefix(
        &self,
        prefix: &ids::IdPrefix<ids::OperationId>,
    ) -> OpStoreResult<PrefixResolution<ids::OperationId>> {
        let prefix = &garnet_core::prefix_to_jj(prefix);
        let other = |err: crate::remote::RemoteError| OpStoreError::Other(err.into());
        let matches_root = prefix.matches(&self.root_operation_id.0);
        let hex_prefix = prefix.hex();
        if hex_prefix.len() == OPERATION_ID_LENGTH * 2 {
            let found = matches_root
                || self
                    .remote
                    .get(&key("operations", &hex_prefix))
                    .await
                    .map_err(other)?
                    .is_some();
            return Ok(if found {
                let id = ids::OperationId::from_bytes(prefix.as_full_bytes().unwrap());
                PrefixResolution::SingleMatch(id)
            } else {
                PrefixResolution::NoMatch
            });
        }

        // Operations are sharded by their first two hex digits, so a prefix
        // of at least that length needs a single directory listing.
        let candidates: Vec<String> = if hex_prefix.len() >= 2 {
            let shard = &hex_prefix[..2];
            self.remote
                .list(&format!("ops/operations/{shard}"))
                .await
                .map_err(other)?
                .into_iter()
                .map(|rest| format!("{shard}{rest}"))
                .collect()
        } else {
            self.remote
                .list("ops/operations")
                .await
                .map_err(other)?
                .into_iter()
                .map(|name| name.replace('/', ""))
                .collect()
        };
        let mut matched = matches_root.then(|| self.root_operation_id.clone());
        for name in candidates {
            if !name.starts_with(&hex_prefix) {
                continue;
            }
            let Some(id) = OperationId::try_from_hex(&name) else {
                continue;
            };
            if matched.is_some() {
                return Ok(PrefixResolution::AmbiguousMatch);
            }
            matched = Some(id.into());
        }
        Ok(match matched {
            Some(id) => PrefixResolution::SingleMatch(id),
            None => PrefixResolution::NoMatch,
        })
    }

    async fn gc_operations(
        &self,
        _head_ids: &[ids::OperationId],
        _keep_newer: SystemTime,
    ) -> OpStoreResult<()> {
        // Garbage collection of remote objects is not implemented yet.
        Ok(())
    }
}
