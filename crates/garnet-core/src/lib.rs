//! Garnet's repository contracts: what a store must provide, the objects it
//! holds, and how jj is given access to it. Implementations live elsewhere.

mod aliases;
mod backend;
pub mod data_index;
pub mod graph_index;
mod heads;
mod ids;
mod jj;
pub mod objects;
mod operations;
mod repository;
pub mod revset;
mod working_copy;
mod workspaces;

pub use aliases::AliasStore;
pub use backend::{Backend, FileReader, FileWriter, MappedFile};
pub use heads::{
    HeadEvent, HeadLog, HeadSubscription, HeadsHandle, RootHeads, WatchableOpHeadsStore,
};
pub use ids::{Id, IdPrefix, InvalidWorkspaceId, Prefix, RecordId, WorkspaceId};
pub use jj::{
    Jj, JjBackend, JjCheckout, JjId, JjOperationStore, JjWorkingCopy, RepositoryExt,
    loader as jj_loader,
};
pub use objects::{Commit, Operation, Tree, TreeValue};
pub use operations::OperationStore;
pub use repository::{CompositeRepository, Repository};
pub use revset::Revset;
pub use working_copy::{
    CheckoutStats, CheckoutTree, LockedWorkingCopy, StateOf, WorkingCopy, WorkingCopyState,
};
pub use workspaces::{
    CreateMode, RoutedWorkspaces, WorkspaceAlreadyExists, WorkspaceFilter, WorkspaceInfo,
    WorkspaceKey, WorkspaceManager, WorkspaceManagerExt, WorkspaceStream,
};

pub type Error = Box<dyn std::error::Error + Send + Sync>;
pub type Result<T> = std::result::Result<T, Error>;
