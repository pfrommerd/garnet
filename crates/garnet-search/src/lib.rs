//! A disposable SQLite index shared by search sessions for one repository.
//! Immutable directories and blobs are ingested once, even across history.
mod ids;
mod ingest;
mod query;
#[cfg(test)]
mod scale_test;
mod store;
use async_trait::async_trait;
mod types;
use garnet_core::Result;
use garnet_core::revset::{JjRevsets, JjSelection, ResolvedRevset as _, RevsetEvaluator as _};
pub use ids::{IdPrefix, SearchChangeId, SearchCommitId, SearchOperationId};
use ingest::{Level, Source};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
pub use store::{SearchIndex, typed, untyped};
pub use types::*;
type RawHeadHandle = Arc<dyn jj_lib::op_heads_store::OpHeadsStore>;
use jj_lib::revset::{GENERATION_RANGE_FULL, PARENTS_RANGE_FULL, RevsetExpression};
use jj_lib::{
    backend::CommitId, object_id::ObjectId as _, op_store::OperationId, repo::RepoLoader,
};
use rusqlite::Connection;

#[derive(Debug)]
pub struct Index {
    path: PathBuf,
    /// Indexing under way, or the error it ended with, by selection.
    jobs: Mutex<HashMap<(i64, Level), Option<String>>>,
    workers: tokio::sync::Semaphore,
}
impl Index {
    pub fn new(dir: &Path) -> Self {
        Self {
            path: dir.join("search-v2.sqlite"),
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
        if db.query_row("PRAGMA user_version", [], |r| r.get::<_, i32>(0))? < 1 {
            db.execute_batch(include_str!("schema.sql"))?;
            db.pragma_update(None, "user_version", 1)?;
        }
        Ok(db)
    }
    /// Search the workspace `heads` belongs to. `loader` reads the repository
    /// those heads refer to; any of its operations can be searched.
    pub fn bind(self: &Arc<Self>, heads: RawHeadHandle, loader: RepoLoader) -> Arc<Bound> {
        Arc::new(Bound {
            index: self.clone(),
            heads,
            loader,
        })
    }
    /// Whether indexing of `sel` to `level` is still under way, having started it if need be.
    fn pending(self: &Arc<Self>, sel: i64, level: Level, job: Job) -> Result<()> {
        let key = (sel, level);
        let mut jobs = self.jobs.lock().unwrap();
        if let Some(state) = jobs.get(&key) {
            if state.is_none() {
                return Ok(());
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
        jobs.insert(key, None);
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
                tokio::runtime::Handle::current().block_on(job.run(&mut db, sel, level))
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
        Ok(())
    }
}

/// What a worker needs to index a selection. A selection that is not a
/// plain list is resolved again there: its evaluation is tied to the thread
/// that started it.
struct Job {
    loader: RepoLoader,
    operation: OperationId,
    revisions: garnet_core::Revset<CommitId>,
    known: Option<(bool, Vec<CommitId>)>,
}
impl Job {
    async fn run(self, db: &mut Connection, sel: i64, level: Level) -> Result<()> {
        let store = self.loader.store().clone();
        let source = match self.known {
            Some((true, heads)) => Source::Ancestors(heads),
            Some((false, ids)) => Source::Commits(ids),
            None => {
                let revsets = view(&self.loader, &self.operation).await?;
                let selection = revsets.evaluate(&self.revisions)?;
                return ingest::build(db, &store, sel, level, Source::Stream(selection.commits()))
                    .await;
            }
        };
        ingest::build(db, &store, sel, level, source).await
    }
}

/// The commits of a selection the index can hold without enumerating it:
/// exactly these, or when the flag is set, these and all their ancestors.
fn listed(selection: &JjSelection<'_>) -> Option<(bool, Vec<CommitId>)> {
    let (closure, ids) = match selection.expression()? {
        RevsetExpression::Commits(ids) => (false, ids),
        RevsetExpression::Ancestors {
            heads,
            generation,
            parents_range,
        } if *generation == GENERATION_RANGE_FULL && *parents_range == PARENTS_RANGE_FULL => {
            match heads.as_ref() {
                RevsetExpression::Commits(ids) => (true, ids),
                _ => return None,
            }
        }
        _ => return None,
    };
    let mut ids = ids.clone();
    ids.sort_unstable();
    ids.dedup();
    Some((closure, ids))
}

/// The repository as it stood at `operation`. Heads are not reconciled.
async fn view(loader: &RepoLoader, operation: &OperationId) -> Result<JjRevsets> {
    let operation = loader.load_operation(operation).await?;
    Ok(JjRevsets::new(loader.load_at(&operation).await?))
}

/// The index on one workspace's head log.
pub struct Bound {
    index: Arc<Index>,
    heads: RawHeadHandle,
    loader: RepoLoader,
}
impl Bound {
    /// Search the workspace. Without `operation`, the revset is resolved at
    /// the workspace's head when the stream is first polled.
    pub fn search(&self, operation: Option<SearchOperationId>, query: SearchQuery) -> Results<'_> {
        stream(self, operation, query)
    }
    async fn operation(&self, explicit: Option<SearchOperationId>) -> Result<OperationId> {
        if let Some(id) = explicit {
            return Ok(id.into_jj());
        }
        let heads = self.heads.get_op_heads().await?;
        let [op] = heads.as_slice() else {
            return Err("select an operation when the workspace has several heads".into());
        };
        Ok(op.clone())
    }
}
#[async_trait]
impl Batches for Bound {
    async fn batch(&self, operation: Option<SearchOperationId>, q: SearchQuery) -> Result<Page> {
        if !q.search_files && !q.search_commits {
            return Err("search files, commit descriptions, or both".into());
        }
        let operation = self.operation(operation).await?;
        let at = SearchOperationId::try_from(&operation)?;
        let index = self.index.clone();
        let loader = self.loader.clone();
        // jj loads and evaluates on the calling thread.
        tokio::task::spawn_blocking(move || {
            let revisions = (q.revisions.clone()).try_map_commit(&mut |id: SearchCommitId| {
                Ok::<_, garnet_core::Error>(id.into_jj())
            })?;
            let revsets = tokio::runtime::Handle::current().block_on(view(&loader, &operation))?;
            let selection = revsets.evaluate(&revisions)?;
            let known = listed(&selection);
            let (closure, members) = match &known {
                Some((closure, ids)) => (*closure, ids.as_slice()),
                None => (false, Default::default()),
            };
            // A listed selection holds the same commits whatever the view.
            let key = match &known {
                Some(_) => {
                    let ids = members.iter().map(|id| id.hex()).collect::<Vec<_>>();
                    let kind = if closure { "ancestors" } else { "commits" };
                    format!("{kind}:{}", ids.join(","))
                }
                None => selection.key().to_owned(),
            };
            let mut db = index.connect()?;
            let (sel, indexed) = ingest::select(&mut db, &key, closure, members)?;
            let level = if q.search_files {
                Level::Files
            } else {
                Level::Metadata
            };
            if indexed < level as u8 {
                drop(selection);
                let job = Job {
                    loader,
                    operation,
                    revisions,
                    known,
                };
                index.pending(sel, level, job)?;
                return Ok(Page::Indexing { operation: at });
            }
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            db.progress_handler(2000, Some(move || std::time::Instant::now() > deadline))?;
            let (hits, more) = query::search(&db, sel, closure, &q)?;
            Ok(Page::Ready {
                operation: at,
                hits,
                more,
            })
        })
        .await?
    }
}
