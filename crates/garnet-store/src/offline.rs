//! Prepare a self-contained local repository before advertising a fork.

use std::path::Path;
use std::sync::Arc;

use futures::StreamExt as _;
use garnet_repo::{Result, WorkspaceId, WorkspaceInfo};
use jj_lib::backend::TreeValue;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::OperationId;
use jj_lib::operation::Operation;
use jj_lib::ref_name::WorkspaceName;
use jj_lib::repo::Repo as _;
use jj_lib::settings::UserSettings;

use crate::Remote;
use crate::catalog::{info_key, name_key, new_id};
use crate::local::validate_workspace_id;
use crate::op_heads::{GarnetOpHeadsStore, HeadLog, workspace_log};
use crate::repository::LocalReplica;
use crate::workspace_archive::StoredWorkspaceInfo;

/// Copy immutable data, not workspace heads. This first implementation copies
/// all object namespaces so historical diffs and index rebuilds are available
/// offline, even for packed and chunked files.
pub async fn prepare_local_fork(
    settings: &UserSettings,
    source_url: &str,
    source_id: WorkspaceId,
    base: &OperationId,
    parent: &Path,
    name: &str,
) -> Result<WorkspaceInfo> {
    validate_workspace_id(name)?;
    if name.parse::<WorkspaceId>().is_ok() {
        return Err("A fork name cannot be a full workspace ID".into());
    }
    std::fs::create_dir_all(parent)?;
    let parent = parent.canonicalize()?;
    let id = new_id();
    let directory = parent.join(id.to_string());
    let staging = tempfile::Builder::new()
        .prefix(".preparing-")
        .tempdir_in(&parent)?;
    let objects = staging.path().join("objects");
    std::fs::create_dir(&objects)?;
    let url = url::Url::from_directory_path(&objects).map_err(|_| "Cannot form local store URL")?;
    let source = Remote::open(source_url)?;
    let local = Remote::open(url.as_str())?;
    // Immutable objects are added before their operation becomes visible. The
    // selected head predates all lists below. No remote head is copied.
    for prefix in ["ops", "packs/index", "packs/data", "content", "chunks"] {
        for file in source.list(prefix).await? {
            if file.is_empty() {
                continue;
            }
            let key = format!("{prefix}/{file}");
            let data = source.get(&key).await?.ok_or_else(|| {
                format!("Source object disappeared while preparing the fork: {key}")
            })?;
            local.put_if_absent(&key, data).await?;
        }
    }
    let verify_state = staging.path().join("verify");
    let replica = LocalReplica::new(local.clone(), &verify_state)?;
    local
        .put_if_absent(
            &info_key(id),
            StoredWorkspaceInfo::new(name.to_owned())?.encode_record()?,
        )
        .await?;
    local
        .put_if_absent(&name_key(name), bytes::Bytes::from(id.to_string()))
        .await?;
    let heads = GarnetOpHeadsStore::new(local, workspace_log(&id.to_string()));
    heads.add_head(base).await?;
    let workspace = Arc::new(HeadLog::new(id, heads, None));
    let loader = replica.stores().loader(settings, workspace, None)?;
    let selected = base.clone();
    crate::remote::runtime()
        .spawn_blocking(move || {
            tokio::runtime::Handle::current().block_on(async move {
                let store = loader.op_store();
                let op = Operation::new(
                    store.clone(),
                    selected.clone(),
                    store.read_operation(&selected).await?,
                );
                // A cold index rebuild validates the commit and operation graph.
                let repo = loader.load_at(&op).await?;
                let id = repo
                    .view()
                    .get_wc_commit_id(WorkspaceName::DEFAULT)
                    .ok_or("The fork operation has no working-copy commit")?;
                let tree = repo.store().get_commit_async(id).await?.tree();
                let mut entries = tree.entries();
                while let Some((path, value)) = entries.next().await {
                    for term in value?.iter().flatten() {
                        match term {
                            TreeValue::File { id, .. } => {
                                let mut file = repo.store().read_file(&path, id).await?;
                                futures::io::copy(&mut file, &mut futures::io::sink()).await?;
                            }
                            TreeValue::Symlink(id) => {
                                repo.store().read_symlink(&path, id).await?;
                            }
                            TreeValue::Tree(_) | TreeValue::GitSubmodule(_) => {}
                        }
                    }
                }
                Ok::<_, garnet_repo::Error>(())
            })
        })
        .await??;
    std::fs::write(
        staging.path().join("origin"),
        format!("{source_url}\n{source_id}\n{}\n", base.hex()),
    )?;
    std::fs::rename(staging.path(), directory)?;
    Ok(WorkspaceInfo {
        id,
        name: name.to_owned(),
        reachable: true,
    })
}
