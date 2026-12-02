//! Workspace discovery and its last successful online listing.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::{StreamExt as _, TryStreamExt as _};
use garnet_repo::{Result, WorkspaceId, WorkspaceInfo};
use object_store::{ObjectStore, ObjectStoreExt as _, path::Path as Key};
use sha2::Digest as _;

use crate::workspace_archive::StoredWorkspaceInfo;

pub(crate) fn info_key(id: WorkspaceId) -> String {
    format!("workspaces/{id}/info")
}

pub(crate) fn name_key(name: &str) -> String {
    format!("workspace_names/{name}")
}

pub(crate) fn new_id() -> WorkspaceId {
    rand::random::<[u8; 16]>().into()
}

#[derive(Debug, Clone)]
pub enum WorkspaceLocation {
    Live(WorkspaceInfo),
    Local {
        info: WorkspaceInfo,
        objects: PathBuf,
    },
}

impl WorkspaceLocation {
    pub fn info(&self) -> &WorkspaceInfo {
        match self {
            Self::Live(info) | Self::Local { info, .. } => info,
        }
    }
}

#[derive(Debug)]
pub(crate) struct Catalog {
    cache: PathBuf,
    pub forks: PathBuf,
    /// Serialize updates to the on-disk catalog within this repository.
    update: tokio::sync::Mutex<()>,
}

impl Catalog {
    pub fn new(state: &Path, location: &str) -> Self {
        let scope = sha2::Sha256::digest(location.as_bytes());
        Self {
            cache: state.join(format!(
                "live-workspaces-{}.json",
                crate::gitfmt::hex(&scope)
            )),
            forks: state.join("offline"),
            update: tokio::sync::Mutex::new(()),
        }
    }

    pub fn cached(&self) -> Result<Vec<WorkspaceInfo>> {
        match std::fs::read(&self.cache) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(err) => Err(err.into()),
        }
    }

    fn save(&self, entries: &[WorkspaceInfo]) -> Result<()> {
        let mut file =
            tempfile::NamedTempFile::new_in(self.cache.parent().expect("cache has parent"))?;
        serde_json::to_writer(&mut file, entries)?;
        file.flush()?;
        file.persist(&self.cache)?;
        Ok(())
    }

    pub async fn remember(&self, entry: WorkspaceInfo) -> Result<()> {
        let _update = self.update.lock().await;
        let mut entries = self.cached()?;
        entries.retain(|known| known.id != entry.id);
        entries.push(entry);
        self.save(&entries)
    }

    pub async fn list<S: ObjectStore + 'static>(
        &self,
        objects: Arc<S>,
        file_root: Option<PathBuf>,
    ) -> Result<Vec<WorkspaceInfo>> {
        // Listing is the only on-demand refresh. Time out inside the I/O
        // runtime so cancellation also drops the in-flight listing.
        let _update = self.update.lock().await;
        let live = crate::remote::runtime()
            .spawn(async move {
                tokio::time::timeout(std::time::Duration::from_secs(3), async move {
                    if let Some(root) = file_root
                        && !tokio::fs::metadata(root).await?.is_dir()
                    {
                        return Err("Live object-store root is not a directory".into());
                    }
                    read_live(objects).await
                })
                .await
            })
            .await?;
        let mut entries = match live {
            Ok(Ok(entries)) => {
                self.save(&entries)?;
                entries
            }
            Ok(Err(err)) => {
                tracing::debug!(%err, "could not list live workspaces");
                self.unreachable()?
            }
            Err(_) => self.unreachable()?,
        };
        entries.extend(self.local()?.into_iter().map(|entry| entry.info().clone()));
        entries.sort_by(|a, b| (&a.name, a.id).cmp(&(&b.name, b.id)));
        Ok(entries)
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

    pub fn local(&self) -> Result<Vec<WorkspaceLocation>> {
        let entries = match std::fs::read_dir(&self.forks) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
            Err(err) => return Err(err.into()),
        };
        let mut workspaces = Vec::new();
        for entry in entries {
            let entry = entry?;
            let Some(id) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<WorkspaceId>().ok())
            else {
                continue;
            };
            let path = entry.path();
            if !entry.file_type()?.is_dir() || !path.join("origin").is_file() {
                continue;
            }
            let objects = path.join("objects");
            let record = std::fs::read(objects.join(info_key(id)))
                .and_then(|data| StoredWorkspaceInfo::decode_record(data.into()));
            let reachable = record.is_ok()
                && std::fs::read_dir(objects.join(format!("workspaces/{id}/op_heads")))
                    .ok()
                    .is_some_and(|mut entries| {
                        entries.any(|entry| {
                            entry.is_ok_and(|entry| {
                                entry.file_name().to_str().is_some_and(|name| {
                                    name.len() == crate::op_archive::OPERATION_ID_LENGTH * 2
                                        && name.bytes().all(|digit| digit.is_ascii_hexdigit())
                                })
                            })
                        })
                    });
            workspaces.push(WorkspaceLocation::Local {
                info: WorkspaceInfo {
                    id,
                    name: record.map_or_else(|_| id.to_string(), |info| info.name),
                    reachable,
                },
                objects,
            });
        }
        Ok(workspaces)
    }
}

async fn read_live<S: ObjectStore + 'static>(objects: Arc<S>) -> Result<Vec<WorkspaceInfo>> {
    let prefix = Key::from("workspaces");
    let keys = objects.list(Some(&prefix)).try_collect::<Vec<_>>().await?;
    futures::stream::iter(
        keys.into_iter()
            .filter_map(|meta| {
                let mut parts = meta.location.prefix_match(&prefix)?;
                let id = parts.next()?.as_ref().parse::<WorkspaceId>().ok()?;
                let is_info = parts.next()?.as_ref() == "info" && parts.next().is_none();
                drop(parts);
                is_info.then_some((id, meta.location))
            })
            .map(|(id, key)| {
                let objects = objects.clone();
                async move {
                    let result = objects.get(&key).await?;
                    let info = StoredWorkspaceInfo::decode_record(result.bytes().await?)?;
                    Ok::<_, garnet_repo::Error>(WorkspaceInfo {
                        id,
                        name: info.name,
                        reachable: true,
                    })
                }
            }),
    )
    .buffer_unordered(16)
    .try_collect()
    .await
}
