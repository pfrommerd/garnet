//! Workspace discovery and its last successful online listing.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::{WorkspaceId, WorkspaceInfo};
use futures::{StreamExt as _, TryStreamExt as _};
use garnet_core::Result;
use object_store::{ObjectStore, ObjectStoreExt as _, path::Path as Key};
use sha2::Digest as _;

use crate::workspace_archive::StoredWorkspaceInfo;

pub(crate) fn info_key(id: WorkspaceId) -> String {
    format!("workspaces/{id}/info")
}

pub(crate) fn name_key(name: &str) -> String {
    // '%' is not a valid name character, making this collision-free while
    // leaving all pre-existing (slash-free) reservations unchanged.
    format!("workspaces/by-name/{}", name.replace('/', "%2F"))
}

pub(crate) fn new_id() -> WorkspaceId {
    rand::random::<[u8; 16]>().into()
}

#[derive(Debug)]
pub(crate) struct Catalog {
    cache: Option<PathBuf>,
    /// Serialize updates to the on-disk catalog within this repository.
    update: tokio::sync::Mutex<()>,
}

impl Catalog {
    pub fn new(state: Option<&Path>, location: &str) -> Self {
        let scope = sha2::Sha256::digest(location.as_bytes());
        Self {
            cache: state.map(|s| {
                s.join(format!(
                    "live-workspaces-{}.json",
                    crate::gitfmt::hex(&scope)
                ))
            }),
            update: tokio::sync::Mutex::new(()),
        }
    }

    pub fn cached(&self) -> Result<Vec<WorkspaceInfo>> {
        let Some(cache) = &self.cache else {
            return Ok(Vec::new());
        };
        match std::fs::read(cache) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(err) => Err(err.into()),
        }
    }

    fn save(&self, entries: &[WorkspaceInfo]) -> Result<()> {
        let Some(cache) = &self.cache else {
            return Ok(());
        };
        let mut file = tempfile::NamedTempFile::new_in(cache.parent().expect("cache has parent"))?;
        serde_json::to_writer(&mut file, entries)?;
        file.flush()?;
        file.persist(cache)?;
        Ok(())
    }

    pub async fn forget(&self, id: WorkspaceId) -> Result<()> {
        let _update = self.update.lock().await;
        let mut entries = self.cached()?;
        entries.retain(|entry| entry.id != id);
        self.save(&entries)
    }

    pub async fn remember(&self, entry: WorkspaceInfo) -> Result<()> {
        let _update = self.update.lock().await;
        let mut entries = self.cached()?;
        entries.retain(|known| known.id != entry.id);
        entries.push(entry);
        self.save(&entries)
    }

    fn unreachable(&self) -> Result<Vec<WorkspaceInfo>> {
        Ok(self
            .cached()?
            .into_iter()
            .map(|mut entry| {
                entry.reachable = false;
                entry
            })
            .collect())
    }
}

/// List the live catalog as entries are read. Only the key listing is timed
/// out. If nothing could be read, the last successful listing is reported as
/// unreachable instead. A complete listing replaces the cached one.
pub(crate) fn list<S: ObjectStore + ?Sized + 'static>(
    catalog: Arc<Catalog>,
    objects: Arc<S>,
    file_root: Option<PathBuf>,
) -> futures::stream::BoxStream<'static, Result<WorkspaceInfo>> {
    let (tx, rx) = tokio::sync::mpsc::channel(16);
    // Run inside the I/O runtime so dropping the stream also drops the
    // in-flight requests.
    crate::remote::runtime().spawn(async move {
        let _update = catalog.update.lock().await;
        let keys = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            if let Some(root) = file_root
                && !tokio::fs::metadata(root).await?.is_dir()
            {
                return Err("Live object-store root is not a directory".into());
            }
            info_keys(objects.as_ref()).await
        })
        .await
        .unwrap_or_else(|_| Err("Timed out listing live workspaces".into()));
        let keys = match keys {
            Ok(keys) => keys,
            Err(err) => {
                tracing::debug!(%err, "could not list live workspaces");
                match catalog.unreachable() {
                    Ok(entries) => {
                        for entry in entries {
                            if tx.send(Ok(entry)).await.is_err() {
                                return;
                            }
                        }
                    }
                    Err(err) => drop(tx.send(Err(err)).await),
                }
                return;
            }
        };
        let mut entries = futures::stream::iter(keys.into_iter().map(|(id, key)| {
            let objects = objects.clone();
            async move {
                let result = objects.get(&key).await?;
                let info = StoredWorkspaceInfo::decode_record(result.bytes().await?)?;
                Ok::<_, garnet_core::Error>(WorkspaceInfo {
                    id,
                    name: info.name,
                    reachable: true,
                })
            }
        }))
        .buffer_unordered(16);
        let mut seen = Vec::new();
        while let Some(entry) = entries.next().await {
            let failed = entry.is_err();
            if let Ok(entry) = &entry {
                seen.push(entry.clone());
            }
            if tx.send(entry).await.is_err() || failed {
                return;
            }
        }
        if let Err(err) = catalog.save(&seen) {
            tracing::debug!(%err, "could not cache the workspace listing");
        }
    });
    futures::stream::unfold(rx, |mut rx| async move { Some((rx.recv().await?, rx)) }).boxed()
}

async fn info_keys<S: ObjectStore + ?Sized>(objects: &S) -> Result<Vec<(WorkspaceId, Key)>> {
    let prefix = Key::from("workspaces");
    let keys = objects.list(Some(&prefix)).try_collect::<Vec<_>>().await?;
    Ok(keys
        .into_iter()
        .filter_map(|meta| {
            let mut parts = meta.location.prefix_match(&prefix)?;
            let id = parts.next()?.as_ref().parse::<WorkspaceId>().ok()?;
            let is_info = parts.next()?.as_ref() == "info" && parts.next().is_none();
            drop(parts);
            is_info.then_some((id, meta.location))
        })
        .collect())
}
