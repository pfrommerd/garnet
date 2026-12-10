//! What an application does with an open repository beyond the store traits,
//! and the session that does it directly against an object store.
mod loader;
pub use loader::{detached_workspace, store_state_dir};

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use garnet_core::data_index::{DataIndexStore, NoDataIndex};
use garnet_core::{
    CreateMode, HeadLog, Id as _, JjId, Repository, RepositoryExt as _, Result, RootHeads,
    WorkspaceManager,
};
use garnet_helpers::{CheckoutEdit, FileEdit, Saved, Updated};
use jj_lib::op_store::OperationId;
use jj_lib::{repo::RepoLoader, settings::UserSettings, store::Store};

use crate::index::{IndexAction, IndexStats};
use crate::repository::StoreRepository;
use crate::{WorkspaceId, WorkspaceInfo, ids};

/// A repository opened by an application. Edits and new workspaces are made
/// the same way over every transport: through the repository. A mount that
/// shows a workspace commits its files when the workspace's heads are read
/// and follows them when they move, so nothing here knows about checkouts.
pub trait Session: Send + Sync + 'static {
    type Repository: Repository
        + garnet_core::JjOperationStore
        + crate::native::NativeBackend
        + garnet_core::AliasStore<RecordId = crate::RecordId>
        + WorkspaceManager<WorkspaceId = WorkspaceId, Heads: HeadLog<OperationId: JjId<OperationId>>>;

    fn repository(&self) -> &Arc<Self::Repository>;
    /// The workspace commands act on: one the caller selected, else the one
    /// checked out.
    fn current_workspace(&self) -> Option<WorkspaceId>;
    /// jj's loader over the heads of `workspace`.
    fn loader(&self, settings: &UserSettings, workspace: WorkspaceId) -> Result<RepoLoader>;
    /// A jj object store that belongs to no workspace.
    fn import_store(&self, settings: &UserSettings) -> Result<Arc<Store>>;
    fn edit_checkout(
        &self,
        settings: &UserSettings,
        workspace: WorkspaceId,
        edit: CheckoutEdit,
    ) -> impl Future<Output = Result<Updated>> {
        async move { edit.apply(&self.loader(settings, workspace)?).await }
    }
    fn edit_file(
        &self,
        settings: &UserSettings,
        workspace: WorkspaceId,
        edit: FileEdit,
    ) -> impl Future<Output = Result<Saved>> {
        async move {
            let loader = self.loader(settings, workspace)?;
            edit.apply_through(&loader, self.repository().as_ref())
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
            let root =
                RootHeads(<Self::Repository as garnet_core::OperationStore>::OperationId::root());
            let loader = repo.loader(settings, Arc::new(root), None)?;
            let base = initial_operation(&loader, &name).await?;
            repo.create_workspace(&name, &[JjId::from_jj(base)], CreateMode::New)
                .await
        }
    }
    /// Publish a workspace at the heads of `source`.
    fn fork(
        &self,
        name: String,
        source: WorkspaceId,
    ) -> impl Future<Output = Result<WorkspaceInfo>> {
        async move {
            self.check_workspace_name(&name)?;
            self.repository().fork_workspace(&name, source).await
        }
    }
    fn index_admin(
        &self,
        op: OperationId,
        action: IndexAction,
    ) -> impl Future<Output = Result<IndexStats>>;
}

/// A data index a store's repository can be searched through.
pub trait DirectIndex:
    DataIndexStore<WorkspaceId, ids::OperationId, ids::CommitId, ids::ChangeId>
    + std::fmt::Debug
    + 'static
{
}
impl<D> DirectIndex for D where
    D: DataIndexStore<WorkspaceId, ids::OperationId, ids::CommitId, ids::ChangeId>
        + std::fmt::Debug
        + 'static
{
}

/// A session straight against an object store, with no mount.
pub struct Direct<D = NoDataIndex> {
    pub repo: Arc<StoreRepository<D>>,
    url: String,
    /// Where the store's local state is kept.
    state: PathBuf,
    selected: Option<WorkspaceId>,
    settings: UserSettings,
    root: PathBuf,
}
impl Direct {
    /// Open the store at `url` without search.
    pub fn open(url: &str, state: &Path, settings: &UserSettings) -> Result<Self> {
        let repo = Arc::new(crate::open(url, state)?);
        Ok(Self::new(repo, url, state, settings))
    }
}
impl<D> Direct<D> {
    /// A session on `repo`, the repository of the store at `url` whose local
    /// state is in `state`.
    pub fn new(
        repo: Arc<StoreRepository<D>>,
        url: &str,
        state: &Path,
        settings: &UserSettings,
    ) -> Self {
        Self {
            repo,
            url: url.to_owned(),
            state: state.to_owned(),
            selected: None,
            settings: settings.clone(),
            root: PathBuf::new(),
        }
    }
    /// The same store, with commands acting on workspace `id`.
    pub fn select(&self, id: WorkspaceId) -> Self {
        Self {
            repo: self.repo.clone(),
            url: self.url.clone(),
            state: self.state.clone(),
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
        &self.url
    }
}
impl<D: DirectIndex> Direct<D> {
    fn root_loader(&self, settings: &UserSettings) -> Result<RepoLoader> {
        let root = RootHeads(ids::OperationId::root());
        self.repo.loader(settings, Arc::new(root), None)
    }
}
impl<D: DirectIndex> Session for Direct<D> {
    type Repository = StoreRepository<D>;

    fn repository(&self) -> &Arc<StoreRepository<D>> {
        &self.repo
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
    fn loader(&self, settings: &UserSettings, workspace: WorkspaceId) -> Result<RepoLoader> {
        let handle = futures::executor::block_on(self.repo.open_workspace(workspace))?;
        self.repo.loader(settings, handle, None)
    }
    fn import_store(&self, settings: &UserSettings) -> Result<Arc<Store>> {
        Ok(self.root_loader(settings)?.store().clone())
    }
    async fn index_admin(&self, id: OperationId, action: IndexAction) -> Result<IndexStats> {
        let loader = self.root_loader(&self.settings)?;
        let op = loader.load_operation(&id).await?;
        (self.repo.graph_index)
            .admin(&op, loader.store(), action)
            .await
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
