//! The commit indexes one connection holds open.
//!
//! jj evaluates revsets as streams that cannot leave their thread, so each
//! connection that uses the index gets a thread of its own. Everything the
//! connection holds open lives there and goes away with it.

use std::collections::HashMap;
use std::sync::Arc;

use futures::stream::LocalBoxStream;
use futures::{StreamExt as _, TryStreamExt as _};
use garnet_core::JjId;
use garnet_core::graph_index::{GraphIndex, MutableGraphIndex as _, ReadonlyGraphIndex};
use jj_lib::backend::{ChangeId, CommitId};
use jj_lib::graph::{GraphEdgeType, GraphNode};
use jj_lib::index::{ChangeIdIndex, ResolvedChangeState};
use jj_lib::object_id::PrefixResolution;
use jj_lib::op_store::{OpStore, OperationId};
use jj_lib::operation::Operation;
use jj_lib::revset::{ResolvedExpression, Revset, RevsetContainingFn, RevsetEvaluationError};
use jj_lib::store::Store;
use tokio::sync::{mpsc, oneshot};

use super::Served;
use crate::wire::revset::WireExpression;
use crate::wire::{
    ApiError, ApiResult, ChangeMatch, Handle, Id, IndexAnswer, IndexQuery, IndexRef, PrefixMatch,
    RevsetAnswer, RevsetItems, RevsetPage, RevsetQuestion, RevsetStream, WireEdge, WireEvolution,
    error_chain, path_from_wire, path_to_wire,
};

/// The most a page of a stream carries, whatever the client asks for.
const MAX_PAGE: u32 = 4096;

type Reply<T> = oneshot::Sender<ApiResult<T>>;

pub(super) enum Command {
    Open(OperationId, Reply<u64>),
    StartModification(u64, Reply<u64>),
    AddCommit(u64, CommitId, Reply<()>),
    MergeIn(u64, u64, Reply<()>),
    Write(u64, OperationId, Reply<u64>),
    Query(IndexRef, IndexQuery, Reply<IndexAnswer>),
    Evaluate(IndexRef, WireExpression, Reply<u64>),
    Ask(u64, RevsetQuestion, Reply<RevsetAnswer>),
    Stream(u64, RevsetStream, Reply<u64>),
    Next(u64, u32, Reply<RevsetPage>),
    Release(Handle),
}

type Mutable<R> =
    <<R as garnet_core::graph_index::GraphIndexStore>::Readonly as ReadonlyGraphIndex>::Mutable;
type Results<T> = LocalBoxStream<'static, Result<T, RevsetEvaluationError>>;

enum Cursor {
    Commits(Results<CommitId>),
    CommitChanges(Results<(CommitId, ChangeId)>),
    Graph(Results<GraphNode<CommitId>>),
}

struct Evaluated {
    revset: Box<dyn Revset>,
    contains: Option<Box<RevsetContainingFn<'static>>>,
}

struct State<R: Served> {
    repository: Arc<R>,
    store: Arc<Store>,
    operations: Arc<dyn OpStore>,
    next: u64,
    readonly: HashMap<u64, R::Readonly>,
    mutable: HashMap<u64, Mutable<R>>,
    /// The change ids of the readonly index and heads asked about last.
    change_ids: Option<((u64, Vec<Id>), Box<dyn ChangeIdIndex>)>,
    revsets: HashMap<u64, Evaluated>,
    cursors: HashMap<u64, Cursor>,
}

/// Starts the thread of one connection. It ends when the sender is dropped.
pub(super) fn spawn<R: Served>(
    repository: Arc<R>,
    store: Arc<Store>,
    operations: Arc<dyn OpStore>,
) -> std::io::Result<mpsc::UnboundedSender<Command>> {
    let (sender, mut commands) = mpsc::unbounded_channel();
    let runtime = tokio::runtime::Handle::current();
    std::thread::Builder::new()
        .name("garnet-index".into())
        .spawn(move || {
            runtime.block_on(async move {
                let mut state = State {
                    repository,
                    store,
                    operations,
                    next: 0,
                    readonly: HashMap::new(),
                    mutable: HashMap::new(),
                    change_ids: None,
                    revsets: HashMap::new(),
                    cursors: HashMap::new(),
                };
                while let Some(command) = commands.recv().await {
                    state.run(command).await;
                }
            });
        })?;
    Ok(sender)
}

fn unknown(what: &str) -> ApiError {
    ApiError::Malformed(format!("no such {what} is open on this connection"))
}

fn index_error(err: jj_lib::index::IndexError) -> ApiError {
    ApiError::other(err)
}

fn revset_error(err: RevsetEvaluationError) -> ApiError {
    match err {
        RevsetEvaluationError::Backend(err) => err.into(),
        RevsetEvaluationError::Other(err) => ApiError::Other(error_chain(err.as_ref())),
    }
}

fn commits(ids: &[Id]) -> Vec<CommitId> {
    ids.iter().map(Id::commit).collect()
}

/// A commit a client named, as the index names it.
fn typed<C: JjId<CommitId>>(id: &Id) -> C {
    C::from_jj(id.commit())
}

fn ids<C: JjId<CommitId>>(commits: impl IntoIterator<Item = C>) -> Vec<Id> {
    (commits.into_iter()).map(|id| Id::of(id.as_jj())).collect()
}

/// The graph queries, which readonly and mutable indexes both answer.
async fn graph_query<I: GraphIndex<CommitId: JjId<CommitId>>>(
    index: &I,
    query: IndexQuery,
) -> ApiResult<IndexAnswer> {
    use IndexAnswer as A;
    use IndexQuery as Q;
    let typed = typed::<I::CommitId>;
    let all = |ids: &[Id]| ids.iter().map(typed).collect::<Vec<_>>();
    let answer = match query {
        Q::ShortestCommitPrefix(id) => A::Len(
            index
                .shortest_commit_prefix_len(&typed(&id))
                .await
                .map_err(index_error)?,
        ),
        Q::ResolveCommitPrefix(prefix) => A::Prefix(
            match index
                .resolve_commit_prefix(&prefix.to()?)
                .await
                .map_err(index_error)?
            {
                PrefixResolution::NoMatch => PrefixMatch::None,
                PrefixResolution::SingleMatch(id) => PrefixMatch::Single(Id::of(id.as_jj())),
                PrefixResolution::AmbiguousMatch => PrefixMatch::Ambiguous,
            },
        ),
        Q::Has(id) => A::Bool(index.contains(&typed(&id)).await.map_err(index_error)?),
        Q::IsAncestor(ancestor, descendant) => A::Bool(
            index
                .is_ancestor(&typed(&ancestor), &typed(&descendant))
                .await
                .map_err(index_error)?,
        ),
        Q::CommonAncestors(first, second) => A::Commits(ids(index
            .common_ancestors(&all(&first), &all(&second))
            .await
            .map_err(index_error)?)),
        Q::AllHeadsForGc => A::Commits(ids(index.all_heads_for_gc().map_err(index_error)?)),
        Q::Heads(candidates) => A::Commits(ids(index
            .heads(&all(&candidates))
            .await
            .map_err(index_error)?)),
        Q::ChangedPaths(id) => {
            let paths = index
                .changed_paths(&typed(&id))
                .await
                .map_err(index_error)?;
            A::Paths(paths.map(|paths| paths.iter().map(|path| path_to_wire(path)).collect()))
        }
        Q::Predecessors(_)
        | Q::LastChange { .. }
        | Q::LastChangesIn { .. }
        | Q::ResolveChangePrefix { .. }
        | Q::ShortestChangePrefix { .. } => {
            return Err(ApiError::Malformed("not a query of the graph".into()));
        }
    };
    Ok(answer)
}

impl<R: Served> State<R> {
    fn allocate(&mut self) -> u64 {
        self.next += 1;
        self.next
    }

    async fn run(&mut self, command: Command) {
        // A reply nobody waits for is a request that was cancelled.
        match command {
            Command::Open(operation, reply) => {
                reply.send(self.open(operation).await).ok();
            }
            Command::StartModification(base, reply) => {
                let started = match self.readonly.get(&base) {
                    Some(index) => {
                        let index = index.start_modification();
                        let handle = self.allocate();
                        self.mutable.insert(handle, index);
                        Ok(handle)
                    }
                    None => Err(unknown("index")),
                };
                reply.send(started).ok();
            }
            Command::AddCommit(index, commit, reply) => {
                reply.send(self.add_commit(index, commit).await).ok();
            }
            Command::MergeIn(index, other, reply) => {
                let merged = match (self.mutable.get_mut(&index), self.readonly.get(&other)) {
                    (Some(index), Some(other)) => index.merge_in(other).map_err(index_error),
                    _ => Err(unknown("index")),
                };
                reply.send(merged).ok();
            }
            Command::Write(index, operation, reply) => {
                reply.send(self.write(index, operation).await).ok();
            }
            Command::Query(index, query, reply) => {
                reply.send(self.query(index, query).await).ok();
            }
            Command::Evaluate(index, expression, reply) => {
                reply.send(self.evaluate(index, expression)).ok();
            }
            Command::Ask(revset, question, reply) => {
                reply.send(self.ask(revset, question).await).ok();
            }
            Command::Stream(revset, stream, reply) => {
                let opened = match self.revsets.get(&revset) {
                    Some(evaluated) => {
                        let cursor = match stream {
                            RevsetStream::Commits => Cursor::Commits(evaluated.revset.stream()),
                            RevsetStream::CommitChanges => {
                                Cursor::CommitChanges(evaluated.revset.commit_change_ids())
                            }
                            RevsetStream::Graph => Cursor::Graph(evaluated.revset.stream_graph()),
                        };
                        let handle = self.allocate();
                        self.cursors.insert(handle, cursor);
                        Ok(handle)
                    }
                    None => Err(unknown("revset")),
                };
                reply.send(opened).ok();
            }
            Command::Next(cursor, limit, reply) => {
                reply.send(self.next(cursor, limit).await).ok();
            }
            Command::Release(handle) => match handle {
                Handle::Index(IndexRef::Readonly(index)) => {
                    self.readonly.remove(&index);
                    if matches!(&self.change_ids, Some(((of, _), _)) if *of == index) {
                        self.change_ids = None;
                    }
                }
                Handle::Index(IndexRef::Mutable(index)) => {
                    self.mutable.remove(&index);
                }
                Handle::Revset(revset) => {
                    self.revsets.remove(&revset);
                }
                Handle::Cursor(cursor) => {
                    self.cursors.remove(&cursor);
                }
            },
        }
    }

    async fn operation(&self, id: OperationId) -> ApiResult<Operation> {
        let data = self.operations.read_operation(&id).await?;
        Ok(Operation::new(self.operations.clone(), id, data))
    }

    async fn open(&mut self, operation: OperationId) -> ApiResult<u64> {
        let operation = self.operation(operation).await?;
        let index =
            (self.repository.index_at_operation(&operation).await).map_err(ApiError::other)?;
        let handle = self.allocate();
        self.readonly.insert(handle, index);
        Ok(handle)
    }

    async fn add_commit(&mut self, index: u64, commit: CommitId) -> ApiResult<()> {
        let commit = self.store.get_commit_async(&commit).await?;
        let index = self
            .mutable
            .get_mut(&index)
            .ok_or_else(|| unknown("index"))?;
        index.add_commit(&commit).await.map_err(index_error)
    }

    async fn write(&mut self, index: u64, operation: OperationId) -> ApiResult<u64> {
        let operation = self.operation(operation).await?;
        let index = self
            .mutable
            .remove(&index)
            .ok_or_else(|| unknown("index"))?;
        let index = (self.repository.write_index(index, &operation)).map_err(ApiError::other)?;
        let handle = self.allocate();
        self.readonly.insert(handle, index);
        Ok(handle)
    }

    /// Queries of Garnet's own contract are answered by readonly indexes.
    fn recorded(&self, index: IndexRef) -> ApiResult<&R::Readonly> {
        let IndexRef::Readonly(index) = index else {
            return Err(ApiError::Malformed(
                "a mutable index does not answer this query".into(),
            ));
        };
        self.readonly.get(&index).ok_or_else(|| unknown("index"))
    }

    async fn change_query(
        &mut self,
        index: IndexRef,
        heads: Vec<Id>,
        query: impl AsyncFnOnce(&dyn ChangeIdIndex) -> ApiResult<IndexAnswer>,
    ) -> ApiResult<IndexAnswer> {
        let commits = commits(&heads);
        match index {
            IndexRef::Mutable(index) => {
                let index = self.mutable.get(&index).ok_or_else(|| unknown("index"))?;
                let changes = (index.change_ids(&mut commits.iter())).map_err(index_error)?;
                query(changes.as_ref()).await
            }
            IndexRef::Readonly(index) => {
                let key = (index, heads);
                if !matches!(&self.change_ids, Some((cached, _)) if *cached == key) {
                    let index = self.readonly.get(&index).ok_or_else(|| unknown("index"))?;
                    let changes = (index.change_ids(&mut commits.iter())).map_err(index_error)?;
                    self.change_ids = Some((key, changes));
                }
                let (_, changes) = self.change_ids.as_ref().expect("just cached");
                query(changes.as_ref()).await
            }
        }
    }

    async fn query(&mut self, index: IndexRef, query: IndexQuery) -> ApiResult<IndexAnswer> {
        use IndexAnswer as A;
        use IndexQuery as Q;
        Ok(match query {
            Q::Predecessors(id) => {
                let entry = (self.recorded(index)?)
                    .predecessors(&JjId::from_jj(id.commit()))
                    .await
                    .map_err(index_error)?;
                A::Evolution(entry.map(|entry| {
                    WireEvolution {
                        commit: Id::of(entry.commit.as_jj()),
                        predecessors: (entry.predecessors.iter())
                            .map(|id| Id::of(id.as_jj()))
                            .collect(),
                        operation: entry.operation.map(|id| Id::of(id.as_jj())),
                        order: entry.order,
                    }
                }))
            }
            Q::LastChange { at, path, kind } => {
                let path = path_from_wire(&path)?;
                let changed = (self.recorded(index)?)
                    .last_change(&JjId::from_jj(at.commit()), &path, kind)
                    .await?;
                A::MaybeCommit(changed.map(|id| Id::of(id.as_jj())))
            }
            Q::LastChangesIn {
                at,
                dir,
                kind,
                after,
                limit,
            } => {
                let (at, dir) = (JjId::from_jj(at.commit()), path_from_wire(&dir)?);
                let after = after
                    .map(jj_lib::repo_path::RepoPathComponentBuf::new)
                    .transpose()
                    .map_err(ApiError::malformed)?;
                let index = self.recorded(index)?;
                let page = index
                    .last_changes_in(&at, &dir, kind, after)
                    .take(limit.min(MAX_PAGE) as usize)
                    .map_ok(|(name, id)| (name.as_internal_str().to_owned(), Id::of(id.as_jj())));
                A::Entries(std::pin::pin!(page).try_collect().await?)
            }
            Q::ResolveChangePrefix { heads, prefix: hex } => {
                let prefix = hex.to_jj()?;
                self.change_query(index, heads, async |changes| {
                    let found = changes.resolve_prefix(&prefix).await.map_err(index_error)?;
                    Ok(A::Change(match found {
                        PrefixResolution::NoMatch => ChangeMatch::None,
                        PrefixResolution::AmbiguousMatch => ChangeMatch::Ambiguous,
                        PrefixResolution::SingleMatch(found) => ChangeMatch::Single(
                            (found.targets.iter())
                                .map(|(id, state)| {
                                    (Id::of(id), *state == ResolvedChangeState::Visible)
                                })
                                .collect(),
                        ),
                    }))
                })
                .await?
            }
            Q::ShortestChangePrefix { heads, change } => {
                let change = change.change();
                self.change_query(index, heads, async |changes| {
                    Ok(A::Len(
                        (changes.shortest_unique_prefix_len(&change).await).map_err(index_error)?,
                    ))
                })
                .await?
            }
            query => match index {
                IndexRef::Readonly(index) => {
                    let index = self.readonly.get(&index).ok_or_else(|| unknown("index"))?;
                    graph_query(index, query).await?
                }
                IndexRef::Mutable(index) => {
                    let index = self.mutable.get(&index).ok_or_else(|| unknown("index"))?;
                    graph_query(index, query).await?
                }
            },
        })
    }

    fn evaluate(&mut self, index: IndexRef, expression: WireExpression) -> ApiResult<u64> {
        let expression = ResolvedExpression::try_from(expression)?;
        let revset = match index {
            IndexRef::Readonly(index) => (self.readonly.get(&index))
                .map(|index| index.evaluate_revset(&expression, &self.store)),
            IndexRef::Mutable(index) => (self.mutable.get(&index))
                .map(|index| index.evaluate_revset(&expression, &self.store)),
        }
        .ok_or_else(|| unknown("index"))?
        .map_err(revset_error)?;
        let handle = self.allocate();
        self.revsets.insert(
            handle,
            Evaluated {
                revset,
                contains: None,
            },
        );
        Ok(handle)
    }

    async fn ask(&mut self, revset: u64, question: RevsetQuestion) -> ApiResult<RevsetAnswer> {
        let evaluated = self
            .revsets
            .get_mut(&revset)
            .ok_or_else(|| unknown("revset"))?;
        Ok(match question {
            RevsetQuestion::IsEmpty => {
                RevsetAnswer::Bool(evaluated.revset.is_empty().await.map_err(revset_error)?)
            }
            RevsetQuestion::CountEstimate => {
                let (low, high) =
                    (evaluated.revset.count_estimate().await).map_err(revset_error)?;
                RevsetAnswer::Count(low, high)
            }
            RevsetQuestion::Contains(id) => {
                let revset = &evaluated.revset;
                let contains = evaluated
                    .contains
                    .get_or_insert_with(|| revset.containing_fn());
                RevsetAnswer::Bool(contains(&id.commit()).await.map_err(revset_error)?)
            }
        })
    }

    async fn next(&mut self, cursor: u64, limit: u32) -> ApiResult<RevsetPage> {
        async fn fill<T, W>(
            stream: &mut Results<T>,
            limit: usize,
            wire: impl Fn(T) -> W,
        ) -> ApiResult<(Vec<W>, bool)> {
            let mut items = Vec::new();
            while items.len() < limit {
                match stream.next().await {
                    Some(item) => items.push(wire(item.map_err(revset_error)?)),
                    None => return Ok((items, true)),
                }
            }
            Ok((items, false))
        }
        let limit = limit.clamp(1, MAX_PAGE) as usize;
        let stream = self
            .cursors
            .get_mut(&cursor)
            .ok_or_else(|| unknown("cursor"))?;
        let page = match stream {
            Cursor::Commits(stream) => fill(stream, limit, |id| Id::of(&id))
                .await
                .map(|(items, done)| (RevsetItems::Commits(items), done)),
            Cursor::CommitChanges(stream) => fill(stream, limit, |(commit, change)| {
                (Id::of(&commit), Id::of(&change))
            })
            .await
            .map(|(items, done)| (RevsetItems::CommitChanges(items), done)),
            Cursor::Graph(stream) => fill(stream, limit, |(commit, edges)| {
                let edges = (edges.iter())
                    .map(|edge| {
                        let kind = match edge.edge_type {
                            GraphEdgeType::Missing => WireEdge::Missing,
                            GraphEdgeType::Direct => WireEdge::Direct,
                            GraphEdgeType::Indirect => WireEdge::Indirect,
                        };
                        (Id::of(&edge.target), kind)
                    })
                    .collect();
                (Id::of(&commit), edges)
            })
            .await
            .map(|(items, done)| (RevsetItems::Graph(items), done)),
        };
        // A stream that failed or ended has nothing more to give.
        if !matches!(page, Ok((_, false))) {
            self.cursors.remove(&cursor);
        }
        let (items, done) = page?;
        Ok(RevsetPage { items, done })
    }
}
