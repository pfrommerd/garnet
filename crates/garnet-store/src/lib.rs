//! Object-store-backed storage for jj: commit backend, operation store and
//! per-workspace operation heads.

pub mod aliases;
pub mod backend;
mod catalog;
pub mod checkout_edit;
pub mod data_index;
pub mod file_edit;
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
pub use mmap_store::MappableObjectStore;
pub use op_heads::S3OpHeadsStore;
pub use op_store::S3OpStore;
pub use remote::Remote;
