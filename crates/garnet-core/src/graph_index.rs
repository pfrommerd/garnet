//! Garnet's index contract. jj sees it through [`crate::Jj`].
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::fmt::Debug;
use std::future::Future;
use std::hash::Hash;
use std::sync::Arc;

use futures::Stream;
use jj_lib::backend::CommitId;
use jj_lib::index::{ChangeIdIndex, IndexResult};
use jj_lib::index_store::IndexStoreResult;
use jj_lib::object_id::PrefixResolution;
use jj_lib::operation::Operation;
use jj_lib::revset::{ResolvedExpression, Revset, RevsetEvaluationError};
use jj_lib::store::Store;

use crate::ids::Id;

/// The commits of a change, each with whether it is visible from the heads asked about.
pub type ChangeTargets<C> = Vec<(C, bool)>;

/// One step of the history of a commit in index `I`.
pub type EvolutionOf<I> = Evolution<<I as GraphIndex>::CommitId, <I as GraphIndex>::OperationId>;

/// Queries answered by both readonly and mutable indexes.
pub trait GraphIndex: Send + Sync + 'static {
    type CommitId: Id;
    type ChangeId: Id;
    type OperationId: Id;
    fn contains(&self, commit: &Self::CommitId) -> impl Future<Output = IndexResult<bool>> + Send;
    fn is_ancestor(
        &self,
        ancestor: &Self::CommitId,
        commit: &Self::CommitId,
    ) -> impl Future<Output = IndexResult<bool>> + Send;
    /// What `commit` replaced, if an indexed operation recorded it.
    fn predecessors(
        &self,
        commit: &Self::CommitId,
    ) -> impl Future<Output = IndexResult<Option<EvolutionOf<Self>>>> + Send;
    /// `starts` and everything they replaced, each commit before its
    /// predecessors. Only what is consumed is looked up.
    fn evolution(
        &self,
        starts: &[Self::CommitId],
    ) -> impl Stream<Item = IndexResult<EvolutionOf<Self>>> + '_
    where
        Self: Sized,
    {
        Walk::new(
            async |commit: &Self::CommitId| self.predecessors(commit).await,
            starts,
        )
        .into_stream()
    }
    /// Origin in an immutable commit, independent of an operation snapshot.
    fn last_change(
        &self,
        at: &Self::CommitId,
        path: &RepoPath,
        kind: Origin,
    ) -> impl Future<Output = BackendResult<Option<Self::CommitId>>> + Send;

    /// Child origins in name order, optionally starting strictly after a name.
    fn last_changes_in<'a>(
        &'a self,
        at: &'a Self::CommitId,
        dir: &'a RepoPath,
        kind: Origin,
        after: Option<RepoPathComponentBuf>,
    ) -> impl Stream<Item = BackendResult<(RepoPathComponentBuf, Self::CommitId)>> + Send + 'a;

    /// The commit whose id starts with `prefix`, if there is exactly one.
    fn resolve_commit_prefix(
        &self,
        prefix: &<Self::CommitId as Id>::Prefix,
    ) -> impl Future<Output = IndexResult<PrefixResolution<Self::CommitId>>> + Send;
    /// How many digits of `commit`'s id tell it apart from every other.
    fn shortest_commit_prefix_len(
        &self,
        commit: &Self::CommitId,
    ) -> impl Future<Output = IndexResult<usize>> + Send;
    /// The commits of the one change whose id starts with `prefix`, among the
    /// changes that have a commit reachable from `heads`.
    fn resolve_change_prefix(
        &self,
        heads: &[Self::CommitId],
        prefix: &<Self::ChangeId as Id>::Prefix,
    ) -> impl Future<Output = IndexResult<PrefixResolution<ChangeTargets<Self::CommitId>>>> + Send;
    /// How many digits of `change` tell it apart from every other change
    /// that has a commit reachable from `heads`.
    fn shortest_change_prefix_len(
        &self,
        heads: &[Self::CommitId],
        change: &Self::ChangeId,
    ) -> impl Future<Output = IndexResult<usize>> + Send;

    /// The commits that are ancestors of both a commit of `first` and one of
    /// `second`, and that no other such commit descends from.
    fn common_ancestors(
        &self,
        first: &[Self::CommitId],
        second: &[Self::CommitId],
    ) -> impl Future<Output = IndexResult<Vec<Self::CommitId>>> + Send;
    /// The `candidates` that are not ancestors of another candidate.
    fn heads(
        &self,
        candidates: &[Self::CommitId],
    ) -> impl Future<Output = IndexResult<Vec<Self::CommitId>>> + Send;
    /// Heads that between them reach every indexed commit, visible or not.
    fn all_heads_for_gc(&self) -> IndexResult<impl Iterator<Item = Self::CommitId> + '_>;
    /// The paths `commit` changed, if the index recorded them.
    fn changed_paths(
        &self,
        commit: &Self::CommitId,
    ) -> impl Future<Output = IndexResult<Option<Vec<RepoPathBuf>>>> + Send;
    /// The commits `expression` selects. jj defines both the expression and
    /// what can be asked of the result.
    fn evaluate_revset(
        &self,
        expression: &ResolvedExpression,
        store: &Arc<Store>,
    ) -> Result<Box<dyn Revset>, RevsetEvaluationError>;
}

pub trait ReadonlyGraphIndex: GraphIndex + Sized {
    type Mutable: MutableGraphIndex<
            Readonly = Self,
            CommitId = Self::CommitId,
            ChangeId = Self::ChangeId,
            OperationId = Self::OperationId,
        >;

    fn change_ids(
        &self,
        heads: &mut dyn Iterator<Item = &CommitId>,
    ) -> IndexResult<Box<dyn ChangeIdIndex>>;
    fn start_modification(&self) -> Self::Mutable;
}

pub trait MutableGraphIndex: GraphIndex + Sized {
    type Readonly: ReadonlyGraphIndex<
            Mutable = Self,
            CommitId = Self::CommitId,
            ChangeId = Self::ChangeId,
            OperationId = Self::OperationId,
        >;

    fn change_ids(
        &self,
        heads: &mut dyn Iterator<Item = &CommitId>,
    ) -> IndexResult<Box<dyn ChangeIdIndex + '_>>;
    fn add_commit(
        &mut self,
        commit: &jj_lib::commit::Commit,
    ) -> impl Future<Output = IndexResult<()>> + Send;
    fn merge_in(&mut self, other: &Self::Readonly) -> IndexResult<()>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Origin {
    /// The full entry at this path, including name, type and executable bit.
    Path,
    /// Bytes of the file (or contents of the directory), following exact moves.
    Content,
}
use jj_lib::backend::BackendResult;
use jj_lib::repo_path::{RepoPath, RepoPathBuf, RepoPathComponentBuf};

pub trait GraphIndexStore: Send + Sync + Debug + 'static {
    /// The name jj reports for this index store.
    const NAME: &'static str;
    type Readonly: ReadonlyGraphIndex;

    /// Loads the index for `op`, building missing parts from this store's
    /// object source. jj evaluates this on the calling thread, so the future
    /// need not be `Send`.
    fn index_at_operation(
        &self,
        op: &Operation,
    ) -> impl Future<Output = IndexStoreResult<Self::Readonly>>;
    fn write_index(
        &self,
        index: <Self::Readonly as ReadonlyGraphIndex>::Mutable,
        op: &Operation,
    ) -> IndexStoreResult<Self::Readonly>;
}

/// One step of a commit's history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Evolution<C, O> {
    pub commit: C,
    pub predecessors: Vec<C>,
    /// Absent when no indexed operation recorded this commit.
    pub operation: Option<O>,
    /// Depth of the recording operation in the operation log. Predecessors
    /// always have a smaller one.
    pub order: u64,
}

impl<C, O> Evolution<C, O> {
    /// A commit no indexed operation recorded.
    pub fn unrecorded(commit: C) -> Self {
        Self {
            commit,
            predecessors: vec![],
            operation: None,
            order: 0,
        }
    }
}

/// Walks predecessors newest first without reading more than is consumed.
pub struct Walk<F, C, O> {
    lookup: F,
    /// Unresolved commits sort first and are queued again once resolved.
    queue: BinaryHeap<(u64, C)>,
    resolved: HashMap<C, Evolution<C, O>>,
    seen: HashSet<C>,
}

impl<C: Clone + Ord + Hash, O, F: AsyncFn(&C) -> IndexResult<Option<Evolution<C, O>>>>
    Walk<F, C, O>
{
    pub fn new(lookup: F, starts: &[C]) -> Self {
        let mut walk = Self {
            lookup,
            queue: BinaryHeap::new(),
            resolved: HashMap::new(),
            seen: HashSet::new(),
        };
        for start in starts {
            if walk.seen.insert(start.clone()) {
                walk.queue.push((u64::MAX, start.clone()));
            }
        }
        walk
    }

    async fn resolve(&mut self, commit: C) -> IndexResult<()> {
        let entry = (self.lookup)(&commit)
            .await?
            .unwrap_or_else(|| Evolution::unrecorded(commit.clone()));
        self.queue.push((entry.order, commit.clone()));
        self.resolved.insert(commit, entry);
        Ok(())
    }

    async fn step(&mut self) -> IndexResult<Option<Evolution<C, O>>> {
        loop {
            let Some((_, commit)) = self.queue.pop() else {
                return Ok(None);
            };
            let Some(entry) = self.resolved.remove(&commit) else {
                self.resolve(commit).await?;
                continue;
            };
            for predecessor in &entry.predecessors {
                if self.seen.insert(predecessor.clone()) {
                    self.queue.push((u64::MAX, predecessor.clone()));
                }
            }
            return Ok(Some(entry));
        }
    }
    pub fn into_stream(self) -> impl Stream<Item = IndexResult<Evolution<C, O>>> {
        futures::stream::try_unfold(self, |mut walk| async move {
            Ok(walk.step().await?.map(|entry| (entry, walk)))
        })
    }
}
