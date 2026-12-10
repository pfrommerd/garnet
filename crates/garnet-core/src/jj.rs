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
use jj_lib::revset::{ResolvedExpression, Revset, RevsetEvaluationError};
use jj_lib::settings::UserSettings;
use jj_lib::store::Store;
use jj_lib::workspace_store::{WorkspaceStore, WorkspaceStoreError};

use crate::graph_index::{
    Evolution, GraphIndex, GraphIndexStore, MutableGraphIndex, ReadonlyGraphIndex,
};
use crate::heads::{HeadLog, HeadSubscription, WatchableOpHeadsStore};
use crate::ids::Id as _;
use crate::working_copy::{
    CheckoutStats, CheckoutTree, LockedWorkingCopy as _, StateOf, WorkingCopy,
};
use crate::{Backend, FileWriter as _, OperationStore, Repository};
use jj_lib::conflict_labels::ConflictLabels;
use jj_lib::merged_tree::MergedTree;
use jj_lib::working_copy::{
    CheckoutError, ResetError, SnapshotError, SnapshotOptions, SnapshotStats, WorkingCopyStateError,
};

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

/// An index store jj can address: its commit ids have jj's form.
pub trait JjGraphIndexStore:
    GraphIndexStore<
    Readonly: ReadonlyGraphIndex<CommitId: JjId<CommitId>, OperationId: JjId<OperationId>>,
>
{
}
impl<G> JjGraphIndexStore for G where
    G: GraphIndexStore<
        Readonly: ReadonlyGraphIndex<CommitId: JjId<CommitId>, OperationId: JjId<OperationId>>,
    >
{
}

/// A store's form of a prefix jj parsed.
pub fn prefix_from_jj<P: crate::Prefix>(prefix: &HexPrefix) -> crate::Result<P> {
    P::from_bytes(prefix.min_prefix_bytes(), prefix.hex().len())
}

/// jj's form of a store's prefix.
pub fn prefix_to_jj(prefix: &impl crate::Prefix) -> HexPrefix {
    let hex = HexPrefix::from_bytes(prefix.bytes()).hex();
    HexPrefix::try_from_hex(&hex[..prefix.digits().min(hex.len())])
        .expect("hex digits are a hex prefix")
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
        let prefix = prefix_from_jj(prefix).map_err(op_store::OpStoreError::Other)?;
        Ok(match self.0.resolve_operation_id_prefix(&prefix).await? {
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
    /// jj asks for a lock around publishing and reconciling. A head log
    /// needs none, so this excludes nobody.
    async fn lock(&self) -> Result<Box<dyn OpHeadsStoreLock + '_>, OpHeadsStoreError> {
        struct NoLock;
        impl OpHeadsStoreLock for NoLock {}
        Ok(Box::new(NoLock))
    }
}

#[async_trait]
impl<H: HeadLog<OperationId: JjId<OperationId>>> WatchableOpHeadsStore for Jj<H> {
    async fn subscribe(&self) -> crate::Result<Option<HeadSubscription>> {
        self.0.subscribe().await
    }
}

#[async_trait(?Send)]
impl<S: JjGraphIndexStore> jj_lib::index_store::IndexStore for Jj<S> {
    fn name(&self) -> &str {
        S::NAME
    }
    async fn get_index_at_op(
        &self,
        op: &Operation,
        _: &Arc<Store>,
    ) -> IndexStoreResult<Box<dyn jj_lib::index::ReadonlyIndex>> {
        let index = self.0.index_at_operation(op).await?;
        Ok(Box::new(JjReadonlyIndex(Box::new(Jj(Arc::new(index))))))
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
        Ok(Box::new(JjReadonlyIndex(Box::new(Jj(Arc::new(index))))))
    }
}

/// jj's graph queries, answered by a Garnet index in its own ids.
macro_rules! jj_index {
    ($wrapper:ident) => {
        #[async_trait]
        impl<I: GraphIndex<CommitId: JjId<CommitId>>> jj_lib::index::Index for $wrapper<I> {
            async fn shortest_unique_commit_id_prefix_len(
                &self,
                commit_id: &CommitId,
            ) -> IndexResult<usize> {
                self.0.shortest_commit_prefix_len(&own(commit_id)).await
            }
            async fn resolve_commit_id_prefix(
                &self,
                prefix: &HexPrefix,
            ) -> IndexResult<PrefixResolution<CommitId>> {
                // A prefix the store cannot hold, such as one longer than
                // its ids, names nothing in it.
                let Ok(prefix) = prefix_from_jj(prefix) else {
                    return Ok(PrefixResolution::NoMatch);
                };
                Ok(match self.0.resolve_commit_prefix(&prefix).await? {
                    PrefixResolution::NoMatch => PrefixResolution::NoMatch,
                    PrefixResolution::SingleMatch(id) => {
                        PrefixResolution::SingleMatch(id.into_jj())
                    }
                    PrefixResolution::AmbiguousMatch => PrefixResolution::AmbiguousMatch,
                })
            }
            async fn has_id(&self, commit_id: &CommitId) -> IndexResult<bool> {
                self.0.contains(&own(commit_id)).await
            }
            async fn is_ancestor(
                &self,
                ancestor_id: &CommitId,
                descendant_id: &CommitId,
            ) -> IndexResult<bool> {
                (self.0.is_ancestor(&own(ancestor_id), &own(descendant_id))).await
            }
            async fn common_ancestors(
                &self,
                set1: &[CommitId],
                set2: &[CommitId],
            ) -> IndexResult<Vec<CommitId>> {
                let set1: Vec<_> = set1.iter().map(own).collect();
                let set2: Vec<_> = set2.iter().map(own).collect();
                let ancestors = self.0.common_ancestors(&set1, &set2).await?;
                Ok(ancestors.into_iter().map(JjId::into_jj).collect())
            }
            fn all_heads_for_gc(&self) -> IndexResult<Box<dyn Iterator<Item = CommitId> + '_>> {
                Ok(Box::new(self.0.all_heads_for_gc()?.map(JjId::into_jj)))
            }
            async fn heads(
                &self,
                candidates: &mut (dyn Iterator<Item = &CommitId> + Send),
            ) -> IndexResult<Vec<CommitId>> {
                let candidates: Vec<_> = candidates.map(own).collect();
                let heads = self.0.heads(&candidates).await?;
                Ok(heads.into_iter().map(JjId::into_jj).collect())
            }
            async fn changed_paths_in_commit(
                &self,
                commit_id: &CommitId,
            ) -> IndexResult<Option<Box<dyn Iterator<Item = RepoPathBuf> + '_>>> {
                let paths = self.0.changed_paths(&own(commit_id)).await?;
                Ok(paths.map(|paths| Box::new(paths.into_iter()) as _))
            }
            fn evaluate_revset(
                &self,
                expression: &ResolvedExpression,
                store: &Arc<Store>,
            ) -> Result<Box<dyn Revset>, RevsetEvaluationError> {
                self.0.evaluate_revset(expression, store)
            }
        }
    };
}
jj_index!(Jj);
jj_index!(JjMut);

/// The index jj holds for one operation, whichever Garnet index is behind it.
/// jj only hands an index back as `dyn Any`, so this is the one type to look
/// for; what the index records beyond jj's contract is asked through it.
pub struct JjReadonlyIndex(Box<dyn AnyReadonlyIndex>);

/// A readonly index with its type erased, in jj's ids.
trait AnyReadonlyIndex: Send + Sync + 'static {
    fn as_any(&self) -> &dyn std::any::Any;
    fn as_index(&self) -> &dyn jj_lib::index::Index;
    fn change_id_index(
        &self,
        heads: &mut dyn Iterator<Item = &CommitId>,
    ) -> IndexResult<Box<dyn ChangeIdIndex>>;
    fn start_modification(&self) -> Box<dyn jj_lib::index::MutableIndex>;
    fn predecessors<'a>(
        &'a self,
        commit: &'a CommitId,
    ) -> futures::future::BoxFuture<'a, IndexResult<Option<Evolution<CommitId, OperationId>>>>;
}

impl<I> AnyReadonlyIndex for Jj<I>
where
    I: ReadonlyGraphIndex<CommitId: JjId<CommitId>, OperationId: JjId<OperationId>>,
{
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
    fn as_index(&self) -> &dyn jj_lib::index::Index {
        self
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
    fn predecessors<'a>(
        &'a self,
        commit: &'a CommitId,
    ) -> futures::future::BoxFuture<'a, IndexResult<Option<Evolution<CommitId, OperationId>>>> {
        Box::pin(async move {
            let entry = self.0.predecessors(&own(commit)).await?;
            Ok(entry.map(|entry| Evolution {
                commit: entry.commit.into_jj(),
                predecessors: (entry.predecessors.into_iter())
                    .map(JjId::into_jj)
                    .collect(),
                operation: entry.operation.map(JjId::into_jj),
                order: entry.order,
            }))
        })
    }
}

impl JjReadonlyIndex {
    /// The Garnet index behind this one, if it is an `I`.
    pub fn downcast_ref<I: ReadonlyGraphIndex>(&self) -> Option<&I> {
        Some(&self.0.as_any().downcast_ref::<Jj<I>>()?.0)
    }

    /// What `commit` replaced, if an indexed operation recorded it, whichever
    /// Garnet index this is.
    pub async fn predecessors(
        &self,
        commit: &CommitId,
    ) -> IndexResult<Option<Evolution<CommitId, OperationId>>> {
        self.0.predecessors(commit).await
    }
}

/// How `starts` evolved, with commits and operations loaded: each commit
/// before what it replaced. Entries arrive as they are read; stop consuming
/// to stop reading.
///
/// A Garnet index records this itself. A repository loaded with any other
/// index has only its operation log to walk.
pub fn evolution<'a>(
    repo: &'a jj_lib::repo::ReadonlyRepo,
    starts: &[CommitId],
) -> futures::stream::LocalBoxStream<'a, crate::Result<jj_lib::evolution::CommitEvolutionEntry>> {
    use futures::{StreamExt as _, TryStreamExt as _};
    use jj_lib::repo::Repo as _;
    let Some(index) = repo.readonly_index().downcast_ref::<JjReadonlyIndex>() else {
        return jj_lib::evolution::walk_predecessors(repo, starts)
            .map_err(crate::Error::from)
            .boxed_local();
    };
    let lookup = async |commit: &CommitId| index.predecessors(commit).await;
    crate::graph_index::Walk::new(lookup, starts)
        .into_stream()
        .map(move |entry| async move {
            let entry = entry?;
            let commit = repo.store().get_commit_async(&entry.commit);
            let operation = async {
                match &entry.operation {
                    Some(id) => repo.loader().load_operation(id).await.map(Some),
                    None => Ok(None),
                }
            };
            let (commit, operation) = futures::join!(commit, operation);
            Ok(jj_lib::evolution::CommitEvolutionEntry {
                commit: commit?,
                operation: operation?,
            })
        })
        .buffered(repo.store().concurrency().max(1))
        .boxed_local()
}

impl jj_lib::index::ReadonlyIndex for JjReadonlyIndex {
    fn as_index(&self) -> &dyn jj_lib::index::Index {
        self.0.as_index()
    }
    fn change_id_index(
        &self,
        heads: &mut dyn Iterator<Item = &CommitId>,
    ) -> IndexResult<Box<dyn ChangeIdIndex>> {
        self.0.change_id_index(heads)
    }
    fn start_modification(&self) -> Box<dyn jj_lib::index::MutableIndex> {
        self.0.start_modification()
    }
}

#[async_trait]
impl<M: MutableGraphIndex<CommitId: JjId<CommitId>>> jj_lib::index::MutableIndex for JjMut<M> {
    fn as_index(&self) -> &dyn jj_lib::index::Index {
        self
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
        let other = other
            .downcast_ref::<JjReadonlyIndex>()
            .and_then(|index| index.0.as_any().downcast_ref::<Jj<M::Readonly>>())
            .ok_or_else(|| {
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

/// Assemble jj's loader over separate stores, without opening, resolving, or
/// reconciling any heads.
pub fn loader<B, P, G, H>(
    settings: &UserSettings,
    backend: Arc<B>,
    operations: Arc<P>,
    index: Arc<G>,
    heads: Arc<H>,
    checkout: Option<(&WorkspaceName, &Path)>,
) -> crate::Result<RepoLoader>
where
    B: JjBackend,
    P: JjOperationStore,
    G: JjGraphIndexStore,
    H: HeadLog<OperationId: JjId<OperationId>>,
{
    Ok(RepoLoader::new(
        revision_settings(settings)?,
        Jj(backend).into_store(settings)?,
        checkout_path(checkout),
        Arc::new(Jj(operations)),
        Arc::new(Jj(heads)),
        Arc::new(Jj(index)),
        Arc::new(Submodules),
    ))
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
        loader(
            settings,
            self.clone(),
            self.clone(),
            self.clone(),
            heads,
            checkout,
        )
    }
}
impl<T: Repository + JjBackend + JjOperationStore> RepositoryExt for T {}

/// A working copy jj can address: its ids have jj's form.
pub trait JjCheckout:
    WorkingCopy<OperationId: JjId<OperationId>, CommitId: JjId<CommitId>, TreeId: JjId<TreeId>>
{
}
impl<W> JjCheckout for W where
    W: WorkingCopy<OperationId: JjId<OperationId>, CommitId: JjId<CommitId>, TreeId: JjId<TreeId>>
{
}

impl<T: JjId<TreeId>> CheckoutTree<T> {
    pub fn from_jj(tree: &MergedTree) -> Self {
        Self {
            tree: tree.tree_ids().clone().into_map(T::from_jj),
            conflict_labels: tree.labels().as_slice().to_vec(),
        }
    }
    pub fn into_jj(self, store: &Arc<Store>) -> MergedTree {
        MergedTree::new(
            store.clone(),
            self.tree.into_map(T::into_jj),
            ConflictLabels::from_vec(self.conflict_labels),
        )
    }
}

fn state_error(message: &str, err: crate::Error) -> WorkingCopyStateError {
    WorkingCopyStateError {
        message: message.to_owned(),
        err,
    }
}

/// Presents a Garnet working copy to jj. jj reads the state without waiting,
/// so this holds the state as it was when loaded.
pub struct JjWorkingCopy<W: JjCheckout> {
    copy: Arc<W>,
    store: Arc<Store>,
    workspace: Option<W::WorkspaceId>,
    workspace_name: WorkspaceNameBuf,
    operation_id: OperationId,
    tree: MergedTree,
    detached: bool,
    /// A checkout always shows the whole tree.
    sparse_patterns: Vec<RepoPathBuf>,
}

impl<W: JjCheckout> JjWorkingCopy<W> {
    /// Reads what the checkout currently shows.
    pub async fn load(copy: Arc<W>, store: Arc<Store>) -> crate::Result<Self> {
        let state = copy.state().await?;
        Ok(Self::from_state(copy, store, state))
    }
    fn from_state(copy: Arc<W>, store: Arc<Store>, state: StateOf<W>) -> Self {
        Self {
            copy,
            workspace: state.workspace,
            workspace_name: WorkspaceNameBuf::from(state.workspace_name),
            operation_id: state.operation.into_jj(),
            tree: state.tree.into_jj(&store),
            detached: state.detached,
            store,
            sparse_patterns: vec![RepoPathBuf::root()],
        }
    }
    /// The workspace the checkout serves, if any.
    pub fn workspace(&self) -> Option<W::WorkspaceId> {
        self.workspace
    }
    /// Whether the checkout is pinned to an operation rather than following a workspace.
    pub fn is_detached(&self) -> bool {
        self.detached
    }
    pub fn checkout(&self) -> &Arc<W> {
        &self.copy
    }
}

#[async_trait(?Send)]
impl<W: JjCheckout> jj_lib::working_copy::WorkingCopy for JjWorkingCopy<W> {
    fn name(&self) -> &str {
        W::NAME
    }
    fn workspace_name(&self) -> &WorkspaceName {
        &self.workspace_name
    }
    fn operation_id(&self) -> &OperationId {
        &self.operation_id
    }
    fn tree(&self) -> Result<&MergedTree, WorkingCopyStateError> {
        Ok(&self.tree)
    }
    fn sparse_patterns(&self) -> Result<&[RepoPathBuf], WorkingCopyStateError> {
        Ok(&self.sparse_patterns)
    }
    async fn start_mutation(
        &self,
    ) -> Result<Box<dyn jj_lib::working_copy::LockedWorkingCopy>, WorkingCopyStateError> {
        let locked = (self.copy.lock().await)
            .map_err(|err| state_error("Failed to lock the working copy", err))?;
        let current = Self::from_state(
            self.copy.clone(),
            self.store.clone(),
            locked.state().clone(),
        );
        Ok(Box::new(JjLockedWorkingCopy {
            old_operation_id: current.operation_id.clone(),
            old_tree: current.tree.clone(),
            renamed: false,
            current,
            locked,
        }))
    }
}

/// A Garnet working copy while jj holds its lock.
struct JjLockedWorkingCopy<W: JjCheckout> {
    current: JjWorkingCopy<W>,
    locked: W::Locked,
    old_operation_id: OperationId,
    old_tree: MergedTree,
    /// jj renames without waiting; the checkout hears of it on `finish`.
    renamed: bool,
}

#[async_trait]
impl<W: JjCheckout> jj_lib::working_copy::LockedWorkingCopy for JjLockedWorkingCopy<W> {
    fn old_operation_id(&self) -> &OperationId {
        &self.old_operation_id
    }
    fn old_tree(&self) -> &MergedTree {
        &self.old_tree
    }
    async fn snapshot(
        &mut self,
        _: &SnapshotOptions,
    ) -> Result<(MergedTree, SnapshotStats), SnapshotError> {
        // What to track and what to ignore is the checkout's business, so the
        // options have no effect here.
        let tree = (self.locked.snapshot().await).map_err(|err| SnapshotError::Other {
            message: "Failed to snapshot the working copy".to_owned(),
            err,
        })?;
        self.current.tree = tree.into_jj(&self.current.store);
        Ok((self.current.tree.clone(), SnapshotStats::default()))
    }
    async fn check_out(
        &mut self,
        commit: &jj_lib::commit::Commit,
    ) -> Result<CheckoutStats, CheckoutError> {
        let stats = (self.locked.check_out(&own(commit.id())).await).map_err(|err| {
            CheckoutError::Other {
                message: "Failed to update the working copy".to_owned(),
                err,
            }
        })?;
        self.current.tree = commit.tree();
        Ok(stats)
    }
    fn rename_workspace(&mut self, name: WorkspaceNameBuf) {
        self.current.workspace_name = name;
        self.renamed = true;
    }
    async fn reset(&mut self, commit: &jj_lib::commit::Commit) -> Result<(), ResetError> {
        (self.locked.reset(&own(commit.id())).await).map_err(|err| ResetError::Other {
            message: "Failed to reset the working copy".to_owned(),
            err,
        })?;
        self.current.tree = commit.tree();
        Ok(())
    }
    async fn recover(&mut self, commit: &jj_lib::commit::Commit) -> Result<(), ResetError> {
        self.reset(commit).await
    }
    fn sparse_patterns(&self) -> Result<&[RepoPathBuf], WorkingCopyStateError> {
        Ok(&self.current.sparse_patterns)
    }
    async fn set_sparse_patterns(
        &mut self,
        patterns: Vec<RepoPathBuf>,
    ) -> Result<CheckoutStats, CheckoutError> {
        if patterns == self.current.sparse_patterns {
            return Ok(CheckoutStats::default());
        }
        Err(CheckoutError::Other {
            message: "This working copy always shows the whole tree".to_owned(),
            err: "sparse patterns are not supported".into(),
        })
    }
    async fn finish(
        self: Box<Self>,
        operation_id: OperationId,
    ) -> Result<Box<dyn jj_lib::working_copy::WorkingCopy>, WorkingCopyStateError> {
        let Self {
            mut current,
            mut locked,
            renamed,
            ..
        } = *self;
        if renamed {
            (locked
                .rename_workspace(current.workspace_name.as_str())
                .await)
                .map_err(|err| state_error("Failed to rename the workspace", err))?;
        }
        (locked.finish(own(&operation_id)).await)
            .map_err(|err| state_error("Failed to record the working copy's operation", err))?;
        current.operation_id = operation_id;
        Ok(Box::new(current))
    }
}
