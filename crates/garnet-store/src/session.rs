//! Direct repository session for commands given an explicit store URL.
mod loader;
pub use loader::{session_loader, store_state_dir, with_workspace};

struct SelectedRepository {
    inner: Arc<dyn CommandRepository>,
    id: WorkspaceId,
}
#[async_trait(?Send)]
impl CommandRepository for SelectedRepository {
    async fn edit_checkout(
        &self,
        workspace: WorkspaceId,
        edit: garnet_repo::checkout_edit::Edit,
    ) -> Result<garnet_repo::checkout_edit::Updated> {
        self.inner.edit_checkout(workspace, edit).await
    }
    fn current_workspace(&self) -> Option<WorkspaceId> {
        Some(self.id)
    }
    async fn edit_file(
        &self,
        workspace: WorkspaceId,
        edit: garnet_repo::file_edit::FileEdit,
    ) -> Result<garnet_repo::file_edit::Saved> {
        self.inner.edit_file(workspace, edit).await
    }
    async fn workspace(&self, scope: Heads) -> Result<Arc<dyn garnet_repo::Workspace>> {
        self.inner.workspace(scope).await
    }
    async fn index_admin(
        &self,
        op: jj_lib::op_store::OperationId,
        action: garnet_repo::index::IndexAction,
    ) -> Result<garnet_repo::index::IndexStats> {
        self.inner.index_admin(op, action).await
    }
    fn loader(&self, settings: &UserSettings, heads: Heads) -> Result<RepoLoader> {
        self.inner.loader(settings, heads)
    }
    fn import_store(&self, settings: &UserSettings) -> Result<Arc<Store>> {
        self.inner.import_store(settings)
    }
    fn import_writer(&self) -> Arc<dyn garnet_repo::BaseObjectWriter> {
        self.inner.import_writer()
    }
    fn aliases(&self) -> Arc<dyn garnet_repo::records::CommitAliases> {
        self.inner.aliases()
    }
    async fn list(&self) -> Result<Vec<WorkspaceInfo>> {
        self.inner.list().await
    }
    async fn create_workspace(&self, name: String) -> Result<WorkspaceInfo> {
        self.inner.create_workspace(name).await
    }
    async fn fork(&self, name: String, source: WorkspaceId) -> Result<WorkspaceInfo> {
        self.inner.fork(name, source).await
    }
    async fn abandon(&self, id: WorkspaceId) -> Result<()> {
        self.inner.abandon(id).await
    }
}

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
    fn root_loader(&self, settings: &UserSettings) -> Result<RepoLoader> {
        garnet_repo::repo_loader(
            settings,
            self.repo.clone(),
            Arc::new(crate::op_heads::RootHeads),
            None,
        )
    }
    fn open(url: &str, state: &Path, settings: &UserSettings) -> Result<Self> {
        Ok(Self {
            repo: Arc::new(ObjectStoreRepository::from_url(url, state)?),
            settings: settings.clone(),
        })
    }
}
#[async_trait(?Send)]
impl CommandRepository for Direct {
    async fn edit_checkout(
        &self,
        workspace: WorkspaceId,
        edit: garnet_repo::checkout_edit::Edit,
    ) -> Result<garnet_repo::checkout_edit::Updated> {
        garnet_repo::checkout_edit::apply(
            &self.loader(&self.settings, workspace.into())?,
            workspace,
            edit,
        )
        .await
    }
    async fn edit_file(
        &self,
        workspace: garnet_repo::WorkspaceId,
        edit: garnet_repo::file_edit::FileEdit,
    ) -> Result<garnet_repo::file_edit::Saved> {
        garnet_repo::file_edit::save(
            &self.loader(&self.settings, workspace.into())?,
            workspace,
            edit,
            Some(self.repo.as_ref()),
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
        Ok(self.root_loader(settings)?.store().clone())
    }
    fn import_writer(&self) -> Arc<dyn garnet_repo::BaseObjectWriter> {
        self.repo.clone()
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
    async fn create_workspace(&self, name: String) -> Result<WorkspaceInfo> {
        let base = initial_operation(&self.root_loader(&self.settings)?, &name).await?;
        self.repo
            .create_workspace(&name, &[base], CreateMode::New)
            .await
    }
    async fn index_admin(
        &self,
        id: jj_lib::op_store::OperationId,
        action: garnet_repo::index::IndexAction,
    ) -> Result<garnet_repo::index::IndexStats> {
        let loader = self.root_loader(&self.settings)?;
        let op = loader.load_operation(&id).await?;
        self.repo.index_admin(&op, loader.store(), action).await
    }
}

/// Build a complete initial view before the workspace ID becomes visible.
pub async fn initial_operation(
    loader: &RepoLoader,
    name: &str,
) -> Result<jj_lib::op_store::OperationId> {
    use jj_lib::{ref_name::WorkspaceName, repo::Repo as _};
    let root = loader
        .load_operation(loader.op_store().root_operation_id())
        .await?;
    let repo = loader.load_at(&root).await?;
    let mut tx = repo.start_transaction();
    tx.set_workspace_name(WorkspaceName::DEFAULT);
    tx.repo_mut()
        .check_out(
            WorkspaceName::DEFAULT.to_owned(),
            &repo.store().root_commit(),
        )
        .await?;
    Ok(tx
        .write(format!("create workspace {name}"))
        .await?
        .leave_unpublished()
        .op_id()
        .clone())
}
