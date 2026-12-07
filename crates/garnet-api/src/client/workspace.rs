//! One client binds a repository and the checkout mounted beside it.
use super::{
    CheckoutConnection, DaemonAliases, DaemonBackend, DaemonOpHeadsStore, DaemonOpStore,
    DaemonWorkspaces, RepoConnection, SocketWorkingCopy, index::SocketIndex,
};
use crate::{STORE_NAME, checkout_socket_path, repository_socket_path};
use async_trait::async_trait;
use garnet_core::{
    CompositeRepository, Jj, JjWorkingCopy, RepositoryExt as _, Result, RootHeads,
    WorkingCopy as _, WorkspaceFilter, WorkspaceId, WorkspaceInfo,
};
use garnet_store::ids;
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

use garnet_search::{Batches, Page, SearchOperationId, SearchQuery};
struct SearchClient {
    conn: Arc<RepoConnection>,
    workspace: WorkspaceId,
}
#[async_trait]
impl Batches for SearchClient {
    async fn batch(&self, operation: Option<SearchOperationId>, q: SearchQuery) -> Result<Page> {
        let workspace = self.workspace;
        Ok(self
            .conn
            .call(move |c, x| async move { c.search(x, workspace, operation, q).await })
            .await?)
    }
}

/// A repository as its socket serves it.
pub type DaemonRepository = CompositeRepository<
    DaemonBackend,
    DaemonOpStore,
    DaemonWorkspaces,
    DaemonAliases,
    SocketIndex,
    SocketDataIndex,
>;

/// What the checkout showed when the client connected.
type Mounted = garnet_core::WorkingCopyState<WorkspaceId, ids::OperationId, ids::TreeId>;

#[derive(Clone)]
pub struct Client {
    root: PathBuf,
    repo_path: PathBuf,
    repo: Arc<DaemonRepository>,
    conn: Arc<RepoConnection>,
    checkout_conn: Arc<CheckoutConnection>,
    /// jj's working copy, on `checkout_conn`: to the mount, this process is
    /// one command for as long as it is connected.
    checkout: Arc<SocketWorkingCopy>,
    /// The working copy edits go through, each as a command of its own, so
    /// that a process that stays connected does not hold the mount still.
    edits: Arc<SocketWorkingCopy>,
    mounted: Arc<Mounted>,
    /// A workspace chosen over the mounted one.
    selected: Option<WorkspaceId>,
}
impl Client {
    /// Connect to the repository and the checkout served at the mount `root`.
    pub fn connect(root: &Path) -> std::result::Result<Self, WorkspaceLoadError> {
        let (repository, checkout) = (repository_socket_path(root), checkout_socket_path(root));
        if !repository.exists() || !checkout.exists() {
            return Err(WorkspaceLoadError::NoWorkspaceHere(root.to_owned()));
        }
        let failed = |path: &Path| {
            let path = path.to_owned();
            move |e| PathError {
                path,
                source: std::io::Error::other(e),
            }
        };
        let conn = RepoConnection::connect(&repository).map_err(failed(&repository))?;
        let checkout_conn = CheckoutConnection::connect(&checkout).map_err(failed(&checkout))?;
        let edits = Arc::new(SocketWorkingCopy::per_lock(&checkout));
        let checkout = Arc::new(SocketWorkingCopy::new(checkout_conn.clone()));
        let mounted = pollster::block_on(checkout.state()).map_err(|e| PathError {
            path: checkout_conn.socket_path().to_owned(),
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
        let data_index = SocketDataIndex {
            conn: conn.clone(),
            mounted: (mounted.detached)
                .then(|| mounted.workspace.map(|id| (id, mounted.operation.clone())))
                .flatten(),
        };
        Ok(Self {
            root: root.into(),
            repo_path,
            repo: Arc::new(CompositeRepository::new(
                DaemonBackend::new(conn.clone()),
                DaemonOpStore::new(conn.clone()),
                DaemonWorkspaces::new(conn.clone()),
                DaemonAliases::new(conn.clone()),
                Arc::new(SocketIndex::new(conn.clone())),
                Arc::new(data_index),
            )),
            conn,
            checkout_conn,
            checkout,
            edits,
            mounted: Arc::new(mounted),
            selected: None,
        })
    }
    pub fn store_url(&self) -> &str {
        &self.conn.info().store_url
    }
    /// The workspace the mount serves, whichever one is selected.
    pub fn mounted(&self) -> Option<WorkspaceId> {
        self.mounted.workspace
    }
    /// The same connections, with commands acting on workspace `id`.
    pub fn select(&self, id: WorkspaceId) -> Self {
        Self {
            selected: Some(id),
            ..self.clone()
        }
    }
    /// Whether the mount serves a commit rather than a workspace.
    pub fn detached(&self) -> bool {
        self.mounted.detached
    }
    pub fn repository_connection(&self) -> &Arc<RepoConnection> {
        &self.conn
    }
    pub fn checkout_connection(&self) -> &Arc<CheckoutConnection> {
        &self.checkout_conn
    }
    /// Workspaces of another store the mount can reach.
    pub async fn list_in_store(&self, store: String) -> Result<Vec<WorkspaceInfo>> {
        Ok(self
            .checkout_connection()
            .call(
                move |c, x| async move { c.list_workspaces(x, store, WorkspaceFilter::All).await },
            )
            .await?)
    }
    /// Change which workspace the mount shows.
    pub async fn switch(
        &self,
        id: WorkspaceId,
        store: Option<String>,
        revision: Option<String>,
    ) -> Result<WorkspaceInfo> {
        Ok(self
            .checkout_connection()
            .call(move |c, x| async move { c.switch_workspace(x, id, store, revision).await })
            .await?)
    }
    /// Ask the mount to take a final snapshot, unmount and exit.
    pub async fn shutdown(&self) -> Result<()> {
        Ok(self
            .checkout_connection()
            .call(move |c, x| async move { c.shutdown(x).await })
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
        let wc = pollster::block_on(JjWorkingCopy::load(
            self.checkout.clone(),
            loader.store().clone(),
        ))
        .map_err(err)?;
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
    type WorkingCopy = SocketWorkingCopy;

    fn repository(&self) -> &Arc<DaemonRepository> {
        &self.repo
    }
    fn working_copy(&self) -> Option<&Arc<SocketWorkingCopy>> {
        Some(&self.edits)
    }
    fn current_workspace(&self) -> Option<WorkspaceId> {
        self.selected.or(self.mounted())
    }
    async fn search(&self, scope: Heads) -> Result<BoundWorkspace> {
        let heads = Arc::new(Jj(Arc::new(DaemonOpHeadsStore::new(
            self.conn.clone(),
            scope.id(),
        ))));
        let search = Arc::new(SearchClient {
            conn: self.conn.clone(),
            workspace: scope.id(),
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
        let mounted = Some(heads.id()) == self.mounted();
        let checkout = mounted.then_some((WorkspaceName::DEFAULT, self.root.as_path()));
        if mounted && self.detached() {
            // A detached mount shows an operation its workspace may have left
            // behind, and publishes nothing.
            let pinned = Arc::new(RootHeads(self.mounted.operation.clone()));
            return self.repo.loader(settings, pinned, checkout);
        }
        let heads = Arc::new(DaemonOpHeadsStore::new(self.conn.clone(), heads.id()));
        self.repo.loader(settings, heads, checkout)
    }
    fn import_store(&self, settings: &UserSettings) -> Result<Arc<Store>> {
        Jj(Arc::new(DaemonBackend::for_import(self.conn.clone()))).into_store(settings)
    }
}

#[derive(Debug)]
pub struct SocketDataIndex {
    conn: Arc<RepoConnection>,
    /// The workspace of a detached mount and the operation it is pinned to.
    mounted: Option<(WorkspaceId, ids::OperationId)>,
}

/// The server resolves the revset and owns the index; only the query and its hits cross the socket.
impl
    garnet_core::data_index::DataIndexStore<
        WorkspaceId,
        ids::OperationId,
        ids::CommitId,
        ids::ChangeId,
    > for SocketDataIndex
{
    fn search(
        &self,
        workspace: WorkspaceId,
        operation: Option<ids::OperationId>,
        query: garnet_core::data_index::SearchQuery<ids::CommitId>,
    ) -> garnet_core::data_index::Results<'_, ids::CommitId, ids::ChangeId, ids::OperationId> {
        use futures::StreamExt as _;
        use garnet_search::Search as _;
        // A detached mount is searched as it shows, not at its workspace's head.
        let pinned = (self.mounted.as_ref())
            .filter(|(mounted, _)| *mounted == workspace)
            .map(|(_, operation)| operation.clone());
        let operation = operation.or(pinned);
        Box::pin(async_stream::try_stream! {
            let search = SearchClient { conn: self.conn.clone(), workspace };
            let (operation, query) = garnet_store::data_index::untyped(operation, query)?;
            let mut entries = garnet_store::data_index::typed(search.search(operation, query));
            while let Some(entry) = entries.next().await { yield entry?; }
        })
    }
}
