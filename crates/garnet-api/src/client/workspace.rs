//! Loading a jj workspace from a mount.

use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use jj_lib::backend::BackendLoadError;
use jj_lib::default_index::DefaultIndexStore;
use jj_lib::default_submodule_store::DefaultSubmoduleStore;
use jj_lib::file_util::PathError;
use jj_lib::ref_name::WorkspaceName;
use jj_lib::repo::RepoLoader;
use jj_lib::repo::StoreFactories;
use jj_lib::repo::StoreLoadError;
use jj_lib::settings::UserSettings;
use jj_lib::signing_factory::signer_from_settings;
use jj_lib::store::Store;
use jj_lib::workspace::WorkingCopyFactories;
use jj_lib::workspace::Workspace;
use jj_lib::workspace::WorkspaceLoadError;
use jj_lib::workspace::WorkspaceLoader;
use jj_lib::workspace::WorkspaceLoaderFactory;

use crate::STORE_NAME;
use crate::client::Connection;
use crate::client::DaemonBackend;
use crate::client::DaemonOpHeadsStore;
use crate::client::DaemonOpStore;
use crate::client::DaemonWorkingCopy;
use crate::socket_path;

/// The mount is serving requests but has no active workspace.
#[derive(Debug, thiserror::Error)]
#[error("no workspace selected.")]
pub struct NoWorkspaceSelected;

/// Returns the factory that loads workspaces by connecting to the daemon
/// that mounted them.
pub fn workspace_loader_factory() -> Box<dyn WorkspaceLoaderFactory> {
    Box::new(DaemonWorkspaceLoaderFactory)
}

struct DaemonWorkspaceLoaderFactory;

impl WorkspaceLoaderFactory for DaemonWorkspaceLoaderFactory {
    fn create(
        &self,
        workspace_root: &Path,
    ) -> Result<Box<dyn WorkspaceLoader>, WorkspaceLoadError> {
        let socket = socket_path(workspace_root);
        if !socket.exists() {
            return Err(WorkspaceLoadError::NoWorkspaceHere(
                workspace_root.to_owned(),
            ));
        }
        let conn = Connection::connect(&socket).map_err(|err| PathError {
            path: socket.clone(),
            source: io::Error::other(err),
        })?;
        Ok(Box::new(DaemonWorkspaceLoader {
            workspace_root: workspace_root.to_owned(),
            repo_path: conn.info().state_dir.clone(),
            conn,
        }))
    }
}

/// Builds a `Workspace` whose stores and working copy forward to a daemon.
struct DaemonWorkspaceLoader {
    workspace_root: PathBuf,
    repo_path: PathBuf,
    conn: Arc<Connection>,
}

impl WorkspaceLoader for DaemonWorkspaceLoader {
    fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    /// The daemon's local state directory, which stands in for jj's `repo`
    /// directory: it holds the commit index and per-repo configuration.
    fn repo_path(&self) -> &Path {
        &self.repo_path
    }

    fn load(
        &self,
        user_settings: &UserSettings,
        _store_factories: &StoreFactories,
        _working_copy_factories: &WorkingCopyFactories,
    ) -> Result<Workspace, WorkspaceLoadError> {
        let load_err = |err: Box<dyn std::error::Error + Send + Sync>| {
            StoreLoadError::Backend(BackendLoadError::new(err))
        };
        if self.conn.info().workspace_id.is_none() {
            return Err(load_err(NoWorkspaceSelected.into()).into());
        }
        let merge_options = user_settings
            .merge_options()
            .map_err(|err| load_err(err.into()))?;
        let signer = signer_from_settings(user_settings).map_err(StoreLoadError::Signing)?;
        let store = Store::new(
            Box::new(DaemonBackend::new(self.conn.clone())),
            signer,
            merge_options,
        );
        // These three are local files next to the daemon's own, safe to
        // share between processes on one machine.
        let index_store = DefaultIndexStore::load(&self.repo_path.join("index"));
        let submodule_store = DefaultSubmoduleStore::load(&self.repo_path.join("submodule_store"));
        let workspace_store =
            garnet_repo::checkout_path(Some((WorkspaceName::DEFAULT, &self.workspace_root)));
        let repo_loader = RepoLoader::new(
            user_settings.clone(),
            store.clone(),
            workspace_store,
            Arc::new(DaemonOpStore::new(self.conn.clone())),
            Arc::new(DaemonOpHeadsStore::new(self.conn.clone())),
            Arc::new(index_store),
            Arc::new(submodule_store),
        );
        let working_copy = DaemonWorkingCopy::load(self.conn.clone(), store)?;
        Ok(Workspace::new(
            &self.workspace_root,
            self.repo_path.clone(),
            Box::new(working_copy),
            repo_loader,
        )?)
    }

    fn get_working_copy_type(&self) -> Result<String, StoreLoadError> {
        Ok(STORE_NAME.to_owned())
    }
}
