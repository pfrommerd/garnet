//! What an application does with an open repository beyond the store traits,
//! and the session that does it directly against an object store.
mod binding;
pub mod checkout;
mod loader;
pub use binding::BoundWorkspace;
pub use checkout::NoWorkingCopy;
pub use garnet_search::Heads;
pub use loader::{detached_workspace, store_state_dir};

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use garnet_core::{
    CreateMode, HeadLog, Jj, JjCheckout, JjId, OperationStore as _, Repository, RepositoryExt as _,
    Result, RootHeads, WorkspaceId, WorkspaceInfo, WorkspaceManager,
};
use jj_lib::op_store::OperationId;
use jj_lib::{repo::RepoLoader, settings::UserSettings, store::Store};

use crate::checkout_edit::{Edit, Updated};
use crate::file_edit::{FileEdit, Saved};
use crate::index::{IndexAction, IndexStats};
use crate::repository::{ObjectStoreRepository, StoreRepository};

/// A repository opened by an application, and the checkout beside it if there
/// is one. Edits and new workspaces are made the same way over every
/// transport: through the repository, with the checkout following.
pub trait Session: Send + Sync + 'static {
    type Repository: Repository
        + garnet_core::JjOperationStore
        + crate::native::NativeBackend
        + WorkspaceManager<WorkspaceId = WorkspaceId, Heads: HeadLog<OperationId: JjId<OperationId>>>;
    type WorkingCopy: JjCheckout<WorkspaceId = WorkspaceId>;

    fn repository(&self) -> &Arc<Self::Repository>;
    /// The files checked out beside the repository, if any.
    fn working_copy(&self) -> Option<&Arc<Self::WorkingCopy>> {
        None
    }
    /// The workspace commands act on: one the caller selected, else the one
    /// checked out.
    fn current_workspace(&self) -> Option<WorkspaceId>;
    /// jj's loader over the heads of `heads`.
    fn loader(&self, settings: &UserSettings, heads: Heads) -> Result<RepoLoader>;
    /// A jj object store that belongs to no workspace.
    fn import_store(&self, settings: &UserSettings) -> Result<Arc<Store>>;
    fn search(&self, scope: Heads) -> impl Future<Output = Result<BoundWorkspace>>;
    fn edit_checkout(
        &self,
        settings: &UserSettings,
        workspace: WorkspaceId,
        edit: Edit,
    ) -> impl Future<Output = Result<Updated>> {
        async move {
            let loader = self.loader(settings, workspace.into())?;
            checkout::edit(self.working_copy(), &loader, workspace, async || {
                let updated = crate::checkout_edit::apply(&loader, workspace, edit).await?;
                let moved = (Some(updated.checkout.clone()), updated.operation.clone());
                Ok((updated, moved.0, moved.1))
            })
            .await
        }
    }
    fn edit_file(
        &self,
        settings: &UserSettings,
        workspace: WorkspaceId,
        edit: FileEdit,
    ) -> impl Future<Output = Result<Saved>> {
        async move {
            let loader = self.loader(settings, workspace.into())?;
            let writer = Some(self.repository().as_ref());
            checkout::edit(self.working_copy(), &loader, workspace, async || {
                let saved = crate::file_edit::save(&loader, workspace, edit, writer).await?;
                let moved = (saved.checkout.clone(), saved.operation.clone());
                Ok((saved, moved.0, moved.1))
            })
            .await
        }
    }
    /// Whether this session can publish a workspace called `name`.
    fn check_workspace_name(&self, _name: &str) -> Result<()> {
        Ok(())
    }
    /// Publish an empty workspace.
    fn create_workspace(
        &self,
        settings: &UserSettings,
        name: String,
    ) -> impl Future<Output = Result<WorkspaceInfo>> {
        async move {
            self.check_workspace_name(&name)?;
            let repo = self.repository();
            let root = RootHeads(repo.root_operation_id().clone());
            let loader = repo.loader(settings, Arc::new(root), None)?;
            let base = initial_operation(&loader, &name).await?;
            repo.create_workspace(&name, &[JjId::from_jj(base)], CreateMode::New)
                .await
        }
    }
    /// Publish a workspace at the heads of `source`, including what was
    /// written to its files if they are checked out here.
    fn fork(
        &self,
        settings: &UserSettings,
        name: String,
        source: WorkspaceId,
    ) -> impl Future<Output = Result<WorkspaceInfo>> {
        async move {
            self.check_workspace_name(&name)?;
            if self.working_copy().is_some() {
                let loader = self.loader(settings, source.into())?;
                checkout::record(self.working_copy(), &loader, source).await?;
            }
            self.repository().fork_workspace(&name, source).await
        }
    }
    fn index_admin(
        &self,
        op: OperationId,
        action: IndexAction,
    ) -> impl Future<Output = Result<IndexStats>>;
}

/// A session straight against an object store, with no mount.
pub struct Direct {
    pub repo: Arc<ObjectStoreRepository>,
    /// `repo`'s stores, searching as the user of this session.
    user: Arc<StoreRepository>,
    selected: Option<WorkspaceId>,
    settings: UserSettings,
    root: PathBuf,
}
impl Direct {
    pub fn open(url: &str, state: &Path, settings: &UserSettings) -> Result<Self> {
        let repo = Arc::new(ObjectStoreRepository::from_url(url, state)?);
        Ok(Self {
            user: Arc::new(as_user(&repo.repo, settings)),
            selected: None,
            repo,
            settings: settings.clone(),
            root: PathBuf::new(),
        })
    }
    /// The same store, with commands acting on workspace `id`.
    pub fn select(&self, id: WorkspaceId) -> Self {
        Self {
            repo: self.repo.clone(),
            user: self.user.clone(),
            selected: Some(id),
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
    type WorkingCopy = NoWorkingCopy;

    fn repository(&self) -> &Arc<StoreRepository> {
        &self.user
    }
    fn current_workspace(&self) -> Option<WorkspaceId> {
        self.selected
    }
    /// Without a secondary catalog nothing owns the `local/` names.
    fn check_workspace_name(&self, name: &str) -> Result<()> {
        if name.starts_with("local/") {
            return Err(
                "The local/ workspace prefix requires a mount with a secondary workspace provider"
                    .into(),
            );
        }
        Ok(())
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

/// `repo`, searching as the user `settings` describe.
fn as_user(repo: &StoreRepository, settings: &UserSettings) -> StoreRepository {
    let repo = repo.with_workspaces(repo.workspaces.clone());
    StoreRepository {
        data_index: Arc::new(repo.data_index.with_settings(settings)),
        ..repo
    }
}
