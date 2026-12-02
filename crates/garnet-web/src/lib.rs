//! A read-only jj repository browser. The caller configures jj's stores;
//! the browser is independent of how the repository is backed.

mod components;
mod pages;
mod repository;
#[cfg(test)]
mod tests;

use std::io;
use std::net::SocketAddr;

use jj_lib::ref_name::WorkspaceNameBuf;
use jj_lib::repo::RepoLoader;
use tokio::net::TcpListener;
use topcoat::context::Cx;
use topcoat::router::error::forbidden;
use topcoat::router::request::{headers, uri};
use topcoat::router::response::Response;
use topcoat::router::{Body, HeaderValue, Layer, LayerFuture, Next, Path, Router, route};

use crate::repository::Repository;

/// Serve a configured jj repository on a loopback listener. If `workspace` is
/// supplied, the default revision is that workspace's recorded `@`.
pub async fn serve(
    listener: TcpListener,
    loader: RepoLoader,
    workspace: Option<WorkspaceNameBuf>,
    title: String,
) -> io::Result<()> {
    let addr = listener.local_addr()?;
    if !addr.ip().is_loopback() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "The repository browser requires a loopback listener",
        ));
    }
    topcoat::serve(listener, router(addr, loader, workspace, title)).await
}

fn router(
    addr: SocketAddr,
    loader: RepoLoader,
    workspace: Option<WorkspaceNameBuf>,
    title: String,
) -> Router {
    Router::builder()
        .app_context(Repository { loader, workspace })
        .app_context(pages::Title(title))
        .layer(LocalBrowser {
            authority: addr.to_string(),
        })
        .page(pages::home)
        .page(pages::tree)
        .page(pages::history)
        .page(pages::commit_page)
        .route(stylesheet)
        .build()
}

struct LocalBrowser {
    authority: String,
}

impl Layer for LocalBrowser {
    fn path(&self) -> Option<&Path> {
        None
    }

    fn handle<'a>(&'a self, cx: &'a Cx, body: Body, next: Next<'a>) -> LayerFuture<'a> {
        Box::pin(async move {
            // Binding to loopback alone doesn't protect against DNS rebinding.
            let headers = headers(cx);
            let expected = self.authority.as_str();
            if headers.get("host").and_then(|v| v.to_str().ok()) != Some(expected)
                || uri(cx).authority().is_some_and(|v| v.as_str() != expected)
                || headers
                    .get("sec-fetch-site")
                    .is_some_and(|v| v == "cross-site" || v == "same-site")
            {
                return Err(forbidden().into());
            }
            let mut response = next.run(cx, body).await?;
            let headers = response.headers_mut();
            for (name, value) in [
                ("cache-control", "no-store"),
                ("x-content-type-options", "nosniff"),
                ("referrer-policy", "no-referrer"),
                (
                    "content-security-policy",
                    "default-src 'none'; style-src 'self'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'",
                ),
            ] {
                headers.insert(name, HeaderValue::from_static(value));
            }
            Ok(response)
        })
    }
}

#[route(GET "/styles.css")]
async fn stylesheet() -> topcoat::Result<Response> {
    Ok(Response::builder()
        .header("content-type", "text/css; charset=utf-8")
        .body(Body::from(include_str!("../styles.css")))?)
}
