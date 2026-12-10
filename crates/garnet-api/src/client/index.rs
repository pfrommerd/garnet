//! The commit index of a repository behind a socket. Every index, revset and
//! stream is held open by the server for this connection; what is here are
//! handles to them, and a query is a request.
use std::sync::Arc;

use async_trait::async_trait;
use futures::future::LocalBoxFuture;
use futures::stream::LocalBoxStream;
use futures::{StreamExt as _, TryStreamExt as _};
use garnet_core::graph_index::{
    ChangeTargets, Evolution, GraphIndex, GraphIndexStore, MutableGraphIndex, Origin,
    ReadonlyGraphIndex,
};
use garnet_store::ids;
use jj_lib::backend::{BackendError, BackendResult, ChangeId, CommitId};
use jj_lib::graph::{GraphEdge, GraphEdgeType, GraphNode};
use jj_lib::index::{
    ChangeIdIndex, IndexError, IndexResult, ResolvedChangeState, ResolvedChangeTargets,
};
use jj_lib::index_store::{IndexStoreError, IndexStoreResult};
use jj_lib::object_id::{HexPrefix, PrefixResolution};
use jj_lib::operation::Operation;
use jj_lib::repo_path::{RepoPath, RepoPathBuf, RepoPathComponentBuf};
use jj_lib::revset::{ResolvedExpression, Revset, RevsetContainingFn, RevsetEvaluationError};
use jj_lib::store::Store;

use super::RepoConnection;
use crate::wire::revset::WireExpression;
use crate::wire::{
    ApiError, ApiResult, ChangeMatch, Handle, Id, IndexAnswer, IndexQuery, IndexRef, PrefixMatch,
    RevsetAnswer, RevsetItems, RevsetQuestion, RevsetStream, WireEdge, WirePrefix, path_from_wire,
    path_to_wire,
};

/// How many entries of a stream to ask for at once.
const PAGE: u32 = 1024;

/// Something the server holds open for this connection until dropped here.
#[derive(Debug)]
struct Remote {
    conn: Arc<RepoConnection>,
    handle: Handle,
}

impl Drop for Remote {
    fn drop(&mut self) {
        let handle = self.handle;
        self.conn
            .send(move |rpc, ctx| async move { rpc.release(ctx, handle).await });
    }
}

fn unexpected() -> ApiError {
    ApiError::Malformed("the server answered a different question".into())
}

fn index_error(err: ApiError) -> IndexError {
    IndexError::Other(err.into())
}

fn revset_error(err: ApiError) -> RevsetEvaluationError {
    match err {
        err @ (ApiError::NotFound { .. } | ApiError::Unsupported(_)) => {
            RevsetEvaluationError::Backend(err.into())
        }
        err => RevsetEvaluationError::Other(err.into()),
    }
}

/// jj's view of an index on the server.
#[derive(Debug, Clone)]
struct RemoteGraph {
    conn: Arc<RepoConnection>,
    /// A mutable index that could not be opened answers every query with why.
    target: Result<Arc<Remote>, ApiError>,
}

impl RemoteGraph {
    fn index(&self) -> ApiResult<IndexRef> {
        match &self.target {
            Ok(remote) => match remote.handle {
                Handle::Index(index) => Ok(index),
                _ => Err(unexpected()),
            },
            Err(err) => Err(err.clone()),
        }
    }

    async fn query(&self, query: IndexQuery) -> ApiResult<IndexAnswer> {
        let index = self.index()?;
        self.conn
            .call(move |rpc, ctx| async move { rpc.index_query(ctx, index, query).await })
            .await
    }

    fn query_blocking(&self, query: IndexQuery) -> ApiResult<IndexAnswer> {
        let index = self.index()?;
        self.conn
            .call_blocking(move |rpc, ctx| async move { rpc.index_query(ctx, index, query).await })
    }

    async fn flag(&self, query: IndexQuery) -> IndexResult<bool> {
        match self.query(query).await {
            Ok(IndexAnswer::Bool(flag)) => Ok(flag),
            Ok(_) => Err(index_error(unexpected())),
            Err(err) => Err(index_error(err)),
        }
    }

    async fn length(&self, query: IndexQuery) -> IndexResult<usize> {
        match self.query(query).await {
            Ok(IndexAnswer::Len(len)) => Ok(len),
            Ok(_) => Err(index_error(unexpected())),
            Err(err) => Err(index_error(err)),
        }
    }

    async fn commits(&self, query: IndexQuery) -> IndexResult<Vec<ids::CommitId>> {
        match self.query(query).await {
            Ok(IndexAnswer::Commits(ids)) => Ok(ids.iter().map(|id| id.commit().into()).collect()),
            Ok(_) => Err(index_error(unexpected())),
            Err(err) => Err(index_error(err)),
        }
    }

    fn change_ids(&self, heads: &mut dyn Iterator<Item = &CommitId>) -> RemoteChangeIds {
        RemoteChangeIds {
            graph: self.clone(),
            heads: heads.map(Id::of).collect(),
        }
    }
}

/// The graph queries, which any index answers.
impl RemoteGraph {
    async fn resolve_commit_prefix(
        &self,
        prefix: WirePrefix,
    ) -> IndexResult<PrefixResolution<ids::CommitId>> {
        match self.query(IndexQuery::ResolveCommitPrefix(prefix)).await {
            Ok(IndexAnswer::Prefix(found)) => Ok(match found {
                PrefixMatch::None => PrefixResolution::NoMatch,
                PrefixMatch::Single(id) => PrefixResolution::SingleMatch(id.commit().into()),
                PrefixMatch::Ambiguous => PrefixResolution::AmbiguousMatch,
            }),
            Ok(_) => Err(index_error(unexpected())),
            Err(err) => Err(index_error(err)),
        }
    }

    fn all_heads_for_gc(&self) -> IndexResult<Vec<ids::CommitId>> {
        match self.query_blocking(IndexQuery::AllHeadsForGc) {
            Ok(IndexAnswer::Commits(ids)) => Ok(ids.iter().map(|id| id.commit().into()).collect()),
            Ok(_) => Err(index_error(unexpected())),
            Err(err) => Err(index_error(err)),
        }
    }

    async fn changed_paths(&self, id: &ids::CommitId) -> IndexResult<Option<Vec<RepoPathBuf>>> {
        let paths = match self.query(IndexQuery::ChangedPaths(Id::of(id))).await {
            Ok(IndexAnswer::Paths(paths)) => paths,
            Ok(_) => return Err(index_error(unexpected())),
            Err(err) => return Err(index_error(err)),
        };
        let Some(paths) = paths else { return Ok(None) };
        let paths = (paths.iter())
            .map(|path| path_from_wire(path))
            .collect::<ApiResult<_>>()
            .map_err(index_error)?;
        Ok(Some(paths))
    }

    fn evaluate_revset(
        &self,
        expression: &ResolvedExpression,
    ) -> Result<Box<dyn Revset>, RevsetEvaluationError> {
        let expression = WireExpression::try_from(expression).map_err(revset_error)?;
        let index = self.index().map_err(revset_error)?;
        let revset = self
            .conn
            .call_blocking(move |rpc, ctx| async move {
                rpc.revset_evaluate(ctx, index, expression).await
            })
            .map_err(revset_error)?;
        Ok(Box::new(RemoteRevset(Arc::new(Remote {
            conn: self.conn.clone(),
            handle: Handle::Revset(revset),
        }))))
    }
}

/// Change ids among the ancestors of some heads, resolved by the server.
struct RemoteChangeIds {
    graph: RemoteGraph,
    heads: Vec<Id>,
}

#[async_trait]
impl ChangeIdIndex for RemoteChangeIds {
    async fn resolve_prefix(
        &self,
        prefix: &HexPrefix,
    ) -> IndexResult<PrefixResolution<ResolvedChangeTargets>> {
        let found = self
            .graph
            .change_targets(self.heads.clone(), WirePrefix::from_jj(prefix))
            .await?;
        Ok(match found {
            PrefixResolution::NoMatch => PrefixResolution::NoMatch,
            PrefixResolution::AmbiguousMatch => PrefixResolution::AmbiguousMatch,
            PrefixResolution::SingleMatch(targets) => {
                let targets = (targets.into_iter())
                    .map(|(id, visible)| {
                        let state = if visible {
                            ResolvedChangeState::Visible
                        } else {
                            ResolvedChangeState::Hidden
                        };
                        (id.0, state)
                    })
                    .collect();
                PrefixResolution::SingleMatch(ResolvedChangeTargets { targets })
            }
        })
    }

    async fn shortest_unique_prefix_len(&self, change: &ChangeId) -> IndexResult<usize> {
        self.graph
            .length(IndexQuery::ShortestChangePrefix {
                heads: self.heads.clone(),
                change: Id::of(change),
            })
            .await
    }
}

/// A revset the server evaluated and keeps for this connection.
#[derive(Debug)]
struct RemoteRevset(Arc<Remote>);

impl RemoteRevset {
    fn handle(remote: &Remote) -> u64 {
        match remote.handle {
            Handle::Revset(revset) => revset,
            _ => unreachable!("a revset holds a revset handle"),
        }
    }

    async fn ask(remote: &Remote, question: RevsetQuestion) -> ApiResult<RevsetAnswer> {
        let revset = Self::handle(remote);
        remote
            .conn
            .call(move |rpc, ctx| async move { rpc.revset_query(ctx, revset, question).await })
            .await
    }

    /// Pages of one of the revset's streams. The server's cursor is opened on
    /// the first poll and released when the stream is dropped unfinished.
    fn pages<'a>(
        &self,
        stream: RevsetStream,
    ) -> LocalBoxStream<'a, Result<RevsetItems, RevsetEvaluationError>> {
        enum Position {
            Start,
            At(Remote),
            End,
        }
        let revset = self.0.clone();
        futures::stream::try_unfold(Position::Start, move |position| {
            let revset = revset.clone();
            async move {
                let cursor = match position {
                    Position::End => return Ok(None),
                    Position::At(cursor) => cursor,
                    Position::Start => {
                        let handle = Self::handle(&revset);
                        let cursor = revset
                            .conn
                            .call(move |rpc, ctx| async move {
                                rpc.revset_stream(ctx, handle, stream).await
                            })
                            .await
                            .map_err(revset_error)?;
                        Remote {
                            conn: revset.conn.clone(),
                            handle: Handle::Cursor(cursor),
                        }
                    }
                };
                let Handle::Cursor(id) = cursor.handle else {
                    unreachable!("a cursor holds a cursor handle")
                };
                let page = cursor
                    .conn
                    .call(move |rpc, ctx| async move { rpc.revset_next(ctx, id, PAGE).await })
                    .await
                    .map_err(revset_error)?;
                let next = if page.done {
                    // The server has let go of it already.
                    std::mem::forget(cursor);
                    Position::End
                } else {
                    Position::At(cursor)
                };
                Ok(Some((page.items, next)))
            }
        })
        .boxed_local()
    }
}

fn wrong_stream<T>() -> Result<T, RevsetEvaluationError> {
    Err(revset_error(unexpected()))
}

#[async_trait(?Send)]
impl Revset for RemoteRevset {
    fn stream<'a>(&self) -> LocalBoxStream<'a, Result<CommitId, RevsetEvaluationError>>
    where
        Self: 'a,
    {
        self.pages(RevsetStream::Commits)
            .map_ok(|items| {
                let items = match items {
                    RevsetItems::Commits(ids) => ids.iter().map(|id| Ok(id.commit())).collect(),
                    _ => vec![wrong_stream()],
                };
                futures::stream::iter(items)
            })
            .try_flatten()
            .boxed_local()
    }

    fn commit_change_ids<'a>(
        &self,
    ) -> LocalBoxStream<'a, Result<(CommitId, ChangeId), RevsetEvaluationError>>
    where
        Self: 'a,
    {
        self.pages(RevsetStream::CommitChanges)
            .map_ok(|items| {
                let items = match items {
                    RevsetItems::CommitChanges(ids) => (ids.iter())
                        .map(|(commit, change)| Ok((commit.commit(), change.change())))
                        .collect(),
                    _ => vec![wrong_stream()],
                };
                futures::stream::iter(items)
            })
            .try_flatten()
            .boxed_local()
    }

    fn stream_graph<'a>(
        &self,
    ) -> LocalBoxStream<'a, Result<GraphNode<CommitId>, RevsetEvaluationError>>
    where
        Self: 'a,
    {
        self.pages(RevsetStream::Graph)
            .map_ok(|items| {
                let items = match items {
                    RevsetItems::Graph(nodes) => (nodes.iter())
                        .map(|(commit, edges)| {
                            let edges = (edges.iter())
                                .map(|(target, kind)| GraphEdge {
                                    target: target.commit(),
                                    edge_type: match kind {
                                        WireEdge::Missing => GraphEdgeType::Missing,
                                        WireEdge::Direct => GraphEdgeType::Direct,
                                        WireEdge::Indirect => GraphEdgeType::Indirect,
                                    },
                                })
                                .collect();
                            Ok((commit.commit(), edges))
                        })
                        .collect(),
                    _ => vec![wrong_stream()],
                };
                futures::stream::iter(items)
            })
            .try_flatten()
            .boxed_local()
    }

    async fn is_empty(&self) -> Result<bool, RevsetEvaluationError> {
        match Self::ask(&self.0, RevsetQuestion::IsEmpty).await {
            Ok(RevsetAnswer::Bool(empty)) => Ok(empty),
            Ok(_) => wrong_stream(),
            Err(err) => Err(revset_error(err)),
        }
    }

    async fn count_estimate(&self) -> Result<(usize, Option<usize>), RevsetEvaluationError> {
        match Self::ask(&self.0, RevsetQuestion::CountEstimate).await {
            Ok(RevsetAnswer::Count(low, high)) => Ok((low, high)),
            Ok(_) => wrong_stream(),
            Err(err) => Err(revset_error(err)),
        }
    }

    fn containing_fn<'a>(&self) -> Box<RevsetContainingFn<'a>>
    where
        Self: 'a,
    {
        let revset = self.0.clone();
        Box::new(move |commit| {
            let (revset, commit) = (revset.clone(), Id::of(commit));
            let contains: LocalBoxFuture<'a, _> = Box::pin(async move {
                match Self::ask(&revset, RevsetQuestion::Contains(commit)).await {
                    Ok(RevsetAnswer::Bool(contains)) => Ok(contains),
                    Ok(_) => wrong_stream(),
                    Err(err) => Err(revset_error(err)),
                }
            });
            contains
        })
    }
}

/// The index store of a repository behind a socket.
#[derive(Debug)]
pub struct SocketIndex {
    conn: Arc<RepoConnection>,
}

impl SocketIndex {
    pub fn new(conn: Arc<RepoConnection>) -> Self {
        Self { conn }
    }

    fn readonly(&self, index: u64) -> SocketReadonlyIndex {
        SocketReadonlyIndex(RemoteGraph {
            conn: self.conn.clone(),
            target: Ok(Arc::new(Remote {
                conn: self.conn.clone(),
                handle: Handle::Index(IndexRef::Readonly(index)),
            })),
        })
    }
}

impl GraphIndexStore for SocketIndex {
    const NAME: &'static str = "garnet-socket";
    type Readonly = SocketReadonlyIndex;

    async fn index_at_operation(&self, op: &Operation) -> IndexStoreResult<SocketReadonlyIndex> {
        let id = Id::of(op.id());
        let index = self
            .conn
            .call(move |rpc, ctx| async move { rpc.index_open(ctx, id).await })
            .await
            .map_err(|err| IndexStoreError::Read(err.into()))?;
        Ok(self.readonly(index))
    }

    fn write_index(
        &self,
        index: SocketMutableIndex,
        op: &Operation,
    ) -> IndexStoreResult<SocketReadonlyIndex> {
        // jj has already written the operation and its view; the server reads
        // them from its own store.
        let write = || {
            let IndexRef::Mutable(index) = index.graph.index()? else {
                return Err(unexpected());
            };
            let id = Id::of(op.id());
            self.conn
                .call_blocking(move |rpc, ctx| async move { rpc.index_write(ctx, index, id).await })
        };
        let written = write().map_err(|err| IndexStoreError::Write(err.into()))?;
        Ok(self.readonly(written))
    }
}

/// The index of one operation.
#[derive(Debug)]
pub struct SocketReadonlyIndex(RemoteGraph);

/// An index being extended by a transaction. What Garnet's contract asks
/// beyond jj's is recorded per operation, so `base` answers it.
#[derive(Debug)]
pub struct SocketMutableIndex {
    base: RemoteGraph,
    graph: RemoteGraph,
}

/// The queries of Garnet's contract that any index answers.
impl RemoteGraph {
    /// The commits of the change `prefix` names among the ancestors of `heads`.
    async fn change_targets(
        &self,
        heads: Vec<Id>,
        prefix: WirePrefix,
    ) -> IndexResult<PrefixResolution<ChangeTargets<ids::CommitId>>> {
        match self
            .query(IndexQuery::ResolveChangePrefix { heads, prefix })
            .await
        {
            Ok(IndexAnswer::Change(found)) => Ok(match found {
                ChangeMatch::None => PrefixResolution::NoMatch,
                ChangeMatch::Ambiguous => PrefixResolution::AmbiguousMatch,
                ChangeMatch::Single(targets) => PrefixResolution::SingleMatch(
                    (targets.iter())
                        .map(|(id, visible)| (id.commit().into(), *visible))
                        .collect(),
                ),
            }),
            Ok(_) => Err(index_error(unexpected())),
            Err(err) => Err(index_error(err)),
        }
    }
}

/// The queries of Garnet's contract, asked of a readonly index.
impl RemoteGraph {
    async fn predecessors(
        &self,
        commit: &ids::CommitId,
    ) -> IndexResult<Option<Evolution<ids::CommitId, ids::OperationId>>> {
        match self.query(IndexQuery::Predecessors(Id::of(commit))).await {
            Ok(IndexAnswer::Evolution(entry)) => Ok(entry.map(|entry| Evolution {
                commit: entry.commit.commit().into(),
                predecessors: (entry.predecessors.iter())
                    .map(|id| id.commit().into())
                    .collect(),
                operation: entry.operation.map(|id| id.operation().into()),
                order: entry.order,
            })),
            Ok(_) => Err(index_error(unexpected())),
            Err(err) => Err(index_error(err)),
        }
    }

    async fn last_change(
        &self,
        at: &ids::CommitId,
        path: &RepoPath,
        kind: Origin,
    ) -> BackendResult<Option<ids::CommitId>> {
        let query = IndexQuery::LastChange {
            at: Id::of(at),
            path: path_to_wire(path),
            kind,
        };
        match self.query(query).await? {
            IndexAnswer::MaybeCommit(changed) => Ok(changed.map(|id| id.commit().into())),
            _ => Err(unexpected().into()),
        }
    }

    fn last_changes_in<'a>(
        &'a self,
        at: &'a ids::CommitId,
        dir: &'a RepoPath,
        kind: Origin,
        after: Option<RepoPathComponentBuf>,
    ) -> impl futures::Stream<Item = BackendResult<(RepoPathComponentBuf, ids::CommitId)>> + Send + 'a
    {
        // A page at a time, so stopping early stops reading.
        let (at, dir) = (Id::of(at), path_to_wire(dir));
        futures::stream::try_unfold(
            Some(after.map(|p| p.as_internal_str().to_owned())),
            move |start| {
                let (at, dir) = (at.clone(), dir.clone());
                async move {
                    let Some(after) = start else {
                        return BackendResult::Ok(None);
                    };
                    let query = IndexQuery::LastChangesIn {
                        at,
                        dir,
                        kind,
                        after,
                        limit: PAGE,
                    };
                    let IndexAnswer::Entries(page) = self.query(query).await? else {
                        return Err(unexpected().into());
                    };
                    let next = (page.len() == PAGE as usize)
                        .then(|| Some(page.last().expect("full page").0.clone()));
                    let page = page.into_iter().map(|(name, id)| {
                        let name = RepoPathComponentBuf::new(name)
                            .map_err(|e| BackendError::Other(e.to_string().into()))?;
                        Ok((name, id.commit().into()))
                    });
                    Ok(Some((futures::stream::iter(page), next)))
                }
            },
        )
        .try_flatten()
    }
}

macro_rules! graph_index {
    ($index:ty, $graph:tt, $recorded:tt) => {
        impl GraphIndex for $index {
            type CommitId = ids::CommitId;
            type ChangeId = ids::ChangeId;
            type OperationId = ids::OperationId;

            async fn contains(&self, commit: &ids::CommitId) -> IndexResult<bool> {
                self.$graph.flag(IndexQuery::Has(Id::of(commit))).await
            }
            async fn is_ancestor(
                &self,
                ancestor: &ids::CommitId,
                commit: &ids::CommitId,
            ) -> IndexResult<bool> {
                (self.$graph)
                    .flag(IndexQuery::IsAncestor(Id::of(ancestor), Id::of(commit)))
                    .await
            }
            async fn predecessors(
                &self,
                commit: &ids::CommitId,
            ) -> IndexResult<Option<Evolution<ids::CommitId, ids::OperationId>>> {
                self.$recorded.predecessors(commit).await
            }
            async fn resolve_commit_prefix(
                &self,
                prefix: &ids::IdPrefix<ids::CommitId>,
            ) -> IndexResult<PrefixResolution<ids::CommitId>> {
                (self.$graph)
                    .resolve_commit_prefix(WirePrefix::of(prefix))
                    .await
            }
            async fn shortest_commit_prefix_len(
                &self,
                commit: &ids::CommitId,
            ) -> IndexResult<usize> {
                (self.$graph)
                    .length(IndexQuery::ShortestCommitPrefix(Id::of(commit)))
                    .await
            }
            async fn resolve_change_prefix(
                &self,
                heads: &[ids::CommitId],
                prefix: &ids::IdPrefix<ids::ChangeId, true>,
            ) -> IndexResult<PrefixResolution<ChangeTargets<ids::CommitId>>> {
                let heads = heads.iter().map(Id::of).collect();
                (self.$graph)
                    .change_targets(heads, WirePrefix::of(prefix))
                    .await
            }
            async fn shortest_change_prefix_len(
                &self,
                heads: &[ids::CommitId],
                change: &ids::ChangeId,
            ) -> IndexResult<usize> {
                (self.$graph)
                    .length(IndexQuery::ShortestChangePrefix {
                        heads: heads.iter().map(Id::of).collect(),
                        change: Id::of(change),
                    })
                    .await
            }
            async fn last_change(
                &self,
                at: &ids::CommitId,
                path: &RepoPath,
                kind: Origin,
            ) -> BackendResult<Option<ids::CommitId>> {
                self.$recorded.last_change(at, path, kind).await
            }
            fn last_changes_in<'a>(
                &'a self,
                at: &'a ids::CommitId,
                dir: &'a RepoPath,
                kind: Origin,
                after: Option<RepoPathComponentBuf>,
            ) -> impl futures::Stream<Item = BackendResult<(RepoPathComponentBuf, ids::CommitId)>>
            + Send
            + 'a {
                self.$recorded.last_changes_in(at, dir, kind, after)
            }
            async fn common_ancestors(
                &self,
                first: &[ids::CommitId],
                second: &[ids::CommitId],
            ) -> IndexResult<Vec<ids::CommitId>> {
                let wire = |ids: &[ids::CommitId]| ids.iter().map(Id::of).collect();
                (self.$graph)
                    .commits(IndexQuery::CommonAncestors(wire(first), wire(second)))
                    .await
            }
            async fn heads(&self, candidates: &[ids::CommitId]) -> IndexResult<Vec<ids::CommitId>> {
                let candidates = candidates.iter().map(Id::of).collect();
                self.$graph.commits(IndexQuery::Heads(candidates)).await
            }
            fn all_heads_for_gc(&self) -> IndexResult<impl Iterator<Item = ids::CommitId> + '_> {
                Ok(self.$graph.all_heads_for_gc()?.into_iter())
            }
            async fn changed_paths(
                &self,
                commit: &ids::CommitId,
            ) -> IndexResult<Option<Vec<RepoPathBuf>>> {
                self.$graph.changed_paths(commit).await
            }
            fn evaluate_revset(
                &self,
                expression: &ResolvedExpression,
                _: &Arc<Store>,
            ) -> Result<Box<dyn Revset>, RevsetEvaluationError> {
                self.$graph.evaluate_revset(expression)
            }
        }
    };
}
graph_index!(SocketReadonlyIndex, 0, 0);
graph_index!(SocketMutableIndex, graph, base);

impl ReadonlyGraphIndex for SocketReadonlyIndex {
    type Mutable = SocketMutableIndex;

    fn change_ids(
        &self,
        heads: &mut dyn Iterator<Item = &CommitId>,
    ) -> IndexResult<Box<dyn ChangeIdIndex>> {
        Ok(Box::new(self.0.change_ids(heads)))
    }

    fn start_modification(&self) -> SocketMutableIndex {
        // jj cannot be told that this failed; the index it gets says so when used.
        let conn = self.0.conn.clone();
        let started = self.0.index().and_then(|base| {
            let IndexRef::Readonly(base) = base else {
                return Err(unexpected());
            };
            conn.call_blocking(move |rpc, ctx| async move {
                rpc.index_start_modification(ctx, base).await
            })
        });
        SocketMutableIndex {
            base: self.0.clone(),
            graph: RemoteGraph {
                target: started.map(|index| {
                    Arc::new(Remote {
                        conn: conn.clone(),
                        handle: Handle::Index(IndexRef::Mutable(index)),
                    })
                }),
                conn,
            },
        }
    }
}

impl SocketMutableIndex {
    fn handle(&self) -> ApiResult<u64> {
        match self.graph.index()? {
            IndexRef::Mutable(index) => Ok(index),
            IndexRef::Readonly(_) => Err(unexpected()),
        }
    }
}

impl MutableGraphIndex for SocketMutableIndex {
    type Readonly = SocketReadonlyIndex;

    fn change_ids(
        &self,
        heads: &mut dyn Iterator<Item = &CommitId>,
    ) -> IndexResult<Box<dyn ChangeIdIndex + '_>> {
        Ok(Box::new(self.graph.change_ids(heads)))
    }

    async fn add_commit(&mut self, commit: &jj_lib::commit::Commit) -> IndexResult<()> {
        // The commit is in the store by now; its id is all the server needs.
        let (index, commit) = (self.handle().map_err(index_error)?, Id::of(commit.id()));
        self.graph
            .conn
            .call(move |rpc, ctx| async move { rpc.index_add_commit(ctx, index, commit).await })
            .await
            .map_err(index_error)
    }

    fn merge_in(&mut self, other: &SocketReadonlyIndex) -> IndexResult<()> {
        let merge = || {
            let index = self.handle()?;
            let IndexRef::Readonly(other) = other.0.index()? else {
                return Err(unexpected());
            };
            self.graph.conn.call_blocking(move |rpc, ctx| async move {
                rpc.index_merge_in(ctx, index, other).await
            })
        };
        merge().map_err(index_error)
    }
}
