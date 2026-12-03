//! Sync native Garnet commits with SHA-1 and SHA-256 Git repositories.

pub mod scratch;
pub mod sync;
mod translate;

pub use scratch::GitBridge;
pub use sync::GitSyncError;
