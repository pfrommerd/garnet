//! The two RPC services: a repository, and the checkout of one workspace.

use garnet_core::RecordId;
use garnet_core::{WorkspaceFilter, WorkspaceId, WorkspaceInfo};
use garnet_store::native::Metadata;
use serde_bytes::ByteBuf;

use crate::wire::ApiResult;
use crate::wire::CheckoutCounts;
use crate::wire::Id;
use crate::wire::PrefixMatch;
use crate::wire::RepositoryInfo;
use crate::wire::TreeState;
use crate::wire::WireCommit;
use crate::wire::WorkingCopyState;
use crate::wire::revset::WireExpression;
use crate::wire::{Handle, IndexAnswer, IndexQuery, IndexRef};
use crate::wire::{RevsetAnswer, RevsetPage, RevsetQuestion, RevsetStream};
use crate::wire::{WireOperation, WireTree, WireView};

/// Everything a client can ask of a repository. The calls mirror the store
/// traits of `garnet-core` one group at a time: the commit backend, the
/// operation store, the workspace catalog and its head logs, aliases, search
/// and the commit index.
///
/// Paths are jj's internal repo-path strings (`dir/file`, empty for the
/// root). Views and operations use serde wire wrappers.
#[tarpc::service]
pub trait RepositoryApi {
    /// Keep hello first so both ends can negotiate the protocol before
    /// exchanging any version-specific message.
    async fn hello(protocol_version: u32) -> ApiResult<RepositoryInfo>;

    // Commit backend.
    async fn read_file(path: String, id: Id) -> ApiResult<ByteBuf>;
    async fn read_file_range(path: String, id: Id, offset: u64, len: u32) -> ApiResult<ByteBuf>;
    /// `like` names an earlier version whose storage may be reused.
    async fn write_file(path: String, like: Option<Id>, contents: ByteBuf) -> ApiResult<Id>;
    async fn read_symlink(path: String, id: Id) -> ApiResult<String>;
    async fn write_symlink(path: String, target: String) -> ApiResult<Id>;
    async fn read_tree(path: String, id: Id) -> ApiResult<WireTree>;
    async fn write_tree(path: String, tree: WireTree, like: Option<Id>) -> ApiResult<Id>;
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
    /// Authorship recorded beside a commit.
    async fn read_metadata(commit: Id) -> ApiResult<Option<Metadata>>;

    // Operation store.
    async fn read_view(id: Id) -> ApiResult<WireView>;
    async fn write_view(view: WireView) -> ApiResult<Id>;
    async fn read_operation(id: Id) -> ApiResult<WireOperation>;
    async fn write_operation(operation: WireOperation) -> ApiResult<Id>;
    async fn resolve_operation_id_prefix(hex_prefix: String) -> ApiResult<PrefixMatch>;
    async fn op_store_gc(head_ids: Vec<Id>, keep_newer_millis: u64) -> ApiResult<()>;

    // The head log of one workspace.
    async fn get_op_heads(workspace: WorkspaceId) -> ApiResult<Vec<Id>>;
    async fn update_op_heads(workspace: WorkspaceId, old_ids: Vec<Id>, new_id: Id)
    -> ApiResult<()>;
    /// Waits for the log's lock and returns a token for [`Self::unlock_op_heads`].
    /// The lock is released when the connection closes.
    async fn lock_op_heads(workspace: WorkspaceId) -> ApiResult<u64>;
    async fn unlock_op_heads(token: u64) -> ApiResult<()>;

    // Workspace catalog. Entries are in presentation order for `filter`.
    async fn list_workspaces(filter: WorkspaceFilter) -> ApiResult<Vec<WorkspaceInfo>>;
    /// With `open_existing`, a workspace that already has the name is returned as it is.
    async fn create_workspace(
        name: String,
        bases: Vec<Id>,
        open_existing: bool,
    ) -> ApiResult<WorkspaceInfo>;
    async fn fork_workspace(name: String, source: WorkspaceId) -> ApiResult<WorkspaceInfo>;
    async fn abandon_workspace(target: WorkspaceId) -> ApiResult<()>;

    // Aliases.
    async fn resolve_alias(ns: String, fmt: String, key: String) -> ApiResult<Option<RecordId>>;
    async fn reverse_alias(ns: String, fmt: String, id: RecordId) -> ApiResult<Option<String>>;
    async fn register_alias(
        ns: String,
        fmt: String,
        key: String,
        id: RecordId,
        reverse: bool,
    ) -> ApiResult<()>;

    /// One batch of a search. `operation` is the one to resolve the revset at;
    /// without it the workspace's head is used and the page reports which it was.
    async fn search(
        workspace: WorkspaceId,
        operation: Option<garnet_search::SearchOperationId>,
        query: garnet_search::SearchQuery,
    ) -> ApiResult<garnet_search::Page>;

    // Commit index. An index, a revset evaluated on one and a position in a
    // revset's stream are held open for the connection until released.
    async fn index_open(operation: Id) -> ApiResult<u64>;
    /// A mutable index starting from readonly index `base`.
    async fn index_start_modification(base: u64) -> ApiResult<u64>;
    async fn index_add_commit(index: u64, commit: Id) -> ApiResult<()>;
    async fn index_merge_in(index: u64, other: u64) -> ApiResult<()>;
    /// Stores mutable index `index` as the index of `operation`, consuming it,
    /// and returns the resulting readonly index.
    async fn index_write(index: u64, operation: Id) -> ApiResult<u64>;
    async fn index_query(index: IndexRef, query: IndexQuery) -> ApiResult<IndexAnswer>;
    async fn revset_evaluate(index: IndexRef, expression: WireExpression) -> ApiResult<u64>;
    async fn revset_query(revset: u64, question: RevsetQuestion) -> ApiResult<RevsetAnswer>;
    /// A cursor at the start of one of the revset's streams.
    async fn revset_stream(revset: u64, stream: RevsetStream) -> ApiResult<u64>;
    async fn revset_next(cursor: u64, limit: u32) -> ApiResult<RevsetPage>;
    async fn release(handle: Handle) -> ApiResult<()>;
    async fn index_admin(
        op: Id,
        action: garnet_store::index::IndexAction,
    ) -> ApiResult<garnet_store::index::IndexStats>;
}

/// Everything a client can ask of a checkout. Everything from `snapshot` to
/// `unlock` requires the lock, which belongs to the connection and is released
/// when the connection closes.
#[tarpc::service]
pub trait CheckoutApi {
    async fn hello(protocol_version: u32) -> ApiResult<()>;
    /// The workspace, operation and base tree recorded for the checkout.
    async fn state() -> ApiResult<WorkingCopyState>;
    /// Waits for the working-copy lock and returns the state at that moment.
    async fn lock() -> ApiResult<WorkingCopyState>;
    /// Flushes pending writes and returns the tree of the files.
    async fn snapshot() -> ApiResult<TreeState>;
    /// Makes the files show `commit`'s tree.
    async fn check_out(commit: Id) -> ApiResult<CheckoutCounts>;
    /// Records `commit`'s tree as the base without changing any file.
    async fn reset(commit: Id) -> ApiResult<()>;
    async fn rename_workspace(name: String) -> ApiResult<()>;
    /// Records the operation the working copy now corresponds to and
    /// releases the lock.
    async fn finish(operation: Id) -> ApiResult<()>;
    /// Releases the lock without recording anything.
    async fn unlock() -> ApiResult<()>;

    // The mount that shows the checkout.
    /// Workspaces of `store`, which need not be the one checked out.
    async fn list_workspaces(
        store: String,
        filter: WorkspaceFilter,
    ) -> ApiResult<Vec<WorkspaceInfo>>;
    async fn switch_workspace(
        id: WorkspaceId,
        store: Option<String>,
        revision: Option<String>,
    ) -> ApiResult<WorkspaceInfo>;
    /// Takes a final snapshot, unmounts and exits.
    async fn shutdown() -> ApiResult<()>;
}
