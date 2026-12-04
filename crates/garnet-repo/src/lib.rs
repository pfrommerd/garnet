//! Repository objects and independently advancing workspace head logs.

pub mod checkout_edit;
pub mod file_edit;
pub mod history;
pub mod index;
mod jj;
pub mod native;
mod raw;
pub mod records;
pub mod search;
pub mod session;
mod workspace;
mod workspaces;
pub use jj::blob_reference;
pub use raw::{BaseObjectWriter, BlobId, RawBackend, RawBlob};
pub use workspace::bind_workspace;
pub use workspaces::{CreateMode, WorkspaceAlreadyExists, WorkspaceProvider, WorkspaceRouter};

use std::sync::Arc;

use async_trait::async_trait;
use futures::stream::BoxStream;
use jj_lib::backend::Backend;
use jj_lib::index_store::IndexStore;
use jj_lib::op_heads_store::OpHeadsStore;
use jj_lib::op_store::OpStore;
use jj_lib::submodule_store::SubmoduleStore;

pub use jj::{LoaderStores, checkout_path, repo_loader, revision_settings};

pub type Error = Box<dyn std::error::Error + Send + Sync>;
pub type Result<T> = std::result::Result<T, Error>;
pub type RepositoryHandle = Arc<dyn Repository>;
/// Low-level head logs can live in a secondary store without repository objects.
pub type WorkspaceHeadsHandle = Arc<dyn WorkspaceHeads>;
pub type WorkspaceHandle = Arc<dyn Workspace>;

/// A repository session binds workspace identity to searchable repository objects.
pub trait Workspace: WorkspaceHeads + search::Search {
    fn scope(&self) -> session::Heads;
    fn working_copy_commit<'a>(
        &self,
        view: &'a jj_lib::op_store::View,
    ) -> Option<&'a jj_lib::backend::CommitId> {
        self.id().working_copy_commit(view)
    }
}
pub type HeadSubscription = BoxStream<'static, HeadEvent>;

/// A 16-byte workspace identity displayed in uppercase jj reverse hex.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(try_from = "String", into = "String")]
pub struct WorkspaceId([u8; 16]);

impl WorkspaceId {
    pub fn working_copy_commit(
        self,
        view: &jj_lib::op_store::View,
    ) -> Option<&jj_lib::backend::CommitId> {
        view.wc_commit_ids
            .get(jj_lib::ref_name::WorkspaceName::DEFAULT)
    }

    pub fn default_commit(
        self,
        view: &jj_lib::op_store::View,
    ) -> Result<&jj_lib::backend::CommitId> {
        self.working_copy_commit(view)
            .ok_or_else(|| "Workspace has no working-copy commit (@)".into())
    }
}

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
#[error("Expected a full workspace ID (32 uppercase reverse-hex digits, K–Z)")]
pub struct InvalidWorkspaceId;

impl std::fmt::Display for WorkspaceId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            &jj_lib::backend::ChangeId::from(*self)
                .reverse_hex()
                .to_ascii_uppercase(),
        )
    }
}

impl std::str::FromStr for WorkspaceId {
    type Err = InvalidWorkspaceId;
    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        if value.len() != 32 || !value.bytes().all(|b| (b'K'..=b'Z').contains(&b)) {
            return Err(InvalidWorkspaceId);
        }
        jj_lib::backend::ChangeId::try_from_reverse_hex(&value.to_ascii_lowercase())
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

/// Resolve a name or abbreviated ID against a catalog snapshot. Exact names
/// take precedence over prefixes; duplicate names still require an ID.
pub fn match_workspace(entries: &[WorkspaceInfo], selector: &str) -> Result<Option<WorkspaceId>> {
    if selector.is_empty() {
        return Ok(None);
    }
    let exact = entries.iter().any(|e| e.name == selector);
    let mut matches = entries.iter().filter(|e| {
        if exact {
            e.name == selector
        } else {
            e.name.starts_with(selector) || e.id.to_string().starts_with(selector)
        }
    });
    let id = matches.next().map(|e| e.id);
    if matches.next().is_some() {
        return Err(format!(
            "Workspace '{selector}' is ambiguous; use an ID from 'gn workspace list'"
        )
        .into());
    }
    Ok(id)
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

pub trait WorkspaceHeads: WatchableOpHeadsStore {
    fn id(&self) -> &WorkspaceId;
}

#[async_trait]
pub trait Repository:
    RawBackend + Backend + OpStore + IndexStore + SubmoduleStore + WorkspaceProvider
{
    /// jj requires its backend by Box, unlike its other stores. Preserve the
    /// concrete backend when boxing it.
    fn boxed_backend(&self) -> Box<dyn Backend>;
    fn commit_aliases(&self) -> Arc<dyn records::CommitAliases>;
}
