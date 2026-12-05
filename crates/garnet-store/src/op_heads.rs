//! Operation heads for one operation log.
//!
//! Each workspace stores one object per head under `workspaces/<id>/op_heads/`.
//! All workspace heads refer to the same operation graph.
//!
//! Updates add the new head before removing the old ones, so a reader never
//! sees an empty set. Concurrent writers can leave several heads behind; jj
//! merges them the next time the log is loaded.

use std::sync::Arc;

use async_trait::async_trait;
use garnet_repo::{HeadSubscription, WatchableOpHeadsStore, WorkspaceHeads, WorkspaceId};
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_heads_store::OpHeadsStore;
use jj_lib::op_heads_store::OpHeadsStoreError;
use jj_lib::op_heads_store::OpHeadsStoreLock;
use jj_lib::op_store::OperationId;

use crate::op_archive::{OPERATION_ID_LENGTH, StoredOpHead};
use crate::op_store::S3OpStore;
use crate::remote::Remote;

/// A loader for an unattached session needs an OpHeadsStore, but must not
/// publish operations. No catalog entry or head objects exist for this handle.
#[derive(Debug)]
pub struct RootHeads;

impl WorkspaceHeads for RootHeads {
    fn id(&self) -> &WorkspaceId {
        static ID: std::sync::LazyLock<WorkspaceId> = std::sync::LazyLock::new(|| [0; 16].into());
        &ID
    }
}
#[async_trait]
impl WatchableOpHeadsStore for RootHeads {
    async fn subscribe(&self) -> garnet_repo::Result<Option<HeadSubscription>> {
        Ok(None)
    }
}
#[async_trait]
impl OpHeadsStore for RootHeads {
    fn name(&self) -> &str {
        "root"
    }
    async fn get_op_heads(&self) -> Result<Vec<OperationId>, OpHeadsStoreError> {
        Ok(vec![S3OpStore::root_operation_id_value()])
    }
    async fn update_op_heads(
        &self,
        _: &[OperationId],
        id: &OperationId,
    ) -> Result<(), OpHeadsStoreError> {
        Err(OpHeadsStoreError::Write {
            new_op_id: id.clone(),
            source: "Select a workspace before publishing an operation".into(),
        })
    }
    async fn lock(&self) -> Result<Box<dyn OpHeadsStoreLock + '_>, OpHeadsStoreError> {
        Ok(Box::new(NoLock))
    }
}

/// Returns the log name for a workspace id.
pub fn workspace_log(workspace_id: &str) -> String {
    format!("workspaces/{workspace_id}")
}

#[derive(Debug)]
pub struct S3OpHeadsStore {
    remote: Arc<Remote>,
    log: String,
}

#[derive(Debug)]
pub struct HeadLog {
    id: WorkspaceId,
    heads: S3OpHeadsStore,
    feed: Option<Arc<dyn crate::watch::HeadFeed>>,
}

impl HeadLog {
    pub fn new(
        id: WorkspaceId,
        heads: S3OpHeadsStore,
        feed: Option<Arc<dyn crate::watch::HeadFeed>>,
    ) -> Self {
        Self { id, heads, feed }
    }
}

impl WorkspaceHeads for HeadLog {
    fn id(&self) -> &WorkspaceId {
        &self.id
    }
}

#[async_trait]
impl WatchableOpHeadsStore for HeadLog {
    async fn subscribe(&self) -> garnet_repo::Result<Option<HeadSubscription>> {
        let dir = self.heads.dir();
        match &self.feed {
            Some(feed) => Ok(Some(feed.subscribe(&dir).await?)),
            None => self.heads.remote.subscribe(&dir),
        }
    }
}

#[async_trait]
impl OpHeadsStore for HeadLog {
    fn name(&self) -> &str {
        self.heads.name()
    }
    async fn get_op_heads(&self) -> Result<Vec<OperationId>, OpHeadsStoreError> {
        self.heads.get_op_heads().await
    }
    async fn update_op_heads(
        &self,
        old: &[OperationId],
        new: &OperationId,
    ) -> Result<(), OpHeadsStoreError> {
        self.heads.update_op_heads(old, new).await
    }
    async fn lock(&self) -> Result<Box<dyn OpHeadsStoreLock + '_>, OpHeadsStoreError> {
        self.heads.lock().await
    }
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
        }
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

#[async_trait]
impl OpHeadsStore for S3OpHeadsStore {
    fn name(&self) -> &str {
        Self::NAME
    }

    async fn update_op_heads(
        &self,
        old_ids: &[OperationId],
        new_id: &OperationId,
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
                    new_op_id: new_id.clone(),
                    source: err.into(),
                })?;
            self.remote.changed(&dir, &key).await;
        }
        Ok(())
    }

    async fn get_op_heads(&self) -> Result<Vec<OperationId>, OpHeadsStoreError> {
        let heads = self.stored_heads().await?;
        if heads.is_empty() {
            return Ok(vec![S3OpStore::root_operation_id_value()]);
        }
        Ok(heads)
    }

    async fn lock(&self) -> Result<Box<dyn OpHeadsStoreLock + '_>, OpHeadsStoreError> {
        // Distinct from the publication lock: jj may publish while holding this.
        match self.local_lock("reconcile").await? {
            Some(lock) => Ok(Box::new(lock)),
            None => Ok(Box::new(NoLock)),
        }
    }
}
