//! Operation heads for one operation log.
//!
//! Each workspace stores one object per head under `workspaces/<id>/op_heads/`.
//! All workspace heads refer to the same operation graph.
//!
//! Updates add the new head before removing the old ones, so a reader never
//! sees an empty set. Concurrent writers can leave several heads behind; jj
//! merges them the next time the log is loaded.

use std::sync::Arc;

use garnet_core::HeadSubscription;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_heads_store::OpHeadsStoreError;
use jj_lib::op_heads_store::OpHeadsStoreLock;
use jj_lib::op_store::OperationId;

use crate::ids;
use crate::op_archive::{OPERATION_ID_LENGTH, StoredOpHead};
use crate::op_store::S3OpStore;
use crate::remote::Remote;

/// Returns the log name for a workspace id.
pub fn workspace_log(workspace_id: &str) -> String {
    format!("workspaces/{workspace_id}")
}

#[derive(Debug)]
pub struct S3OpHeadsStore {
    feed: Option<Arc<dyn crate::watch::HeadFeed>>,
    remote: Arc<Remote>,
    log: String,
}

struct NoLock;

impl OpHeadsStoreLock for NoLock {}

struct LocalLock {
    _file: std::fs::File,
}
impl OpHeadsStoreLock for LocalLock {}

impl S3OpHeadsStore {
    pub const NAME: &str = "garnet_op_heads";

    pub fn new(remote: Arc<Remote>, log: impl Into<String>) -> Self {
        Self {
            remote,
            log: log.into(),
            feed: None,
        }
    }

    pub fn with_feed(mut self, feed: Option<Arc<dyn crate::watch::HeadFeed>>) -> Self {
        self.feed = feed;
        self
    }

    pub fn log(&self) -> &str {
        &self.log
    }

    fn dir(&self) -> String {
        format!("{}/op_heads", self.log)
    }

    async fn local_lock(&self, kind: &str) -> Result<Option<LocalLock>, OpHeadsStoreError> {
        let Some(path) = self.remote.lock_path(&format!("{}/.{kind}.lock", self.log)) else {
            return Ok(None);
        };
        crate::remote::runtime()
            .spawn_blocking(move || {
                std::fs::create_dir_all(path.parent().expect("lock path has a parent"))?;
                let file = std::fs::File::options()
                    .create(true)
                    .truncate(false)
                    .read(true)
                    .write(true)
                    .open(path)?;
                file.lock()?;
                Ok::<_, std::io::Error>(Some(LocalLock { _file: file }))
            })
            .await
            .map_err(|err| OpHeadsStoreError::Lock(err.into()))?
            .map_err(|err| OpHeadsStoreError::Lock(err.into()))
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
        let dir = self.dir();
        let key = format!("{dir}/{hex}");
        let created = self.remote.put_if_absent(&key, data).await.map_err(|err| {
            OpHeadsStoreError::Write {
                new_op_id: id.clone(),
                source: err.into(),
            }
        })?;
        if created {
            self.remote.changed(&dir, &key).await;
        }
        Ok(())
    }
}

impl garnet_core::HeadLog for S3OpHeadsStore {
    type OperationId = ids::OperationId;
    const NAME: &'static str = S3OpHeadsStore::NAME;

    async fn update_heads(
        &self,
        old_ids: &[ids::OperationId],
        new_id: &ids::OperationId,
    ) -> Result<(), OpHeadsStoreError> {
        let _publish = self.local_lock("publish").await?;
        self.add_head(new_id).await?;
        let dir = self.dir();
        for old_id in old_ids.iter().filter(|id| *id != new_id) {
            let key = format!("{dir}/{}", old_id.hex());
            self.remote
                .delete(&key)
                .await
                .map_err(|err| OpHeadsStoreError::Write {
                    new_op_id: new_id.0.clone(),
                    source: err.into(),
                })?;
            self.remote.changed(&dir, &key).await;
        }
        Ok(())
    }

    async fn heads(&self) -> Result<Vec<ids::OperationId>, OpHeadsStoreError> {
        let heads = self.stored_heads().await?;
        if heads.is_empty() {
            return Ok(vec![S3OpStore::root_operation_id_value()]);
        }
        Ok(heads.into_iter().map(Into::into).collect())
    }

    async fn lock(&self) -> Result<Box<dyn OpHeadsStoreLock + '_>, OpHeadsStoreError> {
        // Distinct from the publication lock: jj may publish while holding this.
        match self.local_lock("reconcile").await? {
            Some(lock) => Ok(Box::new(lock)),
            None => Ok(Box::new(NoLock)),
        }
    }

    async fn subscribe(&self) -> garnet_core::Result<Option<HeadSubscription>> {
        let dir = self.dir();
        match &self.feed {
            Some(feed) => Ok(Some(feed.subscribe(&dir).await?)),
            None => self.remote.subscribe(&dir),
        }
    }
}
