//! What the daemon serves on its two sockets: the store's repository, with
//! the mount's catalog, and the mount as a working copy.

use std::sync::Arc;

use garnet_api::server::{Gate, Identity, IndexAdmin, Mount, Options};
use garnet_api::wire::{ApiError, ApiResult};
use garnet_core::{
    CheckoutStats, CheckoutTree, CreateMode, HeadLog, LockedWorkingCopy, StateOf, WorkingCopy,
    WorkingCopyState, WorkspaceManager,
};
use garnet_store::ids;
use garnet_store::index::{IndexAction, IndexStats};
use garnet_store::{WorkspaceFilter, WorkspaceId, WorkspaceInfo, WorkspaceStream};
use jj_lib::op_heads_store::OpHeadsStoreError;
use jj_lib::op_store::OperationId;

use crate::attachment::{MountState, RoutedRepository, Shared, Workspaces};

/// The repository a connection is served: the store's, under a catalog that
/// knows which workspace is mounted.
pub(crate) type ServedRepository = garnet_core::CompositeRepository<
    garnet_store::S3Backend,
    garnet_store::S3OpStore,
    MountCatalog,
    garnet_store::S3Aliases,
    garnet_store::index::LocalGraphIndexStore,
    crate::attachment::Search,
>;

/// The catalog of the store a connection was opened on. Abandoning the
/// mounted workspace also takes it off the mount.
#[derive(Clone)]
pub(crate) struct MountCatalog {
    mount: Arc<MountState>,
    workspaces: Arc<Workspaces>,
}

impl std::fmt::Debug for MountCatalog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MountCatalog").finish_non_exhaustive()
    }
}

impl MountCatalog {
    fn repository(&self) -> &RoutedRepository {
        &self.workspaces.repo
    }

    /// The mount's attachment, if it still shows this store.
    fn attachment(&self) -> ApiResult<Arc<Shared>> {
        let active = self.mount.active.read().unwrap().clone();
        if Arc::ptr_eq(&active.workspaces, &self.workspaces) {
            Ok(active)
        } else {
            Err(ApiError::WorkspaceChanged)
        }
    }
}

/// A workspace's head log as the mount serves it. Reading the heads of the
/// workspace the mount shows first commits what was written to its files, so
/// that whoever reads them builds on everything that is there.
pub(crate) struct MountHeads {
    log: Arc<garnet_store::S3OpHeadsStore>,
    workspace: WorkspaceId,
    catalog: MountCatalog,
}

impl std::fmt::Debug for MountHeads {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MountHeads")
            .field("workspace", &self.workspace)
            .finish_non_exhaustive()
    }
}

impl HeadLog for MountHeads {
    const NAME: &'static str = <garnet_store::S3OpHeadsStore as HeadLog>::NAME;
    type OperationId = ids::OperationId;

    async fn heads(&self) -> Result<Vec<ids::OperationId>, OpHeadsStoreError> {
        let mounted = (self.catalog.attachment().ok())
            .is_some_and(|attachment| attachment.workspace_id() == Some(self.workspace));
        if mounted {
            // The heads are still worth reading if the files cannot be
            // committed right now; the daemon's own snapshots will retry.
            if let Err(err) = self.catalog.mount.snapshot_if_free().await {
                tracing::warn!(%err, "could not snapshot the mount before reading its heads");
            }
        }
        self.log.heads().await
    }
    async fn update_heads(
        &self,
        old: &[ids::OperationId],
        new: &ids::OperationId,
    ) -> Result<(), OpHeadsStoreError> {
        self.log.update_heads(old, new).await
    }
    async fn subscribe(&self) -> garnet_core::Result<Option<garnet_core::HeadSubscription>> {
        self.log.subscribe().await
    }
}

impl WorkspaceManager for MountCatalog {
    type WorkspaceId = WorkspaceId;
    type Heads = MountHeads;

    fn list_workspaces(&self, filter: WorkspaceFilter) -> WorkspaceStream<'_> {
        self.repository().list_workspaces(filter)
    }
    async fn open_workspace(&self, id: WorkspaceId) -> garnet_core::Result<Arc<Self::Heads>> {
        Ok(Arc::new(MountHeads {
            log: self.repository().open_workspace(id).await?,
            workspace: id,
            catalog: self.clone(),
        }))
    }
    async fn abandon_workspace(&self, id: WorkspaceId) -> garnet_core::Result<()> {
        let attachment = self.attachment()?;
        Ok(self.mount.abandon(&attachment, id).await?)
    }
    async fn create_workspace(
        &self,
        name: &str,
        bases: &[ids::OperationId],
        mode: CreateMode,
    ) -> garnet_core::Result<WorkspaceInfo> {
        self.repository().create_workspace(name, bases, mode).await
    }
    /// A fork of the mounted workspace includes what was written to its files.
    async fn fork_workspace(
        &self,
        name: &str,
        source: WorkspaceId,
    ) -> garnet_core::Result<WorkspaceInfo> {
        let heads = self.open_workspace(source).await?.heads().await?;
        self.create_workspace(name, &heads, CreateMode::New).await
    }
}

struct Admin(Arc<Shared>);

impl IndexAdmin for Admin {
    fn index_admin(
        &self,
        operation: OperationId,
        action: IndexAction,
    ) -> futures::future::BoxFuture<'_, garnet_core::Result<IndexStats>> {
        let shared = self.0.clone();
        Box::pin(async move {
            // jj-lib's futures are not `Send`, so drive them on a blocking thread.
            tokio::task::spawn_blocking(move || {
                tokio::runtime::Handle::current().block_on(async {
                    let op = shared.loader.load_operation(&operation).await?;
                    let index = &shared.workspaces.repo.graph_index;
                    index.admin(&op, &shared.store, action).await
                })
            })
            .await?
        })
    }
}

/// The repository, identity and policy for a connection accepted now.
pub(crate) fn repository(mount: &Arc<MountState>) -> (Arc<ServedRepository>, Identity, Options) {
    let shared = mount.active.read().unwrap().clone();
    let catalog = MountCatalog {
        mount: mount.clone(),
        workspaces: shared.workspaces.clone(),
    };
    // A connection keeps the store it was opened on. Once the mount shows
    // another store, nothing more is written through it.
    let gate: Gate = {
        let catalog = catalog.clone();
        Arc::new(move || catalog.attachment().map(drop))
    };
    let options = Options {
        // Every commit written through a mount is signed.
        require_signed_commits: true,
        gate: Some(gate),
        index_admin: Some(Arc::new(Admin(shared.clone()))),
    };
    let served = shared.workspaces.repo.with_workspaces(catalog);
    (Arc::new(served), shared.identity.clone(), options)
}

/// The attachment a connection connected to. Once the mount shows something
/// else, the connection is told to reconnect.
#[derive(Clone)]
struct Attached {
    mount: Arc<MountState>,
    shared: Arc<Shared>,
    /// Identifies the connection to the working-copy lock.
    session: u64,
}

/// The mount as one connection sees it.
pub(crate) struct MountCheckout(Attached);

impl MountCheckout {
    pub fn new(mount: Arc<MountState>, session: u64) -> Self {
        let shared = mount.active.read().unwrap().clone();
        Self(Attached {
            mount,
            shared,
            session,
        })
    }
}

impl Attached {
    fn require_current(&self) -> ApiResult<()> {
        if self.mount.current(&self.shared) {
            Ok(())
        } else {
            Err(ApiError::WorkspaceChanged)
        }
    }

    fn require_writable(&self) -> ApiResult<()> {
        self.require_current()?;
        if self.shared.detached {
            return Err(ApiError::Unsupported(
                "The mounted checkout is detached and read-only".into(),
            ));
        }
        Ok(())
    }

    fn state(&self) -> StateOf<MountCheckout> {
        let (workspace_name, operation) = self.shared.working_copy.current();
        WorkingCopyState {
            workspace: self.shared.workspace.as_ref().map(|info| info.id),
            workspace_name,
            operation: operation.into(),
            tree: CheckoutTree::from_jj(&self.shared.filesystem.tree()),
            detached: self.shared.detached,
        }
    }
}

/// Dropped when the connection closes.
impl Drop for MountCheckout {
    fn drop(&mut self) {
        self.0.shared.working_copy.unlock(self.0.session);
    }
}

impl WorkingCopy for MountCheckout {
    const NAME: &'static str = garnet_api::STORE_NAME;
    type WorkspaceId = WorkspaceId;
    type OperationId = ids::OperationId;
    type CommitId = ids::CommitId;
    type TreeId = ids::TreeId;
    type Locked = LockedMountCheckout;

    async fn state(&self) -> garnet_core::Result<StateOf<Self>> {
        let _requests = self.0.shared.access.read().await;
        self.0.require_current()?;
        Ok(self.0.state())
    }

    async fn lock(&self) -> garnet_core::Result<LockedMountCheckout> {
        self.0.require_writable()?;
        self.0.shared.working_copy.lock(self.0.session).await;
        let locked = LockedMountCheckout {
            checkout: self.0.clone(),
            state: self.0.state(),
            held: true,
        };
        // Dropping `locked` gives the lock back.
        self.0.require_writable()?;
        Ok(locked)
    }
}

/// The mount while a connection holds its working-copy lock.
pub(crate) struct LockedMountCheckout {
    checkout: Attached,
    state: StateOf<MountCheckout>,
    held: bool,
}

impl Drop for LockedMountCheckout {
    fn drop(&mut self) {
        if self.held {
            self.checkout
                .shared
                .working_copy
                .unlock(self.checkout.session);
        }
    }
}

impl LockedMountCheckout {
    /// Admits a request that changes the mount, for as long as the result lives.
    async fn admit(&self) -> ApiResult<tokio::sync::RwLockReadGuard<'_, ()>> {
        let shared = &self.checkout.shared;
        let requests = shared.access.read().await;
        self.checkout.require_writable()?;
        shared.working_copy.require_lock(self.checkout.session)?;
        Ok(requests)
    }
}

impl LockedWorkingCopy for LockedMountCheckout {
    type Unlocked = MountCheckout;

    fn state(&self) -> &StateOf<MountCheckout> {
        &self.state
    }

    async fn snapshot(&mut self) -> garnet_core::Result<CheckoutTree<ids::TreeId>> {
        let _requests = self.admit().await?;
        let tree = crate::snapshot::tree(self.checkout.shared.filesystem.clone()).await?;
        Ok(CheckoutTree::from_jj(&tree))
    }

    async fn check_out(&mut self, commit: &ids::CommitId) -> garnet_core::Result<CheckoutStats> {
        let _requests = self.admit().await?;
        let shared = &self.checkout.shared;
        let commit = shared.store.get_commit_async(&commit.0).await?;
        let counts = crate::snapshot::check_out(shared.filesystem.clone(), commit).await?;
        Ok(CheckoutStats {
            updated_files: counts.updated_files,
            added_files: counts.added_files,
            removed_files: counts.removed_files,
            skipped_files: counts.skipped_files,
        })
    }

    async fn reset(&mut self, commit: &ids::CommitId) -> garnet_core::Result<()> {
        let _requests = self.admit().await?;
        let shared = &self.checkout.shared;
        let commit = shared.store.get_commit_async(&commit.0).await?;
        shared.filesystem.reset(commit.tree());
        shared.filesystem.set_history(commit);
        Ok(())
    }

    async fn rename_workspace(&mut self, name: &str) -> garnet_core::Result<()> {
        let _requests = self.admit().await?;
        (self.checkout.shared.working_copy).set_workspace_name(name.to_owned());
        Ok(())
    }

    async fn finish(mut self, operation: ids::OperationId) -> garnet_core::Result<()> {
        {
            let _requests = self.admit().await?;
            let copy = &self.checkout.shared.working_copy;
            copy.set_operation_id(operation.0);
            copy.unlock(self.checkout.session);
        }
        self.held = false;
        Ok(())
    }
}

impl Mount for MountCheckout {
    async fn list_workspaces(
        &self,
        store: String,
        filter: WorkspaceFilter,
    ) -> ApiResult<Vec<WorkspaceInfo>> {
        self.0.mount.list(&self.0.shared, Some(store), filter).await
    }

    async fn switch_workspace(
        &self,
        id: WorkspaceId,
        store: Option<String>,
        revision: Option<String>,
    ) -> ApiResult<WorkspaceInfo> {
        (self.0.mount)
            .switch(&self.0.shared, id, store, revision)
            .await
    }

    async fn shutdown(&self) -> ApiResult<()> {
        let _requests = self.0.shared.access.read().await;
        self.0.require_current()?;
        // The daemon records what was written once the mount is gone.
        self.0.shared.shutdown.send_replace(true);
        Ok(())
    }
}
