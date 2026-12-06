//! A disposable SQLite index shared by search sessions for one repository.
//! Immutable directories and blobs are ingested once, even across history.
mod ids;
mod ingest;
mod query;
#[cfg(test)]
mod scale_test;
use async_trait::async_trait;
mod types;
use garnet_core::Result;
pub use ids::{SearchChangeId, SearchCommitId};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
pub use types::*;
type RawHeadHandle = Arc<dyn jj_lib::op_heads_store::OpHeadsStore>;
use jj_lib::{backend::CommitId, object_id::ObjectId as _, op_store::OpStore, store::Store};
use rusqlite::Connection;

#[derive(Debug)]
pub struct Index {
    path: PathBuf,
    jobs: Mutex<HashMap<(String, Kind), Option<String>>>,
    workers: tokio::sync::Semaphore,
}
#[derive(Debug, Copy, Clone, Eq, PartialEq, Hash)]
enum Kind {
    Tree,
    History,
    Metadata,
}
impl Index {
    pub fn new(dir: &Path) -> Self {
        Self {
            path: dir.join("search-v1.sqlite"),
            jobs: Default::default(),
            workers: tokio::sync::Semaphore::new(2),
        }
    }
    fn connect(&self) -> Result<Connection> {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt as _;
            builder.mode(0o700);
        }
        builder.create(self.path.parent().unwrap())?;
        let db = Connection::open(&self.path)?;
        db.busy_timeout(Duration::from_secs(5))?;
        if db.query_row("PRAGMA user_version", [], |r| r.get::<_, i32>(0))? < 2 {
            db.execute_batch(include_str!("schema.sql"))?;
            db.pragma_update(None, "user_version", 2)?;
        }
        Ok(db)
    }
    pub fn bind(
        self: &Arc<Self>,
        scope: Heads,
        heads: RawHeadHandle,
        ops: Arc<dyn OpStore>,
        store: Arc<Store>,
    ) -> Arc<Bound> {
        Arc::new(Bound {
            index: self.clone(),
            scope,
            heads,
            ops,
            store,
        })
    }
    fn ready(
        self: &Arc<Self>,
        db: &Connection,
        store: Arc<Store>,
        id: CommitId,
        kind: Kind,
    ) -> Result<bool> {
        let root = id.hex();
        if ingest::covered(db, &root, kind)? {
            return Ok(true);
        }
        let key = (root, kind);
        let mut jobs = self.jobs.lock().unwrap();
        if let Some(state) = jobs.get(&key) {
            if state.is_none() {
                return Ok(false);
            }
            let err = jobs.remove(&key).flatten().unwrap();
            return Err(err.into());
        }
        if jobs.len() >= 128 {
            jobs.retain(|_, failure| failure.is_none());
            if jobs.len() >= 128 {
                return Err("search indexing queue is full".into());
            }
        }
        jobs.insert(key.clone(), None);
        let index = self.clone();
        tokio::spawn(async move {
            let _permit = index
                .workers
                .acquire()
                .await
                .expect("index owns its worker pool");
            let worker = index.clone();
            let result = tokio::task::spawn_blocking(move || {
                let mut db = worker.connect()?;
                db.busy_timeout(Duration::from_secs(60))?;
                tokio::runtime::Handle::current().block_on(ingest::build(&mut db, store, id, kind))
            })
            .await
            .map_err(garnet_core::Error::from)
            .and_then(|r| r);
            let mut jobs = index.jobs.lock().unwrap();
            match result {
                Ok(()) => {
                    jobs.remove(&key);
                }
                Err(e) => {
                    jobs.insert(key, Some(e.to_string()));
                }
            }
        });
        Ok(false)
    }
}
pub struct Bound {
    index: Arc<Index>,
    scope: Heads,
    heads: RawHeadHandle,
    ops: Arc<dyn OpStore>,
    store: Arc<Store>,
}
impl Bound {
    async fn root(&self, explicit: Option<SearchCommitId>) -> Result<CommitId> {
        if let Some(id) = explicit {
            return Ok(id.into_jj());
        }
        let heads = self.heads.get_op_heads().await?;
        let [op] = heads.as_slice() else {
            return Err("select an explicit commit when operation heads are ambiguous".into());
        };
        let op = self.ops.read_operation(op).await?;
        let view = self.ops.read_view(&op.view_id).await?;
        self.scope.id().default_commit(&view).cloned()
    }
    async fn run<T: Send + 'static>(
        &self,
        id: CommitId,
        kind: Kind,
        f: impl FnOnce(&Connection, &str, bool) -> Result<(Vec<T>, bool)> + Send + 'static,
    ) -> Result<Page<T>> {
        let index = self.index.clone();
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || {
            let db = index.connect()?;
            let root_id = SearchCommitId::try_from(&id)?;
            let root = id.hex();
            let complete = index.ready(&db, store, id, kind)?;
            if !complete && (kind != Kind::History || !ingest::covered(&db, &root, Kind::Tree)?) {
                return Ok(Page::Indexing { root: root_id });
            }
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            db.progress_handler(2000, Some(move || std::time::Instant::now() > deadline))?;
            let (hits, more) = f(&db, &root, complete)?;
            if hits.is_empty() && !complete {
                return Ok(Page::Indexing { root: root_id });
            }
            Ok(Page::Ready {
                root: root_id,
                hits,
                more: more || !complete,
            })
        })
        .await?
    }
}
#[async_trait]
impl Batches for Bound {
    async fn file_batch(&self, q: FileQuery) -> Result<Page<FileHit>> {
        let (id, k) = match &q.scope {
            Scope::Workspace => (None, Kind::Tree),
            Scope::Commit(id) => (Some(*id), Kind::Tree),
            Scope::History { from } => (*from, Kind::History),
        };
        let root = self.root(id).await?;
        self.run(root, k, move |db, id, complete| {
            let mut q = q;
            if !complete {
                q.scope = Scope::Commit(id.parse()?)
            }
            query::files(db, id, q)
        })
        .await
    }
    async fn commit_batch(&self, q: CommitQuery) -> Result<Page<CommitHit>> {
        let root = self.root(q.from).await?;
        self.run(root, Kind::Metadata, move |db, id, _| {
            query::commits(db, id, q)
        })
        .await
    }
}
