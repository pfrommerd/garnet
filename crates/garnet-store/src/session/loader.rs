//! Adapt direct store access to commands without a filesystem checkout.
use std::path::{Path, PathBuf};

use super::{Direct, DirectIndex};
use async_trait::async_trait;
use garnet_core::Result;
use jj_lib::{
    backend::BackendLoadError,
    merged_tree::MergedTree,
    op_store::OperationId,
    ref_name::WorkspaceName,
    repo::{StoreFactories, StoreLoadError},
    repo_path::RepoPathBuf,
    settings::UserSettings,
    working_copy::{LockedWorkingCopy, WorkingCopy, WorkingCopyStateError},
    workspace::{WorkingCopyFactories, Workspace, WorkspaceLoadError, WorkspaceLoader},
};
use sha2::{Digest as _, Sha256};

pub fn store_state_dir(store: &str) -> Result<PathBuf> {
    let url = url::Url::parse(store).map_err(|_| "Invalid Garnet store URL")?;
    if !url.username().is_empty() || url.password().is_some() || url.query().is_some() {
        return Err("Use environment credentials, not credentials in the store URL".into());
    }
    let cache = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|p| PathBuf::from(p).join(".cache")))
        .ok_or("Cannot locate user cache directory")?;
    Ok(cache
        .join("garnet/direct")
        .join(crate::gitfmt::hex(&Sha256::digest(url.as_str()))))
}

impl<D: DirectIndex> WorkspaceLoader for Direct<D> {
    fn workspace_root(&self) -> &Path {
        &self.root
    }
    fn repo_path(&self) -> &Path {
        &self.state
    }
    fn get_working_copy_type(&self) -> std::result::Result<String, StoreLoadError> {
        Ok("garnet-direct".into())
    }
    fn load(
        &self,
        settings: &UserSettings,
        _: &StoreFactories,
        _: &WorkingCopyFactories,
    ) -> std::result::Result<Workspace, WorkspaceLoadError> {
        let err = |e: garnet_core::Error| StoreLoadError::Backend(BackendLoadError::new(e));
        let loader = self.root_loader(settings).map_err(err)?;
        detached_workspace(self.workspace_root(), self.repo_path(), loader)
    }
}
/// A jj workspace over `loader` whose working copy is the store itself and
/// cannot be changed.
pub fn detached_workspace(
    root: &Path,
    repo_path: &Path,
    loader: jj_lib::repo::RepoLoader,
) -> std::result::Result<Workspace, WorkspaceLoadError> {
    let err = |e: garnet_core::Error| StoreLoadError::Backend(BackendLoadError::new(e));
    let wc = pollster::block_on(async {
        let heads = loader.op_heads_store().get_op_heads().await?;
        let op = heads.first().ok_or("No operation head")?;
        let view = loader.load_operation(op).await?.view().await?;
        let tree = match view.get_wc_commit_id(WorkspaceName::DEFAULT) {
            Some(id) => loader.store().get_commit(id)?.tree(),
            None => loader.store().empty_merged_tree(),
        };
        Ok(StoreWorkingCopy {
            op: op.clone(),
            tree,
        })
    })
    .map_err(err)?;
    Ok(Workspace::new(
        root,
        repo_path.into(),
        Box::new(wc),
        loader,
    )?)
}

struct StoreWorkingCopy {
    op: OperationId,
    tree: MergedTree,
}
#[async_trait(?Send)]
impl WorkingCopy for StoreWorkingCopy {
    fn name(&self) -> &str {
        "garnet-direct"
    }
    fn workspace_name(&self) -> &WorkspaceName {
        WorkspaceName::DEFAULT
    }
    fn operation_id(&self) -> &OperationId {
        &self.op
    }
    fn tree(&self) -> std::result::Result<&MergedTree, WorkingCopyStateError> {
        Ok(&self.tree)
    }
    fn sparse_patterns(&self) -> std::result::Result<&[RepoPathBuf], WorkingCopyStateError> {
        Ok(&[])
    }
    async fn start_mutation(
        &self,
    ) -> std::result::Result<Box<dyn LockedWorkingCopy>, WorkingCopyStateError> {
        Err(WorkingCopyStateError {
            message: "Cannot update a filesystem checkout".into(),
            err: "Direct store access has no mounted working copy".into(),
        })
    }
}
