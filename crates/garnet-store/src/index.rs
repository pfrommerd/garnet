//! The index kept in a local directory, and its administration.
use serde::{Deserialize, Serialize};
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub enum IndexAction {
    Inspect,
    Rebuild,
    ChangedPaths(u32),
}
#[derive(Debug, Serialize, Deserialize)]
pub struct IndexStats {
    pub num_commits: u32,
    pub num_merges: u32,
    pub max_generation_number: u32,
    pub num_heads: u32,
    pub num_changes: u32,
    pub changed_path_commits_range: Option<std::ops::Range<u32>>,
    pub commit_levels: Vec<Level>,
    pub changed_path_levels: Vec<Level>,
}
#[derive(Debug, Serialize, Deserialize)]
pub struct Level {
    pub name: String,
    pub num_commits: u32,
    pub num_changed_paths: u32,
    pub num_paths: u32,
}
impl From<jj_lib::default_index::IndexStats> for IndexStats {
    fn from(s: jj_lib::default_index::IndexStats) -> Self {
        Self {
            num_commits: s.num_commits,
            num_merges: s.num_merges,
            max_generation_number: s.max_generation_number,
            num_heads: s.num_heads,
            num_changes: s.num_changes,
            changed_path_commits_range: s.changed_path_commits_range,
            commit_levels: s
                .commit_levels
                .into_iter()
                .map(|l| Level {
                    name: l.name,
                    num_commits: l.num_commits,
                    num_paths: 0,
                    num_changed_paths: 0,
                })
                .collect(),
            changed_path_levels: s
                .changed_path_levels
                .into_iter()
                .map(|l| Level {
                    name: l.name,
                    num_commits: l.num_commits,
                    num_paths: l.num_paths,
                    num_changed_paths: l.num_changed_paths,
                })
                .collect(),
        }
    }
}

use std::fmt::Debug;
use std::path::Path;
use std::sync::Arc;

mod evolution;
use evolution::{Head, Table};
use garnet_core::graph_index::{
    GraphIndex, GraphIndexStore, MutableGraphIndex, ReadonlyGraphIndex,
};

/// One step of a commit's history, in a Garnet store's ids.
pub type Evolution = garnet_core::graph_index::Evolution<ids::CommitId, ids::OperationId>;
use jj_lib::backend::CommitId;

use crate::ids;
use jj_lib::default_index::{DefaultIndexStore, DefaultMutableIndex, DefaultReadonlyIndex};
use jj_lib::index::{ChangeIdIndex, IndexResult};
use jj_lib::index_store::{IndexStoreError, IndexStoreResult};
use jj_lib::operation::Operation;
use jj_lib::store::Store;

/// Bumped when Garnet's own tables change shape; they are then rebuilt.
const FORMAT: &str = "1";

/// An index kept in a local directory. Graph queries are jj's default index;
/// the evolution table is Garnet's.
#[derive(Debug)]
pub(crate) struct GraphCache {
    objects: Arc<Store>,
    origins: Arc<dyn ChangeOrigins>,
    graph: DefaultIndexStore,
    evolution: Arc<Table>,
}

impl GraphCache {
    fn open(
        dir: &Path,
        objects: Arc<Store>,
        origins: Arc<dyn ChangeOrigins>,
    ) -> std::io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        let graph = DefaultIndexStore::init(dir).map_err(std::io::Error::other)?;
        let evolution = Arc::new(Table::open(dir)?);
        let format = dir.join("garnet-format");
        if std::fs::read_to_string(&format).ok().as_deref() != Some(FORMAT) {
            evolution.clear()?;
            std::fs::write(format, FORMAT)?;
        }
        Ok(Self {
            objects,
            origins,
            graph,
            evolution,
        })
    }
    /// Inspect or rebuild the index at `op`. Callers serialise rebuilds.
    pub async fn admin(
        &self,
        op: &Operation,
        store: &Arc<Store>,
        action: IndexAction,
    ) -> garnet_core::Result<IndexStats> {
        match action {
            IndexAction::Rebuild => {
                self.graph.reinit()?;
                self.evolution.clear()?;
                let graph = self.graph.build_index_at_operation(op, store).await?;
                self.evolution.ensure(op).await?;
                Ok(graph.stats().into())
            }
            IndexAction::Inspect => Ok(self.index_at_operation(op).await?.graph.stats().into()),
            IndexAction::ChangedPaths(limit) => {
                self.index_at_operation(op).await?;
                Ok(self
                    .graph
                    .build_changed_path_index_at_operation(op.id(), store, limit, |_| {})
                    .await?
                    .stats()
                    .into())
            }
        }
    }
}

impl GraphCache {
    pub async fn index_at_operation(&self, op: &Operation) -> IndexStoreResult<LocalIndex> {
        use jj_lib::index_store::IndexStore as _;
        let graph = self.graph.get_index_at_op(op, &self.objects).await?;
        let head = self
            .evolution
            .ensure(op)
            .await
            .map_err(IndexStoreError::Read)?;
        LocalIndex::new(graph, self.evolution.clone(), head, self.origins.clone())
            .map_err(IndexStoreError::Read)
    }

    pub fn write_index(
        &self,
        index: LocalMutableIndex,
        op: &Operation,
    ) -> IndexStoreResult<LocalIndex> {
        use jj_lib::index_store::IndexStore as _;
        let graph = self.graph.write_index(index.graph, op)?;
        // jj loads the parents' indexes before it writes a child's, so they
        // are normally indexed. Otherwise the next load catches up, and until
        // then this index answers as of the transaction's base.
        let head = self
            .evolution
            .record(op)
            .map_err(|e| IndexStoreError::Write(e.into()))?
            .unwrap_or(index.head);
        LocalIndex::new(graph, self.evolution.clone(), head, self.origins.clone())
            .map_err(IndexStoreError::Write)
    }
}

#[derive(Debug, Clone)]
pub struct LocalIndex {
    graph: DefaultReadonlyIndex,
    evolution: Arc<Table>,
    head: Head,
    origins: Arc<dyn ChangeOrigins>,
}

impl LocalIndex {
    fn new(
        graph: Box<dyn jj_lib::index::ReadonlyIndex>,
        evolution: Arc<Table>,
        head: Head,
        origins: Arc<dyn ChangeOrigins>,
    ) -> Result<Self, garnet_core::Error> {
        Ok(Self {
            graph: graph
                .downcast_ref::<DefaultReadonlyIndex>()
                .ok_or("unexpected index format")?
                .clone(),
            evolution,
            head,
            origins,
        })
    }

    /// The Garnet index a repository was loaded with, if it has one.
    pub fn of(repo: &jj_lib::repo::ReadonlyRepo) -> Option<&Self> {
        let index = repo
            .readonly_index()
            .downcast_ref::<garnet_core::Jj<Self>>()?;
        Some(&index.0)
    }
}

impl GraphIndex for LocalIndex {
    type CommitId = ids::CommitId;
    type ChangeId = ids::ChangeId;
    type OperationId = ids::OperationId;
    fn graph(&self) -> &dyn jj_lib::index::Index {
        &self.graph
    }
    async fn contains(&self, commit: &ids::CommitId) -> IndexResult<bool> {
        self.graph().has_id(commit).await
    }
    async fn is_ancestor(
        &self,
        ancestor: &ids::CommitId,
        commit: &ids::CommitId,
    ) -> IndexResult<bool> {
        self.graph().is_ancestor(ancestor, commit).await
    }
    async fn last_change(
        &self,
        at: &ids::CommitId,
        path: &jj_lib::repo_path::RepoPath,
        kind: garnet_core::graph_index::Origin,
    ) -> jj_lib::backend::BackendResult<Option<ids::CommitId>> {
        self.origins.last_change(at, path, kind).await
    }
    fn last_changes_in<'a>(
        &'a self,
        at: &'a ids::CommitId,
        dir: &'a jj_lib::repo_path::RepoPath,
        kind: garnet_core::graph_index::Origin,
        after: Option<jj_lib::repo_path::RepoPathComponentBuf>,
    ) -> impl futures::Stream<
        Item = jj_lib::backend::BackendResult<(
            jj_lib::repo_path::RepoPathComponentBuf,
            ids::CommitId,
        )>,
    > + Send
    + 'a {
        self.origins.last_changes_in(at, dir, kind, after)
    }
    async fn predecessors(&self, commit: &ids::CommitId) -> IndexResult<Option<Evolution>> {
        self.evolution
            .lookup(&self.head, commit)
            .map(|entry| entry.map(typed))
            .map_err(|e| jj_lib::index::IndexError::Other(e.into()))
    }
}

impl ReadonlyGraphIndex for LocalIndex {
    type Mutable = LocalMutableIndex;

    fn change_ids(
        &self,
        heads: &mut dyn Iterator<Item = &CommitId>,
    ) -> IndexResult<Box<dyn ChangeIdIndex>> {
        jj_lib::index::ReadonlyIndex::change_id_index(&self.graph, heads)
    }
    fn start_modification(&self) -> LocalMutableIndex {
        let graph = jj_lib::index::ReadonlyIndex::start_modification(&self.graph)
            .downcast::<DefaultMutableIndex>()
            .expect("the default index modifies itself");
        LocalMutableIndex {
            graph,
            evolution: self.evolution.clone(),
            head: self.head.clone(),
            origins: self.origins.clone(),
        }
    }
}

/// Commits a transaction adds have no recorded predecessors until its
/// operation is written, so evolution queries answer as of the base.
pub struct LocalMutableIndex {
    graph: Box<DefaultMutableIndex>,
    evolution: Arc<Table>,
    head: Head,
    origins: Arc<dyn ChangeOrigins>,
}

impl GraphIndex for LocalMutableIndex {
    type CommitId = ids::CommitId;
    type ChangeId = ids::ChangeId;
    type OperationId = ids::OperationId;
    fn graph(&self) -> &dyn jj_lib::index::Index {
        &*self.graph
    }
    async fn contains(&self, commit: &ids::CommitId) -> IndexResult<bool> {
        self.graph().has_id(commit).await
    }
    async fn is_ancestor(
        &self,
        ancestor: &ids::CommitId,
        commit: &ids::CommitId,
    ) -> IndexResult<bool> {
        self.graph().is_ancestor(ancestor, commit).await
    }
    async fn last_change(
        &self,
        at: &ids::CommitId,
        path: &jj_lib::repo_path::RepoPath,
        kind: garnet_core::graph_index::Origin,
    ) -> jj_lib::backend::BackendResult<Option<ids::CommitId>> {
        self.origins.last_change(at, path, kind).await
    }
    fn last_changes_in<'a>(
        &'a self,
        at: &'a ids::CommitId,
        dir: &'a jj_lib::repo_path::RepoPath,
        kind: garnet_core::graph_index::Origin,
        after: Option<jj_lib::repo_path::RepoPathComponentBuf>,
    ) -> impl futures::Stream<
        Item = jj_lib::backend::BackendResult<(
            jj_lib::repo_path::RepoPathComponentBuf,
            ids::CommitId,
        )>,
    > + Send
    + 'a {
        self.origins.last_changes_in(at, dir, kind, after)
    }
    async fn predecessors(&self, commit: &ids::CommitId) -> IndexResult<Option<Evolution>> {
        self.evolution
            .lookup(&self.head, commit)
            .map(|entry| entry.map(typed))
            .map_err(|e| jj_lib::index::IndexError::Other(e.into()))
    }
}

impl MutableGraphIndex for LocalMutableIndex {
    type Readonly = LocalIndex;

    fn change_ids(
        &self,
        heads: &mut dyn Iterator<Item = &CommitId>,
    ) -> IndexResult<Box<dyn ChangeIdIndex + '_>> {
        jj_lib::index::MutableIndex::change_id_index(&*self.graph, heads)
    }
    async fn add_commit(&mut self, commit: &jj_lib::commit::Commit) -> IndexResult<()> {
        jj_lib::index::MutableIndex::add_commit(&mut *self.graph, commit).await
    }
    fn merge_in(&mut self, other: &LocalIndex) -> IndexResult<()> {
        jj_lib::index::MutableIndex::merge_in(&mut *self.graph, &other.graph)
    }
}

/// How `starts` evolved, with commits and operations loaded. Entries arrive
/// as they are read; stop consuming to stop reading.
pub fn evolution<'a>(
    repo: &'a jj_lib::repo::ReadonlyRepo,
    starts: &[CommitId],
) -> EvolutionEntries<'a> {
    evolution_in::<LocalIndex>(repo, starts).unwrap_or_else(|| {
        // A stock jj repository has no evolution table; its operation log
        // records predecessors instead.
        use futures::{StreamExt as _, TryStreamExt as _};
        jj_lib::evolution::walk_predecessors(repo, starts)
            .map_err(garnet_core::Error::from)
            .boxed_local()
    })
}

pub type EvolutionEntries<'a> = futures::stream::LocalBoxStream<
    'a,
    garnet_core::Result<jj_lib::evolution::CommitEvolutionEntry>,
>;

/// [`evolution`] as index `I` records it, if that is the index `repo` was
/// loaded with.
pub fn evolution_in<'a, I>(
    repo: &'a jj_lib::repo::ReadonlyRepo,
    starts: &[CommitId],
) -> Option<EvolutionEntries<'a>>
where
    I: ReadonlyGraphIndex<CommitId = ids::CommitId, OperationId = ids::OperationId>,
{
    use futures::StreamExt as _;
    use jj_lib::repo::Repo as _;
    let index = &(repo.readonly_index())
        .downcast_ref::<garnet_core::Jj<I>>()?
        .0;
    let starts: Vec<ids::CommitId> = starts.iter().map(Into::into).collect();
    let entries = index
        .evolution(&starts)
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
        .boxed_local();
    Some(entries)
}

fn typed(
    entry: garnet_core::graph_index::Evolution<CommitId, jj_lib::op_store::OperationId>,
) -> Evolution {
    Evolution {
        commit: entry.commit.into(),
        predecessors: entry.predecessors.into_iter().map(Into::into).collect(),
        operation: entry.operation.map(Into::into),
        order: entry.order,
    }
}

/// Graph and change-tree indexes over an object backend, with rebuildable local caches.
#[derive(Debug)]
pub struct LocalGraphIndexStore<B = crate::S3Backend> {
    pub(crate) cache: GraphCache,
    _backend: std::marker::PhantomData<fn() -> B>,
}

impl<B: garnet_core::JjBackend<CommitId = ids::CommitId>> LocalGraphIndexStore<B> {
    pub fn open(dir: &Path, objects: Arc<B>) -> std::io::Result<Self> {
        let origins = Arc::new(LocalChangeOrigins {
            objects: garnet_core::Jj(objects.clone()),
            changes: crate::history::ChangeTreeIndex::open(dir)?,
        });
        Ok(Self {
            cache: GraphCache::open(dir, garnet_core::Jj(objects).into_read_store(), origins)?,
            _backend: std::marker::PhantomData,
        })
    }
}

impl<B: garnet_core::JjBackend<CommitId = ids::CommitId>> GraphIndexStore
    for LocalGraphIndexStore<B>
{
    const NAME: &'static str = "garnet-local";
    type Readonly = LocalIndex;

    async fn index_at_operation(&self, op: &Operation) -> IndexStoreResult<LocalIndex> {
        self.cache.index_at_operation(op).await
    }
    fn write_index(
        &self,
        index: LocalMutableIndex,
        op: &Operation,
    ) -> IndexStoreResult<LocalIndex> {
        self.cache.write_index(index, op)
    }
}

/// Where paths last changed, whatever backend the commits are read from.
trait ChangeOrigins: Debug + Send + Sync {
    fn last_change<'a>(
        &'a self,
        at: &'a ids::CommitId,
        path: &'a jj_lib::repo_path::RepoPath,
        kind: garnet_core::graph_index::Origin,
    ) -> futures::future::BoxFuture<'a, jj_lib::backend::BackendResult<Option<ids::CommitId>>>;
    fn last_changes_in<'a>(
        &'a self,
        at: &'a ids::CommitId,
        dir: &'a jj_lib::repo_path::RepoPath,
        kind: garnet_core::graph_index::Origin,
        after: Option<jj_lib::repo_path::RepoPathComponentBuf>,
    ) -> futures::stream::BoxStream<
        'a,
        jj_lib::backend::BackendResult<(jj_lib::repo_path::RepoPathComponentBuf, ids::CommitId)>,
    >;
}

#[derive(Debug)]
struct LocalChangeOrigins<B> {
    objects: garnet_core::Jj<B>,
    changes: crate::history::ChangeTreeIndex,
}
impl<B: garnet_core::JjBackend<CommitId = ids::CommitId>> ChangeOrigins for LocalChangeOrigins<B> {
    fn last_change<'a>(
        &'a self,
        at: &'a ids::CommitId,
        path: &'a jj_lib::repo_path::RepoPath,
        kind: garnet_core::graph_index::Origin,
    ) -> futures::future::BoxFuture<'a, jj_lib::backend::BackendResult<Option<ids::CommitId>>> {
        Box::pin(crate::history::last_change(
            &self.changes,
            &self.objects,
            at,
            path,
            kind,
        ))
    }
    fn last_changes_in<'a>(
        &'a self,
        at: &'a ids::CommitId,
        dir: &'a jj_lib::repo_path::RepoPath,
        kind: garnet_core::graph_index::Origin,
        after: Option<jj_lib::repo_path::RepoPathComponentBuf>,
    ) -> futures::stream::BoxStream<
        'a,
        jj_lib::backend::BackendResult<(jj_lib::repo_path::RepoPathComponentBuf, ids::CommitId)>,
    > {
        Box::pin(crate::history::last_changes_in(
            &self.changes,
            &self.objects,
            at,
            dir,
            kind,
            after,
        ))
    }
}
