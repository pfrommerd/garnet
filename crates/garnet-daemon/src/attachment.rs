//! A stable mount owns one replaceable repository/heads binding.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock, Weak};

use futures::StreamExt as _;
use garnet_api::wire::{ApiError, ApiResult, DaemonInfo, Id};
use garnet_core::{
    CompositeRepository, CreateMode, HeadSubscription, HeadsHandle, Jj, RepositoryExt as _,
    RoutedWorkspaces, WorkspaceCreator as _, WorkspaceFilter, WorkspaceId, WorkspaceInfo,
    WorkspaceManager as _, WorkspaceManagerExt as _,
};
use garnet_store::repository::ObjectStoreRepository;
use garnet_store::workspaces::{ObjectWorkspaceProvider, SecondaryWorkspaceStores};
use garnet_store::{S3Aliases, S3Backend, S3OpStore};
use jj_lib::backend::CommitId;
use jj_lib::commit::Commit;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::{OpStore, OperationId};
use jj_lib::operation::Operation;
use jj_lib::ref_name::WorkspaceName;
use jj_lib::repo::{Repo as _, RepoLoader};
use jj_lib::settings::UserSettings;
use sha2::Digest as _;
use tokio::sync::{Mutex, Notify, watch};

use crate::server::Shared;
use crate::working_copy::WorkingCopy;

pub(crate) type Filesystem = garnet_fuse::Filesystem<RoutedRepository>;
type Catalog = RoutedWorkspaces<ObjectWorkspaceProvider, ObjectWorkspaceProvider>;
pub(crate) type RoutedRepository = CompositeRepository<
    S3Backend,
    S3OpStore,
    Catalog,
    S3Aliases,
    garnet_store::index::LocalGraphIndexStore,
    garnet_store::data_index::LocalDataIndexStore<Catalog>,
>;

/// One store as a mount sees it: its objects and operations, and both the
/// store's catalog and the mount's local one.
pub(crate) struct Workspaces {
    pub repository: Arc<ObjectStoreRepository>,
    pub(crate) repo: Arc<RoutedRepository>,
}
impl std::ops::Deref for Workspaces {
    type Target = RoutedRepository;
    fn deref(&self) -> &Self::Target {
        &self.repo
    }
}
impl Workspaces {
    pub fn loader<
        H: garnet_core::HeadLog<OperationId: garnet_core::JjId<jj_lib::op_store::OperationId>>,
    >(
        &self,
        settings: &UserSettings,
        heads: Arc<H>,
        checkout: Option<(&WorkspaceName, &Path)>,
    ) -> garnet_core::Result<RepoLoader> {
        self.repo.loader(settings, heads, checkout)
    }
    /// A loader that reads the repository but cannot publish operations.
    pub fn root_loader(&self, settings: &UserSettings) -> garnet_core::Result<RepoLoader> {
        let root = garnet_core::RootHeads(S3OpStore::root_operation_id_value());
        self.loader(settings, Arc::new(root), None)
    }
}
pub(crate) fn open_routed(
    url: &str,
    state: &Path,
    secondary: &SecondaryWorkspaceStores,
) -> garnet_core::Result<Arc<Workspaces>> {
    let repository = Arc::new(ObjectStoreRepository::from_url(url, state)?);
    let catalog = RoutedWorkspaces::new(
        repository.repo.workspaces.clone(),
        secondary.for_repository(url, state)?,
    );
    let repo = &repository.repo;
    let data_index = Arc::new(repo.data_index.with_catalog(catalog.clone()));
    Ok(Arc::new(Workspaces {
        repo: Arc::new(CompositeRepository::new(
            repo.backend.clone(),
            repo.operations.clone(),
            catalog,
            repo.aliases.clone(),
            repo.graph_index.clone(),
            data_index,
        )),
        repository: repository.clone(),
    }))
}

const INTERNAL: u64 = u64::MAX;
const FOLLOW: u64 = u64::MAX - 1;

pub(crate) struct Prepared {
    pub workspaces: Arc<Workspaces>,
    pub info: DaemonInfo,
    pub loader: RepoLoader,
    /// Answers last-change queries for file times.
    pub heads: HeadsHandle,
    pub commit: Commit,
    pub operation: OperationId,
    pub subscription: Option<HeadSubscription>,
}

pub(crate) async fn prepare(
    settings: &UserSettings,
    mount: &Path,
    workspaces: Arc<Workspaces>,
    info: Option<WorkspaceInfo>,
    require_single_head: bool,
    revision: Option<String>,
) -> garnet_core::Result<Prepared> {
    let repository = &workspaces.repository;
    let state = repository.state_dir().canonicalize()?;
    let checkout = Some((WorkspaceName::DEFAULT, mount));
    let (heads, loader): (HeadsHandle, RepoLoader) = match &info {
        Some(info) => {
            let heads = workspaces.open_workspace(info.id).await?;
            let loader = workspaces.loader(settings, heads.clone(), checkout)?;
            (Arc::new(Jj(heads)), loader)
        }
        None => {
            let heads = Arc::new(garnet_core::RootHeads(S3OpStore::root_operation_id_value()));
            let loader = workspaces.loader(settings, heads.clone(), checkout)?;
            (Arc::new(Jj(heads)), loader)
        }
    };
    let subscription = if info.is_some() && revision.is_none() {
        heads.subscribe().await?
    } else {
        None
    };
    if info.is_some() && revision.is_none() && subscription.is_none() {
        tracing::warn!(
            workspace = %info.as_ref().map(|i| i.id.to_string()).unwrap_or_default(),
            "head notifications unavailable; this mount will not follow changes from other mounts"
        );
    }
    let loader_for_task = loader.clone();
    let workspace_name = info.as_ref().map(|i| i.name.clone()).unwrap_or_default();
    let unattached = info.is_none();
    let detached = unattached || revision.is_some();
    let (commit, operation) = tokio::task::spawn_blocking(move || {
        tokio::runtime::Handle::current().block_on(async move {
            if unattached {
                return Ok((
                    loader_for_task.store().root_commit(),
                    loader_for_task.op_store().root_operation_id().clone(),
                ));
            }
            let mut repo = if detached || require_single_head {
                let ids = loader_for_task.op_heads_store().get_op_heads().await?;
                let op_store = loader_for_task.op_store();
                let id = select_head(op_store.as_ref(), &ids)
                    .await?
                    .ok_or("Cannot switch while the workspace has divergent operation heads")?;
                let op = Operation::new(
                    op_store.clone(),
                    id.clone(),
                    op_store.read_operation(id).await?,
                );
                loader_for_task.load_at(&op).await?
            } else {
                loader_for_task
                    .load_at_head(Some(WorkspaceName::DEFAULT))
                    .await?
            };
            let commit = if let Some(revision) = revision {
                let store = repo.store();
                let id = CommitId::try_from_hex(&revision)
                    .filter(|id| id.as_bytes().len() == store.commit_id_length())
                    .ok_or("Expected a full commit ID")?;
                if !repo.index().has_id(&id).await? {
                    return Err("Commit is not in the requested workspace's history".into());
                }
                store.get_commit_async(&id).await?
            } else {
                if repo
                    .view()
                    .get_wc_commit_id(WorkspaceName::DEFAULT)
                    .is_none()
                {
                    // Older workspaces can lack a working-copy commit.
                    let mut tx = repo.start_transaction();
                    tx.set_workspace_name(WorkspaceName::DEFAULT);
                    tx.repo_mut()
                        .check_out(
                            WorkspaceName::DEFAULT.to_owned(),
                            &repo.store().root_commit(),
                        )
                        .await?;
                    repo = tx
                        .commit(format!("create workspace {workspace_name}"))
                        .await?;
                }
                repo.store()
                    .get_commit_async(
                        repo.view()
                            .get_wc_commit_id(WorkspaceName::DEFAULT)
                            .expect("workspace initialized"),
                    )
                    .await?
            };
            let tree = commit.tree();
            // Fail preparation without touching the active mount if the
            // destination checkout cannot even open its root tree.
            tree.trees().await?;
            Ok::<_, garnet_core::Error>((commit, repo.op_id().clone()))
        })
    })
    .await??;
    let backend = loader.store().backend();
    let info = DaemonInfo {
        store_url: repository.live_url().to_owned(),
        protocol_version: garnet_api::PROTOCOL_VERSION,
        daemon_version: env!("CARGO_PKG_VERSION").to_owned(),
        workspace_id: info.as_ref().map(|i| i.id),
        workspace_name: info.map(|i| i.name).unwrap_or_default(),
        cache_key: sha2::Sha256::digest(state.as_os_str().as_encoded_bytes()).into(),
        detached,
        root_commit_id: Id::of(backend.root_commit_id()),
        root_change_id: Id::of(backend.root_change_id()),
        empty_tree_id: Id::of(backend.empty_tree_id()),
        root_operation_id: Id::of(loader.op_store().root_operation_id()),
        concurrency: backend.concurrency(),
    };
    Ok(Prepared {
        workspaces,
        info,
        loader,
        heads,
        commit,
        operation,
        subscription,
    })
}

pub(crate) struct MountState {
    pub active: RwLock<Arc<Shared>>,
    serial: Mutex<()>,
    /// The daemon's own snapshots take turns.
    snapshots: Mutex<()>,
    /// Whether something written through the mount may not be in a commit.
    unrecorded: AtomicBool,
    changed: Notify,
    settings: UserSettings,
    root: PathBuf,
    mount: PathBuf,
    workspaces: Arc<Workspaces>,
    secondary: SecondaryWorkspaceStores,
}

impl MountState {
    pub fn new(
        shared: Arc<Shared>,
        settings: UserSettings,
        root: PathBuf,
        mount: PathBuf,
        workspaces: Arc<Workspaces>,
        secondary: SecondaryWorkspaceStores,
    ) -> Arc<Self> {
        Arc::new(Self {
            workspaces,
            secondary,
            active: RwLock::new(shared),
            serial: Mutex::new(()),
            snapshots: Mutex::new(()),
            unrecorded: AtomicBool::new(false),
            changed: Notify::new(),
            settings,
            root,
            mount,
        })
    }

    pub fn current(&self, attachment: &Arc<Shared>) -> bool {
        Arc::ptr_eq(attachment, &self.active.read().unwrap())
    }

    /// Records what was written through the mount as a signed amendment of
    /// the working-copy commit. Does nothing when nothing was written.
    pub async fn snapshot(self: &Arc<Self>) -> garnet_core::Result<()> {
        self.record(true).await
    }

    /// Snapshots as [`Self::snapshot`] does. A command that has snapshotted
    /// expects the working copy to stay as it is until its own checkout, so
    /// with `wait_for_commands` this waits until none is under way.
    async fn record(self: &Arc<Self>, wait_for_commands: bool) -> garnet_core::Result<()> {
        // A task of its own, so that a caller that goes away (a cancelled
        // request, say) does not abandon a snapshot half way.
        let mount = self.clone();
        tokio::spawn(async move { mount.record_now(wait_for_commands).await }).await?
    }

    async fn record_now(&self, wait_for_commands: bool) -> garnet_core::Result<()> {
        let shared = self.active.read().unwrap().clone();
        if shared.info.detached {
            return Ok(());
        }
        if shared.filesystem.is_dirty() {
            self.unrecorded.store(true, Ordering::Release);
        }
        if !self.unrecorded.load(Ordering::Acquire) {
            return Ok(());
        }
        {
            let copy = &shared.working_copy;
            let _lock = if wait_for_commands {
                copy.guard_when_idle(crate::snapshot::SESSION).await
            } else {
                copy.guard(crate::snapshot::SWITCH_SESSION).await
            };
            let _turn = self.snapshots.lock().await;
            let _requests = shared.access.read().await;
            if !self.current(&shared) {
                return Ok(());
            }
            crate::snapshot::commit(shared.clone()).await?;
        }
        self.unrecorded.store(false, Ordering::Release);
        Ok(())
    }

    fn state_path(&self, url: &str) -> PathBuf {
        let digest = sha2::Sha256::digest(url.as_bytes());
        self.root
            .join("attachments")
            .join(garnet_store::gitfmt::hex(&digest))
    }

    fn selected_store(&self, old: &Shared, store: Option<String>) -> ApiResult<Arc<Workspaces>> {
        Ok(match store {
            Some(url) if url == self.workspaces.repository.live_url() => self.workspaces.clone(),
            Some(url) => {
                open_routed(&url, &self.state_path(&url), &self.secondary).map_err(other)?
            }
            None => old.workspaces.clone(),
        })
    }

    pub async fn switch(
        self: &Arc<Self>,
        old: &Arc<Shared>,
        workspace: WorkspaceId,
        store: Option<String>,
        revision: Option<String>,
    ) -> ApiResult<WorkspaceInfo> {
        let _serial = self.serial.lock().await;
        if !self.current(old) {
            return Err(ApiError::WorkspaceChanged);
        }
        let workspaces = self.selected_store(old, store)?;
        let info = workspaces
            .require_workspace(workspace)
            .await
            .map_err(other)?;
        let prepared = prepare(
            &self.settings,
            &self.mount,
            workspaces,
            Some(info.clone()),
            true,
            revision,
        )
        .await
        .map_err(other)?;
        self.activate(old, prepared, None).await?;
        Ok(info)
    }

    async fn activate(
        self: &Arc<Self>,
        old: &Arc<Shared>,
        prepared: Prepared,
        abandon: Option<WorkspaceId>,
    ) -> ApiResult<()> {
        // What was written to the old workspace stays with it. The command
        // asking for the switch is itself under way, so do not wait for
        // commands to finish.
        self.record(false).await.map_err(other)?;
        // Serialize with checkout/snapshot and briefly deny new work through
        // the old connection. No old tree reads are needed to replace it.
        let _lock = old.working_copy.guard(INTERNAL).await;
        let _requests = old.access.write().await;
        if let Some(entry) = abandon {
            old.workspaces
                .abandon_workspace(entry)
                .await
                .map_err(other)?;
        }
        let commit = prepared.commit.clone();
        let detached = prepared.info.detached;
        let raw = prepared.workspaces.repo.clone();
        let (new, subscription) =
            make_shared(prepared, old.filesystem.clone(), old.shutdown.clone());
        {
            let mut active = self.active.write().unwrap();
            old.filesystem
                .replace_attachment(commit.tree(), raw, detached);
            old.filesystem.set_history(commit);
            *active = new.clone();
        }
        self.changed.notify_waiters();
        self.follow(&new, subscription);
        Ok(())
    }

    pub async fn create(
        self: &Arc<Self>,
        old: &Arc<Shared>,
        name: String,
    ) -> ApiResult<garnet_core::WorkspaceInfo> {
        let _serial = self.serial.lock().await;
        if !self.current(old) {
            return Err(ApiError::WorkspaceChanged);
        }
        let loader = old.loader.clone();
        let initial_name = name.clone();
        let base = tokio::task::spawn_blocking(move || {
            tokio::runtime::Handle::current().block_on(garnet_store::session::initial_operation(
                &loader,
                &initial_name,
            ))
        })
        .await
        .map_err(ApiError::other)?
        .map_err(other)?;
        old.workspaces
            .create_workspace(&name, &[base.into()], CreateMode::New)
            .await
            .map_err(other)
    }

    pub async fn abandon(
        self: &Arc<Self>,
        old: &Arc<Shared>,
        target: WorkspaceId,
    ) -> ApiResult<()> {
        let _serial = self.serial.lock().await;
        if !self.current(old) {
            return Err(ApiError::WorkspaceChanged);
        }
        if Some(target) == old.info.workspace_id {
            let empty = prepare(
                &self.settings,
                &self.mount,
                old.workspaces.clone(),
                None,
                false,
                None,
            )
            .await
            .map_err(other)?;
            return self.activate(old, empty, Some(target)).await;
        }
        old.workspaces
            .abandon_workspace(target)
            .await
            .map_err(other)
    }

    pub async fn fork(
        self: &Arc<Self>,
        old: &Arc<Shared>,
        name: String,
        source: WorkspaceId,
    ) -> ApiResult<WorkspaceInfo> {
        let _serial = self.serial.lock().await;
        if !self.current(old) {
            return Err(ApiError::WorkspaceChanged);
        }
        let base = if Some(source) == old.info.workspace_id {
            self.record(false).await.map_err(other)?;
            let _lock = old.working_copy.guard(INTERNAL).await;
            old.working_copy.current().1
        } else {
            let handle = old.workspaces.open_workspace(source).await.map_err(other)?;
            let ids: Vec<OperationId> = garnet_core::HeadLog::heads(handle.as_ref())
                .await
                .map_err(ApiError::other)?
                .into_iter()
                .map(Into::into)
                .collect();
            select_head(old.op_store.as_ref(), &ids)
                .await
                .map_err(other)?
                .ok_or_else(|| ApiError::Other("Cannot fork divergent workspace heads".into()))?
                .clone()
        };
        old.workspaces
            .create_workspace(&name, &[base.into()], CreateMode::New)
            .await
            .map_err(other)
    }

    pub async fn list(
        &self,
        active: &Arc<Shared>,
        store: Option<String>,
        filter: WorkspaceFilter,
    ) -> ApiResult<Vec<WorkspaceInfo>> {
        if !self.current(active) {
            return Err(ApiError::WorkspaceChanged);
        }
        self.selected_store(active, store)?
            .workspaces(filter)
            .await
            .map_err(other)
    }

    pub fn follow(
        self: &Arc<Self>,
        attachment: &Arc<Shared>,
        mut subscription: Option<HeadSubscription>,
    ) {
        if subscription.is_none() {
            return;
        }
        let mount = Arc::downgrade(self);
        let attached = Arc::downgrade(attachment);
        let mut stopped = attachment.shutdown.subscribe();
        tokio::spawn(async move {
            loop {
                let (Some(mount), Some(attachment)) =
                    (Weak::upgrade(&mount), Weak::upgrade(&attached))
                else {
                    break;
                };
                let changed = mount.changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                if !mount.current(&attachment) || *stopped.borrow() {
                    break;
                }
                if let Err(err) = refresh(&mount, &attachment).await {
                    tracing::warn!(%err, "could not follow workspace heads");
                }
                tokio::select! {
                    _ = stopped.changed() => break,
                    _ = changed => break,
                    event = subscription.as_mut().expect("watch stream").next() => {
                        if event.is_none() {
                            // Reconnect notification delivery, not a head polling loop.
                            loop {
                                tokio::select! {
                                    _ = stopped.changed() => return,
                                    _ = tokio::time::sleep(std::time::Duration::from_secs(1)) => {}
                                }
                                if !mount.current(&attachment) { return; }
                                match attachment.heads.subscribe().await {
                                    Ok(Some(new)) => { subscription = Some(new); break; }
                                    Ok(None) => return,
                                    Err(err) => tracing::warn!(%err, "could not reconnect workspace subscription"),
                                }
                            }
                        }
                    }
                }
            }
        });
    }
}

pub(crate) fn make_shared(
    prepared: Prepared,
    filesystem: Arc<crate::attachment::Filesystem>,
    shutdown: watch::Sender<bool>,
) -> (Arc<Shared>, Option<HeadSubscription>) {
    (
        Arc::new(Shared {
            workspaces: prepared.workspaces,
            info: prepared.info,
            store: prepared.loader.store().clone(),
            op_store: prepared.loader.op_store().clone(),
            loader: prepared.loader,
            heads: prepared.heads,
            access: tokio::sync::RwLock::new(()),
            filesystem,
            working_copy: WorkingCopy::new(
                WorkspaceName::DEFAULT.as_str().to_owned(),
                prepared.operation,
            ),
            shutdown,
        }),
        prepared.subscription,
    )
}

fn other(err: garnet_core::Error) -> ApiError {
    ApiError::Other(garnet_api::wire::error_chain(err.as_ref()))
}

async fn refresh(mount: &MountState, attachment: &Arc<Shared>) -> garnet_core::Result<()> {
    loop {
        let (name, current) = {
            let _lock = attachment.working_copy.guard(FOLLOW).await;
            if !mount.current(attachment) {
                return Ok(());
            }
            attachment.working_copy.current()
        };
        let Some((id, tree)) = read_follow_target(attachment, &name, &current).await? else {
            return Ok(());
        };
        // A command publishes its op before checking out the new working
        // copy. Following that notification in between races its checkout.
        let _lock = attachment.working_copy.guard_when_idle(FOLLOW).await;
        if !mount.current(attachment) {
            return Ok(());
        }
        if attachment.working_copy.current() != (name, current) {
            // A local command finished while we read the target; don't undo its
            // checkout based on a read from before it published.
            continue;
        }
        // Files written here and not yet in a snapshot are kept; the next
        // snapshot puts them on top of the new head.
        crate::snapshot::check_out(attachment.filesystem.clone(), tree).await?;
        attachment.working_copy.set_operation_id(id);
        return Ok(());
    }
}

async fn read_follow_target(
    attachment: &Shared,
    name: &str,
    current: &OperationId,
) -> garnet_core::Result<Option<(OperationId, Commit)>> {
    let ids = attachment.heads.get_op_heads().await?;
    let selected = select_head(attachment.op_store.as_ref(), &ids).await?;
    let Some(id) = selected.filter(|id| *id != current) else {
        return Ok(None);
    };
    let op = Operation::new(
        attachment.op_store.clone(),
        id.clone(),
        attachment.op_store.read_operation(id).await?,
    );
    if let Some(commit) = op.view().await?.get_wc_commit_id(WorkspaceName::new(name)) {
        let tree = attachment.store.get_commit_async(commit).await?;
        Ok(Some((id.clone(), tree)))
    } else {
        Ok(None)
    }
}

async fn select_head<'a>(
    ops: &dyn OpStore,
    ids: &'a [OperationId],
) -> garnet_core::Result<Option<&'a OperationId>> {
    let mut selected = None;
    for id in ids {
        // During add-before-delete, select the head that supersedes the old
        // entries. Real divergence is left for jj's normal reconciliation.
        let mut remaining: std::collections::HashSet<_> = ids.iter().cloned().collect();
        let mut visited = std::collections::HashSet::new();
        let mut stack = vec![id.clone()];
        while let Some(candidate) = stack.pop() {
            if !visited.insert(candidate.clone()) {
                continue;
            }
            remaining.remove(&candidate);
            if remaining.is_empty() {
                selected = Some(id);
                break;
            }
            stack.extend(ops.read_operation(&candidate).await?.parents);
        }
        if selected.is_some() {
            break;
        }
    }
    Ok(selected)
}
