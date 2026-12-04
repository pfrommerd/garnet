use std::path::{Path, PathBuf};
use std::sync::Arc;

use jj_lib::ref_name::{WorkspaceName, WorkspaceNameBuf};
use jj_lib::repo::RepoLoader;
use jj_lib::settings::UserSettings;
use jj_lib::signing_factory::signer_from_settings;
use jj_lib::store::Store;
use jj_lib::workspace_store::{WorkspaceStore, WorkspaceStoreError};

use crate::{RepositoryHandle, Result, WorkspaceHeadsHandle};

#[derive(Debug)]
struct CheckoutPath(Option<(WorkspaceNameBuf, PathBuf)>);

impl WorkspaceStore for CheckoutPath {
    fn name(&self) -> &str {
        "garnet-checkout-path"
    }

    fn add(&self, _: &WorkspaceName, _: &Path) -> std::result::Result<(), WorkspaceStoreError> {
        Err(read_only())
    }

    fn forget(&self, _: &[&WorkspaceName]) -> std::result::Result<(), WorkspaceStoreError> {
        Err(read_only())
    }

    fn rename(
        &self,
        _: &WorkspaceName,
        _: &WorkspaceName,
    ) -> std::result::Result<(), WorkspaceStoreError> {
        Err(read_only())
    }

    fn get_workspace_path(
        &self,
        name: &WorkspaceName,
    ) -> std::result::Result<Option<PathBuf>, WorkspaceStoreError> {
        Ok(self
            .0
            .as_ref()
            .filter(|(active, _)| active.as_str() == name.as_str())
            .map(|(_, path)| path.clone()))
    }
}

fn read_only() -> WorkspaceStoreError {
    WorkspaceStoreError::Other(Box::new(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "the mount checkout path is not a workspace registry",
    )))
}

/// Repository object stores shared by every workspace attachment.
pub struct LoaderStores {
    pub backend: Box<dyn jj_lib::backend::Backend>,
    pub ops: Arc<dyn jj_lib::op_store::OpStore>,
    pub index: Arc<dyn jj_lib::index_store::IndexStore>,
    pub submodules: Arc<dyn jj_lib::submodule_store::SubmoduleStore>,
}

/// Assemble jj's loader without opening, resolving, or reconciling any heads.
pub fn repo_loader(
    settings: &UserSettings,
    repository: RepositoryHandle,
    workspace: WorkspaceHeadsHandle,
    checkout: Option<(&WorkspaceName, &Path)>,
) -> Result<RepoLoader> {
    let stores = LoaderStores {
        backend: repository.boxed_backend(),
        ops: repository.clone(),
        index: repository.clone(),
        submodules: repository,
    };
    stores.loader(settings, workspace, checkout)
}

impl LoaderStores {
    pub fn loader(
        self,
        settings: &UserSettings,
        workspace: WorkspaceHeadsHandle,
        checkout: Option<(&WorkspaceName, &Path)>,
    ) -> Result<RepoLoader> {
        let store = Store::new(
            self.backend,
            signer_from_settings(settings)?,
            settings.merge_options()?,
        );
        Ok(RepoLoader::new(
            revision_settings(settings)?,
            store,
            checkout_path(checkout),
            self.ops,
            workspace,
            self.index,
            self.submodules,
        ))
    }
}

pub fn checkout_path(checkout: Option<(&WorkspaceName, &Path)>) -> Arc<dyn WorkspaceStore> {
    Arc::new(CheckoutPath(
        checkout.map(|(name, path)| (name.to_owned(), path.to_owned())),
    ))
}

/// Garnet encodes a jj file ID as a blob ID followed by its big-endian size.
pub fn blob_reference(id: &jj_lib::backend::FileId) -> Option<(crate::BlobId, u64)> {
    use jj_lib::object_id::ObjectId as _;
    let (oid, size) = id.as_bytes().split_at_checked(32)?;
    Some((
        oid.try_into().ok()?,
        u64::from_be_bytes(size.try_into().ok()?),
    ))
}

/// Rewrites pass the predecessor to the backend so it can inherit the signed metadata.
/// This input is consumed when writing the revision, not stored as a parent.
pub fn revision_settings(settings: &UserSettings) -> Result<UserSettings> {
    const KEY: &str = "experimental.record-predecessors-in-commit";
    if settings.get_bool(KEY)? {
        return Ok(settings.clone());
    }
    use jj_lib::config::{ConfigLayer, ConfigSource};
    let mut cfg = settings.config().clone();
    let mut layer = ConfigLayer::empty(ConfigSource::CommandArg);
    layer.set_value(KEY, true)?;
    cfg.add_layer(layer);
    Ok(settings.with_new_config(cfg)?)
}
