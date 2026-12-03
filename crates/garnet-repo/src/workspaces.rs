//! Workspace metadata and head logs are independent of repository objects.
use std::sync::Arc;

use async_trait::async_trait;
use jj_lib::op_store::OperationId;

use crate::{Repository, Result, WorkspaceHeadsHandle, WorkspaceId, WorkspaceInfo};

#[derive(Debug, thiserror::Error)]
#[error("Workspace '{0}' already exists")]
pub struct WorkspaceAlreadyExists(pub String);

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CreateMode {
    New,
    OpenOrCreate,
}

#[async_trait]
pub trait WorkspaceProvider: Send + Sync {
    async fn list_workspaces(&self) -> Result<Vec<WorkspaceInfo>>;
    async fn workspace_info(&self, id: WorkspaceId) -> Result<Option<WorkspaceInfo>>;
    async fn open_workspace(&self, id: &WorkspaceId) -> Result<WorkspaceHeadsHandle>;
    async fn create_workspace(
        &self,
        name: &str,
        bases: &[OperationId],
        mode: CreateMode,
    ) -> Result<WorkspaceInfo>;
    async fn abandon_workspace(&self, id: WorkspaceId) -> Result<()>;
}

/// Present two providers as one catalog. Names are qualified at this boundary;
/// each provider owns its unqualified names and stable IDs. The repository
/// remains the only source of object data, regardless of who owns the head.
pub struct WorkspaceRouter<R: ?Sized> {
    pub repository: Arc<R>,
    secondary: Arc<dyn WorkspaceProvider>,
}

impl<R: Repository + ?Sized> WorkspaceRouter<R> {
    pub fn new(repository: Arc<R>, secondary: Arc<dyn WorkspaceProvider>) -> Self {
        Self {
            repository,
            secondary,
        }
    }

    fn qualify(mut entry: WorkspaceInfo) -> WorkspaceInfo {
        entry.name.insert_str(0, "local/");
        entry
    }

    pub async fn require_workspace(&self, id: WorkspaceId) -> Result<WorkspaceInfo> {
        self.workspace_info(id)
            .await?
            .ok_or_else(|| format!("No workspace with ID {id}").into())
    }
}

#[async_trait]
impl<R: Repository + ?Sized> WorkspaceProvider for WorkspaceRouter<R> {
    async fn list_workspaces(&self) -> Result<Vec<WorkspaceInfo>> {
        let (mut entries, secondary) = futures::try_join!(
            self.repository.list_workspaces(),
            self.secondary.list_workspaces()
        )?;
        entries.extend(secondary.into_iter().map(Self::qualify));
        entries.sort_by(|a, b| (&a.name, a.id).cmp(&(&b.name, b.id)));
        Ok(entries)
    }

    async fn workspace_info(&self, id: WorkspaceId) -> Result<Option<WorkspaceInfo>> {
        if let Some(entry) = self.secondary.workspace_info(id).await? {
            return Ok(Some(Self::qualify(entry)));
        }
        self.repository.workspace_info(id).await
    }

    async fn open_workspace(&self, id: &WorkspaceId) -> Result<WorkspaceHeadsHandle> {
        if self.secondary.workspace_info(*id).await?.is_some() {
            self.secondary.open_workspace(id).await
        } else {
            self.repository.open_workspace(id).await
        }
    }

    async fn create_workspace(
        &self,
        name: &str,
        bases: &[OperationId],
        mode: CreateMode,
    ) -> Result<WorkspaceInfo> {
        if let Some(short) = name.strip_prefix("local/") {
            self.secondary
                .create_workspace(short, bases, mode)
                .await
                .map(Self::qualify)
                .map_err(|error| {
                    if error.is::<WorkspaceAlreadyExists>() {
                        WorkspaceAlreadyExists(name.to_owned()).into()
                    } else {
                        error
                    }
                })
        } else {
            self.repository.create_workspace(name, bases, mode).await
        }
    }

    async fn abandon_workspace(&self, id: WorkspaceId) -> Result<()> {
        if self.secondary.workspace_info(id).await?.is_some() {
            self.secondary.abandon_workspace(id).await
        } else {
            self.repository.abandon_workspace(id).await
        }
    }
}
