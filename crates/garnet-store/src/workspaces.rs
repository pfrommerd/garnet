//! Object-store implementation of workspace metadata and head logs. This
//! provider has no commit backend or operation store.
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use garnet_repo::{
    CreateMode, Result, WorkspaceHeadsHandle, WorkspaceId, WorkspaceInfo, WorkspaceProvider,
};
use jj_lib::op_store::OperationId;
use sha2::{Digest as _, Sha256};

use crate::Remote;
use crate::catalog::{Catalog, info_key, name_key, new_id};
use crate::mmap_store::MmapStore;
use crate::op_heads::{S3OpHeadsStore, HeadLog, workspace_log};
use crate::watch::HeadFeed;
use crate::workspace_archive::StoredWorkspaceInfo;

fn legacy_name_key(name: &str) -> String {
    format!("workspace_names/{name}")
}

pub struct SecondaryWorkspaceStores {
    backing: Option<url::Url>,
    memory: Arc<object_store::memory::InMemory>,
    instance: WorkspaceId,
}

impl SecondaryWorkspaceStores {
    pub fn new(url: Option<&str>) -> Result<Self> {
        Ok(Self {
            backing: url.map(url::Url::parse).transpose()?,
            memory: Arc::new(object_store::memory::InMemory::new()),
            instance: new_id(),
        })
    }

    /// Keep heads belonging to different primary repositories separate, even
    /// when one mount switches stores or several mounts share a secondary URL.
    pub fn for_repository(
        &self,
        primary: &str,
        state: &Path,
    ) -> Result<Arc<dyn WorkspaceProvider>> {
        let scope = crate::gitfmt::hex(&Sha256::digest(primary.as_bytes()));
        let provider = if let Some(mut url) = self.backing.clone() {
            url.path_segments_mut()
                .map_err(|_| "Expected a hierarchical local store URL")?
                .pop_if_empty()
                .push("repositories")
                .push(&scope);
            let io = Remote::open(url.as_str())?;
            ObjectWorkspaceProvider::new(io, Some(state))
        } else {
            let store = object_store::prefix::PrefixStore::new(self.memory.clone(), scope.as_str());
            let io = Remote::for_objects(
                &format!("memory://{}/{scope}", self.instance),
                Arc::new(MmapStore::new(Arc::new(store), None)),
            );
            ObjectWorkspaceProvider::new(io, None)
        };
        Ok(Arc::new(provider))
    }
}

#[derive(Debug)]
pub struct ObjectWorkspaceProvider {
    io: Arc<Remote>,
    catalog: Catalog,
    pub(crate) feed: Option<Arc<dyn HeadFeed>>,
}

impl ObjectWorkspaceProvider {
    pub fn new(io: Arc<Remote>, state: Option<&Path>) -> Self {
        let catalog = Catalog::new(state, io.url());
        let feed = (|| {
            let url = url::Url::parse(io.url()).ok()?;
            if url.scheme() != "s3" {
                return None;
            }
            Some(Arc::new(crate::watch::UnixHeadFeed {
                socket: std::env::var_os("GARNET_HEAD_FEED_SOCKET")?.into(),
                repository: format!("s3://{}{}", url.host_str()?, url.path()),
            }) as Arc<dyn HeadFeed>)
        })();
        Self { io, catalog, feed }
    }

    pub(crate) fn bind(&self, id: WorkspaceId, log: impl Into<String>) -> WorkspaceHeadsHandle {
        Arc::new(HeadLog::new(
            id,
            S3OpHeadsStore::new(self.io.clone(), log),
            self.feed.clone(),
        ))
    }
}

#[async_trait]
impl WorkspaceProvider for ObjectWorkspaceProvider {
    async fn list_workspaces(&self) -> Result<Vec<WorkspaceInfo>> {
        self.catalog
            .list(self.io.object_store().clone(), self.io.local_path(""))
            .await
    }

    async fn workspace_info(&self, id: WorkspaceId) -> Result<Option<WorkspaceInfo>> {
        self.io
            .get(&info_key(id))
            .await?
            .map(|bytes| {
                Ok(WorkspaceInfo {
                    id,
                    name: StoredWorkspaceInfo::decode_record(bytes)?.name,
                    reachable: true,
                })
            })
            .transpose()
    }

    async fn open_workspace(&self, id: &WorkspaceId) -> Result<WorkspaceHeadsHandle> {
        self.workspace_info(*id)
            .await?
            .ok_or_else(|| format!("No workspace with ID {id}"))?;
        Ok(self.bind(*id, workspace_log(&id.to_string())))
    }

    async fn create_workspace(
        &self,
        name: &str,
        bases: &[OperationId],
        mode: CreateMode,
    ) -> Result<WorkspaceInfo> {
        crate::local::validate_workspace_name(name)?;
        if name.parse::<WorkspaceId>().is_ok() {
            return Err("A workspace name cannot be a full workspace ID".into());
        }
        if bases.is_empty() {
            return Err("Expected a workspace base operation".into());
        }
        let candidate = new_id();
        let key = name_key(name);
        // Publish initial heads before exposing the ID through the name index.
        // Concurrent mounts opening the winning name must see the same base.
        let record = StoredWorkspaceInfo::new(name.to_owned())?.encode_record()?;
        // Older stores reserved names directly under workspace_names/. Honor
        // those reservations too; all new reservations use workspaces/by-name/.
        let existing = match self.io.get(&key).await? {
            Some(bytes) => Some(bytes),
            None if !name.contains('/') => self.io.get(&legacy_name_key(name)).await?,
            None => None,
        };
        let id = if let Some(bytes) = existing {
            if mode == CreateMode::New {
                return Err(garnet_repo::WorkspaceAlreadyExists(name.to_owned()).into());
            }
            std::str::from_utf8(&bytes)?.parse()?
        } else {
            let heads =
                S3OpHeadsStore::new(self.io.clone(), workspace_log(&candidate.to_string()));
            for base in bases {
                heads.add_head(base).await?;
            }
            if self
                .io
                .put_if_absent(&key, candidate.to_string().into())
                .await?
            {
                candidate
            } else if mode == CreateMode::New {
                return Err(garnet_repo::WorkspaceAlreadyExists(name.to_owned()).into());
            } else {
                let bytes = self
                    .io
                    .get(&key)
                    .await?
                    .ok_or("Workspace name index disappeared")?;
                std::str::from_utf8(&bytes)?.parse()?
            }
        };
        self.io.put_if_absent(&info_key(id), record).await?;
        let info = WorkspaceInfo {
            id,
            name: name.to_owned(),
            reachable: true,
        };
        self.catalog.remember(info.clone()).await?;
        Ok(info)
    }

    async fn abandon_workspace(&self, id: WorkspaceId) -> Result<()> {
        let info = self
            .workspace_info(id)
            .await?
            .ok_or_else(|| format!("No workspace with ID {id}"))?;
        if !self
            .io
            .put_if_absent(&format!("workspaces/{id}/abandoned"), bytes::Bytes::new())
            .await?
        {
            return Err("Workspace already abandoned".into());
        }
        let key = name_key(&info.name);
        if self.io.get(&key).await?.is_some() {
            self.io.delete(&key).await?;
        } else if !info.name.contains('/') {
            self.io.delete(&legacy_name_key(&info.name)).await?;
        }
        self.io.delete(&info_key(id)).await?;
        self.catalog.forget(id).await?;
        Ok(())
    }
}
