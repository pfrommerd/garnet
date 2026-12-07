//! The client side of both sockets, as store and working-copy implementations.
//!
//! [`Client::connect`] is the entry point for a command line: given a
//! directory inside a mount, it connects to the repository and the checkout
//! served there and builds a jj `Workspace` that forwards to them.

mod backend;
mod connection;
mod index;
mod op_heads;
mod op_store;
mod records;
mod working_copy;
mod workspace;

pub use backend::DaemonBackend;
pub use connection::{CheckoutConnection, Connection, RepoConnection, Service};
pub use index::{SocketIndex, SocketMutableIndex, SocketReadonlyIndex};
pub use op_heads::{DaemonOpHeadsStore, DaemonWorkspaces};
pub use op_store::DaemonOpStore;
pub use records::DaemonAliases;
pub use working_copy::{LockedSocketWorkingCopy, SocketWorkingCopy};

pub use workspace::{Client, DaemonRepository, NoWorkspaceSelected, SocketDataIndex};
