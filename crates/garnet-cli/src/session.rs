//! The repository connection behind a command.
//!
//! A command line learns its transport from its arguments: an object store
//! named by `--store`, or the daemon serving the mount it runs in. jj's own
//! commands never see the difference, since both hand jj a workspace built
//! from the same adapters. What jj has no notion of is asked of
//! [`SessionLoader`], which erases the transport for this crate alone.
use std::io;
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use garnet_api::client::Client;
use garnet_core::JjId;
use garnet_core::graph_index::{GraphIndex as _, Origin};
use garnet_core::{Result, WorkspaceManager as _};
use garnet_git::GitBridge;
use garnet_git::sync::{self, FetchStats, PushSelection, PushStats};
use garnet_helpers::{FileEdit, Saved};
use garnet_store::index::{IndexAction, IndexStats};
use garnet_store::session::{Session, detached_workspace};
use garnet_store::{WorkspaceFilter, WorkspaceId, WorkspaceInfo};
use jj_lib::backend::BackendLoadError;
use jj_lib::backend::{BackendResult, CommitId};
use jj_lib::op_store::OperationId;
use jj_lib::repo::{MutableRepo, RepoLoader, StoreFactories, StoreLoadError};
use jj_lib::repo_path::RepoPath;
use jj_lib::settings::UserSettings;
use jj_lib::workspace::{WorkingCopyFactories, Workspace, WorkspaceLoadError, WorkspaceLoader};
use tokio::net::TcpListener;

/// Search over a store opened directly.
type StoreSearch = garnet_search::SearchIndex<
    garnet_store::S3Backend,
    garnet_store::S3OpStore,
    garnet_store::index::LocalGraphIndexStore,
    garnet_store::workspaces::ObjectWorkspaceProvider,
>;
/// A session straight against an object store, with search.
type Direct = garnet_store::session::Direct<StoreSearch>;

/// What the two transports answer differently about themselves.
trait Transport: Session + WorkspaceLoader + Sized {
    fn store_url(&self) -> &str;
    /// The same transport, with its repository opened on workspace `id`.
    fn select(&self, id: WorkspaceId) -> Self;
    /// Whether nothing checked out here follows the workspace.
    fn detached(&self) -> bool;
    fn mount(&self) -> Option<&Client> {
        None
    }
}
impl Transport for Direct {
    fn store_url(&self) -> &str {
        Direct::store_url(self)
    }
    fn select(&self, id: WorkspaceId) -> Self {
        Direct::select(self, id)
    }
    fn detached(&self) -> bool {
        true
    }
}
impl Transport for Client {
    fn store_url(&self) -> &str {
        Client::store_url(self)
    }
    fn select(&self, id: WorkspaceId) -> Self {
        Client::select(self, id)
    }
    fn detached(&self) -> bool {
        Client::detached(self)
    }
    fn mount(&self) -> Option<&Client> {
        Some(self)
    }
}

/// Everything a command asks of its repository that jj's types do not cover.
#[async_trait(?Send)]
pub trait SessionLoader: WorkspaceLoader {
    fn store_url(&self) -> &str;
    /// The workspace commands act on.
    fn selected(&self) -> Option<WorkspaceId>;
    /// Act on `id` instead; nothing checked out follows it.
    fn select(&mut self, id: WorkspaceId);
    fn detached(&self) -> bool;
    /// The daemon serving this mount, when there is one.
    fn mount(&self) -> Option<&Client>;
    /// jj's loader over another workspace of the same repository.
    fn loader(&self, settings: &UserSettings, workspace: WorkspaceId) -> Result<RepoLoader>;
    async fn list(&self, filter: WorkspaceFilter) -> Result<Vec<WorkspaceInfo>>;
    async fn create_workspace(
        &self,
        settings: &UserSettings,
        name: String,
    ) -> Result<WorkspaceInfo>;
    async fn fork(&self, name: String, source: WorkspaceId) -> Result<WorkspaceInfo>;
    async fn abandon(&self, id: WorkspaceId) -> Result<()>;
    async fn index_admin(&self, op: OperationId, action: IndexAction) -> Result<IndexStats>;
    /// The commit that last changed `path` as seen from `at`.
    async fn last_change(
        &self,
        at: &CommitId,
        path: &RepoPath,
        kind: Origin,
    ) -> BackendResult<Option<CommitId>>;
    /// The issues of `revision` that `query` matches.
    async fn issue_ids(
        &self,
        workspace: WorkspaceId,
        revision: &CommitId,
        query: &garnet_issues::query::Query,
    ) -> Result<std::collections::BTreeSet<String>>;
    async fn edit_file(
        &self,
        settings: &UserSettings,
        workspace: WorkspaceId,
        edit: FileEdit,
    ) -> Result<Saved>;
    async fn serve_web(
        &self,
        listener: TcpListener,
        authority: String,
        settings: UserSettings,
    ) -> io::Result<()>;
    async fn git_fetch(
        &self,
        settings: &UserSettings,
        repo: &mut MutableRepo,
        url: &str,
    ) -> Result<FetchStats>;
    fn git_push(
        &self,
        settings: &UserSettings,
        repo: &mut MutableRepo,
        url: &str,
        selection: &PushSelection,
    ) -> Result<PushStats>;
}

/// Connect to the daemon serving the mount at `root`.
pub fn mounted(root: &Path) -> std::result::Result<Box<dyn SessionLoader>, WorkspaceLoadError> {
    Ok(Box::new(Open::new(Client::connect(root)?)))
}

/// Open the store at `url` directly, keeping local state in `state`.
pub fn direct(
    url: &str,
    state: &Path,
    cwd: &Path,
    settings: &UserSettings,
) -> Result<Box<dyn SessionLoader>> {
    let repo = garnet_store::open(url, state)?;
    let search = StoreSearch::new(
        Arc::new(garnet_search::Index::new(
            &garnet_store::repository::search_dir(url, state),
        )),
        repo.workspaces.clone(),
        repo.backend.clone(),
        repo.operations.clone(),
        repo.graph_index.clone(),
        settings.clone(),
    );
    let repo = Arc::new(repo.with_data_index(Arc::new(search)));
    Ok(Box::new(Open::new(
        Direct::new(repo, url, state, settings).at(cwd),
    )))
}

/// Act on workspace `id` instead of the one `loader` is attached to.
pub fn with_workspace(
    mut loader: Box<dyn SessionLoader>,
    id: WorkspaceId,
) -> Box<dyn SessionLoader> {
    loader.select(id);
    loader
}

/// A session as the web UI's host: the browser asks for the repository and
/// loaders, and the session knows how its transport provides them.
struct WebHost<S>(Arc<S>);

impl<S: Transport> garnet_web::Host for WebHost<S> {
    type Repository = S::Repository;

    fn repository(&self) -> &Arc<S::Repository> {
        self.0.repository()
    }
    fn current_workspace(&self) -> Option<WorkspaceId> {
        self.0.current_workspace()
    }
    fn loader(&self, settings: &UserSettings, workspace: WorkspaceId) -> Result<RepoLoader> {
        self.0.loader(settings, workspace)
    }
    fn import_store(&self, settings: &UserSettings) -> Result<Arc<jj_lib::store::Store>> {
        self.0.import_store(settings)
    }
    async fn create_workspace(
        &self,
        settings: &UserSettings,
        name: String,
    ) -> Result<WorkspaceInfo> {
        self.0.create_workspace(settings, name).await
    }
    async fn fork(&self, name: String, source: WorkspaceId) -> Result<WorkspaceInfo> {
        self.0.fork(name, source).await
    }
    /// A Git import keeps its original committer time in the signed payload.
    fn change_time(&self, commit: &jj_lib::commit::Commit) -> jj_lib::backend::Timestamp {
        garnet_store::history::change_time(commit)
    }
}

struct Open<S> {
    session: Arc<S>,
    /// A workspace chosen on the command line over the transport's own.
    chosen: Option<WorkspaceId>,
}
impl<S: Transport> Open<S> {
    fn new(session: S) -> Self {
        Self {
            session: Arc::new(session),
            chosen: None,
        }
    }
    fn bridge(&self, settings: &UserSettings) -> Result<GitBridge<S::Repository>> {
        let path = self.session.repo_path().join("garnet_git");
        std::fs::create_dir_all(&path)?;
        Ok(GitBridge::from_repository(
            &path,
            self.session.import_store(settings)?,
            self.session.repository().clone(),
        ))
    }
}

impl<S: Transport> WorkspaceLoader for Open<S> {
    fn workspace_root(&self) -> &Path {
        self.session.workspace_root()
    }
    fn repo_path(&self) -> &Path {
        self.session.repo_path()
    }
    fn get_working_copy_type(&self) -> std::result::Result<String, StoreLoadError> {
        match self.chosen {
            Some(_) => Ok("garnet-direct".into()),
            None => self.session.get_working_copy_type(),
        }
    }
    fn load(
        &self,
        settings: &UserSettings,
        stores: &StoreFactories,
        working_copies: &WorkingCopyFactories,
    ) -> std::result::Result<Workspace, WorkspaceLoadError> {
        let Some(id) = self.chosen else {
            return self.session.load(settings, stores, working_copies);
        };
        let loader = (self.session.loader(settings, id.into()))
            .map_err(|e| StoreLoadError::Backend(BackendLoadError::new(e)))?;
        detached_workspace(self.workspace_root(), self.repo_path(), loader)
    }
}

#[async_trait(?Send)]
impl<S: Transport> SessionLoader for Open<S> {
    fn store_url(&self) -> &str {
        self.session.store_url()
    }
    fn select(&mut self, id: WorkspaceId) {
        if self.session.current_workspace() != Some(id) {
            self.chosen = Some(id);
            self.session = Arc::new(self.session.select(id));
        }
    }
    fn selected(&self) -> Option<WorkspaceId> {
        self.session.current_workspace()
    }
    fn detached(&self) -> bool {
        self.chosen.is_some() || self.session.detached()
    }
    fn mount(&self) -> Option<&Client> {
        self.session.mount()
    }
    fn loader(&self, settings: &UserSettings, workspace: WorkspaceId) -> Result<RepoLoader> {
        self.session.loader(settings, workspace)
    }
    async fn list(&self, filter: WorkspaceFilter) -> Result<Vec<WorkspaceInfo>> {
        let listing = self.session.repository().list_workspaces(filter.clone());
        Ok(filter.apply(futures::TryStreamExt::try_collect(listing).await?))
    }
    async fn create_workspace(
        &self,
        settings: &UserSettings,
        name: String,
    ) -> Result<WorkspaceInfo> {
        self.session.create_workspace(settings, name).await
    }
    async fn fork(&self, name: String, source: WorkspaceId) -> Result<WorkspaceInfo> {
        self.session.fork(name, source).await
    }
    async fn abandon(&self, id: WorkspaceId) -> Result<()> {
        self.session.repository().abandon_workspace(id).await
    }
    async fn index_admin(&self, op: OperationId, action: IndexAction) -> Result<IndexStats> {
        self.session.index_admin(op, action).await
    }
    async fn last_change(
        &self,
        at: &CommitId,
        path: &RepoPath,
        kind: Origin,
    ) -> BackendResult<Option<CommitId>> {
        let at = JjId::from_jj(at.clone());
        use garnet_core::RepositoryExt as _;
        let index = self
            .session
            .repository()
            .root_index()
            .await
            .map_err(jj_lib::backend::BackendError::Other)?;
        let changed = index.last_change(&at, path, kind);
        Ok(changed.await?.map(JjId::into_jj))
    }
    async fn issue_ids(
        &self,
        workspace: WorkspaceId,
        revision: &CommitId,
        query: &garnet_issues::query::Query,
    ) -> Result<std::collections::BTreeSet<String>> {
        let revision = JjId::from_jj(revision.clone());
        let repository = self.session.repository().as_ref();
        garnet_issues::matching_ids(repository, workspace, revision, query).await
    }
    async fn edit_file(
        &self,
        settings: &UserSettings,
        workspace: WorkspaceId,
        edit: FileEdit,
    ) -> Result<Saved> {
        self.session.edit_file(settings, workspace, edit).await
    }
    async fn serve_web(
        &self,
        listener: TcpListener,
        authority: String,
        settings: UserSettings,
    ) -> io::Result<()> {
        let host = Arc::new(WebHost(self.session.clone()));
        garnet_web::serve(listener, authority, host, settings).await
    }
    async fn git_fetch(
        &self,
        settings: &UserSettings,
        repo: &mut MutableRepo,
        url: &str,
    ) -> Result<FetchStats> {
        Ok(sync::fetch(&self.bridge(settings)?, repo, url).await?)
    }
    fn git_push(
        &self,
        settings: &UserSettings,
        repo: &mut MutableRepo,
        url: &str,
        selection: &PushSelection,
    ) -> Result<PushStats> {
        Ok(sync::push(&self.bridge(settings)?, repo, url, selection)?)
    }
}
