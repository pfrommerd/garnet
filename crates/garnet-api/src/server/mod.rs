//! The serving side of both sockets, for any repository and any working copy.
//!
//! Each function here serves one accepted connection until it closes. Who may
//! connect, and which repository or checkout a connection gets, is decided by
//! whoever accepts it.

mod checkout;
mod index;
mod repository;

use std::sync::Arc;

use futures::StreamExt as _;
use garnet_core::{AliasStore, HeadLog, JjCheckout, JjId, RepositoryExt, WorkspaceManager};
use garnet_store::WorkspaceId;
use garnet_store::index::{IndexAction, IndexStats};
use garnet_store::{WorkspaceFilter, WorkspaceInfo};
use jj_lib::op_store::OperationId;
use tarpc::server::{BaseChannel, Channel as _};
use tokio::net::UnixStream;

use crate::service::{CheckoutApi as _, RepositoryApi as _};
use crate::wire::{ApiError, ApiResult};

/// A repository whose ids can cross the socket.
pub trait Served:
    RepositoryExt
    + WorkspaceManager<WorkspaceId = WorkspaceId, Heads: HeadLog<OperationId: JjId<OperationId>>>
    + AliasStore<RecordId: AsRef<[u8]> + for<'a> TryFrom<&'a [u8]>>
{
}
impl<R> Served for R where
    R: RepositoryExt
        + WorkspaceManager<WorkspaceId = WorkspaceId, Heads: HeadLog<OperationId: JjId<OperationId>>>
        + AliasStore<RecordId: AsRef<[u8]> + for<'a> TryFrom<&'a [u8]>>
{
}

/// Asked before every request that writes; an error refuses the request.
pub type Gate = Arc<dyn Fn() -> ApiResult<()> + Send + Sync>;

/// Maintenance of an index store, which the store contracts do not cover.
pub trait IndexAdmin: Send + Sync {
    fn index_admin(
        &self,
        operation: OperationId,
        action: IndexAction,
    ) -> futures::future::BoxFuture<'_, garnet_core::Result<IndexStats>>;
}

/// What a server says about itself in `hello`.
#[derive(Debug, Clone)]
pub struct Identity {
    pub store_url: String,
    pub version: String,
    /// Opaque namespace for client-owned configuration and scratch data.
    pub cache_key: [u8; 32],
}

/// Policy of whoever serves a repository.
#[derive(Clone, Default)]
pub struct Options {
    /// Refuse commits written without a signature.
    pub require_signed_commits: bool,
    pub gate: Option<Gate>,
    pub index_admin: Option<Arc<dyn IndexAdmin>>,
}

/// Serves `repository` on `stream` until the peer disconnects.
pub async fn serve_repository<R: Served>(
    stream: UnixStream,
    repository: Arc<R>,
    identity: Identity,
    options: Options,
) {
    let session = repository::Session::new(repository, identity, options);
    BaseChannel::with_defaults(crate::transport::wrap(stream))
        .execute(session.serve())
        .for_each(|request| async {
            tokio::spawn(request);
        })
        .await;
}

/// What a mount does beyond being a working copy.
pub trait Mount: Send + Sync + 'static {
    /// Workspaces of `store`, which need not be the one checked out.
    fn list_workspaces(
        &self,
        store: String,
        filter: WorkspaceFilter,
    ) -> impl Future<Output = ApiResult<Vec<WorkspaceInfo>>> + Send;
    /// Show another workspace, or one of its commits.
    fn switch_workspace(
        &self,
        id: WorkspaceId,
        store: Option<String>,
        revision: Option<String>,
    ) -> impl Future<Output = ApiResult<WorkspaceInfo>> + Send;
    fn shutdown(&self) -> impl Future<Output = ApiResult<()>> + Send;
}

/// A working copy that is not a mount.
impl Mount for () {
    async fn list_workspaces(
        &self,
        _: String,
        _: WorkspaceFilter,
    ) -> ApiResult<Vec<WorkspaceInfo>> {
        Err(not_a_mount())
    }
    async fn switch_workspace(
        &self,
        _: WorkspaceId,
        _: Option<String>,
        _: Option<String>,
    ) -> ApiResult<WorkspaceInfo> {
        Err(not_a_mount())
    }
    async fn shutdown(&self) -> ApiResult<()> {
        Err(not_a_mount())
    }
}

fn not_a_mount() -> ApiError {
    ApiError::Unsupported("This working copy is not a mount".into())
}

/// Serves `copy` on `stream` until the peer disconnects. A lock the peer
/// still holds then is released without recording anything.
pub async fn serve_checkout<W, M>(stream: UnixStream, copy: Arc<W>, mount: Arc<M>)
where
    W: JjCheckout<WorkspaceId = WorkspaceId>,
    M: Mount,
{
    let session = checkout::Session::new(copy, mount);
    BaseChannel::with_defaults(crate::transport::wrap(stream))
        .execute(session.serve())
        .for_each(|request| async {
            tokio::spawn(request);
        })
        .await;
}

pub(crate) fn other(err: garnet_core::Error) -> ApiError {
    // Keep the errors a client acts on.
    match err.downcast::<ApiError>() {
        Ok(err) => *err,
        Err(err) => ApiError::Other(crate::wire::error_chain(err.as_ref())),
    }
}
