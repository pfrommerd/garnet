//! The client side of the daemon interface, as jj-lib trait implementations.
//!
//! [`Client::connect`] is the entry point for a command line: given
//! a directory inside a mount, it connects to the daemon and builds a jj
//! `Workspace` whose stores and working copy all forward to it.

mod backend;
mod connection;
mod index;
mod op_heads;
mod op_store;
mod records;
mod working_copy;
mod workspace;

pub use backend::DaemonBackend;
pub use connection::Connection;
pub use index::SocketIndex;
pub use op_heads::{DaemonOpHeadsStore, DaemonWorkspaces};
pub use op_store::DaemonOpStore;
pub use records::DaemonAliases;
pub use working_copy::DaemonWorkingCopy;
pub use working_copy::LockedDaemonWorkingCopy;

pub use workspace::{Client, DaemonRepository, NoWorkspaceSelected, SocketDataIndex};
