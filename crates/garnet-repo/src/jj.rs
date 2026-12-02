use std::path::{Path, PathBuf};
use std::sync::Arc;

use jj_lib::ref_name::{WorkspaceName, WorkspaceNameBuf};
use jj_lib::repo::RepoLoader;
use jj_lib::settings::UserSettings;
use jj_lib::signing_factory::signer_from_settings;
use jj_lib::store::Store;
use jj_lib::workspace_store::{WorkspaceStore, WorkspaceStoreError};

use crate::{RepositoryHandle, Result, WorkspaceHandle};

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

/// The jj stores used together for an attachment. A prepared offline replica
/// uses its local copies without replacing the repository or raw blob reader.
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
    workspace: WorkspaceHandle,
    checkout: Option<(&WorkspaceName, &Path)>,
) -> Result<RepoLoader> {
    let stores = workspace.local_stores().unwrap_or_else(|| LoaderStores {
        backend: repository.boxed_backend(),
        ops: repository.clone(),
        index: repository.clone(),
        submodules: repository,
    });
    stores.loader(settings, workspace, checkout)
}

impl LoaderStores {
    pub fn loader(
        self,
        settings: &UserSettings,
        workspace: WorkspaceHandle,
        checkout: Option<(&WorkspaceName, &Path)>,
    ) -> Result<RepoLoader> {
        let store = Store::new(
            self.backend,
            signer_from_settings(settings)?,
            settings.merge_options()?,
        );
        Ok(RepoLoader::new(
            settings.clone(),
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
