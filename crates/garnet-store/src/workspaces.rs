//! Object-store implementation of workspace metadata and head logs. This
//! provider has no commit backend or operation store.
use std::path::Path;
use std::sync::Arc;

use futures::{StreamExt as _, TryStreamExt as _, stream};
use garnet_core::{
    CreateMode, Result, WorkspaceCreator, WorkspaceFilter, WorkspaceId, WorkspaceInfo,
    WorkspaceManager, WorkspaceManagerExt as _, WorkspaceStream,
};
use sha2::{Digest as _, Sha256};

use crate::Remote;
use crate::catalog::{Catalog, info_key, name_key, new_id};
use crate::mmap_store::MmapStore;
use crate::op_heads::{S3OpHeadsStore, workspace_log};
use crate::watch::HeadFeed;
use crate::workspace_archive::StoredWorkspaceInfo;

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
    pub fn for_repository(&self, primary: &str, state: &Path) -> Result<ObjectWorkspaceProvider> {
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
        Ok(provider)
    }
}

#[derive(Debug, Clone)]
pub struct ObjectWorkspaceProvider {
    io: Arc<Remote>,
    catalog: Arc<Catalog>,
    pub(crate) feed: Option<Arc<dyn HeadFeed>>,
    selected: Option<WorkspaceId>,
}

impl ObjectWorkspaceProvider {
    pub fn new(io: Arc<Remote>, state: Option<&Path>) -> Self {
        let catalog = Arc::new(Catalog::new(state, io.url()));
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
        Self {
            io,
            catalog,
            feed,
            selected: None,
        }
    }
    /// The same catalog, opened on workspace `id`.
    pub fn select(mut self, id: WorkspaceId) -> Self {
        self.selected = Some(id);
        self
    }

    pub(crate) fn bind(&self, log: impl Into<String>) -> Arc<S3OpHeadsStore> {
        Arc::new(S3OpHeadsStore::new(self.io.clone(), log).with_feed(self.feed.clone()))
    }

    async fn info(&self, id: WorkspaceId) -> Result<Option<WorkspaceInfo>> {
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

    async fn named(&self, name: &str) -> Result<Option<WorkspaceInfo>> {
        let Some(bytes) = self.io.get(&name_key(name)).await? else {
            return Ok(None);
        };
        self.info(std::str::from_utf8(&bytes)?.parse()?).await
    }
}

impl WorkspaceManager for ObjectWorkspaceProvider {
    type WorkspaceId = WorkspaceId;
    type Heads = S3OpHeadsStore;

    fn current_workspace(&self) -> Option<WorkspaceId> {
        self.selected
    }

    fn list_workspaces(&self, filter: WorkspaceFilter) -> WorkspaceStream<'_> {
        // The ID and name indexes answer without listing the catalog.
        match filter {
            WorkspaceFilter::Id(id) => stream::once(self.info(id))
                .filter_map(|entry| std::future::ready(entry.transpose()))
                .boxed(),
            WorkspaceFilter::Name(name) => stream::once(async move { self.named(&name).await })
                .filter_map(|entry| std::future::ready(entry.transpose()))
                .boxed(),
            filter => crate::catalog::list(
                self.catalog.clone(),
                self.io.object_store().clone(),
                self.io.local_path(""),
            )
            .try_filter(move |entry| std::future::ready(filter.matches(entry)))
            .boxed(),
        }
    }

    async fn open_workspace(&self, id: WorkspaceId) -> Result<Arc<S3OpHeadsStore>> {
        self.require_workspace(id).await?;
        Ok(self.bind(workspace_log(&id.to_string())))
    }

    async fn abandon_workspace(&self, id: WorkspaceId) -> Result<()> {
        let info = self.require_workspace(id).await?;
        if !self
            .io
            .put_if_absent(&format!("workspaces/{id}/abandoned"), bytes::Bytes::new())
            .await?
        {
            return Err("Workspace already abandoned".into());
        }
        self.io.delete(&name_key(&info.name)).await?;
        self.io.delete(&info_key(id)).await?;
        self.catalog.forget(id).await?;
        Ok(())
    }
}

impl WorkspaceCreator for ObjectWorkspaceProvider {
    async fn create_workspace(
        &self,
        name: &str,
        bases: &[crate::ids::OperationId],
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
        let id = if let Some(bytes) = self.io.get(&key).await? {
            if mode == CreateMode::New {
                return Err(garnet_core::WorkspaceAlreadyExists(name.to_owned()).into());
            }
            std::str::from_utf8(&bytes)?.parse()?
        } else {
            let heads = S3OpHeadsStore::new(self.io.clone(), workspace_log(&candidate.to_string()));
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
                return Err(garnet_core::WorkspaceAlreadyExists(name.to_owned()).into());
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
}
