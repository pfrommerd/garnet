//! Object-store-backed storage for jj: commit backend, operation store and
//! per-workspace operation heads.

mod archive;
pub mod backend;
pub mod content_archive;
pub mod gitfmt;
pub mod local;
pub mod mmap_store;
pub mod odb;
pub mod op_archive;
pub mod op_heads;
// Used by the daemon RPC only; the object store uses `op_archive`.
pub mod op_proto;
pub mod op_store;
pub mod remote;

pub use backend::GarnetBackend;
pub use mmap_store::MappableObjectStore;
pub use op_heads::GarnetOpHeadsStore;
pub use op_store::GarnetOpStore;
pub use remote::Remote;
