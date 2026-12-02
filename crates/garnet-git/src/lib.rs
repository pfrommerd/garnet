//! Sync between a Garnet store and a SHA-256 git remote, using libgit2.
//!
//! Object ids in the store are git SHA-256 ids, so no id mapping is needed:
//! pushing hands libgit2 an object database that reads straight from the
//! store, and fetching imports the received pack into the store.

mod odb_backend;
pub mod remotes;
pub mod scratch;
pub mod sync;

pub use scratch::GitBridge;
pub use sync::GitSyncError;
