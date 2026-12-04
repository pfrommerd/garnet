//! Object-store repository and per-workspace head handles.

use garnet_repo::{
    native::{HistoryId, MetaId, Metadata},
    records::{DirectoryIndex, DirectoryQuery, DirectoryRow, NativeObjects},
};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::SystemTime;

use async_trait::async_trait;
use futures::{AsyncRead, stream::BoxStream};
use garnet_repo::{
    CreateMode, Repository, Result, WorkspaceHeadsHandle, WorkspaceId, WorkspaceInfo,
    WorkspaceProvider,
};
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

use crate::mmap_store::MappableObjectStore;
use crate::remote::open_object_store;
use crate::watch::HeadFeed;
use crate::workspaces::ObjectWorkspaceProvider;
use crate::{Remote, S3Backend, S3OpStore};

#[derive(Debug)]
pub struct ObjectStoreRepository {
    pub search: Arc<garnet_search::Index>,
    io: Arc<Remote>,
    backend: Arc<S3Backend>,
    ops: S3OpStore,
    index: DefaultIndexStore,
    index_admin_lock: tokio::sync::Mutex<()>,
    submodules: DefaultSubmoduleStore,
    workspaces: ObjectWorkspaceProvider,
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
        std::fs::create_dir_all(&index_path)?;
        let backend = Arc::new(S3Backend::new(io.clone()));
        let ops = S3OpStore::new(
            io.clone(),
            jj_lib::op_store::RootOperationData {
                root_commit_id: backend.root_commit_id().clone(),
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
        Ok(Self {
            search: Arc::new(garnet_search::Index::new(&dir)),
            workspaces: ObjectWorkspaceProvider::new(io.clone(), Some(state)),
            state: state.to_owned(),
            io,
            backend,
            ops,
            index: DefaultIndexStore::load(&index_path),
            index_admin_lock: Default::default(),
            submodules: DefaultSubmoduleStore::load(&state.join("submodule_store")),
        })
    }

    pub fn with_head_feed(mut self, feed: Arc<dyn HeadFeed>) -> Self {
        self.workspaces.feed = Some(feed);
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
        action: garnet_repo::index::IndexAction,
    ) -> Result<garnet_repo::index::IndexStats> {
        let _guard = self.index_admin_lock.lock().await;
        self.index_stats(op, store, action).await
    }

    pub async fn index_snapshot(
        &self,
        op: &Operation,
        store: &Arc<jj_lib::store::Store>,
        cached: Vec<String>,
    ) -> Result<garnet_repo::index::Snapshot> {
        use jj_lib::object_id::ObjectId as _;
        let _guard = self.index_admin_lock.lock().await;
        let root = self.state.join("index");
        let stats = self
            .index_stats(op, store, garnet_repo::index::IndexAction::Inspect)
            .await?;
        let cached: std::collections::HashSet<_> = cached.into_iter().collect();
        let mut segments = vec![];
        for (changed, levels) in [
            (false, stats.commit_levels),
            (true, stats.changed_path_levels),
        ] {
            let sub = if changed { "changed_paths" } else { "segments" };
            for level in levels {
                let key = format!("{sub}/{}", level.name);
                if !cached.contains(&key) {
                    segments.push((changed, level.name, std::fs::read(root.join(key))?));
                }
            }
        }
        let association = std::fs::read(root.join("op_links").join(op.id().hex()))?;
        Ok(garnet_repo::index::Snapshot {
            association,
            segments,
        })
    }

    async fn index_stats(
        &self,
        op: &Operation,
        store: &Arc<jj_lib::store::Store>,
        action: garnet_repo::index::IndexAction,
    ) -> Result<garnet_repo::index::IndexStats> {
        use garnet_repo::index::IndexAction;
        match action {
            IndexAction::Rebuild => {
                self.index.reinit()?;
                Ok(self
                    .index
                    .build_index_at_operation(op, store)
                    .await?
                    .stats()
                    .into())
            }
            IndexAction::Inspect => {
                let idx = self.index.get_index_at_op(op, store).await?;
                Ok(idx
                    .downcast_ref::<jj_lib::default_index::DefaultReadonlyIndex>()
                    .ok_or("unexpected index format")?
                    .stats()
                    .into())
            }
            IndexAction::ChangedPaths(limit) => {
                self.index.get_index_at_op(op, store).await?;
                Ok(self
                    .index
                    .build_changed_path_index_at_operation(op.id(), store, limit, |_| {})
                    .await?
                    .stats()
                    .into())
            }
        }
    }
}
#[async_trait]
impl WorkspaceProvider for ObjectStoreRepository {
    async fn list_workspaces(&self) -> Result<Vec<WorkspaceInfo>> {
        self.workspaces.list_workspaces().await
    }
    async fn workspace_info(&self, id: WorkspaceId) -> Result<Option<WorkspaceInfo>> {
        self.workspaces.workspace_info(id).await
    }
    async fn open_workspace(&self, id: &WorkspaceId) -> Result<WorkspaceHeadsHandle> {
        self.workspaces.open_workspace(id).await
    }
    async fn create_workspace(
        &self,
        name: &str,
        bases: &[OperationId],
        mode: CreateMode,
    ) -> Result<WorkspaceInfo> {
        if name.starts_with("local/") {
            return Err(
                "The local/ workspace prefix requires a mount with a secondary workspace provider"
                    .into(),
            );
        }
        self.workspaces.create_workspace(name, bases, mode).await
    }
    async fn abandon_workspace(&self, id: WorkspaceId) -> Result<()> {
        self.workspaces.abandon_workspace(id).await
    }
}
#[async_trait]
impl Repository for ObjectStoreRepository {
    fn commit_aliases(&self) -> Arc<dyn garnet_repo::records::CommitAliases> {
        self.backend.clone()
    }
    fn boxed_backend(&self) -> Box<dyn Backend> {
        Box::new(self.backend.as_ref().clone())
    }
}

#[async_trait]
impl Backend for ObjectStoreRepository {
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
impl OpStore for ObjectStoreRepository {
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
impl IndexStore for ObjectStoreRepository {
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

impl SubmoduleStore for ObjectStoreRepository {
    fn name(&self) -> &str {
        self.submodules.name()
    }
}

#[async_trait]
impl garnet_repo::BaseObjectWriter for ObjectStoreRepository {
    async fn write_tree_from_base(&self, tree: &Tree, base: &TreeId) -> std::io::Result<TreeId> {
        self.backend.write_tree_from_base(tree, base).await
    }
    async fn write_sized_blob(
        &self,
        input: &mut (dyn futures::AsyncRead + Send + Unpin),
        size: u64,
        base: Option<&garnet_repo::BlobId>,
    ) -> std::io::Result<jj_lib::backend::FileId> {
        self.backend.write_sized_blob(input, size, base).await
    }
}
#[async_trait]
impl garnet_repo::RawBackend for ObjectStoreRepository {
    async fn open_blob(
        &self,
        id: &garnet_repo::BlobId,
    ) -> std::io::Result<Arc<dyn garnet_repo::RawBlob>> {
        self.backend.open_blob(id).await
    }
}
#[async_trait]
impl NativeObjects for ObjectStoreRepository {
    async fn read_directory(
        &self,
        index: DirectoryIndex,
        id: [u8; 32],
        query: DirectoryQuery,
    ) -> std::io::Result<Vec<DirectoryRow>> {
        self.backend.read_directory(index, id, query).await
    }
    async fn write_history(
        &self,
        rows: garnet_repo::records::DirectoryRows<'_>,
        base: Option<HistoryId>,
    ) -> std::io::Result<HistoryId> {
        self.backend.write_history(rows, base).await
    }
    async fn read_meta(&self, id: MetaId) -> std::io::Result<Metadata> {
        self.backend.read_meta(id).await
    }
}
