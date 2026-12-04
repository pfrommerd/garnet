//! A single socket connection binds the checkout, repository, and mount controls.
use super::{Connection, DaemonBackend, DaemonOpHeadsStore, DaemonOpStore, DaemonWorkingCopy};
use crate::{STORE_NAME, socket_path};
use async_trait::async_trait;
use garnet_repo::{
    Result, WorkspaceId, WorkspaceInfo,
    session::{CommandRepository, Heads, MountControl, SessionLoader, SessionLoaderFactory},
};
use jj_lib::{
    backend::BackendLoadError,
    file_util::PathError,
    ref_name::WorkspaceName,
    repo::{RepoLoader, StoreFactories, StoreLoadError},
    settings::UserSettings,
    signing_factory::signer_from_settings,
    store::Store,
    workspace::{WorkingCopyFactories, Workspace, WorkspaceLoadError, WorkspaceLoader},
};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

#[derive(Debug, thiserror::Error)]
#[error("no workspace selected.")]
pub struct NoWorkspaceSelected;

use garnet_repo::search::{Batches, CommitHit, CommitQuery, FileHit, FileQuery, Page};
struct SearchClient {
    conn: Arc<Connection>,
    scope: Heads,
}
#[async_trait]
impl Batches for SearchClient {
    async fn file_batch(&self, q: FileQuery) -> Result<Page<FileHit>> {
        let scope = self.scope;
        Ok(self
            .conn
            .call(move |c, x| async move { c.search_files(x, scope, q).await })
            .await?)
    }
    async fn commit_batch(&self, q: CommitQuery) -> Result<Page<CommitHit>> {
        let scope = self.scope;
        Ok(self
            .conn
            .call(move |c, x| async move { c.search_commits(x, scope, q).await })
            .await?)
    }
}

pub fn workspace_loader_factory() -> Box<dyn SessionLoaderFactory> {
    Box::new(Factory)
}
struct Factory;
impl SessionLoaderFactory for Factory {
    fn create(
        &self,
        root: &Path,
    ) -> std::result::Result<Box<dyn SessionLoader>, WorkspaceLoadError> {
        let socket = socket_path(root);
        if !socket.exists() {
            return Err(WorkspaceLoadError::NoWorkspaceHere(root.to_owned()));
        }
        let conn = Connection::connect(&socket).map_err(|e| PathError {
            path: socket,
            source: std::io::Error::other(e),
        })?;
        let cache = std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| std::env::var_os("HOME").map(|p| PathBuf::from(p).join(".cache")))
            .ok_or_else(|| PathError {
                path: root.into(),
                source: std::io::Error::other("Cannot locate user cache directory"),
            })?;
        let repo_path = cache
            .join("garnet/client")
            .join(garnet_store::gitfmt::hex(&conn.info().cache_key));
        std::fs::create_dir_all(&repo_path).map_err(|source| PathError {
            path: repo_path.clone(),
            source,
        })?;
        Ok(Box::new(Loader {
            root: root.into(),
            repo_path,
            conn,
        }))
    }
}
#[derive(Clone)]
struct Loader {
    root: PathBuf,
    repo_path: PathBuf,
    conn: Arc<Connection>,
}
impl SessionLoader for Loader {
    fn store_url(&self) -> &str {
        &self.conn.info().store_url
    }
    fn repository(&self) -> Arc<dyn CommandRepository> {
        Arc::new(self.clone())
    }
    fn detached(&self) -> bool {
        self.conn.info().detached
    }
    fn mount_control(&self) -> Option<&dyn MountControl> {
        Some(self)
    }
}
impl WorkspaceLoader for Loader {
    fn workspace_root(&self) -> &Path {
        &self.root
    }
    fn repo_path(&self) -> &Path {
        &self.repo_path
    }
    fn get_working_copy_type(&self) -> std::result::Result<String, StoreLoadError> {
        Ok(STORE_NAME.into())
    }
    fn load(
        &self,
        settings: &UserSettings,
        _: &StoreFactories,
        _: &WorkingCopyFactories,
    ) -> std::result::Result<Workspace, WorkspaceLoadError> {
        let err = |e: garnet_repo::Error| StoreLoadError::Backend(BackendLoadError::new(e));
        let id = self
            .selected()
            .ok_or_else(|| err(Box::new(NoWorkspaceSelected)))?;
        let loader = self.loader(settings, Heads::Workspace(id)).map_err(err)?;
        let wc = DaemonWorkingCopy::load(self.conn.clone(), loader.store().clone())?;
        Ok(Workspace::new(
            &self.root,
            self.repo_path.clone(),
            Box::new(wc),
            loader,
        )?)
    }
}
#[async_trait(?Send)]
impl CommandRepository for Loader {
    fn current_workspace(&self) -> Option<WorkspaceId> {
        self.conn.info().workspace_id
    }
    async fn edit_checkout(
        &self,
        workspace: WorkspaceId,
        edit: garnet_repo::checkout_edit::Edit,
    ) -> Result<garnet_repo::checkout_edit::Updated> {
        Ok(self
            .conn
            .call(move |c, x| async move { c.edit_checkout(x, workspace, edit).await })
            .await?)
    }
    async fn edit_file(
        &self,
        workspace: WorkspaceId,
        edit: garnet_repo::file_edit::FileEdit,
    ) -> Result<garnet_repo::file_edit::Saved> {
        Ok(self
            .conn
            .call(move |c, x| async move { c.edit_file(x, workspace, edit).await })
            .await?)
    }
    async fn workspace(&self, scope: Heads) -> Result<Arc<dyn garnet_repo::Workspace>> {
        let heads = Arc::new(DaemonOpHeadsStore::new(self.conn.clone(), scope));
        Ok(garnet_repo::bind_workspace(
            scope,
            heads,
            Arc::new(SearchClient {
                conn: self.conn.clone(),
                scope,
            }),
        ))
    }
    async fn index_admin(
        &self,
        op: jj_lib::op_store::OperationId,
        action: garnet_repo::index::IndexAction,
    ) -> Result<garnet_repo::index::IndexStats> {
        let op = crate::wire::Id::of(&op);
        Ok(self
            .conn
            .call(move |c, x| async move { c.index_admin(x, op, action).await })
            .await?)
    }
    fn loader(&self, settings: &UserSettings, heads: Heads) -> Result<RepoLoader> {
        let store = Store::new(
            Box::new(DaemonBackend::new(self.conn.clone())),
            signer_from_settings(settings)?,
            settings.merge_options()?,
        );
        let checkout = matches!(heads,Heads::Workspace(id) if Some(id)==self.selected())
            .then_some((WorkspaceName::DEFAULT, self.root.as_path()));
        Ok(RepoLoader::new(
            garnet_repo::revision_settings(settings)?,
            store,
            garnet_repo::checkout_path(checkout),
            Arc::new(DaemonOpStore::new(self.conn.clone())),
            Arc::new(DaemonOpHeadsStore::new(self.conn.clone(), heads)),
            Arc::new(super::index::SocketIndex::new(self.conn.clone())?),
            Arc::new(SocketSubmodules),
        ))
    }
    fn import_store(&self, settings: &UserSettings) -> Result<Arc<Store>> {
        Ok(Store::new(
            Box::new(DaemonBackend::for_import(self.conn.clone())),
            signer_from_settings(settings)?,
            settings.merge_options()?,
        ))
    }
    fn aliases(&self) -> Arc<dyn garnet_repo::records::CommitAliases> {
        self.conn.clone()
    }
    fn import_writer(&self) -> Arc<dyn garnet_repo::BaseObjectWriter> {
        self.conn.clone()
    }
    async fn list(&self) -> Result<Vec<WorkspaceInfo>> {
        Ok(self
            .conn
            .call(|c, x| async move { c.list_workspaces(x, None).await })
            .await?)
    }
    async fn fork(&self, name: String, id: WorkspaceId) -> Result<WorkspaceInfo> {
        Ok(self
            .conn
            .call(move |c, x| async move { c.fork_workspace(x, name, id).await })
            .await?)
    }
    async fn abandon(&self, id: WorkspaceId) -> Result<()> {
        Ok(self
            .conn
            .call(move |c, x| async move { c.abandon_workspace(x, id).await })
            .await?)
    }
    async fn create_workspace(&self, name: String) -> Result<WorkspaceInfo> {
        Ok(self
            .conn
            .call(move |c, x| async move { c.create_workspace(x, name).await })
            .await?)
    }
}
// jj's SubmoduleStore currently exposes only its implementation name.
#[derive(Debug)]
struct SocketSubmodules;
impl jj_lib::submodule_store::SubmoduleStore for SocketSubmodules {
    fn name(&self) -> &str {
        "garnet"
    }
}
#[async_trait]
impl MountControl for Loader {
    async fn list_in_store(&self, store: String) -> Result<Vec<WorkspaceInfo>> {
        Ok(self
            .conn
            .call(move |c, x| async move { c.list_workspaces(x, Some(store)).await })
            .await?)
    }
    async fn switch(
        &self,
        id: WorkspaceId,
        store: Option<String>,
        revision: Option<String>,
    ) -> Result<WorkspaceInfo> {
        Ok(self
            .conn
            .call(move |c, x| async move { c.switch_workspace(x, id, store, revision).await })
            .await?)
    }
}
