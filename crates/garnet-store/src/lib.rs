//! Object-store-backed storage for jj: commit backend, operation store and
//! per-workspace operation heads.

pub mod aliases;
pub mod backend;
mod catalog;
pub mod files;
pub mod history;
pub mod ids;
pub mod index;
pub mod local;
pub mod mmap_store;
pub mod native;
pub mod odb;
pub mod op_heads;
pub mod op_store;
pub mod workspaces;

mod redb_store;
pub mod remote;
pub mod repository;
pub mod session;
pub mod watch;
pub mod workspace_archive;

mod archive;
pub mod content_archive;
pub mod git_metadata;
pub mod git_projection;
pub mod gitfmt;
pub mod op_archive;

pub use aliases::S3Aliases;
pub use backend::S3Backend;
pub use ids::{InvalidWorkspaceId, RecordId, WorkspaceId};
pub use mmap_store::MappableObjectStore;
pub use op_heads::S3OpHeadsStore;
pub use op_store::S3OpStore;
pub use remote::Remote;
pub use repository::{StoreRepository, open};

/// An entry of a store's workspace catalog.
pub type WorkspaceInfo = garnet_core::WorkspaceInfo<WorkspaceId>;
/// Selects entries of a store's workspace catalog.
pub type WorkspaceFilter = garnet_core::WorkspaceFilter<WorkspaceId>;
/// A listing of a store's workspace catalog.
pub type WorkspaceStream<'a> = garnet_core::WorkspaceStream<'a, WorkspaceId>;
