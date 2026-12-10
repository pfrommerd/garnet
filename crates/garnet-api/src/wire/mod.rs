//! Types that cross the sockets, and their conversions to jj's types.

pub mod revset;

use std::error::Error;

use jj_lib::backend;
use jj_lib::backend::BackendError;
use jj_lib::backend::ChangeId;
use jj_lib::backend::CommitId;
use jj_lib::backend::CopyId;
use jj_lib::backend::FileId;
use jj_lib::backend::MillisSinceEpoch;
use jj_lib::backend::SecureSig;
use jj_lib::backend::SymlinkId;
use jj_lib::backend::TreeId;
use jj_lib::backend::TreeValue;
use jj_lib::conflict_labels::ConflictLabels;
use jj_lib::merge::Merge;
use jj_lib::merged_tree::MergedTree;
use jj_lib::object_id::ObjectId;
use jj_lib::op_store;
use jj_lib::op_store::OpStoreError;
use jj_lib::repo_path::RepoPath;
use jj_lib::repo_path::RepoPathBuf;
use jj_lib::repo_path::RepoPathComponentBuf;
use jj_lib::store::Store;
use serde::Deserialize;
use serde::Serialize;
use std::sync::Arc;

pub type ApiResult<T> = Result<T, ApiError>;

/// An error reported by the daemon, or a failure to reach it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
pub enum ApiError {
    #[error("Object {hash} of type {object_type} not found")]
    NotFound { object_type: String, hash: String },
    #[error("{0}")]
    Unsupported(String),
    #[error("The daemon speaks protocol version {daemon}, this client speaks {client}")]
    ProtocolMismatch { daemon: u32, client: u32 },
    #[error("The working-copy lock is not held by this connection")]
    LockNotHeld,
    #[error("The mounted workspace changed; reconnect and retry the command")]
    WorkspaceChanged,
    #[error("Malformed request: {0}")]
    Malformed(String),
    #[error("{0}")]
    Other(String),
    #[error("Lost the connection to the mount daemon: {0}")]
    Transport(String),
}

/// Renders an error and its sources on one line, since only text crosses the
/// socket.
pub fn error_chain(err: &(dyn Error + 'static)) -> String {
    let mut text = err.to_string();
    let mut source = err.source();
    while let Some(err) = source {
        text.push_str(": ");
        text.push_str(&err.to_string());
        source = err.source();
    }
    text
}

impl ApiError {
    pub fn other(err: impl Error + 'static) -> Self {
        Self::Other(error_chain(&err))
    }

    pub fn malformed(err: impl std::fmt::Display) -> Self {
        Self::Malformed(err.to_string())
    }
}

impl From<BackendError> for ApiError {
    fn from(err: BackendError) -> Self {
        match err {
            BackendError::ObjectNotFound {
                object_type, hash, ..
            } => Self::NotFound { object_type, hash },
            BackendError::Unsupported(message) => Self::Unsupported(message),
            err => Self::other(err),
        }
    }
}

impl From<OpStoreError> for ApiError {
    fn from(err: OpStoreError) -> Self {
        match err {
            OpStoreError::ObjectNotFound {
                object_type, hash, ..
            } => Self::NotFound { object_type, hash },
            err => Self::other(err),
        }
    }
}

impl From<ApiError> for BackendError {
    fn from(err: ApiError) -> Self {
        match err {
            ApiError::NotFound { object_type, hash } => Self::ObjectNotFound {
                object_type,
                hash,
                source: None,
            },
            ApiError::Unsupported(message) => Self::Unsupported(message),
            err => Self::Other(err.into()),
        }
    }
}

impl From<ApiError> for OpStoreError {
    fn from(err: ApiError) -> Self {
        match err {
            ApiError::NotFound { object_type, hash } => Self::ObjectNotFound {
                object_type,
                hash,
                source: None,
            },
            err => Self::Other(err.into()),
        }
    }
}

/// An object id of any kind, as raw bytes.
#[derive(Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Id(#[serde(with = "serde_bytes")] pub Vec<u8>);

impl std::fmt::Debug for Id {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for byte in &self.0 {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

impl Id {
    pub fn of(id: &impl ObjectId) -> Self {
        Self(id.to_bytes())
    }

    pub fn commit(&self) -> CommitId {
        CommitId::from_bytes(&self.0)
    }

    pub fn change(&self) -> ChangeId {
        ChangeId::from_bytes(&self.0)
    }

    pub fn tree(&self) -> TreeId {
        TreeId::from_bytes(&self.0)
    }

    pub fn file(&self) -> FileId {
        FileId::from_bytes(&self.0)
    }

    pub fn symlink(&self) -> SymlinkId {
        SymlinkId::from_bytes(&self.0)
    }

    pub fn operation(&self) -> op_store::OperationId {
        op_store::OperationId::from_bytes(&self.0)
    }

    pub fn view(&self) -> op_store::ViewId {
        op_store::ViewId::from_bytes(&self.0)
    }
}

/// What a client learns from the repository's `hello`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepositoryInfo {
    pub store_url: String,
    pub protocol_version: u32,
    pub server_version: String,
    /// Opaque namespace for client-owned configuration and scratch data.
    pub cache_key: [u8; 32],
    pub root_commit_id: Id,
    pub root_change_id: Id,
    pub empty_tree_id: Id,
    pub root_operation_id: Id,
    /// How many requests the server is happy to serve at once.
    pub concurrency: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireTimestamp {
    pub millis: i64,
    pub tz_offset: i32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireSignature {
    pub name: String,
    pub email: String,
    pub timestamp: WireTimestamp,
}

impl From<&backend::Signature> for WireSignature {
    fn from(signature: &backend::Signature) -> Self {
        Self {
            name: signature.name.clone(),
            email: signature.email.clone(),
            timestamp: WireTimestamp {
                millis: signature.timestamp.timestamp.0,
                tz_offset: signature.timestamp.tz_offset,
            },
        }
    }
}

impl From<WireSignature> for backend::Signature {
    fn from(signature: WireSignature) -> Self {
        Self {
            name: signature.name,
            email: signature.email,
            timestamp: backend::Timestamp {
                timestamp: MillisSinceEpoch(signature.timestamp.millis),
                tz_offset: signature.timestamp.tz_offset,
            },
        }
    }
}

/// A jj commit object.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireCommit {
    pub parents: Vec<Id>,
    pub predecessors: Vec<Id>,
    /// Tree ids as a flattened merge: one id when resolved, otherwise
    /// alternating sides and bases.
    pub root_tree: Vec<Id>,
    pub conflict_labels: Vec<String>,
    pub change_id: Id,
    pub description: String,
    pub author: WireSignature,
    pub committer: WireSignature,
    /// Signed data and signature.
    pub secure_sig: Option<(serde_bytes::ByteBuf, serde_bytes::ByteBuf)>,
}

fn merge_from_vec<T>(values: Vec<T>, what: &str) -> ApiResult<Merge<T>> {
    if values.len() % 2 == 0 {
        return Err(ApiError::Malformed(format!(
            "{what} has an even number of terms"
        )));
    }
    Ok(Merge::from_vec(values))
}

impl From<&backend::Commit> for WireCommit {
    fn from(commit: &backend::Commit) -> Self {
        Self {
            parents: commit.parents.iter().map(Id::of).collect(),
            predecessors: commit.predecessors.iter().map(Id::of).collect(),
            root_tree: commit.root_tree.iter().map(Id::of).collect(),
            conflict_labels: commit.conflict_labels.iter().cloned().collect(),
            change_id: Id::of(&commit.change_id),
            description: commit.description.clone(),
            author: (&commit.author).into(),
            committer: (&commit.committer).into(),
            secure_sig: commit.secure_sig.as_ref().map(|sig| {
                (
                    serde_bytes::ByteBuf::from(sig.data.clone()),
                    serde_bytes::ByteBuf::from(sig.sig.clone()),
                )
            }),
        }
    }
}

impl TryFrom<WireCommit> for backend::Commit {
    type Error = ApiError;

    fn try_from(commit: WireCommit) -> ApiResult<Self> {
        let root_tree = commit.root_tree.iter().map(Id::tree).collect();
        Ok(Self {
            parents: commit.parents.iter().map(Id::commit).collect(),
            predecessors: commit.predecessors.iter().map(Id::commit).collect(),
            root_tree: merge_from_vec(root_tree, "commit tree")?,
            conflict_labels: merge_from_vec(commit.conflict_labels, "commit conflict labels")?,
            change_id: commit.change_id.change(),
            description: commit.description,
            author: commit.author.into(),
            committer: commit.committer.into(),
            secure_sig: commit.secure_sig.map(|(data, sig)| SecureSig {
                data: data.into_vec(),
                sig: sig.into_vec(),
            }),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WireTreeValue {
    File {
        id: Id,
        executable: bool,
        copy_id: Id,
    },
    Symlink(Id),
    Tree(Id),
    GitSubmodule(Id),
}

/// One directory of a jj tree: sorted `(name, value)` entries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireTree {
    pub entries: Vec<(String, WireTreeValue)>,
}

impl From<&backend::Tree> for WireTree {
    fn from(tree: &backend::Tree) -> Self {
        let entries = tree
            .entries()
            .map(|entry| {
                let value = match entry.value() {
                    TreeValue::File {
                        id,
                        executable,
                        copy_id,
                    } => WireTreeValue::File {
                        id: Id::of(id),
                        executable: *executable,
                        copy_id: Id::of(copy_id),
                    },
                    TreeValue::Symlink(id) => WireTreeValue::Symlink(Id::of(id)),
                    TreeValue::Tree(id) => WireTreeValue::Tree(Id::of(id)),
                    TreeValue::GitSubmodule(id) => WireTreeValue::GitSubmodule(Id::of(id)),
                };
                (entry.name().as_internal_str().to_owned(), value)
            })
            .collect();
        Self { entries }
    }
}

impl TryFrom<WireTree> for backend::Tree {
    type Error = ApiError;

    fn try_from(tree: WireTree) -> ApiResult<Self> {
        let mut entries = Vec::with_capacity(tree.entries.len());
        for (name, value) in tree.entries {
            let name = RepoPathComponentBuf::new(name).map_err(ApiError::malformed)?;
            let value = match value {
                WireTreeValue::File {
                    id,
                    executable,
                    copy_id,
                } => TreeValue::File {
                    id: id.file(),
                    executable,
                    copy_id: CopyId::from_bytes(&copy_id.0),
                },
                WireTreeValue::Symlink(id) => TreeValue::Symlink(id.symlink()),
                WireTreeValue::Tree(id) => TreeValue::Tree(id.tree()),
                WireTreeValue::GitSubmodule(id) => TreeValue::GitSubmodule(id.commit()),
            };
            entries.push((name, value));
        }
        if !entries.is_sorted_by(|a, b| a.0 < b.0) {
            return Err(ApiError::Malformed("tree entries are not sorted".into()));
        }
        Ok(Self::from_sorted_entries(entries))
    }
}

/// The start of an id: packed bytes, a half byte in the high nibble of the
/// last, and how many hex digits of them count.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WirePrefix {
    #[serde(with = "serde_bytes")]
    pub bytes: Vec<u8>,
    pub digits: u32,
}

impl WirePrefix {
    pub fn of(prefix: &impl garnet_core::Prefix) -> Self {
        Self {
            bytes: prefix.bytes().to_vec(),
            digits: prefix.digits() as u32,
        }
    }

    pub fn from_jj(prefix: &jj_lib::object_id::HexPrefix) -> Self {
        Self {
            bytes: prefix.min_prefix_bytes().to_vec(),
            digits: prefix.hex().len() as u32,
        }
    }

    /// The prefix in a store's own type, which checks it.
    pub fn to<P: garnet_core::Prefix>(&self) -> ApiResult<P> {
        P::from_bytes(&self.bytes, self.digits as usize).map_err(ApiError::malformed)
    }

    pub fn to_jj(&self) -> ApiResult<jj_lib::object_id::HexPrefix> {
        let digits = self.digits as usize;
        let hex = jj_lib::object_id::HexPrefix::from_bytes(&self.bytes).hex();
        (self.bytes.len() == digits.div_ceil(2))
            .then(|| jj_lib::object_id::HexPrefix::try_from_hex(&hex[..digits]))
            .flatten()
            .ok_or_else(|| ApiError::Malformed("invalid id prefix".into()))
    }
}

/// Result of resolving an operation id prefix.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PrefixMatch {
    None,
    Single(Id),
    Ambiguous,
}

/// A possibly conflicted root tree with its conflict labels.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TreeState {
    pub tree_ids: Vec<Id>,
    pub labels: Vec<String>,
}

impl From<&MergedTree> for TreeState {
    fn from(tree: &MergedTree) -> Self {
        Self {
            tree_ids: tree.tree_ids().iter().map(Id::of).collect(),
            labels: tree.labels().as_slice().to_vec(),
        }
    }
}

impl TreeState {
    pub fn to_merged_tree(&self, store: &Arc<Store>) -> ApiResult<MergedTree> {
        let ids = self.tree_ids.iter().map(Id::tree).collect();
        Ok(MergedTree::new(
            store.clone(),
            merge_from_vec(ids, "working-copy tree")?,
            ConflictLabels::from_vec(self.labels.clone()),
        ))
    }
}

impl<T: garnet_core::JjId<TreeId>> From<garnet_core::CheckoutTree<T>> for TreeState {
    fn from(tree: garnet_core::CheckoutTree<T>) -> Self {
        Self {
            tree_ids: tree.tree.into_iter().map(|id| Id::of(id.as_jj())).collect(),
            labels: tree.conflict_labels,
        }
    }
}

impl TreeState {
    pub fn into_checkout<T: garnet_core::JjId<TreeId>>(
        self,
    ) -> ApiResult<garnet_core::CheckoutTree<T>> {
        let ids = self
            .tree_ids
            .iter()
            .map(|id| T::from_jj(id.tree()))
            .collect();
        Ok(garnet_core::CheckoutTree {
            tree: merge_from_vec(ids, "working-copy tree")?,
            conflict_labels: self.labels,
        })
    }
}

/// A checkout's recorded workspace, operation and base tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkingCopyState {
    /// Absent while the checkout serves no workspace.
    pub workspace: Option<garnet_store::WorkspaceId>,
    pub workspace_name: String,
    pub operation_id: Id,
    pub tree: TreeState,
    /// The checkout is pinned to `operation_id` and cannot be changed.
    pub detached: bool,
}

/// An index a connection holds open on the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum IndexRef {
    Readonly(u64),
    Mutable(u64),
}

/// Anything a connection holds open on the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Handle {
    Index(IndexRef),
    Revset(u64),
    Cursor(u64),
}

/// A question an index answers in one message.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum IndexQuery {
    ShortestCommitPrefix(Id),
    ResolveCommitPrefix(WirePrefix),
    Has(Id),
    IsAncestor(Id, Id),
    CommonAncestors(Vec<Id>, Vec<Id>),
    AllHeadsForGc,
    Heads(Vec<Id>),
    ChangedPaths(Id),
    Predecessors(Id),
    LastChange {
        at: Id,
        path: String,
        kind: garnet_core::graph_index::Origin,
    },
    /// One page of the last changes of the children of `dir`, in name order.
    LastChangesIn {
        at: Id,
        dir: String,
        kind: garnet_core::graph_index::Origin,
        after: Option<String>,
        limit: u32,
    },
    /// Change ids are resolved among the ancestors of `heads`.
    ResolveChangePrefix {
        heads: Vec<Id>,
        prefix: WirePrefix,
    },
    ShortestChangePrefix {
        heads: Vec<Id>,
        change: Id,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum IndexAnswer {
    Len(usize),
    Bool(bool),
    Prefix(PrefixMatch),
    Commits(Vec<Id>),
    MaybeCommit(Option<Id>),
    Paths(Option<Vec<String>>),
    Evolution(Option<WireEvolution>),
    Entries(Vec<(String, Id)>),
    Change(ChangeMatch),
}

/// Result of resolving a change id prefix.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ChangeMatch {
    None,
    /// The commits of the change, each with whether it is visible.
    Single(Vec<(Id, bool)>),
    Ambiguous,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WireEvolution {
    pub commit: Id,
    pub predecessors: Vec<Id>,
    pub operation: Option<Id>,
    pub order: u64,
}

/// Which of a revset's streams a cursor reads.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub enum RevsetStream {
    Commits,
    CommitChanges,
    Graph,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub enum WireEdge {
    Missing,
    Direct,
    Indirect,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum RevsetItems {
    Commits(Vec<Id>),
    CommitChanges(Vec<(Id, Id)>),
    Graph(Vec<(Id, Vec<(Id, WireEdge)>)>),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RevsetPage {
    pub items: RevsetItems,
    /// The stream ended and its cursor is gone.
    pub done: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum RevsetQuestion {
    IsEmpty,
    CountEstimate,
    Contains(Id),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum RevsetAnswer {
    Bool(bool),
    Count(usize, Option<usize>),
}

/// Counts of paths a checkout changed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckoutCounts {
    pub updated_files: u32,
    pub added_files: u32,
    pub removed_files: u32,
    pub skipped_files: u32,
}

/// Encodes a repo path for the wire.
pub fn path_to_wire(path: &RepoPath) -> String {
    path.as_internal_file_string().to_owned()
}

/// Decodes a repo path from the wire.
pub fn path_from_wire(path: &str) -> ApiResult<RepoPathBuf> {
    RepoPathBuf::from_internal_string(path).map_err(ApiError::malformed)
}

/// Milliseconds since the Unix epoch, for the `keep_newer` argument of gc.
pub fn millis_since_epoch(time: std::time::SystemTime) -> u64 {
    time.duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

pub fn time_from_millis(millis: u64) -> std::time::SystemTime {
    std::time::UNIX_EPOCH + std::time::Duration::from_millis(millis)
}

/// Serde representations of jj objects for tarpc. The on-disk archive envelope
/// and rkyv layout are not part of the wire protocol.
#[serde_with::serde_as]
#[derive(Debug, Serialize, Deserialize)]
pub struct WireView(
    #[serde_as(as = "serde_with::TryFromInto<garnet_store::op_archive::StoredView>")]
    pub  op_store::View,
);

#[serde_with::serde_as]
#[derive(Debug, Serialize, Deserialize)]
pub struct WireOperation(
    #[serde_as(as = "serde_with::TryFromInto<garnet_store::op_archive::StoredOperation>")]
    pub  op_store::Operation,
);
