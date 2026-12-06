//! Garnet as jj sees it: jj's store traits implemented for Garnet's, and
//! the settings and stores a jj loader needs. The orphan rule forbids
//! implementing jj's traits for every `T` directly, hence the wrappers.
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::SystemTime;

use async_trait::async_trait;
use futures::AsyncRead;
use futures::stream::BoxStream;
use jj_lib::backend::{
    BackendError, BackendResult, ChangeId, Commit, CommitId, CopyHistory, CopyId, CopyRecord,
    FileId, RelatedCopy, SigningFn, SymlinkId, Tree, TreeId,
};
use jj_lib::index::{ChangeIdIndex, IndexResult};
use jj_lib::index_store::{IndexStoreError, IndexStoreResult};
use jj_lib::object_id::{HexPrefix, PrefixResolution};
use jj_lib::op_heads_store::{OpHeadsStoreError, OpHeadsStoreLock};
use jj_lib::op_store::{self, OpStoreResult, OperationId, View, ViewId};
use jj_lib::operation::Operation;
use jj_lib::ref_name::{WorkspaceName, WorkspaceNameBuf};
use jj_lib::repo::RepoLoader;
use jj_lib::repo_path::{RepoPath, RepoPathBuf};
use jj_lib::settings::UserSettings;
use jj_lib::store::Store;
use jj_lib::workspace_store::{WorkspaceStore, WorkspaceStoreError};

use crate::graph_index::{GraphIndexStore, MutableGraphIndex, ReadonlyGraphIndex};
use crate::heads::{HeadLog, HeadSubscription, WatchableOpHeadsStore};
use crate::ids::Id as _;
use crate::{Backend, FileWriter as _, OperationStore, Repository};

/// An id that jj addresses the same object by, as `J`. jj borrows the ids of
/// root objects, so the id holds jj's form rather than computing it.
pub trait JjId<J>: Sized {
    fn as_jj(&self) -> &J;
    fn into_jj(self) -> J;
    fn from_jj(id: J) -> Self;
}

/// A backend jj can address: each of its ids has jj's form.
pub trait JjBackend:
    Backend<
        CommitId: JjId<CommitId>,
        ChangeId: JjId<ChangeId>,
        TreeId: JjId<TreeId>,
        FileId: JjId<FileId>,
        SymlinkId: JjId<SymlinkId>,
    >
{
}
impl<B> JjBackend for B where
    B: Backend<
            CommitId: JjId<CommitId>,
            ChangeId: JjId<ChangeId>,
            TreeId: JjId<TreeId>,
            FileId: JjId<FileId>,
            SymlinkId: JjId<SymlinkId>,
        >
{
}

/// An operation store jj can address: its ids have jj's form.
pub trait JjOperationStore:
    OperationStore<OperationId: JjId<OperationId>, ViewId: JjId<ViewId>>
{
}
impl<P> JjOperationStore for P where
    P: OperationStore<OperationId: JjId<OperationId>, ViewId: JjId<ViewId>>
{
}

/// jj lends ids; a store takes its own.
fn own<J: Clone, T: JjId<J>>(id: &J) -> T {
    T::from_jj(id.clone())
}

/// Presents a Garnet store to jj.
#[derive(Debug)]
pub struct Jj<T: ?Sized>(pub Arc<T>);

impl<T: ?Sized> Clone for Jj<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<B: JjBackend> Jj<B> {
    /// The Garnet backend behind a jj store, if it is a `B`.
    pub fn of(store: &Store) -> Option<&Arc<B>> {
        Some(&store.backend_impl::<Self>()?.0)
    }
    /// A jj Store for index readers, without a signing backend or user settings.
    pub fn into_read_store(self) -> Arc<Store> {
        use jj_lib::files::{FileMergeHunkLevel, MergeOptions};
        Store::new(
            Box::new(self),
            jj_lib::signing::Signer::new(None, vec![]),
            MergeOptions {
                hunk_level: FileMergeHunkLevel::Line,
                same_change: jj_lib::merge::SameChange::Accept,
            },
        )
    }
    /// A jj object store over this backend, signing with the user's settings.
    pub fn into_store(self, settings: &UserSettings) -> crate::Result<Arc<Store>> {
        Ok(Store::new(
            Box::new(self),
            jj_lib::signing_factory::signer_from_settings(settings)?,
            settings.merge_options()?,
        ))
    }
}

/// Presents a Garnet mutable index, which is owned rather than shared, to jj.
struct JjMut<T>(T);

fn no_copy_tracking() -> BackendError {
    BackendError::Unsupported("Garnet doesn't support copy tracking".to_owned())
}

#[async_trait]
impl<B: JjBackend> jj_lib::backend::Backend for Jj<B> {
    fn name(&self) -> &str {
        B::NAME
    }
    fn commit_id_length(&self) -> usize {
        B::CommitId::LENGTH
    }
    fn change_id_length(&self) -> usize {
        B::ChangeId::LENGTH
    }
    fn root_commit_id(&self) -> &CommitId {
        self.0.root_commit_id().as_jj()
    }
    fn root_change_id(&self) -> &ChangeId {
        self.0.root_change_id().as_jj()
    }
    fn empty_tree_id(&self) -> &TreeId {
        self.0.empty_tree_id().as_jj()
    }
    fn concurrency(&self) -> usize {
        self.0.concurrency()
    }
    async fn read_file(
        &self,
        path: &RepoPath,
        id: &FileId,
    ) -> BackendResult<Pin<Box<dyn AsyncRead + Send>>> {
        Ok(Box::pin(self.0.read_file(path, &own(id)).await?))
    }
    async fn write_file(
        &self,
        path: &RepoPath,
        contents: &mut (dyn AsyncRead + Send + Unpin),
    ) -> BackendResult<FileId> {
        let mut writer = self.0.write_file(path, None, None).await?;
        let written = futures::io::copy(contents, &mut writer).await;
        written.map_err(|source| BackendError::WriteObject {
            object_type: "file",
            source: source.into(),
        })?;
        Ok(writer.finish().await?.into_jj())
    }
    async fn read_symlink(&self, path: &RepoPath, id: &SymlinkId) -> BackendResult<String> {
        self.0.read_symlink(path, &own(id)).await
    }
    async fn write_symlink(&self, path: &RepoPath, target: &str) -> BackendResult<SymlinkId> {
        Ok(self.0.write_symlink(path, target).await?.into_jj())
    }
    async fn read_copy(&self, _: &CopyId) -> BackendResult<CopyHistory> {
        Err(no_copy_tracking())
    }
    async fn write_copy(&self, _: &CopyHistory) -> BackendResult<CopyId> {
        Err(no_copy_tracking())
    }
    async fn get_related_copies(&self, _: &CopyId) -> BackendResult<Vec<RelatedCopy>> {
        Err(no_copy_tracking())
    }
    async fn read_tree(&self, path: &RepoPath, id: &TreeId) -> BackendResult<Tree> {
        Ok(self.0.read_tree(path, &own(id)).await?.into_jj())
    }
    async fn write_tree(&self, path: &RepoPath, contents: &Tree) -> BackendResult<TreeId> {
        let contents = crate::Tree::<B>::from_jj(contents);
        Ok(self.0.write_tree(path, contents, None).await?.into_jj())
    }
    async fn read_commit(&self, id: &CommitId) -> BackendResult<Commit> {
        Ok(self.0.read_commit(&own(id)).await?.into_jj())
    }
    async fn write_commit(
        &self,
        contents: Commit,
        sign: Option<&mut SigningFn>,
    ) -> BackendResult<(CommitId, Commit)> {
        let contents = crate::Commit::<B>::from_jj(contents);
        let (id, commit) = self.0.write_commit(contents, sign).await?;
        Ok((id.into_jj(), commit.into_jj()))
    }
    fn get_copy_records(
        &self,
        _: Option<&[RepoPathBuf]>,
        _: &CommitId,
        _: &CommitId,
    ) -> BackendResult<BoxStream<'_, BackendResult<CopyRecord>>> {
        Ok(Box::pin(futures::stream::empty()))
    }
    async fn gc(&self, heads: &[CommitId], keep_newer: SystemTime) -> BackendResult<()> {
        let heads: Vec<_> = heads.iter().map(own).collect();
        self.0.gc_objects(&heads, keep_newer).await
    }
}

#[async_trait]
impl<P: JjOperationStore> op_store::OpStore for Jj<P> {
    fn name(&self) -> &str {
        P::NAME
    }
    fn root_operation_id(&self) -> &OperationId {
        self.0.root_operation_id().as_jj()
    }
    async fn read_view(&self, id: &ViewId) -> OpStoreResult<View> {
        self.0.read_view(&own(id)).await
    }
    async fn write_view(&self, view: &View) -> OpStoreResult<ViewId> {
        Ok(self.0.write_view(view).await?.into_jj())
    }
    async fn read_operation(&self, id: &OperationId) -> OpStoreResult<op_store::Operation> {
        Ok(self.0.read_operation(&own(id)).await?.into_jj())
    }
    async fn write_operation(&self, operation: &op_store::Operation) -> OpStoreResult<OperationId> {
        let operation = crate::Operation::<P>::from_jj(operation.clone());
        Ok(self.0.write_operation(operation).await?.into_jj())
    }
    async fn resolve_operation_id_prefix(
        &self,
        prefix: &HexPrefix,
    ) -> OpStoreResult<PrefixResolution<OperationId>> {
        Ok(match self.0.resolve_operation_id_prefix(prefix).await? {
            PrefixResolution::NoMatch => PrefixResolution::NoMatch,
            PrefixResolution::SingleMatch(id) => PrefixResolution::SingleMatch(id.into_jj()),
            PrefixResolution::AmbiguousMatch => PrefixResolution::AmbiguousMatch,
        })
    }
    async fn gc(&self, heads: &[OperationId], keep_newer: SystemTime) -> OpStoreResult<()> {
        let heads: Vec<_> = heads.iter().map(own).collect();
        self.0.gc_operations(&heads, keep_newer).await
    }
}

#[async_trait]
impl<H: HeadLog<OperationId: JjId<OperationId>>> jj_lib::op_heads_store::OpHeadsStore for Jj<H> {
    fn name(&self) -> &str {
        H::NAME
    }
    async fn update_op_heads(
        &self,
        old: &[OperationId],
        new: &OperationId,
    ) -> Result<(), OpHeadsStoreError> {
        let old: Vec<_> = old.iter().map(own).collect();
        self.0.update_heads(&old, &own(new)).await
    }
    async fn get_op_heads(&self) -> Result<Vec<OperationId>, OpHeadsStoreError> {
        Ok((self.0.heads().await?.into_iter())
            .map(JjId::into_jj)
            .collect())
    }
    async fn lock(&self) -> Result<Box<dyn OpHeadsStoreLock + '_>, OpHeadsStoreError> {
        self.0.lock().await
    }
}

#[async_trait]
impl<H: HeadLog<OperationId: JjId<OperationId>>> WatchableOpHeadsStore for Jj<H> {
    async fn subscribe(&self) -> crate::Result<Option<HeadSubscription>> {
        self.0.subscribe().await
    }
}

#[async_trait(?Send)]
impl<S: GraphIndexStore> jj_lib::index_store::IndexStore for Jj<S> {
    fn name(&self) -> &str {
        S::NAME
    }
    async fn get_index_at_op(
        &self,
        op: &Operation,
        _: &Arc<Store>,
    ) -> IndexStoreResult<Box<dyn jj_lib::index::ReadonlyIndex>> {
        let index = self.0.index_at_operation(op).await?;
        Ok(Box::new(Jj(Arc::new(index))))
    }
    fn write_index(
        &self,
        index: Box<dyn jj_lib::index::MutableIndex>,
        op: &Operation,
    ) -> IndexStoreResult<Box<dyn jj_lib::index::ReadonlyIndex>> {
        // jj hands back the index it obtained from `start_modification`.
        let index = index
            .downcast::<JjMut<<S::Readonly as ReadonlyGraphIndex>::Mutable>>()
            .ok_or_else(|| IndexStoreError::Write("index belongs to another store".into()))?
            .0;
        let index = self.0.write_index(index, op)?;
        Ok(Box::new(Jj(Arc::new(index))))
    }
}

impl<I: ReadonlyGraphIndex> jj_lib::index::ReadonlyIndex for Jj<I> {
    fn as_index(&self) -> &dyn jj_lib::index::Index {
        self.0.graph()
    }
    fn change_id_index(
        &self,
        heads: &mut dyn Iterator<Item = &CommitId>,
    ) -> IndexResult<Box<dyn ChangeIdIndex>> {
        self.0.change_ids(heads)
    }
    fn start_modification(&self) -> Box<dyn jj_lib::index::MutableIndex> {
        Box::new(JjMut(self.0.start_modification()))
    }
}

#[async_trait]
impl<M: MutableGraphIndex> jj_lib::index::MutableIndex for JjMut<M> {
    fn as_index(&self) -> &dyn jj_lib::index::Index {
        self.0.graph()
    }
    fn change_id_index(
        &self,
        heads: &mut dyn Iterator<Item = &CommitId>,
    ) -> IndexResult<Box<dyn ChangeIdIndex + '_>> {
        self.0.change_ids(heads)
    }
    async fn add_commit(&mut self, commit: &jj_lib::commit::Commit) -> IndexResult<()> {
        self.0.add_commit(commit).await
    }
    fn merge_in(&mut self, other: &dyn jj_lib::index::ReadonlyIndex) -> IndexResult<()> {
        let other = other.downcast_ref::<Jj<M::Readonly>>().ok_or_else(|| {
            jj_lib::index::IndexError::Other("index belongs to another store".into())
        })?;
        self.0.merge_in(&other.0)
    }
}

#[derive(Debug)]
struct CheckoutPath(Option<(WorkspaceNameBuf, PathBuf)>);

impl WorkspaceStore for CheckoutPath {
    fn name(&self) -> &str {
        "garnet-checkout-path"
    }

    fn add(&self, _: &WorkspaceName, _: &Path) -> std::result::Result<(), WorkspaceStoreError> {
        Err(read_only())
    }

    fn forget(&self, _: &[&WorkspaceName]) -> std::result::Result<(), WorkspaceStoreError> {
        Err(read_only())
    }

    fn rename(
        &self,
        _: &WorkspaceName,
        _: &WorkspaceName,
    ) -> std::result::Result<(), WorkspaceStoreError> {
        Err(read_only())
    }

    fn get_workspace_path(
        &self,
        name: &WorkspaceName,
    ) -> std::result::Result<Option<PathBuf>, WorkspaceStoreError> {
        Ok(self
            .0
            .as_ref()
            .filter(|(active, _)| active.as_str() == name.as_str())
            .map(|(_, path)| path.clone()))
    }
}

fn read_only() -> WorkspaceStoreError {
    WorkspaceStoreError::Other(Box::new(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "the mount checkout path is not a workspace registry",
    )))
}

fn checkout_path(checkout: Option<(&WorkspaceName, &Path)>) -> Arc<dyn WorkspaceStore> {
    Arc::new(CheckoutPath(
        checkout.map(|(name, path)| (name.to_owned(), path.to_owned())),
    ))
}

/// Rewrites pass the predecessor to the backend so it can inherit the signed metadata.
/// This input is consumed when writing the revision, not stored as a parent.
fn revision_settings(settings: &UserSettings) -> crate::Result<UserSettings> {
    const KEY: &str = "experimental.record-predecessors-in-commit";
    if settings.get_bool(KEY)? {
        return Ok(settings.clone());
    }
    use jj_lib::config::{ConfigLayer, ConfigSource};
    let mut cfg = settings.config().clone();
    let mut layer = ConfigLayer::empty(ConfigSource::CommandArg);
    layer.set_value(KEY, true)?;
    cfg.add_layer(layer);
    Ok(settings.with_new_config(cfg)?)
}

// jj's SubmoduleStore exposes only its implementation name.
#[derive(Debug)]
struct Submodules;
impl jj_lib::submodule_store::SubmoduleStore for Submodules {
    fn name(&self) -> &str {
        "garnet"
    }
}

/// What jj needs of a whole repository.
pub trait RepositoryExt: Repository + JjBackend + JjOperationStore {
    /// Use a minimal graph snapshot for commit-scoped queries that do not depend on a view.
    fn root_index(
        self: &Arc<Self>,
    ) -> impl std::future::Future<Output = crate::Result<Self::Readonly>> {
        async move {
            let store = Arc::new(Jj(self.clone()));
            let id = self.root_operation_id().as_jj().clone();
            let data = op_store::OpStore::read_operation(&*store, &id).await?;
            let op = Operation::new(store, id, data);
            Ok(self.index_at_operation(&op).await?)
        }
    }

    /// Assemble jj's loader without opening, resolving, or reconciling any heads.
    fn loader<H: HeadLog<OperationId: JjId<OperationId>>>(
        self: &Arc<Self>,
        settings: &UserSettings,
        heads: Arc<H>,
        checkout: Option<(&WorkspaceName, &Path)>,
    ) -> crate::Result<RepoLoader> {
        Ok(RepoLoader::new(
            revision_settings(settings)?,
            Jj(self.clone()).into_store(settings)?,
            checkout_path(checkout),
            Arc::new(Jj(self.clone())),
            Arc::new(Jj(heads)),
            Arc::new(Jj(self.clone())),
            Arc::new(Submodules),
        ))
    }
}
impl<T: Repository + JjBackend + JjOperationStore> RepositoryExt for T {}
