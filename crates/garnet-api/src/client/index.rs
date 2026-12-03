//! Evaluate graph queries on a private copy of the daemon's per-operation index.
//! Mutable transactions are local until jj publishes their view and operation.
use super::Connection;
use crate::wire::Id;
use async_trait::async_trait;
use jj_lib::{
    default_index::DefaultIndexStore,
    index::{MutableIndex, ReadonlyIndex},
    index_store::{IndexStore, IndexStoreError, IndexStoreResult},
    object_id::ObjectId as _,
    operation::Operation,
    store::Store,
};
use std::{io, sync::Arc};

#[derive(Debug)]
pub(super) struct SocketIndex {
    conn: Arc<Connection>,
    scratch: tempfile::TempDir,
    local: DefaultIndexStore,
    gate: tokio::sync::Mutex<()>,
}
impl SocketIndex {
    pub(super) fn new(conn: Arc<Connection>) -> io::Result<Self> {
        let scratch = tempfile::tempdir()?;
        let local = DefaultIndexStore::init(scratch.path()).map_err(io::Error::other)?;
        Ok(Self {
            conn,
            scratch,
            local,
            gate: Default::default(),
        })
    }
    async fn hydrate(&self, op: &Operation) -> io::Result<()> {
        let _gate = self.gate.lock().await;
        let dir = self.scratch.path();
        let link = dir.join("op_links").join(op.id().hex());
        if link.is_file() {
            return Ok(());
        }
        let mut cached = vec![];
        for sub in ["segments", "changed_paths"] {
            for e in std::fs::read_dir(dir.join(sub))? {
                cached.push(format!("{sub}/{}", e?.file_name().to_string_lossy()));
            }
        }
        let id = Id::of(op.id());
        let snapshot = self
            .conn
            .call(move |c, x| async move { c.index_snapshot(x, id, cached).await })
            .await
            .map_err(io::Error::other)?;
        for (changed, name, data) in snapshot.segments {
            if name.is_empty() || !name.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(io::Error::other("invalid index segment name"));
            }
            std::fs::write(
                dir.join(if changed { "changed_paths" } else { "segments" })
                    .join(name),
                data,
            )?;
        }
        std::fs::write(link, snapshot.association)
    }
}
#[async_trait(?Send)]
impl IndexStore for SocketIndex {
    fn name(&self) -> &str {
        "garnet-socket"
    }
    async fn get_index_at_op(
        &self,
        op: &Operation,
        store: &Arc<Store>,
    ) -> IndexStoreResult<Box<dyn ReadonlyIndex>> {
        self.hydrate(op)
            .await
            .map_err(|e| IndexStoreError::Read(e.into()))?;
        self.local.get_index_at_op(op, store).await
    }
    fn write_index(
        &self,
        index: Box<dyn MutableIndex>,
        op: &Operation,
    ) -> IndexStoreResult<Box<dyn ReadonlyIndex>> {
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
