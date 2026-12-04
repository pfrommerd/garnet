//! The interface between the `garnet` command line and the mount daemon.
//!
//! A daemon owns one mounted workspace: it holds the connection to the
//! object store, the mounted filesystem and the working-copy state. Clients
//! reach it through a Unix socket at `<mount>/.gn/daemon.sock` and speak the
//! [`Daemon`] service defined here, using tarpc with bincode framing.
//!
//! The [`client`] module is the other side of that interface for jj: it
//! implements jj-lib's pluggable traits (`Backend`, `OpStore`,
//! `OpHeadsStore`, `WorkingCopy` and `WorkspaceLoader`) by forwarding every
//! call to the daemon, so the command line sees an ordinary jj workspace.
//!
//! Limits of this version of the protocol:
//!
//! - File contents travel in a single message, so a file cannot be larger
//!   than [`transport::MAX_FRAME_LEN`].
//! - Copy tracking is not carried; the client reports it as unsupported.

pub mod client;
mod service;
pub mod transport;
pub mod wire;

pub use service::Daemon;
pub use service::DaemonClient;
pub use service::DaemonRequest;
pub use service::DaemonResponse;
pub use wire::ApiError;
pub use wire::ApiResult;

/// Version of the protocol. A daemon refuses clients that speak another one.
pub const PROTOCOL_VERSION: u32 = 20;

/// Name of the directory at a workspace root that holds the daemon socket
/// and per-workspace configuration.
pub const DOT_DIR: &str = ".gn";

/// Name of the daemon socket inside [`DOT_DIR`].
pub const SOCKET_NAME: &str = "daemon.sock";

/// Name jj sees for the backend, operation stores and working copy that are
/// served by a daemon.
pub const STORE_NAME: &str = "garnet-daemon";

/// Path of the daemon socket for a workspace root.
pub fn socket_path(workspace_root: &std::path::Path) -> std::path::PathBuf {
    workspace_root.join(DOT_DIR).join(SOCKET_NAME)
}
