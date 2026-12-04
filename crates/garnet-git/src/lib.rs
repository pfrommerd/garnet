//! Sync native Garnet commits with SHA-1 and SHA-256 Git repositories.

mod import_metadata;
mod network;
pub mod scratch;
pub mod sync;
mod translate;

pub use scratch::GitBridge;
pub use sync::GitSyncError;
