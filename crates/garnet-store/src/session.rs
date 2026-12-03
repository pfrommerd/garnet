//! Direct repository session for commands given an explicit store URL.
mod loader;
pub use loader::{session_loader, store_state_dir};

use crate::repository::ObjectStoreRepository;
use async_trait::async_trait;
use garnet_repo::{
    CreateMode, Repository as _, Result, WorkspaceId, WorkspaceInfo, WorkspaceProvider as _,
    session::{CommandRepository, Heads},
};
use jj_lib::{repo::RepoLoader, settings::UserSettings, store::Store};
use std::{path::Path, sync::Arc};

pub fn open(
    url: &str,
    state: &Path,
    settings: &UserSettings,
) -> Result<Arc<dyn CommandRepository>> {
    Ok(Arc::new(Direct::open(url, state, settings)?))
}
struct Direct {
    repo: Arc<ObjectStoreRepository>,
    settings: UserSettings,
}
impl Direct {
    fn open(url: &str, state: &Path, settings: &UserSettings) -> Result<Self> {
        Ok(Self {
            repo: Arc::new(ObjectStoreRepository::from_url(url, state)?),
            settings: settings.clone(),
        })
    }
}
#[async_trait(?Send)]
impl CommandRepository for Direct {
    async fn edit_file(
        &self,
        workspace: garnet_repo::WorkspaceId,
        edit: garnet_repo::file_edit::FileEdit,
    ) -> Result<garnet_repo::file_edit::Saved> {
        garnet_repo::file_edit::save(
            &self.loader(&self.settings, workspace.into())?,
            workspace,
            edit,
        )
        .await
    }
    async fn workspace(&self, scope: Heads) -> Result<Arc<dyn garnet_repo::Workspace>> {
        let heads = self.repo.open_workspace(&scope.id()).await?;
        let search = self.repo.search.bind(
            scope,
            heads.clone(),
            self.repo.clone(),
            self.import_store(&self.settings)?,
        );
        Ok(garnet_repo::bind_workspace(scope, heads, search))
    }
    fn loader(&self, settings: &UserSettings, heads: Heads) -> Result<RepoLoader> {
        let handle = futures::executor::block_on(self.repo.open_workspace(&heads.id()))?;
        garnet_repo::repo_loader(settings, self.repo.clone(), handle, None)
    }
    fn import_store(&self, settings: &UserSettings) -> Result<Arc<Store>> {
        Ok(self.loader(settings, Heads::Trunk)?.store().clone())
    }
    fn aliases(&self) -> Arc<dyn garnet_repo::records::CommitAliases> {
        self.repo.commit_aliases()
    }
    async fn list(&self) -> Result<Vec<WorkspaceInfo>> {
        self.repo.list_workspaces().await
    }
    async fn fork(&self, name: String, source: WorkspaceId) -> Result<WorkspaceInfo> {
        let heads = self
            .repo
            .open_workspace(&source)
            .await?
            .get_op_heads()
            .await?;
        if heads.len() != 1 {
            return Err("Cannot fork divergent workspace heads".into());
        }
        self.repo
            .create_workspace(&name, &heads, CreateMode::New)
            .await
    }
    async fn abandon(&self, id: WorkspaceId) -> Result<()> {
        self.repo.abandon_workspace(id).await
    }
    async fn create_from_trunk(&self, name: String) -> Result<()> {
        let heads = self.repo.trunk().get_op_heads().await?;
        if heads.len() != 1 {
            return Err("Cannot create from divergent trunk heads".into());
        }
        self.repo
            .create_workspace(&name, &heads, CreateMode::New)
            .await?;
        Ok(())
    }
    async fn index_admin(
        &self,
        id: jj_lib::op_store::OperationId,
        action: garnet_repo::index::IndexAction,
    ) -> Result<garnet_repo::index::IndexStats> {
        let loader = self.loader(&self.settings, Heads::Trunk)?;
        let op = loader.load_operation(&id).await?;
        self.repo.index_admin(&op, loader.store(), action).await
    }
}
