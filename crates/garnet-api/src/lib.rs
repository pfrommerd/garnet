//! A repository and a working copy, each exposed over a Unix socket.
//!
//! Two services are defined here, spoken with tarpc and bincode framing:
//! [`RepositoryApi`] forwards the store contracts of `garnet-core` (objects,
//! operations, workspaces and their head logs, aliases, search and the commit
//! index), and [`CheckoutApi`] forwards a working copy. The [`server`]
//! module serves any implementation of those contracts; the [`client`]
//! module implements them again on the other side by forwarding every call,
//! so a command line sees an ordinary repository and an ordinary jj workspace.
//!
//! A mount offers both at `<mount>/.gn/repo.socket` and
//! `<mount>/.gn/checkout.socket`.
//!
//! Limits of this version of the protocol:
//!
//! - File contents travel in a single message, so a file cannot be larger
//!   than [`transport::MAX_FRAME_LEN`].
//! - Copy tracking is not carried; the client reports it as unsupported.

pub mod client;
pub mod server;
mod service;
pub mod transport;
pub mod wire;

pub use service::{CheckoutApi, CheckoutApiClient, RepositoryApi, RepositoryApiClient};
pub use wire::ApiError;
pub use wire::ApiResult;

/// Version of the protocol. A daemon refuses clients that speak another one.
pub const PROTOCOL_VERSION: u32 = 37;

/// Name of the directory at a workspace root that holds the sockets and
/// per-workspace configuration.
pub const DOT_DIR: &str = ".gn";

/// Name of the repository's socket inside [`DOT_DIR`].
pub const REPOSITORY_SOCKET_NAME: &str = "repo.socket";

/// Name of the checkout's socket inside [`DOT_DIR`].
pub const CHECKOUT_SOCKET_NAME: &str = "checkout.socket";

/// Name jj sees for the backend, operation stores and working copy that are
/// served over a socket.
pub const STORE_NAME: &str = "garnet-daemon";

/// Path of the repository's socket for a workspace root.
pub fn repository_socket_path(workspace_root: &std::path::Path) -> std::path::PathBuf {
    workspace_root.join(DOT_DIR).join(REPOSITORY_SOCKET_NAME)
}

/// Path of the checkout's socket for a workspace root.
pub fn checkout_socket_path(workspace_root: &std::path::Path) -> std::path::PathBuf {
    workspace_root.join(DOT_DIR).join(CHECKOUT_SOCKET_NAME)
}
