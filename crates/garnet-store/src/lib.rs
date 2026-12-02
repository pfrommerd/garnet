//! Object-store-backed storage for jj: commit backend, operation store and
//! per-workspace operation heads.

pub mod backend;
pub mod gitfmt;
pub mod local;
pub mod odb;
pub mod op_heads;
pub mod op_proto;
pub mod op_store;
pub mod remote;

pub use backend::GarnetBackend;
pub use op_heads::GarnetOpHeadsStore;
pub use op_store::GarnetOpStore;
pub use remote::Remote;
