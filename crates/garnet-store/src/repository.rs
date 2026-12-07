//! Object-store repository: its stores, its local index and its search index.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::data_index::LocalDataIndexStore;
use crate::index::LocalGraphIndexStore;
use garnet_core::{
    Backend as _, CompositeRepository, CreateMode, Result, WorkspaceCreator as _, WorkspaceInfo,
};
use jj_lib::operation::Operation;

use crate::mmap_store::MappableObjectStore;
use crate::remote::open_object_store;
use crate::watch::HeadFeed;
use crate::workspaces::ObjectWorkspaceProvider;
use crate::{Remote, S3Aliases, S3Backend, S3OpStore};

/// Objects, operations and the primary workspace catalog of one store.
pub type StoreRepository = CompositeRepository<
    S3Backend,
    S3OpStore,
    ObjectWorkspaceProvider,
    S3Aliases,
    LocalGraphIndexStore,
    LocalDataIndexStore<ObjectWorkspaceProvider>,
>;

#[derive(Debug)]
pub struct ObjectStoreRepository {
    pub search: Arc<garnet_search::Index>,
    io: Arc<Remote>,
    pub repo: Arc<StoreRepository>,
    index_admin_lock: tokio::sync::Mutex<()>,
    state: PathBuf,
}
impl ObjectStoreRepository {
    pub fn from_url(url: &str, state: &Path) -> Result<Self> {
        Self::new_with_location(open_object_store(url)?, state, url)
    }
    pub fn new<S: MappableObjectStore + 'static>(objects: Arc<S>, state: &Path) -> Result<Self> {
        Self::new_with_location(objects, state, "")
    }
    fn new_with_location<S: MappableObjectStore + 'static>(
        objects: Arc<S>,
        state: &Path,
        location: &str,
    ) -> Result<Self> {
        let io = Remote::for_objects(location, objects);
        pollster::block_on(io.ensure_repository_format())?;
        let index_path = state.join("index");
        let backend = S3Backend::new(io.clone());
        let ops = S3OpStore::new(
            io.clone(),
            jj_lib::op_store::RootOperationData {
                root_commit_id: backend.root_commit_id().0.clone(),
            },
        );
        use sha2::Digest as _;
        let cache = std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| std::env::var_os("HOME").map(|p| PathBuf::from(p).join(".cache")));
        let dir = cache.filter(|_| !location.is_empty()).map_or_else(
            || state.join("code-search"),
            |p| {
                p.join("garnet/code-search")
                    .join(crate::gitfmt::hex(&sha2::Sha256::digest(
                        location.as_bytes(),
                    )))
            },
        );
        let index = Arc::new(LocalGraphIndexStore::open(
            &index_path,
            Arc::new(backend.clone()),
        )?);
        let search = Arc::new(garnet_search::Index::new(&dir));
        let catalog = ObjectWorkspaceProvider::new(io.clone(), Some(state));
        // A session that knows its user searches with that user's settings instead.
        let settings = jj_lib::settings::UserSettings::from_config_and_home_dir(
            jj_lib::config::StackedConfig::with_defaults(),
            None,
        )?;
        let data = Arc::new(LocalDataIndexStore::new(
            search.clone(),
            catalog.clone(),
            backend.clone(),
            ops.clone(),
            index.clone(),
            settings,
        ));
        Ok(Self {
            search,
            repo: Arc::new(CompositeRepository::new(
                backend,
                ops,
                catalog,
                S3Aliases::new(io.clone()),
                index,
                data,
            )),
            state: state.to_owned(),
            io,
            index_admin_lock: Default::default(),
        })
    }

    pub fn with_head_feed(mut self, feed: Arc<dyn HeadFeed>) -> Self {
        let mut workspaces = self.repo.workspaces.clone();
        workspaces.feed = Some(feed);
        self.repo = Arc::new(self.repo.with_workspaces(workspaces));
        self
    }

    pub fn live_url(&self) -> &str {
        self.io.url()
    }
    pub fn state_dir(&self) -> &Path {
        &self.state
    }
    pub async fn index_admin(
        &self,
        op: &Operation,
        store: &Arc<jj_lib::store::Store>,
        action: crate::index::IndexAction,
    ) -> Result<crate::index::IndexStats> {
        let _guard = self.index_admin_lock.lock().await;
        self.repo.graph_index.cache.admin(op, store, action).await
    }

    pub async fn index_snapshot(
        &self,
        op: &Operation,
        cached: Vec<String>,
    ) -> Result<crate::index::Snapshot> {
        let _guard = self.index_admin_lock.lock().await;
        self.repo.graph_index.cache.snapshot(op, cached).await
    }

    /// Without a secondary catalog nothing owns the `local/` names.
    pub async fn create_workspace(
        &self,
        name: &str,
        bases: &[crate::ids::OperationId],
        mode: CreateMode,
    ) -> Result<WorkspaceInfo> {
        if name.starts_with("local/") {
            return Err(
                "The local/ workspace prefix requires a mount with a secondary workspace provider"
                    .into(),
            );
        }
        self.repo.create_workspace(name, bases, mode).await
    }
}
