//! Types that cross the daemon socket, and their conversions to jj's types.

use std::error::Error;
use std::path::PathBuf;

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
use prost::Message as _;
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

/// What a client learns from `hello`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonInfo {
    pub protocol_version: u32,
    pub daemon_version: String,
    pub workspace_id: String,
    pub store_url: String,
    /// The daemon's local state directory. It holds the commit index, which
    /// clients on the same machine read and extend directly, and per-repo
    /// configuration.
    pub state_dir: PathBuf,
    pub commit_id_length: usize,
    pub change_id_length: usize,
    pub root_commit_id: Id,
    pub root_change_id: Id,
    pub empty_tree_id: Id,
    pub root_operation_id: Id,
    /// How many requests the daemon is happy to serve at once.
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

/// The mount's recorded workspace, operation and base tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkingCopyState {
    pub workspace_name: String,
    pub operation_id: Id,
    pub tree: TreeState,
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

pub fn view_to_wire(view: &op_store::View) -> serde_bytes::ByteBuf {
    serde_bytes::ByteBuf::from(garnet_store::op_proto::view_to_proto(view).encode_to_vec())
}

pub fn view_from_wire(data: &[u8]) -> ApiResult<op_store::View> {
    let proto = jj_lib::protos::simple_op_store::View::decode(data).map_err(ApiError::malformed)?;
    garnet_store::op_proto::view_from_proto(proto).map_err(ApiError::malformed)
}

pub fn operation_to_wire(operation: &op_store::Operation) -> serde_bytes::ByteBuf {
    serde_bytes::ByteBuf::from(
        garnet_store::op_proto::operation_to_proto(operation).encode_to_vec(),
    )
}

pub fn operation_from_wire(data: &[u8]) -> ApiResult<op_store::Operation> {
    let proto =
        jj_lib::protos::simple_op_store::Operation::decode(data).map_err(ApiError::malformed)?;
    garnet_store::op_proto::operation_from_proto(proto).map_err(ApiError::malformed)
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
