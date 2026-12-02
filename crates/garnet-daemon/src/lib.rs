//! The Garnet mount daemon.
//!
//! One daemon serves one workspace at one mount point. It opens the
//! workspace from the object store, runs the filesystem (through
//! `garnet-fuse`), and answers `garnet-api` requests on a Unix socket at
//! `<mount>/.gn/daemon.sock`, which is how the `garnet` command line reads
//! and writes the repository and drives the working copy.
//!
//! The filesystem exposes the checked-out tree read-only. The daemon
//! socket is a virtual entry in the mount, separate from tracked files.

mod server;
mod settings;
mod working_copy;

use std::io;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use futures::StreamExt as _;
use garnet_api::Daemon as _;
use garnet_api::wire::DaemonInfo;
use garnet_api::wire::Id;
use garnet_store::local;
use garnet_store::local::WorkspaceChoice;
use jj_lib::ref_name::WorkspaceName;
use jj_lib::repo::Repo as _;
use jj_lib::settings::UserSettings;
use sha2::Digest as _;
use tarpc::server::BaseChannel;
use tarpc::server::Channel as _;
use tokio::net::UnixListener;
use tokio::net::UnixStream;
use tokio::sync::watch;

use crate::server::Session;
use crate::server::Shared;
pub use crate::settings::default_settings;
use crate::working_copy::WorkingCopy;

/// What to mount and where.
#[derive(Debug, Clone)]
pub struct DaemonConfig {
    /// Store location, e.g. `s3://bucket/repo` or `file:///path/to/store`.
    pub store_url: String,
    /// The workspace to mount; `None` creates a new one.
    pub workspace_id: Option<String>,
    /// The directory the workspace appears in.
    pub mount_point: PathBuf,
    /// Where to keep local state (the commit index). Defaults to a
    /// per-workspace directory under the user's cache directory.
    pub state_dir: Option<PathBuf>,
}

#[derive(Debug, thiserror::Error)]
pub enum DaemonError {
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

/// A daemon that is serving requests.
pub struct RunningDaemon {
    info: DaemonInfo,
    socket_path: PathBuf,
    shutdown: watch::Sender<bool>,
    task: tokio::task::JoinHandle<io::Result<()>>,
}

impl RunningDaemon {
    /// Opens the workspace and starts serving it. Must be called on a tokio
    /// runtime; requests are handled on that runtime.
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
        let workspace_id = config
            .workspace_id
            .clone()
            .unwrap_or_else(local::new_workspace_id);
        let state_dir = match &config.state_dir {
            Some(dir) => dir.clone(),
            None => default_state_dir(&config.store_url, &workspace_id)?,
        };
        std::fs::create_dir_all(&state_dir).map_err(io_at(&state_dir))?;
        let repo_dir = state_dir.join("repo");
        let opened = local::open_workspace(
            settings,
            &repo_dir,
            &config.store_url,
            &WorkspaceChoice::Named(workspace_id),
        )
        .await?;
        let repo_dir = std::fs::canonicalize(&repo_dir).map_err(io_at(&repo_dir))?;

        let repo = &opened.repo;
        let store = repo.store().clone();
        let wc_commit_id = repo
            .view()
            .get_wc_commit_id(WorkspaceName::DEFAULT)
            .expect("an opened workspace has a working-copy commit")
            .clone();
        let wc_commit = store.get_commit_async(&wc_commit_id).await?;
        let filesystem = Arc::new(garnet_fuse::Filesystem::new(wc_commit.tree()));

        let backend = store.backend();
        let info = DaemonInfo {
            protocol_version: garnet_api::PROTOCOL_VERSION,
            daemon_version: env!("CARGO_PKG_VERSION").to_owned(),
            workspace_id: opened.id.clone(),
            store_url: config.store_url.clone(),
            state_dir: repo_dir,
            commit_id_length: backend.commit_id_length(),
            change_id_length: backend.change_id_length(),
            root_commit_id: Id::of(backend.root_commit_id()),
            root_change_id: Id::of(backend.root_change_id()),
            empty_tree_id: Id::of(backend.empty_tree_id()),
            root_operation_id: Id::of(opened.loader.op_store().root_operation_id()),
            concurrency: backend.concurrency(),
        };

        let socket_path = garnet_api::socket_path(&config.mount_point);
        let (shutdown, shutdown_receiver) = watch::channel(false);
        let (listener, mount) = if mount_filesystem {
            if UnixStream::connect(&socket_path).await.is_ok() {
                return Err(DaemonError::AlreadyRunning(socket_path));
            }
            let mut mount = garnet_fuse::Mount::start(
                config.mount_point.clone(),
                filesystem.clone(),
                garnet_api::DOT_DIR,
                garnet_api::SOCKET_NAME,
            )
            .await
            .map_err(io_at(&config.mount_point))?;
            // bind(2) traverses the mount and must not block a Tokio worker.
            // MKNOD supplies the socket's permissions directly.
            let path = socket_path.clone();
            let listener =
                tokio::task::spawn_blocking(move || std::os::unix::net::UnixListener::bind(path))
                    .await
                    .map_err(io::Error::from)
                    .and_then(|result| result)
                    .and_then(|listener| {
                        listener.set_nonblocking(true)?;
                        UnixListener::from_std(listener)
                    });
            let listener = match listener {
                Ok(listener) => listener,
                Err(err) => {
                    mount.shutdown();
                    mount.stopped().await.map_err(io_at(&config.mount_point))?;
                    return Err(io_at(&socket_path)(err));
                }
            };
            (listener, Some(mount))
        } else {
            let dot_dir = config.mount_point.join(garnet_api::DOT_DIR);
            std::fs::create_dir_all(&dot_dir).map_err(io_at(&dot_dir))?;
            (bind_socket(&socket_path).await?, None)
        };
        let shared = Arc::new(Shared {
            info: info.clone(),
            store,
            op_store: opened.loader.op_store().clone(),
            op_heads_store: opened.loader.op_heads_store().clone(),
            filesystem,
            working_copy: WorkingCopy::new(
                WorkspaceName::DEFAULT.as_str().to_owned(),
                repo.op_id().clone(),
            ),
            shutdown: shutdown.clone(),
        });
        let stop = shutdown.clone();
        let path = socket_path.clone();
        let task = tokio::spawn(async move {
            let serve = accept_loop(listener, shared, shutdown_receiver);
            if let Some(mut mount) = mount {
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
                std::fs::remove_file(path)
            }
        });
        Ok(Self {
            info,
            socket_path,
            shutdown,
            task,
        })
    }

    /// The description clients get from `hello`.
    pub fn info(&self) -> &DaemonInfo {
        &self.info
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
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
            .map_err(io_at(&self.socket_path))
    }
}

impl Drop for RunningDaemon {
    fn drop(&mut self) {
        self.shutdown();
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

async fn accept_loop(
    listener: UnixListener,
    shared: Arc<Shared>,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut next_session_id = 0u64;
    loop {
        let stream = tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, _addr)) => stream,
                Err(err) => {
                    tracing::warn!(?err, "failed to accept a connection");
                    continue;
                }
            },
            _ = shutdown.wait_for(|stop| *stop) => break,
        };
        if !peer_is_owner(&stream) {
            continue;
        }
        next_session_id += 1;
        let session = Session::new(shared.clone(), next_session_id);
        tokio::spawn(async move {
            let channel = BaseChannel::with_defaults(garnet_api::transport::wrap(stream));
            channel
                .execute(session.clone().serve())
                .for_each(|request| async {
                    tokio::spawn(request);
                })
                .await;
            // The connection is gone; a client that died must not keep the
            // working copy locked.
            session.disconnected();
        });
    }
}
