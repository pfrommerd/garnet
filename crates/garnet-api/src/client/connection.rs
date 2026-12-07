//! A connection to one of the two sockets.

use std::future::Future;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Duration;
use std::time::Instant;

use tarpc::client::RpcError;
use tarpc::context;
use tarpc::context::Context;
use tokio::net::UnixStream;

use crate::PROTOCOL_VERSION;
use crate::service::{CheckoutApiClient, RepositoryApiClient};
use crate::transport;
use crate::wire::ApiError;
use crate::wire::ApiResult;
use crate::wire::RepositoryInfo;

/// Requests can wait a long time: for the working-copy lock, or for a large
/// snapshot to upload. A closed socket still fails them immediately.
const DEADLINE: Duration = Duration::from_secs(24 * 60 * 60);

/// The runtime that drives the sockets. jj polls store futures from arbitrary
/// executors and calls some trait methods synchronously, so requests run
/// here and callers only wait for the result.
fn runtime() -> &'static tokio::runtime::Handle {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RUNTIME
        .get_or_init(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_name("garnet-api")
                .enable_all()
                .build()
                .expect("failed to start the client runtime")
        })
        .handle()
}

fn request_context() -> Context {
    let mut ctx = context::current();
    ctx.deadline = Instant::now() + DEADLINE;
    ctx
}

/// One of the two services, as a client speaks it.
pub trait Service: Clone + Send + Sync + 'static {
    /// What the server says about itself in `hello`.
    type Info: Send + Sync + 'static;
    fn open(stream: UnixStream) -> Self;
    fn hello(
        &self,
        ctx: Context,
        protocol_version: u32,
    ) -> impl Future<Output = Result<ApiResult<Self::Info>, RpcError>> + Send;
}

impl Service for RepositoryApiClient {
    type Info = RepositoryInfo;
    fn open(stream: UnixStream) -> Self {
        Self::new(tarpc::client::Config::default(), transport::wrap(stream)).spawn()
    }
    async fn hello(&self, ctx: Context, version: u32) -> Result<ApiResult<Self::Info>, RpcError> {
        RepositoryApiClient::hello(self, ctx, version).await
    }
}

impl Service for CheckoutApiClient {
    type Info = ();
    fn open(stream: UnixStream) -> Self {
        Self::new(tarpc::client::Config::default(), transport::wrap(stream)).spawn()
    }
    async fn hello(&self, ctx: Context, version: u32) -> Result<ApiResult<()>, RpcError> {
        CheckoutApiClient::hello(self, ctx, version).await
    }
}

/// An open connection, shared by everything that forwards to it.
pub struct Connection<S: Service> {
    client: S,
    info: S::Info,
    socket_path: PathBuf,
}

/// A connection to a repository.
pub type RepoConnection = Connection<RepositoryApiClient>;
/// A connection to a checkout.
pub type CheckoutConnection = Connection<CheckoutApiClient>;

impl<S: Service> std::fmt::Debug for Connection<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Connection")
            .field("socket_path", &self.socket_path)
            .finish_non_exhaustive()
    }
}

impl<S: Service> Connection<S> {
    /// Connects to the server listening at `socket_path` and checks that it
    /// speaks this version of the protocol. Blocks until done.
    pub fn connect(socket_path: &Path) -> ApiResult<Arc<Self>> {
        let path = socket_path.to_owned();
        block_on(async move {
            let stream = UnixStream::connect(&path)
                .await
                .map_err(|err| ApiError::Transport(err.to_string()))?;
            let client = S::open(stream);
            let info = flatten(client.hello(request_context(), PROTOCOL_VERSION).await)?;
            Ok(Arc::new(Self {
                client,
                info,
                socket_path: path,
            }))
        })
    }

    /// What the server said about itself when the connection was opened.
    pub fn info(&self) -> &S::Info {
        &self.info
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Sends one request and waits for its response. Can be awaited on any
    /// executor.
    pub async fn call<T, F, Fut>(&self, request: F) -> ApiResult<T>
    where
        T: Send + 'static,
        F: FnOnce(S, Context) -> Fut + Send + 'static,
        Fut: Future<Output = Result<ApiResult<T>, RpcError>> + Send,
    {
        let client = self.client.clone();
        let task = runtime().spawn(async move { request(client, request_context()).await });
        match task.await {
            Ok(response) => flatten(response),
            Err(err) => Err(ApiError::Transport(err.to_string())),
        }
    }

    /// Like [`Self::call`], for synchronous callers.
    pub fn call_blocking<T, F, Fut>(&self, request: F) -> ApiResult<T>
    where
        T: Send + 'static,
        F: FnOnce(S, Context) -> Fut + Send + 'static,
        Fut: Future<Output = Result<ApiResult<T>, RpcError>> + Send,
    {
        let client = self.client.clone();
        block_on(async move { flatten(request(client, request_context()).await) })
    }

    /// Sends a request without waiting for the response.
    pub fn send<T, F, Fut>(&self, request: F)
    where
        T: Send + 'static,
        F: FnOnce(S, Context) -> Fut + Send + 'static,
        Fut: Future<Output = Result<ApiResult<T>, RpcError>> + Send,
    {
        let client = self.client.clone();
        runtime().spawn(async move { request(client, request_context()).await });
    }
}

fn flatten<T>(response: Result<ApiResult<T>, RpcError>) -> ApiResult<T> {
    match response {
        Ok(result) => result,
        Err(err) => Err(ApiError::Transport(crate::wire::error_chain(&err))),
    }
}

/// Runs a future on the client runtime and blocks the calling thread until
/// it finishes. Works whether or not the caller is itself inside a runtime.
fn block_on<T, Fut>(future: Fut) -> ApiResult<T>
where
    T: Send + 'static,
    Fut: Future<Output = ApiResult<T>> + Send + 'static,
{
    let (sender, receiver) = std::sync::mpsc::channel();
    runtime().spawn(async move {
        sender.send(future.await).ok();
    });
    receiver
        .recv()
        .unwrap_or_else(|err| Err(ApiError::Transport(err.to_string())))
}
