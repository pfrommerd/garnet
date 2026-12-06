//! Evaluate graph queries on a private copy of the daemon's per-operation index.
//! Mutable transactions are local until jj publishes their view and operation.
use super::Connection;
use crate::wire::{Id, path_to_wire};
use futures::TryStreamExt as _;
use garnet_core::graph_index::{GraphIndexStore, Origin};
use garnet_store::ids::CommitId;
use garnet_store::index::{ChangeOrigins, GraphCache, LocalIndex, LocalMutableIndex};
use jj_lib::{
    backend::{BackendError, BackendResult},
    repo_path::{RepoPath, RepoPathComponentBuf},
};
use jj_lib::{
    index_store::{IndexStoreError, IndexStoreResult},
    operation::Operation,
    store::Store,
};
use std::{io, sync::Arc};

#[derive(Debug)]
pub struct SocketIndex {
    conn: Arc<Connection>,
    local: GraphCache,
    gate: tokio::sync::Mutex<()>,
    // Dropped last: the directory `local` reads from.
    _scratch: tempfile::TempDir,
}
impl SocketIndex {
    pub fn new(conn: Arc<Connection>, objects: Arc<Store>) -> io::Result<Self> {
        let scratch = tempfile::tempdir()?;
        Ok(Self {
            local: GraphCache::open(
                scratch.path(),
                objects,
                Arc::new(SocketChangeOrigins(conn.clone())),
            )?,
            conn,
            gate: Default::default(),
            _scratch: scratch,
        })
    }
    async fn hydrate(&self, op: &Operation) -> io::Result<()> {
        let _gate = self.gate.lock().await;
        if self.local.has_operation(op.id()) {
            return Ok(());
        }
        let cached = self.local.cached_segments()?;
        let id = Id::of(op.id());
        let snapshot = self
            .conn
            .call(move |c, x| async move { c.index_snapshot(x, id, cached).await })
            .await
            .map_err(io::Error::other)?;
        self.local.install(op.id(), snapshot)
    }
}
impl GraphIndexStore for SocketIndex {
    const NAME: &'static str = "garnet-socket";
    type Readonly = LocalIndex;

    async fn index_at_operation(&self, op: &Operation) -> IndexStoreResult<LocalIndex> {
        self.hydrate(op)
            .await
            .map_err(|e| IndexStoreError::Read(e.into()))?;
        self.local.index_at_operation(op).await
    }
    fn write_index(
        &self,
        index: LocalMutableIndex,
        op: &Operation,
    ) -> IndexStoreResult<LocalIndex> {
        let local = self.local.write_index(index, op)?;
        // jj has already written the operation and its view. The daemon builds the
        // authoritative index from those objects, never trusting uploaded segments.
        let id = Id::of(op.id());
        self.conn
            .call_blocking(move |c, x| async move { c.ensure_index(x, id).await })
            .map_err(|e| IndexStoreError::Write(e.into()))?;
        Ok(local)
    }
}

#[derive(Debug)]
struct SocketChangeOrigins(Arc<Connection>);
impl ChangeOrigins for SocketChangeOrigins {
    fn last_change<'a>(
        &'a self,
        at: &'a CommitId,
        path: &'a RepoPath,
        kind: Origin,
    ) -> futures::future::BoxFuture<'a, BackendResult<Option<CommitId>>> {
        Box::pin(async move {
            let (at, path) = (Id::of(at), path_to_wire(path));
            let changed = self
                .0
                .call(move |rpc, ctx| async move { rpc.last_change(ctx, at, path, kind).await })
                .await?;
            Ok(changed.map(|id| id.commit().into()))
        })
    }
    fn last_changes_in<'a>(
        &'a self,
        at: &'a CommitId,
        dir: &'a RepoPath,
        kind: Origin,
        after: Option<RepoPathComponentBuf>,
    ) -> futures::stream::BoxStream<'a, BackendResult<(RepoPathComponentBuf, CommitId)>> {
        // The daemon answers a page at a time, so stopping early stops reading.
        const PAGE: u32 = 1024;
        let (at, dir) = (Id::of(at), path_to_wire(dir));
        Box::pin(
            futures::stream::try_unfold(
                Some(after.map(|p| p.as_internal_str().to_owned())),
                move |start| {
                    let (at, dir) = (at.clone(), dir.clone());
                    async move {
                        let Some(after) = start else {
                            return BackendResult::Ok(None);
                        };
                        let page = self
                            .0
                            .call(move |rpc, ctx| async move {
                                rpc.last_changes_in(ctx, at, dir, kind, after, PAGE).await
                            })
                            .await?;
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
            .try_flatten(),
        )
    }
}
