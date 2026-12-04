//! The RPC service a mount daemon exposes.

use garnet_repo::native::{HistoryId, MetaId, Metadata};
use garnet_repo::records::{DirectoryIndex, DirectoryQuery, DirectoryRow, RecordId};
use serde_bytes::ByteBuf;

use crate::wire::ApiResult;
use crate::wire::CheckoutCounts;
use crate::wire::DaemonInfo;
use crate::wire::Id;
use crate::wire::PrefixMatch;
use crate::wire::TreeState;
use crate::wire::WireCommit;
use crate::wire::WorkingCopyState;
use crate::wire::{WireOperation, WireTree, WireView};

/// Everything a client can ask of a mount daemon.
///
/// The calls fall into four groups that mirror jj-lib's traits: the commit
/// backend, the operation store, the operation heads, and the working copy
/// (the `wc_*` calls).
///
/// Paths are jj's internal repo-path strings (`dir/file`, empty for the
/// root). Views and operations use serde wire wrappers.
#[tarpc::service]
pub trait Daemon {
    /// Keep hello first so clients and daemons can negotiate the protocol
    /// before exchanging any version-specific message.
    async fn hello(protocol_version: u32) -> ApiResult<DaemonInfo>;
    async fn edit_checkout(
        workspace: garnet_repo::WorkspaceId,
        edit: garnet_repo::checkout_edit::Edit,
    ) -> ApiResult<garnet_repo::checkout_edit::Updated>;
    async fn edit_file(
        workspace: garnet_repo::WorkspaceId,
        edit: garnet_repo::file_edit::FileEdit,
    ) -> ApiResult<garnet_repo::file_edit::Saved>;
    async fn search_files(
        scope: garnet_repo::session::Heads,
        query: garnet_repo::search::FileQuery,
    ) -> ApiResult<garnet_repo::search::Page<garnet_repo::search::FileHit>>;
    async fn search_commits(
        scope: garnet_repo::session::Heads,
        query: garnet_repo::search::CommitQuery,
    ) -> ApiResult<garnet_repo::search::Page<garnet_repo::search::CommitHit>>;
    async fn ensure_index(op: Id) -> ApiResult<()>;
    async fn index_snapshot(op: Id, cached: Vec<String>) -> ApiResult<crate::wire::IndexSnapshot>;
    async fn index_admin(
        op: Id,
        action: garnet_repo::index::IndexAction,
    ) -> ApiResult<garnet_repo::index::IndexStats>;

    // Commit backend.
    async fn read_file(path: String, id: Id) -> ApiResult<ByteBuf>;
    async fn write_file(path: String, contents: ByteBuf) -> ApiResult<Id>;
    async fn write_blob_from_base(base: garnet_repo::BlobId, contents: ByteBuf) -> ApiResult<Id>;
    async fn read_symlink(path: String, id: Id) -> ApiResult<String>;
    async fn write_symlink(path: String, target: String) -> ApiResult<Id>;
    async fn read_tree(path: String, id: Id) -> ApiResult<WireTree>;
    async fn write_tree(path: String, tree: WireTree) -> ApiResult<Id>;
    async fn write_tree_from_base(tree: WireTree, base: Id) -> ApiResult<Id>;
    async fn read_commit(id: Id) -> ApiResult<WireCommit>;
    /// Returns the bytes a signature for `commit` must cover. Signing keys
    /// stay with the client: it signs these bytes and passes the result to
    /// `write_commit`.
    async fn commit_signing_data(commit: WireCommit) -> ApiResult<ByteBuf>;
    /// Preserve an external commit, including its original signature, independently of local signing.
    async fn import_commit(commit: WireCommit) -> ApiResult<(Id, WireCommit)>;
    /// Writes a commit and returns its id and the commit as stored.
    async fn write_commit(
        commit: WireCommit,
        signature: Option<ByteBuf>,
    ) -> ApiResult<(Id, WireCommit)>;
    async fn backend_gc(heads: Vec<Id>, keep_newer_millis: u64) -> ApiResult<()>;

    // Operation store.
    async fn read_view(id: Id) -> ApiResult<WireView>;
    async fn write_view(view: WireView) -> ApiResult<Id>;
    async fn read_operation(id: Id) -> ApiResult<WireOperation>;
    async fn write_operation(operation: WireOperation) -> ApiResult<Id>;
    async fn resolve_operation_id_prefix(hex_prefix: String) -> ApiResult<PrefixMatch>;
    async fn op_store_gc(head_ids: Vec<Id>, keep_newer_millis: u64) -> ApiResult<()>;

    // Operation heads of this workspace's log.
    async fn get_op_heads(heads: garnet_repo::session::Heads) -> ApiResult<Vec<Id>>;
    async fn update_op_heads(
        heads: garnet_repo::session::Heads,
        old_ids: Vec<Id>,
        new_id: Id,
    ) -> ApiResult<()>;

    /// Management requests operate on the mount, not on jj's working copy.
    async fn list_workspaces(store: Option<String>) -> ApiResult<Vec<garnet_repo::WorkspaceInfo>>;
    async fn switch_workspace(
        id: garnet_repo::WorkspaceId,
        store: Option<String>,
        revision: Option<String>,
    ) -> ApiResult<garnet_repo::WorkspaceInfo>;
    async fn fork_workspace(
        name: String,
        from: garnet_repo::WorkspaceId,
    ) -> ApiResult<garnet_repo::WorkspaceInfo>;
    async fn create_workspace(name: String) -> ApiResult<garnet_repo::WorkspaceInfo>;
    async fn abandon_workspace(target: garnet_repo::WorkspaceId) -> ApiResult<()>;

    async fn read_directory(
        index: DirectoryIndex,
        id: RecordId,
        query: DirectoryQuery,
    ) -> ApiResult<Vec<DirectoryRow>>;
    async fn write_history(
        rows: Vec<DirectoryRow>,
        base: Option<HistoryId>,
    ) -> ApiResult<HistoryId>;
    async fn read_meta(id: MetaId) -> ApiResult<Metadata>;
    async fn resolve_alias(ns: String, fmt: String, key: String) -> ApiResult<Option<RecordId>>;
    async fn reverse_alias(ns: String, fmt: String, id: RecordId) -> ApiResult<Option<String>>;
    async fn register_alias(
        ns: String,
        fmt: String,
        key: String,
        id: RecordId,
        reverse: bool,
    ) -> ApiResult<()>;

    // Working copy. Everything but `wc_state` and `wc_lock` requires the
    // lock, which belongs to the connection and is released when the
    // connection closes.
    /// The operation and base tree recorded for the mount.
    async fn wc_state() -> ApiResult<WorkingCopyState>;
    /// Waits for the working-copy lock and returns the state at that moment.
    async fn wc_lock() -> ApiResult<WorkingCopyState>;
    /// Flushes pending writes and returns the tree of the mounted files.
    async fn wc_snapshot() -> ApiResult<TreeState>;
    /// Makes the mount show `commit_id`'s tree.
    async fn wc_check_out(commit_id: Id) -> ApiResult<CheckoutCounts>;
    /// Records `commit_id`'s tree as the base without changing any file.
    async fn wc_reset(commit_id: Id) -> ApiResult<()>;
    async fn wc_rename_workspace(name: String) -> ApiResult<()>;
    /// Records the operation the working copy now corresponds to and
    /// releases the lock.
    async fn wc_finish(operation_id: Id) -> ApiResult<()>;
    /// Releases the lock without recording anything.
    async fn wc_unlock() -> ApiResult<()>;

    /// Takes a final snapshot, unmounts and exits.
    async fn shutdown() -> ApiResult<()>;
}
