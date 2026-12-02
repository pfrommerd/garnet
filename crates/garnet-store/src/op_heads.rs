//! Operation heads for one operation log.
//!
//! Every workspace has its own log (`workspaces/<id>`), and imports maintain
//! a trunk log (`trunk`) that new workspaces fork from. A log's heads
//! are one small object per head under `<log>/op_heads/`.
//!
//! Updates add the new head before removing the old ones, so a reader never
//! sees an empty set. Concurrent writers can leave several heads behind; jj
//! merges them the next time the log is loaded.

use std::sync::Arc;

use async_trait::async_trait;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_heads_store::OpHeadsStore;
use jj_lib::op_heads_store::OpHeadsStoreError;
use jj_lib::op_heads_store::OpHeadsStoreLock;
use jj_lib::op_store::OperationId;

use crate::op_archive::{OPERATION_ID_LENGTH, StoredOpHead};
use crate::op_store::GarnetOpStore;
use crate::remote::Remote;

/// The log that imports write to and new workspaces fork from.
pub const TRUNK_LOG: &str = "trunk";

/// Returns the log name for a workspace id.
pub fn workspace_log(workspace_id: &str) -> String {
    format!("workspaces/{workspace_id}")
}

#[derive(Debug)]
pub struct GarnetOpHeadsStore {
    remote: Arc<Remote>,
    log: String,
}

struct NoLock;

impl OpHeadsStoreLock for NoLock {}

impl GarnetOpHeadsStore {
    pub const NAME: &str = "garnet_op_heads";

    pub fn new(remote: Arc<Remote>, log: impl Into<String>) -> Self {
        Self {
            remote,
            log: log.into(),
        }
    }

    pub fn log(&self) -> &str {
        &self.log
    }

    fn dir(&self) -> String {
        format!("{}/op_heads", self.log)
    }

    /// Returns the recorded heads, which is empty for a log that was never
    /// written.
    pub async fn stored_heads(&self) -> Result<Vec<OperationId>, OpHeadsStoreError> {
        let names = self
            .remote
            .list(&self.dir())
            .await
            .map_err(|err| OpHeadsStoreError::Read(err.into()))?;
        Ok(names
            .iter()
            .filter_map(OperationId::try_from_hex)
            .filter(|id| id.as_bytes().len() == OPERATION_ID_LENGTH)
            .collect())
    }

    /// Records `id` as a head without removing any other.
    pub async fn add_head(&self, id: &OperationId) -> Result<(), OpHeadsStoreError> {
        let hex = id.hex();
        let write_error =
            |source: Box<dyn std::error::Error + Send + Sync>| OpHeadsStoreError::Write {
                new_op_id: id.clone(),
                source,
            };
        let stored = StoredOpHead {
            id: id
                .as_bytes()
                .try_into()
                .map_err(|err| write_error(Box::new(err)))?,
        };
        let data = stored
            .encode_record()
            .map_err(|err| write_error(err.into()))?;
        self.remote
            .put_if_absent(&format!("{}/{hex}", self.dir()), data)
            .await
            .map(|_| ())
            .map_err(|err| OpHeadsStoreError::Write {
                new_op_id: id.clone(),
                source: err.into(),
            })
    }
}

#[async_trait]
impl OpHeadsStore for GarnetOpHeadsStore {
    fn name(&self) -> &str {
        Self::NAME
    }

    async fn update_op_heads(
        &self,
        old_ids: &[OperationId],
        new_id: &OperationId,
    ) -> Result<(), OpHeadsStoreError> {
        self.add_head(new_id).await?;
        for old_id in old_ids.iter().filter(|id| *id != new_id) {
            self.remote
                .delete(&format!("{}/{}", self.dir(), old_id.hex()))
                .await
                .map_err(|err| OpHeadsStoreError::Write {
                    new_op_id: new_id.clone(),
                    source: err.into(),
                })?;
        }
        Ok(())
    }

    async fn get_op_heads(&self) -> Result<Vec<OperationId>, OpHeadsStoreError> {
        let heads = self.stored_heads().await?;
        if heads.is_empty() {
            return Ok(vec![GarnetOpStore::root_operation_id_value()]);
        }
        Ok(heads)
    }

    async fn lock(&self) -> Result<Box<dyn OpHeadsStoreLock + '_>, OpHeadsStoreError> {
        // Merging divergent heads twice is harmless, so no lock is taken.
        Ok(Box::new(NoLock))
    }
}
