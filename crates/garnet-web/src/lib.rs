//! A jj repository browser with workspace search and issue editing. The caller configures jj's stores;
//! the browser is independent of how the repository is backed.

mod components;
mod highlight;
mod pages;
mod repository;
use garnet_issues::query as search_input;
#[cfg(test)]
mod tests;

use std::io;

use jj_lib::settings::UserSettings;
use std::sync::Arc;
use tokio::net::TcpListener;
use topcoat::context::Cx;
use topcoat::router::error::forbidden;
use topcoat::router::request::{headers, uri};
use topcoat::router::response::Response;
use topcoat::router::{Body, HeaderValue, Layer, LayerFuture, Next, Path, Router, route};

pub use crate::repository::Host;
use crate::repository::Sources;

/// Serve the repository `host` opened, without changing what it has
/// checked out.
pub async fn serve<H: Host>(
    listener: TcpListener,
    authority: String,
    repository: Arc<H>,
    settings: UserSettings,
) -> io::Result<()> {
    topcoat::serve(
        listener,
        router_with_highlighting(
            authority,
            Sources::Catalog {
                repository,
                settings,
            },
            std::env::var("GARNET_WEB_PREHIGHLIGHT").as_deref() != Ok("0"),
        ),
    )
    .await
}

#[cfg(test)]
fn router(authority: String, sources: Sources) -> Router {
    router_with_highlighting(authority, sources, false)
}

fn router_with_highlighting(authority: String, sources: Sources, enabled: bool) -> Router {
    Router::builder()
        .app_context(sources)
        .app_context(highlight::Service::new(enabled))
        .layer(LocalBrowser { authority })
        .page(pages::home)
        .page(pages::workspace_revisions)
        .page(pages::workspace_options_page)
        .page(pages::search)
        .page(pages::issues)
        .page(pages::targeted_issues)
        .page(pages::agents)
        .page(pages::targeted_agents)
        .route(pages::create_agent)
        .route(pages::agent_icon)
        .route(pages::placeholder_icon)
        .route(pages::save_issue)
        .route(pages::editor::save)
        .route(pages::editor::impact)
        .route(pages::save_selector)
        .route(pages::update_checkout)
        .page(pages::tree)
        .page(pages::history)
        .page(pages::change_page)
        .page(pages::commit_page)
        .route(pages::commit_description::save)
        .route(stylesheet)
        .route(history_transitions)
        .route(navigation)
        .route(editor_asset)
        .route(theme)
        .build()
}

struct LocalBrowser {
    authority: String,
}

impl LocalBrowser {
    fn accepts_host(&self, host: &str) -> bool {
        host.eq_ignore_ascii_case(&self.authority)
            || ((!self.authority.contains(':') || self.authority.ends_with(']'))
                && host
                    .strip_suffix(":80")
                    .is_some_and(|h| h.eq_ignore_ascii_case(&self.authority)))
    }
}

impl Layer for LocalBrowser {
    fn path(&self) -> Option<&Path> {
        None
    }

    fn handle<'a>(&'a self, cx: &'a Cx, body: Body, next: Next<'a>) -> LayerFuture<'a> {
        Box::pin(async move {
            let headers = headers(cx);
            let host = headers.get("host").and_then(|v| v.to_str().ok());
            if !host.is_some_and(|h| self.accepts_host(h))
                || uri(cx)
                    .authority()
                    .is_some_and(|v| !self.accepts_host(v.as_str()))
                || headers.get("origin").is_some_and(|value| {
                    !value
                        .to_str()
                        .ok()
                        .and_then(|v| v.strip_prefix("http://"))
                        .is_some_and(|authority| self.accepts_host(authority))
                })
                || headers
                    .get("sec-fetch-site")
                    .is_some_and(|v| v == "cross-site" || v == "same-site")
            {
                return Err(forbidden().into());
            }
            let mut response = next.run(cx, body).await?;
            let headers = response.headers_mut();
            headers
                .entry("cache-control")
                .or_insert(HeaderValue::from_static("no-store"));
            for (name, value) in [
                ("x-content-type-options", "nosniff"),
                ("referrer-policy", "same-origin"),
                (
                    "content-security-policy",
                    "default-src 'none'; img-src 'self'; style-src 'self'; script-src 'self' 'wasm-unsafe-eval'; worker-src 'self'; connect-src 'self'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'",
                ),
            ] {
                headers.insert(name, HeaderValue::from_static(value));
            }
            Ok(response)
        })
    }
}

#[route(GET "/editor-asset")]
async fn editor_asset(cx: &Cx) -> topcoat::Result<Response> {
    let query = pages::query(cx, "name").unwrap_or_default();
    let name = query.as_str();
    let (mime, bytes): (&str, &'static [u8]) =
        include!(concat!(env!("OUT_DIR"), "/browser/dist/assets.rs"));
    Ok(Response::builder()
        .header("content-type", mime)
        .header("content-encoding", "gzip")
        .body(Body::from(bytes))?)
}

#[route(GET "/theme.js")]
async fn theme() -> topcoat::Result<Response> {
    Ok(Response::builder()
        .header("content-type", "text/javascript; charset=utf-8")
        .body(Body::from(include_str!("../theme.js")))?)
}

#[route(GET "/navigation.js")]
async fn navigation() -> topcoat::Result<Response> {
    Ok(Response::builder()
        .header("content-type", "text/javascript; charset=utf-8")
        .body(Body::from(concat!(
            include_str!("../search-query.js"),
            "\n",
            include_str!("../navigation.js"),
            "\n",
            include_str!("../editor.js"),
            "\n",
            include_str!("../file-actions.js")
        )))?)
}

#[route(GET "/styles.css")]
async fn stylesheet() -> topcoat::Result<Response> {
    Ok(Response::builder()
        .header("content-type", "text/css; charset=utf-8")
        .body(Body::from(include_str!("../styles.css")))?)
}

#[route(GET "/history-transitions.css")]
async fn history_transitions() -> topcoat::Result<Response> {
    Ok(Response::builder()
        .header("content-type", "text/css; charset=utf-8")
        .body(Body::from(include_str!("../history-transitions.css")))?)
}
