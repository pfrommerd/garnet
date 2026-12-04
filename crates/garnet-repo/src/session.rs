//! Interfaces bound together when a command opens a repository or mount.
use crate::{Result, WorkspaceId, WorkspaceInfo, records::CommitAliases};
use async_trait::async_trait;
use jj_lib::{
    repo::RepoLoader,
    settings::UserSettings,
    store::Store,
    workspace::{WorkspaceLoadError, WorkspaceLoader},
};
use std::{path::Path, sync::Arc};

#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
pub enum Heads {
    Workspace(WorkspaceId),
}

impl From<WorkspaceId> for Heads {
    fn from(id: WorkspaceId) -> Self {
        Self::Workspace(id)
    }
}
impl Heads {
    pub fn id(self) -> WorkspaceId {
        match self {
            Self::Workspace(id) => id,
        }
    }
}

#[async_trait(?Send)]
pub trait CommandRepository: Send + Sync {
    /// Workspace supplied by this repository connection, if any.
    fn current_workspace(&self) -> Option<WorkspaceId> {
        None
    }
    async fn edit_checkout(
        &self,
        workspace: WorkspaceId,
        edit: crate::checkout_edit::Edit,
    ) -> Result<crate::checkout_edit::Updated>;
    async fn edit_file(
        &self,
        workspace: WorkspaceId,
        edit: crate::file_edit::FileEdit,
    ) -> Result<crate::file_edit::Saved>;
    async fn workspace(&self, scope: Heads) -> Result<Arc<dyn crate::Workspace>>;
    async fn index_admin(
        &self,
        op: jj_lib::op_store::OperationId,
        action: crate::index::IndexAction,
    ) -> Result<crate::index::IndexStats>;
    fn loader(&self, settings: &UserSettings, heads: Heads) -> Result<RepoLoader>;
    fn import_store(&self, settings: &UserSettings) -> Result<Arc<Store>>;
    fn import_writer(&self) -> Arc<dyn crate::BaseObjectWriter>;
    fn aliases(&self) -> Arc<dyn CommitAliases>;
    async fn list(&self) -> Result<Vec<WorkspaceInfo>>;
    async fn create_workspace(&self, name: String) -> Result<WorkspaceInfo>;
    async fn fork(&self, name: String, source: WorkspaceId) -> Result<WorkspaceInfo>;
    async fn abandon(&self, id: WorkspaceId) -> Result<()>;
}

/// Change which workspace a daemon serves at its mount.
#[async_trait]
pub trait MountControl: Send + Sync {
    async fn list_in_store(&self, store: String) -> Result<Vec<WorkspaceInfo>>;
    async fn switch(
        &self,
        id: WorkspaceId,
        store: Option<String>,
        revision: Option<String>,
    ) -> Result<WorkspaceInfo>;
}
pub trait SessionLoader: WorkspaceLoader {
    fn store_url(&self) -> &str;
    fn repository(&self) -> Arc<dyn CommandRepository>;
    fn selected(&self) -> Option<WorkspaceId> {
        self.repository().current_workspace()
    }
    fn detached(&self) -> bool;
    fn mount_control(&self) -> Option<&dyn MountControl> {
        None
    }
}
pub trait SessionLoaderFactory {
    fn create(
        &self,
        root: &Path,
    ) -> std::result::Result<Box<dyn SessionLoader>, WorkspaceLoadError>;
}
