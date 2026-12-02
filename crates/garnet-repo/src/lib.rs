//! Repository objects and independently advancing workspace head logs.

mod jj;
mod raw;
pub use jj::blob_reference;
pub use raw::{BlobId, RawBackend, RawBlob};

use std::sync::Arc;

use async_trait::async_trait;
use futures::stream::BoxStream;
use jj_lib::backend::Backend;
use jj_lib::index_store::IndexStore;
use jj_lib::op_heads_store::OpHeadsStore;
use jj_lib::op_store::OpStore;
use jj_lib::submodule_store::SubmoduleStore;

pub use jj::{LoaderStores, checkout_path, repo_loader};

pub type Error = Box<dyn std::error::Error + Send + Sync>;
pub type Result<T> = std::result::Result<T, Error>;
pub type RepositoryHandle = Arc<dyn Repository>;
pub type WorkspaceHandle = Arc<dyn Workspace>;
pub type HeadSubscription = BoxStream<'static, HeadEvent>;

/// A distinct workspace identity with jj's 16-byte ChangeId text format.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(try_from = "String", into = "String")]
pub struct WorkspaceId([u8; 16]);

impl From<[u8; 16]> for WorkspaceId {
    fn from(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }
}

impl From<WorkspaceId> for jj_lib::backend::ChangeId {
    fn from(id: WorkspaceId) -> Self {
        Self::new(id.0.to_vec())
    }
}

impl TryFrom<jj_lib::backend::ChangeId> for WorkspaceId {
    type Error = InvalidWorkspaceId;
    fn try_from(id: jj_lib::backend::ChangeId) -> std::result::Result<Self, Self::Error> {
        use jj_lib::object_id::ObjectId as _;
        id.as_bytes()
            .try_into()
            .map(Self)
            .map_err(|_| InvalidWorkspaceId)
    }
}

#[derive(Debug, thiserror::Error)]
#[error("Expected a full workspace ID (32 reverse-hex digits, k–z)")]
pub struct InvalidWorkspaceId;

impl std::fmt::Display for WorkspaceId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&jj_lib::backend::ChangeId::from(*self).reverse_hex())
    }
}

impl std::str::FromStr for WorkspaceId {
    type Err = InvalidWorkspaceId;
    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        jj_lib::backend::ChangeId::try_from_reverse_hex(value)
            .ok_or(InvalidWorkspaceId)?
            .try_into()
    }
}

impl TryFrom<String> for WorkspaceId {
    type Error = InvalidWorkspaceId;
    fn try_from(value: String) -> std::result::Result<Self, Self::Error> {
        value.parse()
    }
}

impl From<WorkspaceId> for String {
    fn from(id: WorkspaceId) -> Self {
        id.to_string()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct WorkspaceInfo {
    pub id: WorkspaceId,
    pub name: String,
    pub reachable: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeadEvent {
    Changed,
    /// Notifications may have been lost. Re-read the authoritative head set.
    ResyncRequired,
}

#[async_trait]
pub trait WatchableOpHeadsStore: OpHeadsStore {
    /// Registers before returning. Callers must read the initial heads after
    /// registration. `None` means unsupported, never a polling fallback.
    async fn subscribe(&self) -> Result<Option<HeadSubscription>>;
}

pub trait Workspace: WatchableOpHeadsStore {
    fn id(&self) -> &WorkspaceId;
    /// Local replicas keep jj writes in their prepared store until publication.
    fn local_stores(&self) -> Option<LoaderStores> {
        None
    }
}

#[async_trait]
pub trait Repository: RawBackend + Backend + OpStore + IndexStore + SubmoduleStore {
    async fn list_workspaces(&self) -> Result<Vec<WorkspaceInfo>>;
    /// Open a workspace head log without changing repository identity.
    async fn open_workspace(&self, id: &WorkspaceId) -> Result<WorkspaceHandle>;

    /// jj requires its backend by Box, unlike its other stores. Preserve the
    /// concrete backend when boxing it.
    fn boxed_backend(&self) -> Box<dyn Backend>;
}
