//! A repository is its objects, its operations, its workspaces and its aliases.
use std::io;
use std::sync::Arc;
use std::time::SystemTime;

use jj_lib::backend::{BackendResult, SigningFn};
use jj_lib::object_id::PrefixResolution;
use jj_lib::op_store::{OpStoreResult, View};
use jj_lib::repo_path::RepoPath;

use crate::data_index::{DataIndexStore, Results, SearchQuery};
use crate::graph_index::{GraphIndexStore, ReadonlyGraphIndex};
use crate::heads::HeadLog;

use crate::ids::Id;
use crate::objects::{Commit, Metadata, Operation, Tree};
use crate::workspaces::{
    CreateMode, WorkspaceFilter, WorkspaceInfo, WorkspaceManager, WorkspaceStream,
};
use crate::{AliasStore, Backend, OperationStore, Result};

pub trait Repository:
    Backend
    + OperationStore
    + WorkspaceManager
    + AliasStore
    + DataIndexStore<Self::WorkspaceId, Self::OperationId, Self::CommitId, Self::ChangeId>
    + GraphIndexStore<
        Readonly: ReadonlyGraphIndex<
            CommitId = Self::CommitId,
            ChangeId = Self::ChangeId,
            OperationId = Self::OperationId,
        >,
    >
{
}
impl<T> Repository for T where
    T: Backend
        + OperationStore
        + WorkspaceManager
        + AliasStore
        + DataIndexStore<T::WorkspaceId, T::OperationId, T::CommitId, T::ChangeId>
        + GraphIndexStore<
            Readonly: ReadonlyGraphIndex<
                CommitId = T::CommitId,
                ChangeId = T::ChangeId,
                OperationId = T::OperationId,
            >,
        >
{
}

/// A repository assembled from independent stores.
#[derive(Debug)]
pub struct CompositeRepository<B, P, W, A, G, D> {
    pub backend: B,
    pub operations: P,
    pub workspaces: W,
    pub aliases: A,
    pub graph_index: Arc<G>,
    pub data_index: Arc<D>,
}

impl<B, P, W, A, G, D> CompositeRepository<B, P, W, A, G, D> {
    pub fn new(
        backend: B,
        operations: P,
        workspaces: W,
        aliases: A,
        graph_index: Arc<G>,
        data_index: Arc<D>,
    ) -> Self {
        Self {
            backend,
            operations,
            workspaces,
            aliases,
            graph_index,
            data_index,
        }
    }
}

impl<B: Clone, P: Clone, W, A: Clone, G, D> CompositeRepository<B, P, W, A, G, D> {
    /// The same objects and operations under another workspace catalog.
    pub fn with_workspaces<V>(&self, workspaces: V) -> CompositeRepository<B, P, V, A, G, D> {
        CompositeRepository::new(
            self.backend.clone(),
            self.operations.clone(),
            workspaces,
            self.aliases.clone(),
            self.graph_index.clone(),
            self.data_index.clone(),
        )
    }
}

impl<B, P, W, A, G, D> CompositeRepository<B, P, W, A, G, D>
where
    B: Clone,
    P: Clone,
    W: Clone,
    A: Clone,
{
    /// The same repository searched through another data index.
    pub fn with_data_index<E>(&self, data_index: Arc<E>) -> CompositeRepository<B, P, W, A, G, E> {
        CompositeRepository::new(
            self.backend.clone(),
            self.operations.clone(),
            self.workspaces.clone(),
            self.aliases.clone(),
            self.graph_index.clone(),
            data_index,
        )
    }
}

impl<
    B: Backend,
    P: Send + Sync + 'static,
    W: Send + Sync + 'static,
    A: Send + Sync + 'static,
    G: Send + Sync + 'static,
    D: Send + Sync + 'static,
> Backend for CompositeRepository<B, P, W, A, G, D>
where
    Self: std::fmt::Debug,
{
    const NAME: &'static str = B::NAME;
    type CommitId = B::CommitId;
    type ChangeId = B::ChangeId;
    type TreeId = B::TreeId;
    type FileId = B::FileId;
    type SymlinkId = B::SymlinkId;
    type Reader = B::Reader;
    type Mapped = B::Mapped;
    type Writer = B::Writer;

    fn root_commit_id(&self) -> &B::CommitId {
        self.backend.root_commit_id()
    }
    fn root_change_id(&self) -> &B::ChangeId {
        self.backend.root_change_id()
    }
    fn empty_tree_id(&self) -> &B::TreeId {
        self.backend.empty_tree_id()
    }
    fn concurrency(&self) -> usize {
        self.backend.concurrency()
    }
    fn file_size(&self, id: &B::FileId) -> Option<u64> {
        self.backend.file_size(id)
    }
    fn read_file(
        &self,
        path: &RepoPath,
        id: &B::FileId,
    ) -> impl Future<Output = BackendResult<B::Reader>> + Send {
        self.backend.read_file(path, id)
    }
    fn map_file(
        &self,
        path: &RepoPath,
        id: &B::FileId,
    ) -> impl Future<Output = BackendResult<B::Mapped>> + Send {
        self.backend.map_file(path, id)
    }
    fn write_file(
        &self,
        path: &RepoPath,
        like: Option<&B::FileId>,
        size: Option<u64>,
    ) -> impl Future<Output = BackendResult<B::Writer>> + Send {
        self.backend.write_file(path, like, size)
    }
    fn read_symlink(
        &self,
        path: &RepoPath,
        id: &B::SymlinkId,
    ) -> impl Future<Output = BackendResult<String>> + Send {
        self.backend.read_symlink(path, id)
    }
    fn write_symlink(
        &self,
        path: &RepoPath,
        target: &str,
    ) -> impl Future<Output = BackendResult<B::SymlinkId>> + Send {
        self.backend.write_symlink(path, target)
    }
    fn read_tree(
        &self,
        path: &RepoPath,
        id: &B::TreeId,
    ) -> impl Future<Output = BackendResult<Tree<B>>> + Send {
        self.backend.read_tree(path, id)
    }
    fn write_tree(
        &self,
        path: &RepoPath,
        contents: Tree<B>,
        like: Option<&B::TreeId>,
    ) -> impl Future<Output = BackendResult<B::TreeId>> + Send {
        self.backend.write_tree(path, contents, like)
    }
    fn read_commit(
        &self,
        id: &B::CommitId,
    ) -> impl Future<Output = BackendResult<Commit<B>>> + Send {
        self.backend.read_commit(id)
    }
    fn write_commit(
        &self,
        contents: Commit<B>,
        sign: Option<&mut SigningFn>,
    ) -> impl Future<Output = BackendResult<(B::CommitId, Commit<B>)>> + Send {
        self.backend.write_commit(contents, sign)
    }
    fn gc_objects(
        &self,
        heads: &[B::CommitId],
        keep_newer: SystemTime,
    ) -> impl Future<Output = BackendResult<()>> + Send {
        self.backend.gc_objects(heads, keep_newer)
    }
    fn read_metadata(
        &self,
        id: &B::CommitId,
    ) -> impl Future<Output = BackendResult<Option<Metadata>>> + Send {
        self.backend.read_metadata(id)
    }
}

impl<
    B: Send + Sync + 'static,
    P: OperationStore,
    W: Send + Sync + 'static,
    A: Send + Sync + 'static,
    G: Send + Sync + 'static,
    D: Send + Sync + 'static,
> OperationStore for CompositeRepository<B, P, W, A, G, D>
where
    Self: std::fmt::Debug,
{
    const NAME: &'static str = P::NAME;
    type OperationId = P::OperationId;
    type ViewId = P::ViewId;

    fn root_operation_id(&self) -> &P::OperationId {
        self.operations.root_operation_id()
    }
    fn read_view(&self, id: &P::ViewId) -> impl Future<Output = OpStoreResult<View>> + Send {
        self.operations.read_view(id)
    }
    fn write_view(&self, view: &View) -> impl Future<Output = OpStoreResult<P::ViewId>> + Send {
        self.operations.write_view(view)
    }
    fn read_operation(
        &self,
        id: &P::OperationId,
    ) -> impl Future<Output = OpStoreResult<Operation<P>>> + Send {
        self.operations.read_operation(id)
    }
    fn write_operation(
        &self,
        operation: Operation<P>,
    ) -> impl Future<Output = OpStoreResult<P::OperationId>> + Send {
        self.operations.write_operation(operation)
    }
    fn resolve_operation_id_prefix(
        &self,
        prefix: &<P::OperationId as Id>::Prefix,
    ) -> impl Future<Output = OpStoreResult<PrefixResolution<P::OperationId>>> + Send {
        self.operations.resolve_operation_id_prefix(prefix)
    }
    fn gc_operations(
        &self,
        heads: &[P::OperationId],
        keep_newer: SystemTime,
    ) -> impl Future<Output = OpStoreResult<()>> + Send {
        self.operations.gc_operations(heads, keep_newer)
    }
}

impl<
    B: Send + Sync + 'static,
    P: Send + Sync + 'static,
    W: WorkspaceManager,
    A: Send + Sync + 'static,
    G: Send + Sync + 'static,
    D: Send + Sync + 'static,
> WorkspaceManager for CompositeRepository<B, P, W, A, G, D>
{
    type WorkspaceId = W::WorkspaceId;
    type Heads = W::Heads;

    fn list_workspaces(
        &self,
        filter: WorkspaceFilter<Self::WorkspaceId>,
    ) -> WorkspaceStream<'_, Self::WorkspaceId> {
        self.workspaces.list_workspaces(filter)
    }
    fn open_workspace(
        &self,
        id: Self::WorkspaceId,
    ) -> impl Future<Output = Result<Arc<Self::Heads>>> + Send {
        self.workspaces.open_workspace(id)
    }
    fn abandon_workspace(&self, id: Self::WorkspaceId) -> impl Future<Output = Result<()>> + Send {
        self.workspaces.abandon_workspace(id)
    }
    fn fork_workspace(
        &self,
        name: &str,
        source: Self::WorkspaceId,
    ) -> impl Future<Output = Result<WorkspaceInfo<Self::WorkspaceId>>> + Send {
        self.workspaces.fork_workspace(name, source)
    }
    fn create_workspace(
        &self,
        name: &str,
        bases: &[<Self::Heads as HeadLog>::OperationId],
        mode: CreateMode,
    ) -> impl Future<Output = Result<WorkspaceInfo<Self::WorkspaceId>>> + Send {
        self.workspaces.create_workspace(name, bases, mode)
    }
}

impl<
    B: Send + Sync + 'static,
    P: Send + Sync + 'static,
    W: Send + Sync + 'static,
    A: AliasStore,
    G: Send + Sync + 'static,
    D: Send + Sync + 'static,
> AliasStore for CompositeRepository<B, P, W, A, G, D>
{
    type RecordId = A::RecordId;

    fn resolve(
        &self,
        ns: &str,
        fmt: &str,
        key: &str,
    ) -> impl Future<Output = io::Result<Option<A::RecordId>>> + Send {
        self.aliases.resolve(ns, fmt, key)
    }
    fn register(
        &self,
        ns: &str,
        fmt: &str,
        key: &str,
        id: &A::RecordId,
    ) -> impl Future<Output = io::Result<()>> + Send {
        self.aliases.register(ns, fmt, key, id)
    }
    fn cache_reverse(
        &self,
        ns: &str,
        fmt: &str,
        key: &str,
        id: &A::RecordId,
    ) -> impl Future<Output = io::Result<()>> + Send {
        self.aliases.cache_reverse(ns, fmt, key, id)
    }
    fn reverse(
        &self,
        ns: &str,
        fmt: &str,
        id: &A::RecordId,
    ) -> impl Future<Output = io::Result<Option<String>>> + Send {
        self.aliases.reverse(ns, fmt, id)
    }
}

impl<
    B: Backend,
    P: OperationStore,
    W: WorkspaceManager + std::fmt::Debug,
    A: AliasStore + std::fmt::Debug,
    G: GraphIndexStore,
    D: Send + Sync + std::fmt::Debug + 'static,
> GraphIndexStore for CompositeRepository<B, P, W, A, G, D>
{
    const NAME: &'static str = G::NAME;
    type Readonly = G::Readonly;

    fn index_at_operation(
        &self,
        op: &jj_lib::operation::Operation,
    ) -> impl Future<Output = jj_lib::index_store::IndexStoreResult<Self::Readonly>> {
        self.graph_index.index_at_operation(op)
    }
    fn write_index(
        &self,
        index: <Self::Readonly as ReadonlyGraphIndex>::Mutable,
        op: &jj_lib::operation::Operation,
    ) -> jj_lib::index_store::IndexStoreResult<Self::Readonly> {
        self.graph_index.write_index(index, op)
    }
}

impl<
    B: Backend,
    P: OperationStore,
    W: WorkspaceManager,
    A,
    G,
    D: DataIndexStore<W::WorkspaceId, P::OperationId, B::CommitId, B::ChangeId>,
> DataIndexStore<W::WorkspaceId, P::OperationId, B::CommitId, B::ChangeId>
    for CompositeRepository<B, P, W, A, G, D>
where
    A: Send + Sync,
    G: Send + Sync,
{
    fn search(
        &self,
        workspace: W::WorkspaceId,
        operation: Option<P::OperationId>,
        query: SearchQuery<B::CommitId>,
    ) -> Results<'_, B::CommitId, B::ChangeId, P::OperationId> {
        self.data_index.search(workspace, operation, query)
    }
}

impl<B: Clone, P: Clone, W: Clone, A: Clone, G, D> Clone for CompositeRepository<B, P, W, A, G, D> {
    fn clone(&self) -> Self {
        self.with_workspaces(self.workspaces.clone())
    }
}
