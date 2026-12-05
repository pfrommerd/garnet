//! Read-only repository queries using only jj's storage and graph APIs.

use std::collections::BTreeSet;
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::{AsyncReadExt as _, StreamExt as _, TryStreamExt as _};
use garnet_repo::WorkspaceId;
use jj_lib::backend::{
    BackendError, CommitId, MergedTreeValue, MergedTreeValueExt as _, Timestamp, TreeValue,
};
use jj_lib::commit::Commit;
use jj_lib::matchers::EverythingMatcher;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::{OpStoreError, OperationId, RefTarget};
use jj_lib::operation::Operation;

pub(crate) fn workspace_id(key: &str) -> Result<WorkspaceId> {
    key.parse()
        .map_err(|_| bad_request("invalid workspace").into())
}
fn workspace_key(id: WorkspaceId) -> String {
    id.to_string()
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

pub(crate) enum Sources {
    Catalog {
        repository: Arc<dyn garnet_repo::session::CommandRepository>,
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
    let id = CommitId::try_from_hex(hex).filter(|id| id.as_bytes().len() == store.commit_id_length()).ok_or_else(not_found)?;
    store.get_commit_async(&id).await.map_err(|err| match err {
        BackendError::ObjectNotFound { .. } => not_found().into(),
        _ => read_error(err),
    })
}

impl Sources {
    pub fn attribution_records(&self) -> Option<Arc<dyn garnet_repo::records::NativeObjects>> {
        match self {
            Self::Catalog { repository, .. } => Some(repository.aliases()),
            #[cfg(test)] Self::Single(..) => None,
        }
    }

    pub async fn detached_commit(&self, id: &str) -> Result<Commit> {
        let store = match self {
            Self::Catalog { repository, settings } => repository.import_store(settings)
                .map_err(|e| read_error(std::io::Error::other(e)))?,
            #[cfg(test)] Self::Single(loader, _) => loader.store().clone(),
        };
        read_commit(&store, id).await
    }

    pub async fn detached(&self, id: &str) -> Result<(Commit, Vec<(String, String)>)> {
        let commit = self.detached_commit(id).await?;
        let choices = match self {
            Self::Catalog { repository, .. } => {
                let repository = repository.clone();
                local_query(move || async move {
                    Ok(repository.list().await.map_err(|e| read_error(std::io::Error::other(e)))?
                        .into_iter().filter(|e| e.reachable).map(|e| (workspace_key(e.id), e.name)).collect())
                }).await?
            }
            #[cfg(test)] Self::Single(_, ws) => vec![(ws.to_string(), "Test".into())],
        };
        Ok((commit, choices))
    }
    pub async fn create_workspace(
        &self,
        name: String,
        from: Option<WorkspaceId>,
    ) -> Result<WorkspaceId> {
        match self {
            Self::Catalog { repository, .. } => {
                let repository = repository.clone();
                local_query(move || async move {
                    let created = match from {
                        Some(id) => repository.fork(name, id).await,
                        None => repository.create_workspace(name).await,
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

    pub async fn edit_checkout(&self, workspace: WorkspaceId, edit: garnet_repo::checkout_edit::Edit) -> Result<garnet_repo::checkout_edit::Updated> {
        match self {
            Self::Catalog { repository, .. } => {
                let repository = repository.clone();
                local_query(move || async move { repository.edit_checkout(workspace, edit).await.map_err(|e| bad_request(e.to_string()).into()) }).await
            }
            #[cfg(test)] Self::Single(..) => Err(not_found().into()),
        }
    }
    pub async fn edit_file(
        &self,
        workspace: garnet_repo::WorkspaceId,
        edit: garnet_repo::file_edit::FileEdit,
    ) -> Result<garnet_repo::file_edit::Saved> {
        match self {
            Self::Catalog { repository, .. } => {
                let repository = repository.clone();
                local_query(move || async move {
                    repository
                        .edit_file(workspace, edit)
                        .await
                        .map_err(|e| bad_request(e.to_string()).into())
                })
                .await
            }
            #[cfg(test)]
            Self::Single(loader, _) => {
                let loader = loader.clone();
                local_query(move || async move { garnet_repo::file_edit::save(&loader, workspace, edit, None).await.map_err(|e| bad_request(e.to_string()).into()) }).await
            }
        }
    }
    pub async fn workspace(&self, key: &str) -> Result<Arc<dyn garnet_repo::Workspace>> {
        let scope = workspace_id(key)?.into();
        match self {
            Self::Catalog { repository, .. } => {
                let repository = repository.clone();
                local_query(move || async move {
                    repository
                        .workspace(scope)
                        .await
                        .map_err(|e| read_error(std::io::Error::other(e)))
                })
                .await
            }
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
            Self::Single(_, workspace) if key.as_ref().is_some_and(|key| key != &workspace.to_string()) => Err(not_found().into()),
            #[cfg(test)] Self::Single(loader, workspace) => Ok(BrowserSelection::Selected(Selection {
                source: Repository {
                    loader: loader.clone(),
                    workspace: *workspace,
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
                let selected = repo.current_workspace();
                local_query(move || async move {
                    let entries = repo
                        .list()
                        .await
                        .map_err(|e| read_error(std::io::Error::other(e)))?;
                    let choices = entries
                        .iter()
                        .filter(|e| e.reachable)
                        .map(|e| (workspace_key(e.id), e.name.clone()))
                        .collect();
                    let Some(workspace) =
                        key.as_deref().map(workspace_id).transpose()?.or(selected)
                    else {
                        return Ok(BrowserSelection::Empty(choices));
                    };
                    if !entries.iter().any(|e| e.reachable && e.id == workspace) {
                        return Err(not_found().into());
                    }
                    let key = workspace_key(workspace);
                    let loader = repo
                        .loader(&settings, workspace.into())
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
        let id = OperationId::try_from_hex(op)
            .filter(|id| id.as_bytes().len() == store.root_operation_id().as_bytes().len())
            .ok_or_else(not_found)?;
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
            let _lock = heads.lock().await.map_err(read_error)?;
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
        if let Some(id) = self.workspace.working_copy_commit(repo.view().store_view()) {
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
                let commit = repo.store().get_commit_async(&id).await.map_err(read_error)?;
                Ok::<_, topcoat::Error>((id, commit.change_id().reverse_hex()))
            }).buffer_unordered(8).try_collect().await?;
        for rev in &mut revisions {
            if rev.key != "@" { rev.change = changes.get(&rev.id).cloned(); }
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
    value: MergedTreeValue,
}

/// Read the same path origins used by CLI queries and mount timestamps.
pub(crate) async fn last_changes(
    sources: &Sources,
    commit: &Commit,
    path: &RepoPath,
    entries: &[Entry],
) -> Result<Vec<Commit>> {
    let rows: Vec<_> = entries.iter().map(|e| (e.name.as_str(), &e.value)).collect();
    let objects = match sources {
        Sources::Catalog { repository, .. } => Some(repository.aliases()),
        #[cfg(test)]
        Sources::Single(..) => None,
    };
    garnet_repo::history::last_changes(
        objects.as_deref().map(|o| o as &dyn garnet_repo::records::NativeObjects),
        commit, path, &rows, garnet_repo::history::Origin::Path,
    ).await.map_err(read_error)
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
                    value: value.map(|term| term.cloned()),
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
        let mut entries = jj_lib::evolution::walk_predecessors(&repo, &starts).boxed_local();
        let mut seen = BTreeSet::new();
        let mut versions = Vec::new();
        while let Some(entry) = entries.try_next().await.map_err(read_error)? {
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
            if seen.insert(parent.id().clone()) { pending.insert(key(&parent), parent); }
        }
        if skipped < offset { skipped += 1; } else { result.push(commit); }
        if result.len() > HISTORY_LENGTH { break; }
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
        let roots = if include_working_copy { start } else { start.parents() };
        let revset = roots.ancestors()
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
                match line_changes(commit.store(), &entry.path, &values.before, &values.after).await? {
                    Some((plus, minus)) => { added += plus; removed += minus; }
                    None => partial = true,
                }
            }
            // Keep counting past the limit, and keep the requested file reachable.
            if files.len() >= FILE_LIMIT && !is_selected {
                truncated = true;
                continue;
            }
            let patch = if is_selected || (rows < ROW_LIMIT && Instant::now() < patch_budget) {
                let patch = unified_diff(commit.store(), &entry.path, &values.before, &values.after).await?;
                rows += patch.as_ref().map_or(0, |patch| patch.rows.len());
                Some(patch)
            } else { None };
            let status = if !values.before.is_resolved() || !values.after.is_resolved() {
                "Conflict"
            } else if values.before.is_absent() {
                "Added"
            } else if values.after.is_absent() {
                "Deleted"
            } else {
                "Modified"
            };
            files.push(Change { path: entry.path, status, patch });
        }
    }
    if selected.is_some() && !found {
        return Err(not_found().into());
    }
    Ok(Changes { files, truncated, total, added, removed, partial })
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
