//! Read-only repository queries using only jj's storage and graph APIs.

use std::collections::BTreeSet;
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::{AsyncReadExt as _, StreamExt as _, TryStreamExt as _};
use garnet_core::data_index::{self, DataIndexStore as _};
use garnet_core::{HeadLog, JjId, RepositoryExt, WorkspaceManager};
use jj_lib::backend::{
    BackendError, ChangeId, CommitId, MergedTreeValue, MergedTreeValueExt as _, Timestamp,
    TreeValue,
};
use jj_lib::commit::Commit;
use jj_lib::matchers::EverythingMatcher;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::{OpStoreError, OperationId, RefTarget};
use jj_lib::operation::Operation;

/// A workspace as pages and URLs name it: the text of its id. What ids look
/// like is up to the repository behind the browser.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct WorkspaceId(Arc<str>);

impl WorkspaceId {
    fn of(id: impl std::fmt::Display) -> Self {
        Self(id.to_string().into())
    }
    #[cfg(test)]
    pub(crate) fn test(key: &str) -> Self {
        Self(key.into())
    }
}
impl std::fmt::Display for WorkspaceId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
/// A catalog entry, with its id as pages name it.
pub(crate) type WorkspaceInfo = garnet_core::WorkspaceInfo<WorkspaceId>;

fn workspace_key(id: &WorkspaceId) -> String {
    id.to_string()
}

/// The working-copy commit a view records. A Garnet workspace has one
/// working copy, under jj's default name.
pub(crate) fn working_copy_commit(view: &jj_lib::op_store::View) -> Option<&CommitId> {
    view.wc_commit_ids
        .get(jj_lib::ref_name::WorkspaceName::DEFAULT)
}
use jj_lib::repo::{ReadonlyRepo, Repo as _, RepoLoader};
use jj_lib::repo_path::{RepoPath, RepoPathBuf};
use jj_lib::revset::ResolvedRevsetExpression;
use jj_lib::store::Store;
use jj_lib::tree::TreeMergeExt as _;
use similar::TextDiff;
use topcoat::router::error::{bad_request, internal_server_error, not_found};
use url::form_urlencoded;

pub(crate) type Result<T> = topcoat::Result<T>;

use futures::future::BoxFuture;
use garnet_agents::{Attribution, Roster};
use garnet_core::graph_index::{GraphIndex as _, Origin};
use garnet_helpers::{CheckoutEdit, Updated};
use garnet_helpers::{FileEdit, Saved};
use jj_lib::backend::BackendResult;
use jj_lib::settings::UserSettings;

type Origins = std::collections::HashMap<String, CommitId>;
type SearchQuery = data_index::SearchQuery<CommitId>;
type SearchResults<'a> = data_index::Results<'a, CommitId, ChangeId, OperationId>;
async fn names(
    changes: impl futures::Stream<
        Item = BackendResult<(jj_lib::repo_path::RepoPathComponentBuf, CommitId)>,
    >,
) -> BackendResult<Origins> {
    changes
        .map_ok(|(name, id)| (name.as_internal_str().to_owned(), id))
        .try_collect()
        .await
}

/// The workspace ids of host `H`.
type IdOf<H> = <<H as Host>::Repository as WorkspaceManager>::WorkspaceId;

/// Whoever opened the repository the browser shows. The browser is generic
/// over it: which store the repository is kept in, and how it is reached, is
/// the host's business.
pub trait Host: Send + Sync + 'static {
    type Repository: RepositoryExt
        + WorkspaceManager<Heads: HeadLog<OperationId: JjId<OperationId>>>;

    fn repository(&self) -> &Arc<Self::Repository>;
    /// The workspace shown when a page names none.
    fn current_workspace(&self) -> Option<IdOf<Self>>;
    /// jj's loader over the heads of `workspace`.
    fn loader(
        &self,
        settings: &UserSettings,
        workspace: IdOf<Self>,
    ) -> garnet_core::Result<RepoLoader>;
    /// A jj object store that belongs to no workspace.
    fn import_store(&self, settings: &UserSettings) -> garnet_core::Result<Arc<Store>>;
    /// Publish an empty workspace.
    fn create_workspace(
        &self,
        settings: &UserSettings,
        name: String,
    ) -> impl Future<Output = garnet_core::Result<garnet_core::WorkspaceInfo<IdOf<Self>>>>;
    /// Publish a workspace at the heads of `source`.
    fn fork(
        &self,
        name: String,
        source: IdOf<Self>,
    ) -> impl Future<Output = garnet_core::Result<garnet_core::WorkspaceInfo<IdOf<Self>>>>;
    /// When the change `commit` records was made. A store that takes in
    /// commits made elsewhere may know of a time before it wrote them.
    fn change_time(&self, commit: &Commit) -> Timestamp {
        commit.committer().timestamp
    }
}

/// The host with its types erased. Pages are plain functions registered with
/// the router, so they cannot carry a type parameter.
#[async_trait::async_trait(?Send)]
pub(crate) trait AnyHost: Send + Sync {
    /// The workspace `key` names, if it is the text of an id.
    fn workspace_id(&self, key: &str) -> Option<WorkspaceId>;
    /// The workspace shown when a page names none.
    fn current_workspace(&self) -> Option<WorkspaceId>;
    fn loader(
        &self,
        settings: &UserSettings,
        workspace: WorkspaceId,
    ) -> garnet_core::Result<RepoLoader>;
    fn import_store(&self, settings: &UserSettings) -> garnet_core::Result<Arc<Store>>;
    fn attribute<'a>(
        &'a self,
        roster: &'a Roster,
        commit: &'a Commit,
    ) -> BoxFuture<'a, garnet_core::Result<Attribution>>;
    /// The whole catalog in presentation order.
    async fn list(&self) -> garnet_core::Result<Vec<WorkspaceInfo>>;
    async fn create_workspace(
        &self,
        settings: &UserSettings,
        name: String,
    ) -> garnet_core::Result<WorkspaceInfo>;
    async fn fork(&self, name: String, source: WorkspaceId) -> garnet_core::Result<WorkspaceInfo>;
    async fn edit_checkout(
        &self,
        settings: &UserSettings,
        workspace: WorkspaceId,
        edit: CheckoutEdit,
    ) -> garnet_core::Result<Updated>;
    async fn edit_file(
        &self,
        settings: &UserSettings,
        workspace: WorkspaceId,
        edit: FileEdit,
    ) -> garnet_core::Result<Saved>;
    fn search(
        &self,
        workspace: WorkspaceId,
        operation: Option<OperationId>,
        q: SearchQuery,
    ) -> SearchResults<'_>;
    fn matching_issue_ids<'a>(
        &'a self,
        workspace: &'a WorkspaceId,
        revision: CommitId,
        query: &'a garnet_issues::query::Query,
    ) -> BoxFuture<'a, garnet_core::Result<BTreeSet<String>>>;
    /// Where each entry of `dir` last changed, as of `commit`.
    async fn last_changes(&self, commit: &Commit, dir: &RepoPath) -> garnet_core::Result<Origins>;
    fn change_time(&self, commit: &Commit) -> Timestamp;
}

/// The host's own id for the workspace pages call `key`.
fn id_of<H: Host>(key: &WorkspaceId) -> garnet_core::Result<IdOf<H>> {
    key.0.parse().map_err(|_| "invalid workspace".into())
}

fn entry<Id: std::fmt::Display>(info: garnet_core::WorkspaceInfo<Id>) -> WorkspaceInfo {
    WorkspaceInfo {
        id: WorkspaceId::of(info.id),
        name: info.name,
        reachable: info.reachable,
    }
}

#[async_trait::async_trait(?Send)]
impl<H: Host> AnyHost for H {
    fn workspace_id(&self, key: &str) -> Option<WorkspaceId> {
        // An id is named by its own rendering, whatever else parses to it.
        let id: IdOf<H> = key.parse().ok()?;
        Some(WorkspaceId::of(id))
    }
    fn current_workspace(&self) -> Option<WorkspaceId> {
        Host::current_workspace(self).map(WorkspaceId::of)
    }
    fn loader(
        &self,
        settings: &UserSettings,
        workspace: WorkspaceId,
    ) -> garnet_core::Result<RepoLoader> {
        Host::loader(self, settings, id_of::<H>(&workspace)?)
    }
    fn import_store(&self, settings: &UserSettings) -> garnet_core::Result<Arc<Store>> {
        Host::import_store(self, settings)
    }
    fn attribute<'a>(
        &'a self,
        roster: &'a Roster,
        commit: &'a Commit,
    ) -> BoxFuture<'a, garnet_core::Result<Attribution>> {
        Box::pin(roster.attribute(commit, self.repository().as_ref()))
    }
    async fn list(&self) -> garnet_core::Result<Vec<WorkspaceInfo>> {
        let all = garnet_core::WorkspaceFilter::All;
        let listing = self.repository().list_workspaces(all.clone());
        let entries = all.apply(listing.try_collect().await?);
        Ok(entries.into_iter().map(entry).collect())
    }
    async fn create_workspace(
        &self,
        settings: &UserSettings,
        name: String,
    ) -> garnet_core::Result<WorkspaceInfo> {
        Ok(entry(Host::create_workspace(self, settings, name).await?))
    }
    async fn fork(&self, name: String, source: WorkspaceId) -> garnet_core::Result<WorkspaceInfo> {
        Ok(entry(Host::fork(self, name, id_of::<H>(&source)?).await?))
    }
    async fn edit_checkout(
        &self,
        settings: &UserSettings,
        workspace: WorkspaceId,
        edit: CheckoutEdit,
    ) -> garnet_core::Result<Updated> {
        let loader = Host::loader(self, settings, id_of::<H>(&workspace)?)?;
        edit.apply(&loader).await
    }
    async fn edit_file(
        &self,
        settings: &UserSettings,
        workspace: WorkspaceId,
        edit: FileEdit,
    ) -> garnet_core::Result<Saved> {
        let loader = Host::loader(self, settings, id_of::<H>(&workspace)?)?;
        edit.apply_through(&loader, self.repository().as_ref())
            .await
    }
    fn search(
        &self,
        workspace: WorkspaceId,
        operation: Option<OperationId>,
        q: SearchQuery,
    ) -> SearchResults<'_> {
        let workspace = match id_of::<H>(&workspace) {
            Ok(workspace) => workspace,
            Err(err) => return futures::stream::once(std::future::ready(Err(err))).boxed(),
        };
        let query = q.try_map_commit(|id| Ok::<_, std::convert::Infallible>(JjId::from_jj(id)));
        let Ok(query) = query;
        self.repository()
            .search(workspace, operation.map(JjId::from_jj), query)
            .map_ok(|event| {
                event
                    .try_map(
                        |hit| hit.try_map(|id| Ok(JjId::into_jj(id)), |id| Ok(JjId::into_jj(id))),
                        |id| Ok(JjId::into_jj(id)),
                    )
                    .unwrap_or_else(|never: std::convert::Infallible| match never {})
            })
            .boxed()
    }
    fn matching_issue_ids<'a>(
        &'a self,
        workspace: &'a WorkspaceId,
        revision: CommitId,
        query: &'a garnet_issues::query::Query,
    ) -> BoxFuture<'a, garnet_core::Result<BTreeSet<String>>> {
        Box::pin(async move {
            garnet_issues::matching_ids(
                self.repository().as_ref(),
                id_of::<H>(workspace)?,
                JjId::from_jj(revision),
                query,
            )
            .await
        })
    }
    async fn last_changes(&self, commit: &Commit, dir: &RepoPath) -> garnet_core::Result<Origins> {
        let at = JjId::from_jj(commit.id().clone());
        let index = self.repository().root_index().await?;
        let changes = (index.last_changes_in(&at, dir, Origin::Path, None))
            .map_ok(|(name, id)| (name, JjId::into_jj(id)));
        Ok(names(changes).await?)
    }
    fn change_time(&self, commit: &Commit) -> Timestamp {
        Host::change_time(self, commit)
    }
}

/// One workspace of the repository behind the browser, to search.
pub(crate) struct RepositorySearch {
    host: Arc<dyn AnyHost>,
    workspace: WorkspaceId,
}

impl RepositorySearch {
    pub fn search(&self, operation: Option<OperationId>, q: SearchQuery) -> SearchResults<'_> {
        self.host.search(self.workspace.clone(), operation, q)
    }

    pub async fn matching_issue_ids(
        &self,
        revision: CommitId,
        query: &garnet_issues::query::Query,
    ) -> garnet_core::Result<BTreeSet<String>> {
        self.host
            .matching_issue_ids(&self.workspace, revision, query)
            .await
    }
}

pub(crate) enum Sources {
    Catalog {
        repository: Arc<dyn AnyHost>,
        settings: jj_lib::settings::UserSettings,
    },
    #[cfg(test)]
    Single(RepoLoader, WorkspaceId),
}
pub(crate) enum BrowserSelection {
    Selected(Selection),
    Empty(Vec<(String, String)>),
}
pub(crate) struct Selection {
    pub source: Repository,
    pub key: String,
    pub choices: Vec<(String, String)>,
}
pub(crate) async fn read_commit(store: &Arc<Store>, hex: &str) -> Result<Commit> {
    let id = CommitId::try_from_hex(hex)
        .filter(|id| id.as_bytes().len() == store.commit_id_length())
        .ok_or_else(not_found)?;
    store.get_commit_async(&id).await.map_err(|err| match err {
        BackendError::ObjectNotFound { .. } => not_found().into(),
        _ => read_error(err),
    })
}

impl Sources {
    /// The workspace `key` names, if it is the text of an id.
    pub fn workspace_id(&self, key: &str) -> Result<WorkspaceId> {
        match self {
            Self::Catalog { repository, .. } => repository.workspace_id(key),
            #[cfg(test)]
            Self::Single(_, workspace) => (workspace.to_string() == key).then(|| workspace.clone()),
        }
        .ok_or_else(|| bad_request("invalid workspace").into())
    }

    /// When the change `commit` records was made.
    pub fn change_time(&self, commit: &Commit) -> Timestamp {
        match self {
            Self::Catalog { repository, .. } => repository.change_time(commit),
            #[cfg(test)]
            Self::Single(..) => commit.committer().timestamp,
        }
    }

    pub async fn attribute(
        &self,
        roster: &garnet_agents::Roster,
        commit: &Commit,
    ) -> Result<garnet_agents::Attribution> {
        match self {
            Self::Catalog { repository, .. } => repository.attribute(roster, commit).await,
            #[cfg(test)]
            Self::Single(..) => Ok(roster.attribute_commit(commit)),
        }
        .map_err(|e| read_error(std::io::Error::other(e)))
    }

    pub async fn detached_commit(&self, id: &str) -> Result<Commit> {
        let store = match self {
            Self::Catalog {
                repository,
                settings,
                ..
            } => repository
                .import_store(settings)
                .map_err(|e| read_error(std::io::Error::other(e)))?,
            #[cfg(test)]
            Self::Single(loader, _) => loader.store().clone(),
        };
        read_commit(&store, id).await
    }

    pub async fn detached(&self, id: &str) -> Result<(Commit, Vec<(String, String)>)> {
        let commit = self.detached_commit(id).await?;
        let choices = match self {
            Self::Catalog { repository, .. } => {
                let repository = repository.clone();
                local_query(move || async move {
                    Ok(repository
                        .list()
                        .await
                        .map_err(|e| read_error(std::io::Error::other(e)))?
                        .into_iter()
                        .filter(|e| e.reachable)
                        .map(|e| (workspace_key(&e.id), e.name))
                        .collect())
                })
                .await?
            }
            #[cfg(test)]
            Self::Single(_, ws) => vec![(ws.to_string(), "Test".into())],
        };
        Ok((commit, choices))
    }
    pub async fn create_workspace(
        &self,
        name: String,
        from: Option<WorkspaceId>,
    ) -> Result<WorkspaceId> {
        match self {
            Self::Catalog {
                repository,
                settings,
            } => {
                let (repository, settings) = (repository.clone(), settings.clone());
                local_query(move || async move {
                    let created = match from {
                        Some(id) => repository.fork(name, id).await,
                        None => repository.create_workspace(&settings, name).await,
                    }
                    .map_err(|e| bad_request(e.to_string()))?;
                    Ok(created.id)
                })
                .await
            }
            #[cfg(test)]
            Self::Single(..) => Err(not_found().into()),
        }
    }

    pub async fn edit_checkout(
        &self,
        workspace: WorkspaceId,
        edit: CheckoutEdit,
    ) -> Result<Updated> {
        match self {
            Self::Catalog {
                repository,
                settings,
            } => {
                let (repository, settings) = (repository.clone(), settings.clone());
                local_query(move || async move {
                    repository
                        .edit_checkout(&settings, workspace, edit)
                        .await
                        .map_err(|e| bad_request(e.to_string()).into())
                })
                .await
            }
            #[cfg(test)]
            Self::Single(..) => Err(not_found().into()),
        }
    }
    pub async fn edit_file(
        &self,
        workspace: WorkspaceId,
        edit: garnet_helpers::FileEdit,
    ) -> Result<garnet_helpers::Saved> {
        match self {
            Self::Catalog {
                repository,
                settings,
            } => {
                let (repository, settings) = (repository.clone(), settings.clone());
                local_query(move || async move {
                    repository
                        .edit_file(&settings, workspace, edit)
                        .await
                        .map_err(|e| bad_request(e.to_string()).into())
                })
                .await
            }
            #[cfg(test)]
            Self::Single(loader, _) => {
                let loader = loader.clone();
                local_query(move || async move {
                    (edit.apply(&loader).await).map_err(|e| bad_request(e.to_string()).into())
                })
                .await
            }
        }
    }
    pub fn workspace_search(&self, key: &str) -> Result<RepositorySearch> {
        let workspace = self.workspace_id(key)?;
        match self {
            Self::Catalog { repository, .. } => Ok(RepositorySearch {
                host: repository.clone(),
                workspace,
            }),
            #[cfg(test)]
            Self::Single(..) => Err(not_found().into()),
        }
    }
    pub async fn select(&self, key: Option<String>) -> Result<Selection> {
        match self.browse(key).await? {
            BrowserSelection::Selected(scope) => Ok(scope),
            BrowserSelection::Empty(_) => Err(not_found().into()),
        }
    }
    pub async fn browse(&self, key: Option<String>) -> Result<BrowserSelection> {
        match self {
            #[cfg(test)]
            Self::Single(_, workspace)
                if key
                    .as_ref()
                    .is_some_and(|key| key != &workspace.to_string()) =>
            {
                Err(not_found().into())
            }
            #[cfg(test)]
            Self::Single(loader, workspace) => Ok(BrowserSelection::Selected(Selection {
                source: Repository {
                    loader: loader.clone(),
                    workspace: workspace.clone(),
                },
                key: workspace.to_string(),
                choices: vec![(workspace.to_string(), "Test".into())],
            })),
            Self::Catalog {
                repository,
                settings,
            } => {
                let repo = repository.clone();
                let settings = settings.clone();
                let selected = repository.current_workspace();
                local_query(move || async move {
                    let entries = repo
                        .list()
                        .await
                        .map_err(|e| read_error(std::io::Error::other(e)))?;
                    let choices = entries
                        .iter()
                        .filter(|e| e.reachable)
                        .map(|e| (workspace_key(&e.id), e.name.clone()))
                        .collect();
                    let named = (key.as_deref())
                        .map(|key| {
                            (repo.workspace_id(key)).ok_or_else(|| bad_request("invalid workspace"))
                        })
                        .transpose()?;
                    let Some(workspace) = named.or(selected) else {
                        return Ok(BrowserSelection::Empty(choices));
                    };
                    if !entries.iter().any(|e| e.reachable && e.id == workspace) {
                        return Err(not_found().into());
                    }
                    let key = workspace_key(&workspace);
                    let loader = repo
                        .loader(&settings, workspace.clone())
                        .map_err(|e| read_error(std::io::Error::other(e)))?;
                    Ok(BrowserSelection::Selected(Selection {
                        source: Repository { loader, workspace },
                        key,
                        choices,
                    }))
                })
                .await
            }
        }
    }
}
pub(crate) struct Repository {
    pub loader: RepoLoader,
    pub workspace: WorkspaceId,
}

impl Repository {
    pub fn parse_commit_id(&self, hex: &str) -> Option<CommitId> {
        CommitId::try_from_hex(hex)
            .filter(|id| id.as_bytes().len() == self.loader.store().commit_id_length())
    }

    pub fn parse_operation_id(&self, hex: &str) -> Option<OperationId> {
        let root = self.loader.op_store().root_operation_id();
        OperationId::try_from_hex(hex).filter(|id| id.as_bytes().len() == root.as_bytes().len())
    }

    pub async fn heads(&self) -> Result<Vec<OperationId>> {
        let mut heads = self
            .loader
            .op_heads_store()
            .get_op_heads()
            .await
            .map_err(read_error)?;
        heads.sort_unstable();
        heads.dedup();
        Ok(heads)
    }

    pub async fn load(&self, op: &str) -> Result<Arc<ReadonlyRepo>> {
        let store = self.loader.op_store();
        let id = self.parse_operation_id(op).ok_or_else(not_found)?;
        let data = store.read_operation(&id).await.map_err(|err| match err {
            OpStoreError::ObjectNotFound { .. } => not_found().into(),
            _ => read_error(err),
        })?;
        // Unlike load_at_head(), this never reconciles operation heads.
        let operation = Operation::new(store.clone(), id, data);
        let loader = self.loader.clone();
        local_query(move || async move { loader.load_at(&operation).await.map_err(read_error) })
            .await
    }

    pub async fn commit(&self, hex: &str) -> Result<Commit> {
        read_commit(self.loader.store(), hex).await
    }

    pub async fn create_bookmark(&self, input: &str, target: &str) -> Result<String> {
        let name = jj_lib::revset::parse_symbol(input)
            .map_err(|_| bad_request("Invalid bookmark name"))?;
        if name.is_empty() || name.chars().any(char::is_control) {
            return Err(bad_request("Invalid bookmark name").into());
        }
        let target = self.commit(target).await?.id().clone();
        let loader = self.loader.clone();
        local_query(move || async move {
            let heads = loader.op_heads_store();
            let ids = heads.get_op_heads().await.map_err(read_error)?;
            let [head] = ids.as_slice() else {
                return Err(bad_request(
                    "Resolve divergent workspace heads before creating a bookmark",
                )
                .into());
            };
            let op = loader.load_operation(head).await.map_err(read_error)?;
            let repo = loader.load_at(&op).await.map_err(read_error)?;
            let bookmark = jj_lib::ref_name::RefName::new(&name);
            if repo.view().get_local_bookmark(bookmark).is_present() {
                return Err(bad_request("Bookmark already exists").into());
            }
            let mut tx = repo.start_transaction();
            tx.repo_mut()
                .set_local_bookmark_target(bookmark, RefTarget::normal(target));
            let new = tx
                .write(format!("create bookmark {name}"))
                .await
                .map_err(read_error)?
                .leave_unpublished();
            heads
                .update_op_heads(new.operation().parent_ids(), new.op_id())
                .await
                .map_err(read_error)?;
            Ok(format!("local:{name}"))
        })
        .await
    }

    pub fn default_ref(&self) -> &'static str {
        "@"
    }

    pub async fn revisions(&self, repo: &ReadonlyRepo) -> Result<Vec<Revision>> {
        let mut revisions = Vec::new();
        if let Some(id) = working_copy_commit(repo.view().store_view()) {
            revisions.push(Revision::new("@", "Working copy", id, 0));
        }
        for (name, targets) in repo.view().bookmarks() {
            let name = name.as_str();
            let priority = if matches!(name, "main" | "master") {
                1
            } else {
                3
            };
            add_bookmark(
                &mut revisions,
                format!("local:{name}"),
                name.to_owned(),
                targets.local_target,
                priority,
            );
            for (remote, target) in targets.remote_refs {
                let remote = remote.as_str();
                let key: String = form_urlencoded::Serializer::new(String::from("remote:"))
                    .append_pair("name", name)
                    .append_pair("remote", remote)
                    .finish();
                add_bookmark(
                    &mut revisions,
                    key,
                    format!("{name}@{remote}"),
                    &target.target,
                    priority + 1,
                );
            }
        }
        // Unbookmarked histories are still browseable; expose each visible head.
        let known: BTreeSet<_> = revisions.iter().map(|rev| rev.id.clone()).collect();
        let mut heads: Vec<_> = repo
            .view()
            .heads()
            .iter()
            .filter(|id| !known.contains(*id))
            .collect();
        heads.sort_unstable();
        for id in heads {
            let label = if id == repo.store().root_commit_id() {
                "Beginning of history".to_owned()
            } else {
                format!("Head {}", short(&id.hex()))
            };
            revisions.push(Revision::new(&format!("head:{}", id.hex()), &label, id, 6));
        }
        // Local and remote bookmarks often share a target. Read each target once.
        let changes: std::collections::BTreeMap<_, _> = futures::stream::iter(known)
            .map(|id| async move {
                let commit = repo
                    .store()
                    .get_commit_async(&id)
                    .await
                    .map_err(read_error)?;
                Ok::<_, topcoat::Error>((id, commit.change_id().reverse_hex()))
            })
            .buffer_unordered(8)
            .try_collect()
            .await?;
        for rev in &mut revisions {
            if rev.key != "@" {
                rev.change = changes.get(&rev.id).cloned();
            }
        }
        revisions.sort_by_key(|rev| rev.priority);
        Ok(revisions)
    }
}

pub(crate) struct Revision {
    pub key: String,
    pub label: String,
    pub id: CommitId,
    pub change: Option<String>,
    priority: u8,
}

impl Revision {
    pub(crate) fn new(key: &str, label: &str, id: &CommitId, priority: u8) -> Self {
        Self {
            key: key.to_owned(),
            label: label.to_owned(),
            id: id.clone(),
            change: None,
            priority,
        }
    }
}

fn add_bookmark(
    revisions: &mut Vec<Revision>,
    key: String,
    label: String,
    target: &RefTarget,
    priority: u8,
) {
    if let Some(Some(id)) = target.as_resolved() {
        revisions.push(Revision::new(&key, &label, id, priority));
    } else if !target.is_resolved() {
        let ids: BTreeSet<_> = target.adds().flatten().collect();
        for id in ids {
            let hex = id.hex();
            revisions.push(Revision::new(
                &format!("conflict:{key}:{hex}"),
                &format!("{label} · conflict ({})", short(&hex)),
                id,
                7,
            ));
        }
    }
}

pub(crate) struct Entry {
    pub path: RepoPathBuf,
    pub name: String,
    pub kind: &'static str,
    pub directory: bool,
}

/// Read the same path origins used by CLI queries and mount timestamps.
pub(crate) async fn last_changes(
    sources: &Sources,
    commit: &Commit,
    path: &RepoPath,
    entries: &[Entry],
) -> Result<Vec<Commit>> {
    let changes = match sources {
        Sources::Catalog { repository, .. } => {
            let repository = repository.clone();
            let (commit, path) = (commit.clone(), path.to_owned());
            local_query(move || async move {
                (repository.last_changes(&commit, &path).await)
                    .map_err(|e| read_error(std::io::Error::other(e)))
            })
            .await?
        }
        #[cfg(test)]
        // A stock jj repository records no origins; they are found by walking.
        Sources::Single(..) => walked_changes_in(commit, path).await.map_err(read_error)?,
    };
    let commits = load_commits(commit.store(), changes.values().cloned())
        .await
        .map_err(read_error)?;
    entries
        .iter()
        .map(|entry| Some(commits[changes.get(&entry.name)?].clone()))
        .collect::<Option<_>>()
        .ok_or_else(|| read_error(std::io::Error::other("entry without a recorded origin")))
}

pub(crate) enum Content {
    Directory(Vec<Entry>),
    Text(String),
    Symlink(String),
    Submodule(String),
    Unavailable(&'static str),
}

pub(crate) async fn directory(commit: &Commit, path: &RepoPath) -> Result<Option<Vec<Entry>>> {
    let tree = commit.tree();
    let trees = tree.trees().await.map_err(read_error)?;
    if let Some(dir) = trees.sub_tree_recursive(path).await.map_err(read_error)? {
        let names: BTreeSet<_> = dir
            .iter()
            .flat_map(|tree| tree.entries_non_recursive().map(|entry| entry.name()))
            .collect();
        let mut entries = names
            .into_iter()
            .filter_map(|name| {
                let value = dir.value(name);
                let directory = value.is_tree();
                let kind = match value.as_resolved() {
                    Some(None) => return None,
                    Some(Some(TreeValue::Tree(_))) => "Directory",
                    Some(Some(TreeValue::File {
                        executable: true, ..
                    })) => "Executable",
                    Some(Some(TreeValue::File { .. })) => "File",
                    Some(Some(TreeValue::Symlink(_))) => "Symlink",
                    Some(Some(TreeValue::GitSubmodule(_))) => "Submodule",
                    None if directory => "Directory (conflict)",
                    None => "Conflict",
                };
                Some(Entry {
                    path: path.join(name),
                    name: name.as_internal_str().to_owned(),
                    kind,
                    directory,
                })
            })
            .collect::<Vec<_>>();
        entries.sort_by_key(|entry| !entry.directory);
        return Ok(Some(entries));
    }
    Ok(None)
}

pub(crate) async fn content(commit: &Commit, path: &RepoPath) -> Result<Content> {
    if let Some(entries) = directory(commit, path).await? {
        return Ok(Content::Directory(entries));
    }
    let tree = commit.tree();
    let value = tree.path_value(path).await.map_err(read_error)?;
    match value.as_resolved() {
        Some(Some(TreeValue::File { .. })) => Ok(
            match preview(commit.store(), path, &value, 256 * 1024).await? {
                Ok(text) => Content::Text(text),
                Err(message) => Content::Unavailable(message),
            },
        ),
        Some(Some(TreeValue::Symlink(id))) => Ok(Content::Symlink(
            commit
                .store()
                .read_symlink(path, id)
                .await
                .map_err(read_error)?,
        )),
        Some(Some(TreeValue::GitSubmodule(id))) => Ok(Content::Submodule(id.hex())),
        Some(None | Some(TreeValue::Tree(_))) => Err(not_found().into()),
        None => Ok(Content::Unavailable(
            "This path is conflicted in the selected revision.",
        )),
    }
}

const TOO_LARGE: &str = "File exceeds the preview size limit.";

async fn preview(
    store: &Arc<Store>,
    path: &RepoPath,
    value: &MergedTreeValue,
    limit: u64,
) -> Result<std::result::Result<String, &'static str>> {
    match value.as_resolved() {
        Some(Some(TreeValue::File { id, .. })) => {
            let mut contents = Vec::new();
            let reader = store.read_file(path, id).await.map_err(read_error)?;
            reader
                .take(limit + 1)
                .read_to_end(&mut contents)
                .await
                .map_err(read_error)?;
            if contents.len() as u64 > limit {
                Ok(Err(TOO_LARGE))
            } else if contents.contains(&0) {
                Ok(Err("Binary file; no text preview available."))
            } else {
                Ok(String::from_utf8(contents)
                    .map_err(|_| "Binary or non-UTF-8 file; no text preview available."))
            }
        }
        Some(Some(TreeValue::Symlink(id))) => Ok(Ok(store
            .read_symlink(path, id)
            .await
            .map_err(read_error)?)),
        Some(Some(TreeValue::GitSubmodule(id))) => {
            Ok(Ok(format!("Submodule commit {}\n", id.hex())))
        }
        Some(None) => Ok(Ok(String::new())),
        Some(Some(TreeValue::Tree(_))) => Ok(Err("Directory; no text preview available.")),
        None => Ok(Err("Conflicted path; no text preview available.")),
    }
}

pub(crate) async fn change_versions(
    repo: Arc<ReadonlyRepo>,
    hex: &str,
) -> Result<Vec<(Commit, bool)>> {
    let change = jj_lib::backend::ChangeId::try_from_reverse_hex(hex)
        .filter(|id| id.as_bytes().len() == repo.store().change_id_length())
        .ok_or_else(not_found)?;
    local_query(move || async move {
        let targets = repo
            .resolve_change_id(&change)
            .await
            .map_err(read_error)?
            .ok_or_else(not_found)?;
        let visible: BTreeSet<_> = targets.visible_with_offsets().map(|(_, id)| id).collect();
        let starts = targets
            .targets
            .iter()
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>();
        let mut entries = garnet_core::evolution(&repo, &starts);
        let mut seen = BTreeSet::new();
        let mut versions = Vec::new();
        while let Some(entry) = entries
            .try_next()
            .await
            .map_err(|e| read_error(std::io::Error::other(e)))?
        {
            let commit = entry.commit;
            if commit.change_id() == &change && seen.insert(commit.id().clone()) {
                let current = visible.contains(commit.id());
                versions.push((commit, current));
            }
        }
        versions.sort_by_key(|(_, current)| !current);
        Ok(versions)
    })
    .await
}

pub(crate) const HISTORY_LENGTH: usize = 50;

/// Read pinned ancestry directly from objects: a workspace index need not contain this commit.
pub(crate) async fn object_history(start: &Commit, offset: usize) -> Result<Vec<Commit>> {
    let mut pending = std::collections::BTreeMap::new();
    let mut seen = BTreeSet::from([start.id().clone()]);
    let key = |c: &Commit| (c.committer().timestamp.timestamp.0, c.id().clone());
    pending.insert(key(start), start.clone());
    let mut result = Vec::new();
    let mut skipped = 0;
    while let Some((_, commit)) = pending.pop_last() {
        for parent in commit.parents().await.map_err(read_error)? {
            if seen.insert(parent.id().clone()) {
                pending.insert(key(&parent), parent);
            }
        }
        if skipped < offset {
            skipped += 1;
        } else {
            result.push(commit);
        }
        if result.len() > HISTORY_LENGTH {
            break;
        }
    }
    Ok(result)
}

pub(crate) async fn history(
    repo: &Arc<ReadonlyRepo>,
    from: &CommitId,
    include_working_copy: bool,
    offset: usize,
) -> Result<Vec<Commit>> {
    let repo_for_query = repo.clone();
    let from = from.clone();
    let ids = local_query(move || async move {
        if !repo_for_query
            .index()
            .has_id(&from)
            .await
            .map_err(read_error)?
        {
            return Err(not_found().into());
        }
        let start = ResolvedRevsetExpression::commit(from);
        let roots = if include_working_copy {
            start
        } else {
            start.parents()
        };
        let revset = roots
            .ancestors()
            .evaluate(repo_for_query.as_ref())
            .map_err(read_error)?;
        revset
            .stream()
            .skip(offset)
            .take(HISTORY_LENGTH + 1)
            .try_collect::<Vec<_>>()
            .await
            .map_err(read_error)
    })
    .await?;
    let mut commits = Vec::with_capacity(ids.len());
    for id in ids {
        commits.push(
            repo.store()
                .get_commit_async(&id)
                .await
                .map_err(read_error)?,
        );
    }
    Ok(commits)
}

pub(crate) struct Change {
    pub path: RepoPathBuf,
    pub status: &'static str,
    /// `None` once the page's diff budget is spent; the file can be requested by path.
    pub patch: Option<std::result::Result<Patch, &'static str>>,
}

pub(crate) enum PatchRow {
    Hunk(String),
    Addition(usize),
    Deletion(usize),
    Context(usize),
    MissingNewline,
}

pub(crate) struct Patch {
    pub before: String,
    pub after: String,
    pub rows: Vec<PatchRow>,
}

pub(crate) struct Changes {
    /// At most `FILE_LIMIT` paths, plus the selected one if it lies beyond.
    pub files: Vec<Change>,
    pub truncated: bool,
    /// Totals for the whole comparison, not just the listed or selected files.
    pub total: usize,
    pub added: usize,
    pub removed: usize,
    /// Line totals omit files that were too large or arrived after the time budget.
    pub partial: bool,
}

pub(crate) async fn changes(
    commit: &Commit,
    parent: Option<&Commit>,
    selected: Option<&RepoPath>,
) -> Result<Changes> {
    const FILE_LIMIT: usize = 1000;
    // One page renders every listed diff, so bound its size and the time to build it.
    const ROW_LIMIT: usize = 20_000;
    let mut files = Vec::new();
    let mut truncated = false;
    let (mut total, mut added, mut removed, mut partial) = (0, 0, 0, false);
    let (mut rows, mut found) = (0, false);
    let start = Instant::now();
    let stats_budget = start + Duration::from_millis(500);
    let patch_budget = start + Duration::from_millis(1500);
    if let Some(parent) = parent {
        let mut diff = parent.tree().diff(&commit.tree(), &EverythingMatcher);
        while let Some(entry) = diff.next().await {
            let values = entry.values.map_err(read_error)?;
            let is_selected = selected.is_some_and(|path| path == entry.path.as_ref());
            found |= is_selected;
            total += 1;
            if Instant::now() > stats_budget {
                partial = true;
            } else {
                match line_changes(commit.store(), &entry.path, &values.before, &values.after)
                    .await?
                {
                    Some((plus, minus)) => {
                        added += plus;
                        removed += minus;
                    }
                    None => partial = true,
                }
            }
            // Keep counting past the limit, and keep the requested file reachable.
            if files.len() >= FILE_LIMIT && !is_selected {
                truncated = true;
                continue;
            }
            let patch = if is_selected || (rows < ROW_LIMIT && Instant::now() < patch_budget) {
                let patch =
                    unified_diff(commit.store(), &entry.path, &values.before, &values.after)
                        .await?;
                rows += patch.as_ref().map_or(0, |patch| patch.rows.len());
                Some(patch)
            } else {
                None
            };
            let status = if !values.before.is_resolved() || !values.after.is_resolved() {
                "Conflict"
            } else if values.before.is_absent() {
                "Added"
            } else if values.after.is_absent() {
                "Deleted"
            } else {
                "Modified"
            };
            files.push(Change {
                path: entry.path,
                status,
                patch,
            });
        }
    }
    if selected.is_some() && !found {
        return Err(not_found().into());
    }
    Ok(Changes {
        files,
        truncated,
        total,
        added,
        removed,
        partial,
    })
}

const STATS_LIMIT: u64 = 1024 * 1024;

/// Added and removed lines for one path; `None` if a side exceeds the size limit.
/// Binary, conflicted, and metadata-only changes contribute no lines.
async fn line_changes(
    store: &Arc<Store>,
    path: &RepoPath,
    before: &MergedTreeValue,
    after: &MergedTreeValue,
) -> Result<Option<(usize, usize)>> {
    let mut sides = Vec::new();
    for value in [before, after] {
        match preview(store, path, value, STATS_LIMIT).await? {
            Ok(text) => sides.push(text),
            Err(TOO_LARGE) => return Ok(None),
            Err(_) => return Ok(Some((0, 0))),
        }
    }
    let (before, after) = (&sides[0], &sides[1]);
    if before.is_empty() || after.is_empty() {
        return Ok(Some((after.lines().count(), before.lines().count())));
    }
    let diff = TextDiff::configure()
        .deadline(Instant::now() + Duration::from_millis(50))
        .diff_lines(before.as_str(), after.as_str());
    let (mut added, mut removed) = (0, 0);
    for change in diff.iter_all_changes() {
        match change.tag() {
            similar::ChangeTag::Insert => added += 1,
            similar::ChangeTag::Delete => removed += 1,
            similar::ChangeTag::Equal => {}
        }
    }
    Ok(Some((added, removed)))
}

async fn unified_diff(
    store: &Arc<Store>,
    path: &RepoPath,
    before: &MergedTreeValue,
    after: &MergedTreeValue,
) -> Result<std::result::Result<Patch, &'static str>> {
    let before = preview(store, path, before, 64 * 1024).await?;
    let after = preview(store, path, after, 64 * 1024).await?;
    match (before, after) {
        (Ok(before), Ok(after)) if before == after => {
            Ok(Err("File metadata changed; no text changes."))
        }
        (Ok(before), Ok(after)) => {
            let diff = TextDiff::configure()
                .deadline(Instant::now() + Duration::from_millis(75))
                .diff_lines(&before, &after);
            let mut rows = Vec::new();
            for hunk in diff.unified_diff().iter_hunks() {
                rows.push(PatchRow::Hunk(hunk.header().to_string()));
                for change in hunk.iter_changes() {
                    use similar::ChangeTag::*;
                    rows.push(match change.tag() {
                        Equal => PatchRow::Context(change.new_index().unwrap()),
                        Insert => PatchRow::Addition(change.new_index().unwrap()),
                        Delete => PatchRow::Deletion(change.old_index().unwrap()),
                    });
                    if change.missing_newline() {
                        rows.push(PatchRow::MissingNewline);
                    }
                    if rows.len() > 4000 {
                        return Ok(Err("Patch exceeds the preview size limit."));
                    }
                }
            }
            Ok(Ok(Patch {
                before,
                after,
                rows,
            }))
        }
        (Err(message), _) | (_, Err(message)) => Ok(Err(message)),
    }
}

pub(crate) fn parse_path(path: String) -> Result<RepoPathBuf> {
    if path.contains('\0') || path.split('/').any(|part| matches!(part, "." | "..")) {
        return Err(bad_request("Invalid repository path").into());
    }
    RepoPathBuf::from_internal_string(path)
        .map_err(|_| bad_request("Invalid repository path").into())
}

pub(crate) fn short(hex: &str) -> &str {
    hex.get(..12).unwrap_or(hex)
}

pub(crate) fn date(timestamp: Timestamp, format: &str) -> String {
    // Guard the offset before jj-lib converts the stored number of minutes.
    if !(-1439..=1439).contains(&timestamp.tz_offset) {
        return "Unknown date".to_owned();
    }
    timestamp
        .to_zoned()
        .map(|t| t.strftime(format).to_string())
        .unwrap_or_else(|_| "Unknown date".to_owned())
}

pub(crate) fn read_error(error: impl std::error::Error + Send + Sync + 'static) -> topcoat::Error {
    tracing::debug!(%error, "repository read failed");
    internal_server_error(std::io::Error::other("Could not read the repository")).into()
}

// jj's index load and revset stream are !Send. Construct and drive each on the
// same worker thread while Topcoat's request task awaits the result.
pub(crate) async fn local_query<T: Send + 'static, F: Future<Output = Result<T>>>(
    query: impl FnOnce() -> F + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(move || tokio::runtime::Handle::current().block_on(query()))
        .await
        .map_err(read_error)?
}

/// Load each distinct commit once.
async fn load_commits(
    store: &Arc<Store>,
    ids: impl IntoIterator<Item = CommitId>,
) -> BackendResult<std::collections::HashMap<CommitId, Commit>> {
    let unique: BTreeSet<_> = ids.into_iter().collect();
    futures::stream::iter(unique)
        .map(|id| async move {
            let commit = store.get_commit_async(&id).await?;
            Ok::<_, BackendError>((id, commit))
        })
        .buffer_unordered(store.concurrency().max(1))
        .try_collect()
        .await
}

/// Where each child of `dir` last changed, found by following parents: a
/// stock jj repository has no index that records it.
#[cfg(test)]
async fn walked_changes_in(at: &Commit, dir: &RepoPath) -> BackendResult<Origins> {
    use jj_lib::repo_path::RepoPathComponent;
    let children = |commit: &Commit| {
        let tree = commit.tree();
        async move { tree.trees().await?.sub_tree_recursive(dir).await }
    };
    let Some(sides) = children(at).await? else {
        return Ok(Origins::new());
    };
    let names: BTreeSet<_> = (sides.iter())
        .flat_map(|side| side.entries_non_recursive())
        .map(|entry| entry.name().to_owned())
        .collect();
    let entries: Vec<_> = (names.into_iter())
        .map(|name| {
            let value = sides.value(&name).map(|side| side.cloned());
            (name.as_internal_str().to_owned(), value)
        })
        .collect();
    let mut changes = vec![at.clone(); entries.len()];
    let mut pending = vec![(at.clone(), (0..entries.len()).collect::<Vec<_>>())];
    while let Some((current, mut remaining)) = pending.pop() {
        if remaining.is_empty() {
            continue;
        }
        for parent in current.parents().await? {
            let Some(dir) = children(&parent).await? else {
                continue;
            };
            let (same, other): (Vec<_>, Vec<_>) = remaining.into_iter().partition(|&i| {
                let (name, value) = &entries[i];
                dir.value(RepoPathComponent::new(name).expect("directory child"))
                    .iter()
                    .copied()
                    .eq(value.iter().map(Option::as_ref))
            });
            if !same.is_empty() {
                pending.push((parent, same));
            }
            remaining = other;
            if remaining.is_empty() {
                break;
            }
        }
        for i in remaining {
            changes[i] = current.clone();
        }
    }
    Ok((entries.into_iter().zip(changes))
        .map(|((name, _), commit)| (name, commit.id().clone()))
        .collect())
}
