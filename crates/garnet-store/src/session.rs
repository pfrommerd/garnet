//! What an application does with an open repository beyond the store traits,
//! and the session that does it directly against an object store.
mod binding;
mod loader;
pub use binding::BoundWorkspace;
pub use garnet_search::Heads;
pub use loader::{detached_workspace, store_state_dir};

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use garnet_core::{
    CreateMode, HeadLog as _, Jj, Repository, RepositoryExt as _, Result, RootHeads, WorkspaceId,
    WorkspaceInfo, WorkspaceManager,
};
use jj_lib::op_store::OperationId;
use jj_lib::{repo::RepoLoader, settings::UserSettings, store::Store};

use crate::checkout_edit::{Edit, Updated};
use crate::file_edit::{FileEdit, Saved};
use crate::index::{IndexAction, IndexStats};
use crate::repository::{ObjectStoreRepository, StoreRepository};

/// A repository opened by an application. The two transports, an object store
/// and a mount daemon, differ in everything here: who searches, who applies an
/// edit, and who chooses the base of a new workspace.
pub trait Session: Send + Sync + 'static {
    type Repository: Repository
        + garnet_core::JjOperationStore
        + crate::native::NativeBackend
        + WorkspaceManager<WorkspaceId = WorkspaceId>;

    fn repository(&self) -> &Arc<Self::Repository>;
    /// The workspace this session is attached to, if any.
    fn current_workspace(&self) -> Option<WorkspaceId> {
        self.repository().current_workspace()
    }
    /// jj's loader over the heads of `heads`.
    fn loader(&self, settings: &UserSettings, heads: Heads) -> Result<RepoLoader>;
    /// A jj object store that belongs to no workspace.
    fn import_store(&self, settings: &UserSettings) -> Result<Arc<Store>>;
    fn search(&self, scope: Heads) -> impl Future<Output = Result<BoundWorkspace>>;
    fn edit_checkout(
        &self,
        workspace: WorkspaceId,
        edit: Edit,
    ) -> impl Future<Output = Result<Updated>>;
    fn edit_file(
        &self,
        workspace: WorkspaceId,
        edit: FileEdit,
    ) -> impl Future<Output = Result<Saved>>;
    fn create_workspace(&self, name: String) -> impl Future<Output = Result<WorkspaceInfo>>;
    fn fork(
        &self,
        name: String,
        source: WorkspaceId,
    ) -> impl Future<Output = Result<WorkspaceInfo>>;
    fn index_admin(
        &self,
        op: OperationId,
        action: IndexAction,
    ) -> impl Future<Output = Result<IndexStats>>;
}

/// A session straight against an object store, with no mount.
pub struct Direct {
    pub repo: Arc<ObjectStoreRepository>,
    /// `repo`'s stores, opened on the selected workspace if there is one.
    selected: Arc<StoreRepository>,
    settings: UserSettings,
    root: PathBuf,
}
impl Direct {
    pub fn open(url: &str, state: &Path, settings: &UserSettings) -> Result<Self> {
        let repo = Arc::new(ObjectStoreRepository::from_url(url, state)?);
        Ok(Self {
            selected: Arc::new(as_user(&repo.repo, repo.repo.workspaces.clone(), settings)),
            repo,
            settings: settings.clone(),
            root: PathBuf::new(),
        })
    }
    /// The same store, with commands acting on workspace `id`.
    pub fn select(&self, id: WorkspaceId) -> Self {
        let workspaces = self.repo.repo.workspaces.clone().select(id);
        Self {
            repo: self.repo.clone(),
            selected: Arc::new(as_user(&self.repo.repo, workspaces, &self.settings)),
            settings: self.settings.clone(),
            root: self.root.clone(),
        }
    }
    /// The directory commands run in. Nothing is checked out there.
    pub fn at(mut self, root: &Path) -> Self {
        self.root = root.into();
        self
    }
    pub fn store_url(&self) -> &str {
        self.repo.live_url()
    }
    fn root_loader(&self, settings: &UserSettings) -> Result<RepoLoader> {
        let root = RootHeads(crate::S3OpStore::root_operation_id_value());
        (self.repo.repo).loader(settings, Arc::new(root), None)
    }
}
impl Session for Direct {
    type Repository = StoreRepository;

    fn repository(&self) -> &Arc<StoreRepository> {
        &self.selected
    }
    fn loader(&self, settings: &UserSettings, heads: Heads) -> Result<RepoLoader> {
        let handle = futures::executor::block_on(self.repo.repo.open_workspace(heads.id()))?;
        (self.repo.repo).loader(settings, handle, None)
    }
    fn import_store(&self, settings: &UserSettings) -> Result<Arc<Store>> {
        Ok(self.root_loader(settings)?.store().clone())
    }
    async fn search(&self, scope: Heads) -> Result<BoundWorkspace> {
        let heads = Arc::new(Jj(self.repo.repo.open_workspace(scope.id()).await?));
        let loader = self.loader(&self.settings, scope)?;
        let search = self.repo.search.bind(scope, heads.clone(), loader);
        Ok(BoundWorkspace::new(scope, heads, search))
    }
    async fn edit_checkout(&self, workspace: WorkspaceId, edit: Edit) -> Result<Updated> {
        let loader = self.loader(&self.settings, workspace.into())?;
        crate::checkout_edit::apply(&loader, workspace, edit).await
    }
    async fn edit_file(&self, workspace: WorkspaceId, edit: FileEdit) -> Result<Saved> {
        let loader = self.loader(&self.settings, workspace.into())?;
        crate::file_edit::save(&loader, workspace, edit, Some(&self.repo.repo.backend)).await
    }
    async fn create_workspace(&self, name: String) -> Result<WorkspaceInfo> {
        let base = initial_operation(&self.root_loader(&self.settings)?, &name).await?;
        self.repo
            .create_workspace(&name, &[base.into()], CreateMode::New)
            .await
    }
    async fn fork(&self, name: String, source: WorkspaceId) -> Result<WorkspaceInfo> {
        let heads = self.repo.repo.open_workspace(source).await?.heads().await?;
        if heads.len() != 1 {
            return Err("Cannot fork divergent workspace heads".into());
        }
        self.repo
            .create_workspace(&name, &heads, CreateMode::New)
            .await
    }
    async fn index_admin(&self, id: OperationId, action: IndexAction) -> Result<IndexStats> {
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

/// `repo` under another catalog, searching as the user `settings` describe.
fn as_user(
    repo: &StoreRepository,
    workspaces: crate::workspaces::ObjectWorkspaceProvider,
    settings: &UserSettings,
) -> StoreRepository {
    let repo = repo.with_workspaces(workspaces);
    StoreRepository {
        data_index: Arc::new(repo.data_index.with_settings(settings)),
        ..repo
    }
}
