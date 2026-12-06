//! A single socket connection binds the checkout, repository, and mount controls.
use super::{
    Connection, DaemonAliases, DaemonBackend, DaemonOpHeadsStore, DaemonOpStore, DaemonWorkingCopy,
    DaemonWorkspaces, index::SocketIndex,
};
use crate::{STORE_NAME, socket_path};
use async_trait::async_trait;
use garnet_core::{
    CompositeRepository, Jj, RepositoryExt as _, Result, WorkspaceFilter, WorkspaceId,
    WorkspaceInfo,
};
use garnet_store::checkout_edit::{Edit, Updated};
use garnet_store::file_edit::{FileEdit, Saved};
use garnet_store::index::{IndexAction, IndexStats};
use garnet_store::session::{BoundWorkspace, Heads, Session};
use jj_lib::op_store::OperationId;
use jj_lib::{
    backend::BackendLoadError,
    file_util::PathError,
    ref_name::WorkspaceName,
    repo::{RepoLoader, StoreFactories, StoreLoadError},
    settings::UserSettings,
    store::Store,
    workspace::{WorkingCopyFactories, Workspace, WorkspaceLoadError, WorkspaceLoader},
};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

#[derive(Debug, thiserror::Error)]
#[error("no workspace selected.")]
pub struct NoWorkspaceSelected;

use garnet_search::{Batches, CommitHit, CommitQuery, FileHit, FileQuery, Page};
struct SearchClient {
    conn: Arc<Connection>,
    scope: Heads,
}
#[async_trait]
impl Batches for SearchClient {
    async fn file_batch(&self, q: FileQuery) -> Result<Page<FileHit>> {
        let scope = self.scope;
        Ok(self
            .conn
            .call(move |c, x| async move { c.search_files(x, scope, q).await })
            .await?)
    }
    async fn commit_batch(&self, q: CommitQuery) -> Result<Page<CommitHit>> {
        let scope = self.scope;
        Ok(self
            .conn
            .call(move |c, x| async move { c.search_commits(x, scope, q).await })
            .await?)
    }
}

/// The repository as a mount daemon serves it.
pub type DaemonRepository = CompositeRepository<
    DaemonBackend,
    DaemonOpStore,
    DaemonWorkspaces,
    DaemonAliases,
    SocketIndex,
    SocketDataIndex,
>;

#[derive(Clone)]
pub struct Client {
    root: PathBuf,
    repo_path: PathBuf,
    repo: Arc<DaemonRepository>,
    conn: Arc<Connection>,
}
impl Client {
    /// Connect to the daemon serving the mount at `root`.
    pub fn connect(root: &Path) -> std::result::Result<Self, WorkspaceLoadError> {
        let socket = socket_path(root);
        if !socket.exists() {
            return Err(WorkspaceLoadError::NoWorkspaceHere(root.to_owned()));
        }
        let conn = Connection::connect(&socket).map_err(|e| PathError {
            path: socket,
            source: std::io::Error::other(e),
        })?;
        let cache = std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| std::env::var_os("HOME").map(|p| PathBuf::from(p).join(".cache")))
            .ok_or_else(|| PathError {
                path: root.into(),
                source: std::io::Error::other("Cannot locate user cache directory"),
            })?;
        let repo_path = cache
            .join("garnet/client")
            .join(garnet_store::gitfmt::hex(&conn.info().cache_key));
        std::fs::create_dir_all(&repo_path).map_err(|source| PathError {
            path: repo_path.clone(),
            source,
        })?;
        let backend = DaemonBackend::new(conn.clone());
        let objects = Jj(Arc::new(backend.clone())).into_read_store();
        let index = SocketIndex::new(conn.clone(), objects).map_err(|source| PathError {
            path: repo_path.clone(),
            source,
        })?;
        Ok(Self {
            root: root.into(),
            repo_path,
            repo: Arc::new(CompositeRepository::new(
                backend,
                DaemonOpStore::new(conn.clone()),
                DaemonWorkspaces::new(conn.clone()),
                DaemonAliases::new(conn.clone()),
                Arc::new(index),
                Arc::new(SocketDataIndex(conn.clone())),
            )),
            conn,
        })
    }
    pub fn store_url(&self) -> &str {
        &self.conn.info().store_url
    }
    /// The workspace the mount serves, whichever one is selected.
    pub fn mounted(&self) -> Option<WorkspaceId> {
        self.conn.info().workspace_id
    }
    /// The same connection, with commands acting on workspace `id`.
    pub fn select(&self, id: WorkspaceId) -> Self {
        let workspaces = DaemonWorkspaces::new(self.conn.clone()).select(id);
        Self {
            repo: Arc::new(self.repo.with_workspaces(workspaces)),
            ..self.clone()
        }
    }
    /// Whether the mount serves a commit rather than a workspace.
    pub fn detached(&self) -> bool {
        self.conn.info().detached
    }
    /// Workspaces of another store the daemon can reach.
    pub async fn list_in_store(&self, store: String) -> Result<Vec<WorkspaceInfo>> {
        Ok(self
            .conn
            .call(move |c, x| async move {
                c.list_workspaces(x, Some(store), WorkspaceFilter::All)
                    .await
            })
            .await?)
    }
    /// Change which workspace the daemon serves at its mount.
    pub async fn switch(
        &self,
        id: WorkspaceId,
        store: Option<String>,
        revision: Option<String>,
    ) -> Result<WorkspaceInfo> {
        Ok(self
            .conn
            .call(move |c, x| async move { c.switch_workspace(x, id, store, revision).await })
            .await?)
    }
}
impl WorkspaceLoader for Client {
    fn workspace_root(&self) -> &Path {
        &self.root
    }
    fn repo_path(&self) -> &Path {
        &self.repo_path
    }
    fn get_working_copy_type(&self) -> std::result::Result<String, StoreLoadError> {
        Ok(STORE_NAME.into())
    }
    fn load(
        &self,
        settings: &UserSettings,
        _: &StoreFactories,
        _: &WorkingCopyFactories,
    ) -> std::result::Result<Workspace, WorkspaceLoadError> {
        let err = |e: garnet_core::Error| StoreLoadError::Backend(BackendLoadError::new(e));
        let id = self
            .mounted()
            .ok_or_else(|| err(Box::new(NoWorkspaceSelected)))?;
        let loader = self.loader(settings, Heads::Workspace(id)).map_err(err)?;
        let wc = DaemonWorkingCopy::load(self.conn.clone(), loader.store().clone())?;
        Ok(Workspace::new(
            &self.root,
            self.repo_path.clone(),
            Box::new(wc),
            loader,
        )?)
    }
}
impl Session for Client {
    type Repository = DaemonRepository;

    fn repository(&self) -> &Arc<DaemonRepository> {
        &self.repo
    }
    async fn edit_checkout(&self, workspace: WorkspaceId, edit: Edit) -> Result<Updated> {
        Ok(self
            .conn
            .call(move |c, x| async move { c.edit_checkout(x, workspace, edit).await })
            .await?)
    }
    async fn edit_file(&self, workspace: WorkspaceId, edit: FileEdit) -> Result<Saved> {
        Ok(self
            .conn
            .call(move |c, x| async move { c.edit_file(x, workspace, edit).await })
            .await?)
    }
    async fn search(&self, scope: Heads) -> Result<BoundWorkspace> {
        let heads = Arc::new(Jj(Arc::new(DaemonOpHeadsStore::new(
            self.conn.clone(),
            scope,
        ))));
        let search = Arc::new(SearchClient {
            conn: self.conn.clone(),
            scope,
        });
        Ok(BoundWorkspace::new(scope, heads, search))
    }
    async fn index_admin(&self, op: OperationId, action: IndexAction) -> Result<IndexStats> {
        let op = crate::wire::Id::of(&op);
        Ok(self
            .conn
            .call(move |c, x| async move { c.index_admin(x, op, action).await })
            .await?)
    }
    fn loader(&self, settings: &UserSettings, heads: Heads) -> Result<RepoLoader> {
        let checkout = matches!(heads, Heads::Workspace(id) if Some(id) == self.mounted())
            .then_some((WorkspaceName::DEFAULT, self.root.as_path()));
        let heads = Arc::new(DaemonOpHeadsStore::new(self.conn.clone(), heads));
        self.repo.loader(settings, heads, checkout)
    }
    fn import_store(&self, settings: &UserSettings) -> Result<Arc<Store>> {
        Jj(Arc::new(DaemonBackend::for_import(self.conn.clone()))).into_store(settings)
    }
    async fn fork(&self, name: String, id: WorkspaceId) -> Result<WorkspaceInfo> {
        Ok(self
            .conn
            .call(move |c, x| async move { c.fork_workspace(x, name, id).await })
            .await?)
    }
    async fn create_workspace(&self, name: String) -> Result<WorkspaceInfo> {
        Ok(self
            .conn
            .call(move |c, x| async move { c.create_workspace(x, name).await })
            .await?)
    }
}

#[derive(Debug)]
pub struct SocketDataIndex(Arc<Connection>);

impl
    garnet_core::data_index::DataIndexStore<
        WorkspaceId,
        garnet_store::ids::CommitId,
        garnet_store::ids::ChangeId,
    > for SocketDataIndex
{
    fn search_files(
        &self,
        workspace: WorkspaceId,
        query: garnet_core::data_index::FileQuery<garnet_store::ids::CommitId>,
    ) -> garnet_core::data_index::Results<
        '_,
        garnet_core::data_index::FileHit<garnet_store::ids::CommitId>,
        garnet_store::ids::CommitId,
    > {
        use futures::StreamExt as _;
        use garnet_core::JjId as _;
        use garnet_search::Search as _;
        Box::pin(async_stream::try_stream! {
            let search = SearchClient { conn: self.0.clone(), scope: workspace.into() };
            let mut entries = garnet_store::data_index::FileResults::typed(search.search_files(query.try_map_commit(|id| garnet_search::SearchCommitId::try_from(id.as_jj()))?));
            while let Some(entry) = entries.next().await { yield entry?; }
        })
    }
    fn search_commits(
        &self,
        workspace: WorkspaceId,
        query: garnet_core::data_index::CommitQuery<
            garnet_store::ids::CommitId,
            garnet_store::ids::ChangeId,
        >,
    ) -> garnet_core::data_index::Results<
        '_,
        garnet_core::data_index::CommitHit<
            garnet_store::ids::CommitId,
            garnet_store::ids::ChangeId,
        >,
        garnet_store::ids::CommitId,
    > {
        use futures::StreamExt as _;
        use garnet_core::JjId as _;
        use garnet_search::Search as _;
        Box::pin(async_stream::try_stream! {
            let search = SearchClient { conn: self.0.clone(), scope: workspace.into() };
            let mut entries = garnet_store::data_index::CommitResults::typed(search.search_commits(query.try_map_ids(|id| garnet_search::SearchCommitId::try_from(id.as_jj()))?));
            while let Some(entry) = entries.next().await { yield entry?; }
        })
    }
}
