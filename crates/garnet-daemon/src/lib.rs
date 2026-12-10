//! The Garnet mount daemon.
//!
//! One daemon serves one workspace at one mount point. It opens the
//! workspace from the object store, runs the filesystem (through
//! `garnet-fuse`), and serves two `garnet-api` sockets in `<mount>/.gn`:
//! `repo.socket` is the store's repository and `checkout.socket` is the
//! mount as a working copy. That is how the `garnet` command line reads and
//! writes the repository and drives the working copy.
//!
//! Files written through the mount are recorded by the daemon itself: it
//! amends the working-copy commit when the mount has been idle for a
//! moment, on `fsync`, and when it shuts down. Those commits carry the
//! mounting user as committer and are always signed, so a daemon does not
//! start without an author and a working signing key. The sockets are
//! virtual entries in the mount, separate from tracked files.

mod attachment;
mod serve;
mod settings;
mod snapshot;
mod working_copy;

use std::io;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use garnet_core::{CreateMode, WorkspaceManager as _};
use garnet_store::local;
use garnet_store::workspaces::SecondaryWorkspaceStores;
use garnet_store::{WorkspaceFilter, WorkspaceId};
use jj_lib::settings::UserSettings;
use sha2::Digest as _;
use tokio::net::UnixListener;
use tokio::net::UnixStream;
use tokio::sync::watch;

use crate::attachment::MountState;

/// How long the mount must be quiet before its changes are snapshotted.
const SNAPSHOT_IDLE: Duration = Duration::from_secs(2);
/// The longest a change waits for a snapshot while writes keep coming.
const SNAPSHOT_MAX_DELAY: Duration = Duration::from_secs(30);
/// How long to wait before trying a failed snapshot again.
const SNAPSHOT_RETRY: Duration = Duration::from_secs(5);

/// What to mount and where.
#[derive(Debug, Clone)]
pub struct DaemonConfig {
    /// Store location, e.g. `s3://bucket/repo` or `file:///path/to/store`.
    pub store_url: String,
    /// Backing URL for local/ workspace metadata. None uses daemon-private memory.
    pub local_store_url: Option<String>,
    /// A workspace selector; `None` leaves the mount empty until a switch.
    pub workspace_id: Option<String>,
    /// The directory the workspace appears in.
    pub mount_point: PathBuf,
    /// Where to keep local state (the commit index). Defaults to a
    /// per-workspace directory under the user's cache directory.
    pub state_dir: Option<PathBuf>,
    /// How long the mount must be quiet before the daemon snapshots what
    /// was written. Defaults to two seconds.
    pub snapshot_idle: Option<Duration>,
}

#[derive(Debug, thiserror::Error)]
pub enum DaemonError {
    #[error("Cannot open workspace")]
    Open(#[source] garnet_core::Error),
    #[error("Cannot access {path}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("Another daemon is already serving {0}")]
    AlreadyRunning(PathBuf),
    #[error("Cannot find a cache directory; set XDG_CACHE_HOME or HOME, or pass a state directory")]
    NoCacheDir,
    #[error("A mount needs an author: set user.name and user.email")]
    NoAuthor,
    #[error(
        "A mount signs every commit it writes: set signing.backend (and signing.key) to a key \
         that can sign without prompting"
    )]
    NoSigning,
    #[error("Cannot sign with the configured key: {0}")]
    Signing(String),
    #[error(transparent)]
    Store(#[from] local::LocalError),
    #[error(transparent)]
    Backend(#[from] jj_lib::backend::BackendError),
}

fn io_at(path: &Path) -> impl FnOnce(io::Error) -> DaemonError + '_ {
    move |source| DaemonError::Io {
        path: path.to_owned(),
        source,
    }
}

/// The default local state directory for a workspace of a store.
fn default_state_dir(store_url: &str, workspace_id: &str) -> Result<PathBuf, DaemonError> {
    let cache = std::env::var_os("XDG_CACHE_HOME")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")))
        .ok_or(DaemonError::NoCacheDir)?;
    let digest = sha2::Sha256::digest(store_url.as_bytes());
    let store_key: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
    Ok(cache
        .join("garnet")
        .join(format!("{store_key}-{workspace_id}")))
}

/// Binds the daemon socket, replacing one left behind by a dead daemon.
async fn bind_socket(path: &Path) -> Result<UnixListener, DaemonError> {
    if path.exists() {
        if UnixStream::connect(path).await.is_ok() {
            return Err(DaemonError::AlreadyRunning(path.to_owned()));
        }
        std::fs::remove_file(path).map_err(io_at(path))?;
    }
    let listener = UnixListener::bind(path).map_err(io_at(path))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).map_err(io_at(path))?;
    Ok(listener)
}

/// What a mount shows.
#[derive(Debug, Clone)]
pub struct MountInfo {
    pub store_url: String,
    pub workspace_id: Option<WorkspaceId>,
    pub workspace_name: String,
    /// The mount shows a fixed commit and takes no writes.
    pub detached: bool,
}

/// A daemon that is serving requests.
pub struct RunningDaemon {
    info: MountInfo,
    /// The repository's socket and the checkout's.
    socket_paths: [PathBuf; 2],
    shutdown: watch::Sender<bool>,
    task: tokio::task::JoinHandle<io::Result<()>>,
}

impl RunningDaemon {
    /// Opens the workspace and starts serving it. `settings` are the
    /// mounting user's: they must name an author (`user.name`,
    /// `user.email`) and a signing key that works without prompting. Must
    /// be called on a tokio runtime; requests are handled on that runtime.
    pub async fn start(config: DaemonConfig, settings: &UserSettings) -> Result<Self, DaemonError> {
        Self::start_inner(config, settings, true).await
    }

    /// Serves RPC without a kernel mount. For API/CLI tests on hosts without FUSE.
    #[doc(hidden)]
    pub async fn start_headless(
        config: DaemonConfig,
        settings: &UserSettings,
    ) -> Result<Self, DaemonError> {
        Self::start_inner(config, settings, false).await
    }

    async fn start_inner(
        config: DaemonConfig,
        settings: &UserSettings,
        mount_filesystem: bool,
    ) -> Result<Self, DaemonError> {
        let settings = &settings::daemon_settings(settings)?;
        let workspace_id = match &config.workspace_id {
            Some(id) => {
                let (prefix, name) = id
                    .strip_prefix("local/")
                    .map_or(("", id.as_str()), |name| ("local.", name));
                local::validate_workspace_name(name)?;
                // Preserve the old local.NAME state directory for existing mounts.
                format!("{prefix}{}", name.replace('/', "%2F"))
            }
            None => {
                let digest =
                    sha2::Sha256::digest(config.mount_point.as_os_str().as_encoded_bytes());
                format!("mount.{}", garnet_store::gitfmt::hex(&digest[..8]))
            }
        };
        let state_dir = match &config.state_dir {
            Some(dir) => dir.clone(),
            None => default_state_dir(&config.store_url, &workspace_id)?,
        };
        let root = if state_dir.is_absolute() {
            state_dir
        } else {
            std::env::current_dir()
                .map_err(io_at(&state_dir))?
                .join(state_dir)
        };
        let secondary = SecondaryWorkspaceStores::new(config.local_store_url.as_deref())
            .map_err(DaemonError::Open)?;
        let workspaces = attachment::open_routed(&config.store_url, &root.join("repo"), &secondary)
            .map_err(DaemonError::Open)?;
        let workspace = if let Some(selector) = config.workspace_id.as_deref() {
            let info = async {
                if let Ok(id) = selector.parse() {
                    return Ok(workspaces
                        .workspace(id)
                        .await?
                        .ok_or(garnet_core::WorkspaceNotFound(id))?);
                }
                let entries: Vec<_> = futures::TryStreamExt::try_collect(
                    workspaces.list_workspaces(WorkspaceFilter::All),
                )
                .await?;
                if let Some(id) = garnet_store::WorkspaceInfo::resolve(&entries, selector)? {
                    return Ok(workspaces
                        .workspace(id)
                        .await?
                        .ok_or(garnet_core::WorkspaceNotFound(id))?);
                }
                let loader = workspaces.root_loader(settings)?;
                let base = garnet_store::session::initial_operation(&loader, selector).await?;
                workspaces
                    .create_workspace(selector, &[base.into()], CreateMode::OpenOrCreate)
                    .await
            }
            .await
            .map_err(DaemonError::Open)?;
            Some(info)
        } else {
            None
        };
        let prepared = attachment::prepare(
            settings,
            &config.mount_point,
            workspaces.clone(),
            workspace,
            false,
            None,
        )
        .await
        .map_err(DaemonError::Open)?;
        let info = MountInfo {
            store_url: prepared.identity.store_url.clone(),
            workspace_id: prepared.workspace.as_ref().map(|info| info.id),
            workspace_name: (prepared.workspace.as_ref())
                .map(|info| info.name.clone())
                .unwrap_or_default(),
            detached: prepared.detached,
        };
        let filesystem = Arc::new(
            garnet_fuse::Filesystem::new(
                prepared.commit.tree(),
                prepared.workspaces.repo.clone(),
                root.join("scratch"),
                prepared.detached,
            )
            // A Git import keeps its original committer time in the signed payload.
            .with_change_time(Arc::new(garnet_store::history::change_time)),
        );

        filesystem.set_history(prepared.commit.clone());
        let socket_paths = [
            garnet_api::repository_socket_path(&config.mount_point),
            garnet_api::checkout_socket_path(&config.mount_point),
        ];
        let (shutdown, shutdown_receiver) = watch::channel(false);
        let (listeners, mount) = if mount_filesystem {
            for path in &socket_paths {
                if UnixStream::connect(path).await.is_ok() {
                    return Err(DaemonError::AlreadyRunning(path.clone()));
                }
            }
            let mut mount = garnet_fuse::Mount::start(
                config.mount_point.clone(),
                filesystem.clone(),
                garnet_api::DOT_DIR,
                &[
                    garnet_api::REPOSITORY_SOCKET_NAME,
                    garnet_api::CHECKOUT_SOCKET_NAME,
                ],
            )
            .await
            .map_err(io_at(&config.mount_point))?;
            // bind(2) traverses the mount and must not block a Tokio worker.
            // MKNOD supplies the sockets' permissions directly.
            let mut listeners = Vec::new();
            for path in &socket_paths {
                let bound = path.clone();
                let listener = tokio::task::spawn_blocking(move || {
                    std::os::unix::net::UnixListener::bind(bound)
                })
                .await
                .map_err(io::Error::from)
                .and_then(|result| result)
                .and_then(|listener| {
                    listener.set_nonblocking(true)?;
                    UnixListener::from_std(listener)
                });
                match listener {
                    Ok(listener) => listeners.push(listener),
                    Err(err) => {
                        mount.shutdown();
                        mount.stopped().await.map_err(io_at(&config.mount_point))?;
                        return Err(io_at(path)(err));
                    }
                }
            }
            (listeners, Some(mount))
        } else {
            let dot_dir = config.mount_point.join(garnet_api::DOT_DIR);
            std::fs::create_dir_all(&dot_dir).map_err(io_at(&dot_dir))?;
            let mut listeners = Vec::new();
            for path in &socket_paths {
                listeners.push(bind_socket(path).await?);
            }
            (listeners, None)
        };
        let [repository_listener, checkout_listener]: [UnixListener; 2] =
            listeners.try_into().expect("one listener per socket");
        let (shared, subscription) =
            attachment::make_shared(prepared, filesystem.clone(), shutdown.clone());
        let attachment = MountState::new(
            shared.clone(),
            settings.clone(),
            root,
            config.mount_point,
            workspaces,
            secondary,
        );
        attachment.follow(&shared, subscription);
        // `fsync` on a file in the mount waits for a snapshot.
        let mut syncs = filesystem.sync_requests();
        let syncing = attachment.clone();
        let sync_task = tokio::spawn(async move {
            while let Some(request) = syncs.recv().await {
                let mount = syncing.clone();
                tokio::spawn(async move {
                    let result = mount.snapshot().await.map_err(|err| err.to_string());
                    request.send(result).ok();
                });
            }
        });
        tokio::spawn(snapshot_when_idle(
            attachment.clone(),
            filesystem.clone(),
            config.snapshot_idle.unwrap_or(SNAPSHOT_IDLE),
            shutdown.subscribe(),
        ));
        let stop = shutdown.clone();
        let paths = socket_paths.clone();
        let task = tokio::spawn(async move {
            let serve = async {
                tokio::join!(
                    serve_repository(
                        repository_listener,
                        attachment.clone(),
                        shutdown_receiver.clone()
                    ),
                    serve_checkout(checkout_listener, attachment.clone(), shutdown_receiver),
                );
            };
            let result = if let Some(mut mount) = mount {
                tokio::select! {
                    result = mount.stopped() => {
                        stop.send_replace(true);
                        result
                    }
                    _ = serve => {
                        mount.shutdown();
                        mount.stopped().await
                    }
                }
            } else {
                serve.await;
                paths.iter().try_for_each(std::fs::remove_file)
            };
            // The files are out of reach now, so nothing more can be
            // written: record what was.
            sync_task.abort();
            if let Err(err) = attachment.snapshot().await {
                tracing::error!(%err, "could not snapshot the mount on shutdown");
                return result.and(Err(io::Error::other(format!(
                    "changes written through the mount were not recorded: {err}"
                ))));
            }
            result
        });
        Ok(Self {
            info,
            socket_paths,
            shutdown,
            task,
        })
    }

    /// What the mount showed when the daemon started. A connection to the
    /// checkout's socket learns what it shows now.
    pub fn info(&self) -> &MountInfo {
        &self.info
    }

    pub fn repository_socket_path(&self) -> &Path {
        &self.socket_paths[0]
    }

    pub fn checkout_socket_path(&self) -> &Path {
        &self.socket_paths[1]
    }

    /// Asks the daemon to stop, as the `shutdown` request does.
    pub fn shutdown(&self) {
        self.shutdown.send_replace(true);
    }

    /// Resolves once a stop has been requested, by [`Self::shutdown`] or by
    /// a client's `shutdown` request.
    pub fn stopped(&self) -> impl Future<Output = ()> + 'static {
        let mut stop = self.shutdown.subscribe();
        async move {
            stop.wait_for(|stop| *stop).await.ok();
        }
    }

    /// Waits until the daemon has stopped and the filesystem has unmounted.
    pub async fn wait(mut self) -> Result<(), DaemonError> {
        (&mut self.task)
            .await
            .map_err(io::Error::from)
            .and_then(|result| result)
            .map_err(io_at(&self.socket_paths[0]))
    }
}

impl Drop for RunningDaemon {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Snapshots the mount once writes to it pause. A snapshot that fails is
/// tried again; what was written stays in the scratch files meanwhile.
async fn snapshot_when_idle(
    mount: Arc<MountState>,
    filesystem: Arc<crate::attachment::Filesystem>,
    idle: Duration,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut changes = filesystem.changes();
    let stopped = async |shutdown: &mut watch::Receiver<bool>| {
        shutdown.wait_for(|stop| *stop).await.ok();
    };
    loop {
        tokio::select! {
            _ = stopped(&mut shutdown) => return,
            changed = changes.changed() => if changed.is_err() { return },
        }
        loop {
            // Wait for a pause, but not forever while writes keep coming.
            let deadline = tokio::time::Instant::now() + SNAPSHOT_MAX_DELAY.max(idle);
            loop {
                tokio::select! {
                    _ = stopped(&mut shutdown) => return,
                    _ = tokio::time::sleep(idle) => break,
                    changed = changes.changed() => {
                        if changed.is_err() || tokio::time::Instant::now() >= deadline {
                            break;
                        }
                    }
                }
            }
            changes.borrow_and_update();
            match mount.snapshot().await {
                Ok(()) => break,
                Err(err) => tracing::warn!(%err, "could not snapshot the mount; will retry"),
            }
            tokio::select! {
                _ = stopped(&mut shutdown) => return,
                _ = tokio::time::sleep(SNAPSHOT_RETRY) => {}
            }
        }
    }
}

/// Only the user who runs the daemon may talk to it.
fn peer_is_owner(stream: &UnixStream) -> bool {
    // SAFETY: geteuid has no preconditions and cannot fail.
    let own_uid = unsafe { libc::geteuid() };
    match stream.peer_cred() {
        Ok(cred) => cred.uid() == own_uid,
        Err(err) => {
            tracing::warn!(?err, "cannot read peer credentials; rejecting connection");
            false
        }
    }
}

/// The next connection of the daemon's user, or `None` once it is stopping.
async fn accept(
    listener: &UnixListener,
    shutdown: &mut watch::Receiver<bool>,
) -> Option<UnixStream> {
    loop {
        let stream = tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, _addr)) => stream,
                Err(err) => {
                    tracing::warn!(?err, "failed to accept a connection");
                    continue;
                }
            },
            _ = shutdown.wait_for(|stop| *stop) => return None,
        };
        if peer_is_owner(&stream) {
            return Some(stream);
        }
    }
}

/// Serves the repository of the store the mount shows when a client connects.
async fn serve_repository(
    listener: UnixListener,
    mount: Arc<MountState>,
    mut shutdown: watch::Receiver<bool>,
) {
    while let Some(stream) = accept(&listener, &mut shutdown).await {
        let (repository, identity, options) = serve::repository(&mount);
        tokio::spawn(garnet_api::server::serve_repository(
            stream, repository, identity, options,
        ));
    }
}

/// Serves the mount as a working copy.
async fn serve_checkout(
    listener: UnixListener,
    mount: Arc<MountState>,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut next_session_id = 0u64;
    while let Some(stream) = accept(&listener, &mut shutdown).await {
        next_session_id += 1;
        let checkout = Arc::new(serve::MountCheckout::new(mount.clone(), next_session_id));
        tokio::spawn(garnet_api::server::serve_checkout(
            stream,
            checkout.clone(),
            checkout,
        ));
    }
}
