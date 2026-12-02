//! A connection to a mount daemon.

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
use crate::service::DaemonClient;
use crate::transport;
use crate::wire::ApiError;
use crate::wire::ApiResult;
use crate::wire::DaemonInfo;

/// Requests can wait a long time: for the working-copy lock, or for a large
/// snapshot to upload. A closed socket still fails them immediately.
const DEADLINE: Duration = Duration::from_secs(24 * 60 * 60);

/// The runtime that drives the socket. jj polls store futures from arbitrary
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
                .expect("failed to start the daemon client runtime")
        })
        .handle()
}

fn request_context() -> Context {
    let mut ctx = context::current();
    ctx.deadline = Instant::now() + DEADLINE;
    ctx
}

/// An open connection to a daemon, shared by all the stores of a workspace.
pub struct Connection {
    client: DaemonClient,
    info: DaemonInfo,
    socket_path: PathBuf,
}

impl std::fmt::Debug for Connection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Connection")
            .field("socket_path", &self.socket_path)
            .field("workspace_id", &self.info.workspace_id)
            .finish_non_exhaustive()
    }
}

impl Connection {
    /// Connects to the daemon listening at `socket_path` and checks that it
    /// speaks this version of the protocol. Blocks until done.
    pub fn connect(socket_path: &Path) -> ApiResult<Arc<Self>> {
        let path = socket_path.to_owned();
        block_on(async move {
            let stream = UnixStream::connect(&path)
                .await
                .map_err(|err| ApiError::Transport(err.to_string()))?;
            let client =
                DaemonClient::new(tarpc::client::Config::default(), transport::wrap(stream))
                    .spawn();
            let info = flatten(client.hello(request_context(), PROTOCOL_VERSION).await)?;
            Ok(Arc::new(Self {
                client,
                info,
                socket_path: path,
            }))
        })
    }

    /// What the daemon said about itself when the connection was opened.
    pub fn info(&self) -> &DaemonInfo {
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
        F: FnOnce(DaemonClient, Context) -> Fut + Send + 'static,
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
        F: FnOnce(DaemonClient, Context) -> Fut + Send + 'static,
        Fut: Future<Output = Result<ApiResult<T>, RpcError>> + Send,
    {
        let client = self.client.clone();
        block_on(async move { flatten(request(client, request_context()).await) })
    }

    /// Sends a request without waiting for the response.
    pub fn send<T, F, Fut>(&self, request: F)
    where
        T: Send + 'static,
        F: FnOnce(DaemonClient, Context) -> Fut + Send + 'static,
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
