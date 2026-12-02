//! Object-store repository and per-workspace head handles.

use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::time::SystemTime;

use async_trait::async_trait;
use futures::{AsyncRead, stream::BoxStream};
use garnet_repo::{Repository, Result, WorkspaceHandle, WorkspaceId, WorkspaceInfo};
use jj_lib::backend::{
    Backend, BackendResult, ChangeId, Commit, CommitId, CopyHistory, CopyId, CopyRecord, FileId,
    RelatedCopy, SigningFn, SymlinkId, Tree, TreeId,
};
use jj_lib::default_index::DefaultIndexStore;
use jj_lib::default_submodule_store::DefaultSubmoduleStore;
use jj_lib::index::{MutableIndex, ReadonlyIndex};
use jj_lib::index_store::{IndexStore, IndexStoreResult};
use jj_lib::object_id::{HexPrefix, PrefixResolution};
use jj_lib::op_store::{self, OpStore, OpStoreResult, OperationId, View, ViewId};
use jj_lib::operation::Operation;
use jj_lib::repo_path::{RepoPath, RepoPathBuf};
use jj_lib::submodule_store::SubmoduleStore;

use crate::catalog::{Catalog, info_key, name_key, new_id};
use crate::local::{self, WorkspaceChoice};
use crate::mmap_store::{MappableObjectStore, MmapStore};
use crate::op_heads::{GarnetOpHeadsStore, HeadLog, TRUNK_LOG, workspace_log};
use crate::remote::open_object_store;
use crate::watch::HeadFeed;
use crate::workspace_archive::StoredWorkspaceInfo;
use crate::{Remote, S3Backend, S3OpStore};

pub use crate::catalog::WorkspaceLocation;

#[derive(Debug)]
pub struct ObjectStoreRepository<S: MappableObjectStore = MmapStore> {
    objects: Arc<S>,
    // Existing jj backends consume the runtime-aware object I/O adapter. The
    // repository itself accepts an already scoped mapped store.
    io: Arc<Remote>,
    backend: Arc<S3Backend>,
    ops: S3OpStore,
    index: DefaultIndexStore,
    submodules: DefaultSubmoduleStore,
    feed: Option<Arc<dyn HeadFeed>>,
    catalog: Catalog,
    replicas: std::sync::Mutex<std::collections::BTreeMap<std::path::PathBuf, Arc<LocalReplica>>>,
}

impl ObjectStoreRepository<MmapStore> {
    pub fn from_url(url: &str, state: &Path) -> Result<Self> {
        let objects = open_object_store(url)?;
        let mut repo = Self::new_with_location(objects, state, url)?;
        if let Ok(url) = url::Url::parse(url)
            && url.scheme() == "s3"
            && let Some(bucket) = url.host_str()
            && let Some(socket) = std::env::var_os("GARNET_HEAD_FEED_SOCKET")
        {
            repo.feed = Some(Arc::new(crate::watch::UnixHeadFeed {
                socket: socket.into(),
                repository: format!("s3://{bucket}{}", url.path()),
            }));
        }
        Ok(repo)
    }
}

impl<S: MappableObjectStore + 'static> ObjectStoreRepository<S> {
    pub fn new(objects: Arc<S>, state: &Path) -> Result<Self> {
        Self::new_with_location(objects, state, "")
    }

    fn new_with_location(objects: Arc<S>, state: &Path, location: &str) -> Result<Self> {
        let index_path = state.join("index");
        std::fs::create_dir_all(&index_path)?;
        let io = Remote::for_objects(location, objects.clone());
        let backend = Arc::new(S3Backend::new(io.clone()));
        let ops = S3OpStore::new(
            io.clone(),
            jj_lib::op_store::RootOperationData {
                root_commit_id: backend.root_commit_id().clone(),
            },
        );
        Ok(Self {
            objects,
            io,
            backend,
            ops,
            index: DefaultIndexStore::load(&index_path),
            submodules: DefaultSubmoduleStore::load(&state.join("submodule_store")),
            feed: None,
            replicas: Default::default(),
            catalog: Catalog::new(state, location),
        })
    }

    pub fn with_head_feed(mut self, feed: Arc<dyn HeadFeed>) -> Self {
        self.feed = Some(feed);
        self
    }

    pub fn with_local_forks(mut self, path: std::path::PathBuf) -> Self {
        self.catalog.forks = path;
        self
    }

    pub fn trunk(&self) -> WorkspaceHandle {
        // Trunk is not a workspace catalog entry.
        self.bind([0; 16].into(), TRUNK_LOG)
    }

    fn bind(&self, id: WorkspaceId, log: impl Into<String>) -> WorkspaceHandle {
        Arc::new(HeadLog::new(
            id,
            GarnetOpHeadsStore::new(self.io.clone(), log),
            self.feed.clone(),
        ))
    }

    async fn live_info(&self, id: WorkspaceId) -> Result<Option<WorkspaceInfo>> {
        self.io
            .get(&info_key(id))
            .await?
            .map(|bytes| {
                Ok(WorkspaceInfo {
                    id,
                    name: StoredWorkspaceInfo::decode_record(bytes)?.name,
                    reachable: true,
                })
            })
            .transpose()
    }

    async fn live_id_by_name(&self, name: &str) -> Result<Option<WorkspaceId>> {
        local::validate_workspace_id(name)?;
        self.io
            .get(&name_key(name))
            .await?
            .map(|id| Ok(std::str::from_utf8(&id)?.parse()?))
            .transpose()
    }

    /// Resolve a CLI selector. An exact local ID never needs a live request.
    pub async fn locate_workspace(&self, selector: &str) -> Result<WorkspaceLocation> {
        let local = self.catalog.local()?;
        if let Ok(id) = selector.parse::<WorkspaceId>() {
            if let Some(entry) = local.into_iter().find(|entry| entry.info().id == id) {
                return Ok(entry);
            }
            return self
                .live_info(id)
                .await?
                .map(WorkspaceLocation::Live)
                .ok_or_else(|| format!("No workspace with ID {id}").into());
        }
        let mut matches = local
            .into_iter()
            .filter(|entry| entry.info().name == selector);
        if let Some(entry) = matches.next() {
            if matches.next().is_some()
                || self
                    .catalog
                    .cached()?
                    .iter()
                    .any(|live| live.name == selector)
            {
                return Err(format!("Workspace name '{selector}' is ambiguous; use an ID from 'garnet workspace list'").into());
            }
            return Ok(entry);
        }
        let id = self
            .live_id_by_name(selector)
            .await?
            .ok_or_else(|| format!("No workspace named '{selector}'"))?;
        self.live_info(id)
            .await?
            .map(WorkspaceLocation::Live)
            .ok_or_else(|| format!("Workspace '{selector}' is not ready").into())
    }

    /// Create a named workspace if needed. The create-only name index ensures
    /// simultaneous mounts by name agree on the same ID before creating heads.
    pub async fn ensure_workspace(&self, selector: Option<&str>) -> Result<WorkspaceInfo> {
        if let Some(id) = selector.and_then(|s| s.parse::<WorkspaceId>().ok()) {
            let info = self
                .live_info(id)
                .await?
                .ok_or_else(|| format!("No workspace with ID {id}"))?;
            self.catalog.remember(info.clone()).await?;
            return Ok(info);
        }
        let candidate = new_id();
        let name = selector
            .map(str::to_owned)
            .unwrap_or_else(|| candidate.to_string());
        local::validate_workspace_id(&name)?;
        let key = name_key(&name);
        let id = if let Some(id) = self.live_id_by_name(&name).await? {
            id
        } else if self
            .io
            .put_if_absent(&key, bytes::Bytes::from(candidate.to_string()))
            .await?
        {
            candidate
        } else {
            self.live_id_by_name(&name)
                .await?
                .ok_or("Workspace name index disappeared")?
        };
        if let Some(info) = self.live_info(id).await? {
            self.catalog.remember(info.clone()).await?;
            return Ok(info);
        }
        local::ensure_workspace_log(&self.io, &WorkspaceChoice::Named(id.to_string())).await?;
        let record = StoredWorkspaceInfo::new(name.clone())?.encode_record()?;
        self.io.put_if_absent(&info_key(id), record).await?;
        let info = WorkspaceInfo {
            id,
            name,
            reachable: true,
        };
        self.catalog.remember(info.clone()).await?;
        Ok(info)
    }
}

#[async_trait]
impl<S: MappableObjectStore + 'static> Repository for ObjectStoreRepository<S> {
    async fn list_workspaces(&self) -> Result<Vec<WorkspaceInfo>> {
        self.catalog
            .list(self.objects.clone(), self.io.local_path(""))
            .await
    }

    async fn open_workspace(&self, id: &WorkspaceId) -> Result<WorkspaceHandle> {
        if let Some(WorkspaceLocation::Local { info, objects }) = self
            .catalog
            .local()?
            .into_iter()
            .find(|entry| entry.info().id == *id)
        {
            if !info.reachable {
                return Err(format!("Local fork {id} is not reachable").into());
            }
            let url = url::Url::from_directory_path(&objects)
                .map_err(|_| "Cannot form local fork store URL")?;
            let mut replicas = self.replicas.lock().unwrap();
            let replica = match replicas.entry(objects.clone()) {
                std::collections::btree_map::Entry::Occupied(e) => e.get().clone(),
                std::collections::btree_map::Entry::Vacant(e) => e
                    .insert(Arc::new(LocalReplica::new(
                        Remote::open(url.as_str())?,
                        &objects.with_file_name("verify"),
                    )?))
                    .clone(),
            };
            let heads = GarnetOpHeadsStore::new(replica.io.clone(), workspace_log(&id.to_string()));
            return Ok(Arc::new(
                HeadLog::new(*id, heads, None).with_replica(replica),
            ));
        }
        if self.live_info(*id).await?.is_none() {
            return Err(format!("No workspace with ID {id}").into());
        }
        let heads = self.bind(*id, workspace_log(&id.to_string()));
        Ok(heads)
    }

    fn boxed_backend(&self) -> Box<dyn Backend> {
        Box::new(self.backend.as_ref().clone())
    }
}

#[async_trait]
impl<S: MappableObjectStore + 'static> Backend for ObjectStoreRepository<S> {
    fn name(&self) -> &str {
        self.backend.name()
    }
    fn commit_id_length(&self) -> usize {
        self.backend.commit_id_length()
    }
    fn change_id_length(&self) -> usize {
        self.backend.change_id_length()
    }
    fn root_commit_id(&self) -> &CommitId {
        self.backend.root_commit_id()
    }
    fn root_change_id(&self) -> &ChangeId {
        self.backend.root_change_id()
    }
    fn empty_tree_id(&self) -> &TreeId {
        self.backend.empty_tree_id()
    }
    fn concurrency(&self) -> usize {
        self.backend.concurrency()
    }
    async fn read_file(
        &self,
        path: &RepoPath,
        id: &FileId,
    ) -> BackendResult<Pin<Box<dyn AsyncRead + Send>>> {
        self.backend.read_file(path, id).await
    }
    async fn write_file(
        &self,
        path: &RepoPath,
        data: &mut (dyn AsyncRead + Send + Unpin),
    ) -> BackendResult<FileId> {
        self.backend.write_file(path, data).await
    }
    async fn read_symlink(&self, path: &RepoPath, id: &SymlinkId) -> BackendResult<String> {
        self.backend.read_symlink(path, id).await
    }
    async fn write_symlink(&self, path: &RepoPath, target: &str) -> BackendResult<SymlinkId> {
        self.backend.write_symlink(path, target).await
    }
    async fn read_copy(&self, id: &CopyId) -> BackendResult<CopyHistory> {
        self.backend.read_copy(id).await
    }
    async fn write_copy(&self, copy: &CopyHistory) -> BackendResult<CopyId> {
        self.backend.write_copy(copy).await
    }
    async fn get_related_copies(&self, id: &CopyId) -> BackendResult<Vec<RelatedCopy>> {
        self.backend.get_related_copies(id).await
    }
    async fn read_tree(&self, path: &RepoPath, id: &TreeId) -> BackendResult<Tree> {
        self.backend.read_tree(path, id).await
    }
    async fn write_tree(&self, path: &RepoPath, tree: &Tree) -> BackendResult<TreeId> {
        self.backend.write_tree(path, tree).await
    }
    async fn read_commit(&self, id: &CommitId) -> BackendResult<Commit> {
        self.backend.read_commit(id).await
    }
    async fn write_commit(
        &self,
        commit: Commit,
        sign: Option<&mut SigningFn>,
    ) -> BackendResult<(CommitId, Commit)> {
        self.backend.write_commit(commit, sign).await
    }
    fn get_copy_records(
        &self,
        paths: Option<&[RepoPathBuf]>,
        root: &CommitId,
        head: &CommitId,
    ) -> BackendResult<BoxStream<'_, BackendResult<CopyRecord>>> {
        self.backend.get_copy_records(paths, root, head)
    }
    async fn gc(&self, heads: &[CommitId], keep: SystemTime) -> BackendResult<()> {
        self.backend.gc(heads, keep).await
    }
}

#[async_trait]
impl<S: MappableObjectStore + 'static> OpStore for ObjectStoreRepository<S> {
    fn name(&self) -> &str {
        self.ops.name()
    }
    fn root_operation_id(&self) -> &OperationId {
        self.ops.root_operation_id()
    }
    async fn read_view(&self, id: &ViewId) -> OpStoreResult<View> {
        self.ops.read_view(id).await
    }
    async fn write_view(&self, view: &View) -> OpStoreResult<ViewId> {
        self.ops.write_view(view).await
    }
    async fn read_operation(&self, id: &OperationId) -> OpStoreResult<op_store::Operation> {
        self.ops.read_operation(id).await
    }
    async fn write_operation(&self, op: &op_store::Operation) -> OpStoreResult<OperationId> {
        self.ops.write_operation(op).await
    }
    async fn resolve_operation_id_prefix(
        &self,
        prefix: &HexPrefix,
    ) -> OpStoreResult<PrefixResolution<OperationId>> {
        self.ops.resolve_operation_id_prefix(prefix).await
    }
    async fn gc(&self, heads: &[OperationId], keep: SystemTime) -> OpStoreResult<()> {
        self.ops.gc(heads, keep).await
    }
}

#[async_trait(?Send)]
impl<S: MappableObjectStore + 'static> IndexStore for ObjectStoreRepository<S> {
    fn name(&self) -> &str {
        self.index.name()
    }
    async fn get_index_at_op(
        &self,
        op: &Operation,
        store: &Arc<jj_lib::store::Store>,
    ) -> IndexStoreResult<Box<dyn ReadonlyIndex>> {
        self.index.get_index_at_op(op, store).await
    }
    fn write_index(
        &self,
        index: Box<dyn MutableIndex>,
        op: &Operation,
    ) -> IndexStoreResult<Box<dyn ReadonlyIndex>> {
        self.index.write_index(index, op)
    }
}

impl<S: MappableObjectStore + 'static> SubmoduleStore for ObjectStoreRepository<S> {
    fn name(&self) -> &str {
        self.submodules.name()
    }
}

/// A local copy of immutable data and indexes, not a workspace catalog or repository.
#[derive(Debug)]
pub(crate) struct LocalReplica {
    io: Arc<Remote>,
    backend: S3Backend,
    ops: Arc<S3OpStore>,
    index: Arc<DefaultIndexStore>,
    submodules: Arc<DefaultSubmoduleStore>,
}
impl LocalReplica {
    pub(crate) fn new(io: Arc<Remote>, state: &Path) -> Result<Self> {
        let backend = S3Backend::new(io.clone());
        let ops = Arc::new(S3OpStore::new(
            io.clone(),
            op_store::RootOperationData {
                root_commit_id: backend.root_commit_id().clone(),
            },
        ));
        let path = state.join("index");
        std::fs::create_dir_all(&path)?;
        Ok(Self {
            io,
            backend,
            ops,
            index: Arc::new(DefaultIndexStore::load(&path)),
            submodules: Arc::new(DefaultSubmoduleStore::load(&state.join("submodule_store"))),
        })
    }
    pub(crate) fn stores(&self) -> garnet_repo::LoaderStores {
        garnet_repo::LoaderStores {
            backend: Box::new(self.backend.clone()),
            ops: self.ops.clone(),
            index: self.index.clone(),
            submodules: self.submodules.clone(),
        }
    }
}
#[async_trait]
impl<S: MappableObjectStore + 'static> garnet_repo::RawBackend for ObjectStoreRepository<S> {
    async fn open_blob(
        &self,
        id: &garnet_repo::BlobId,
    ) -> std::io::Result<Arc<dyn garnet_repo::RawBlob>> {
        // Blob IDs identify the same contents in every replica. Try local storage first
        // so reads of prepared files do not depend on the live store's availability.
        let replicas: Vec<_> = self.replicas.lock().unwrap().values().cloned().collect();
        for replica in replicas {
            match replica.backend.open_blob(id).await {
                Ok(blob) => return Ok(blob),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                Err(e) => return Err(e),
            }
        }
        self.backend.open_blob(id).await
    }
}
