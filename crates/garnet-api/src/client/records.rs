//! Aliases and history directories share the socket session with jj's stores.
use super::RepoConnection as Connection;
use garnet_core::RecordId;
use std::io;
use std::sync::Arc;

/// The alias table of the repository a mount daemon serves.
#[derive(Debug, Clone)]
pub struct DaemonAliases(Arc<Connection>);

impl DaemonAliases {
    pub fn new(conn: Arc<Connection>) -> Self {
        Self(conn)
    }
    async fn put(
        &self,
        ns: &str,
        fmt: &str,
        key: &str,
        id: RecordId,
        reverse: bool,
    ) -> io::Result<()> {
        let (ns, fmt, key) = (ns.to_owned(), fmt.to_owned(), key.to_owned());
        self.0
            .call(move |rpc, ctx| async move {
                rpc.register_alias(ctx, ns, fmt, key, id, reverse).await
            })
            .await
            .map_err(io::Error::other)
    }
}

impl garnet_core::AliasStore for DaemonAliases {
    async fn resolve(&self, ns: &str, fmt: &str, key: &str) -> io::Result<Option<RecordId>> {
        let (ns, fmt, key) = (ns.to_owned(), fmt.to_owned(), key.to_owned());
        self.0
            .call(move |rpc, ctx| async move { rpc.resolve_alias(ctx, ns, fmt, key).await })
            .await
            .map_err(io::Error::other)
    }
    async fn reverse(&self, ns: &str, fmt: &str, id: &RecordId) -> io::Result<Option<String>> {
        let (ns, fmt, id) = (ns.to_owned(), fmt.to_owned(), *id);
        self.0
            .call(move |rpc, ctx| async move { rpc.reverse_alias(ctx, ns, fmt, id).await })
            .await
            .map_err(io::Error::other)
    }
    async fn register(&self, ns: &str, fmt: &str, key: &str, id: &RecordId) -> io::Result<()> {
        self.put(ns, fmt, key, *id, false).await
    }
    async fn cache_reverse(&self, ns: &str, fmt: &str, key: &str, id: &RecordId) -> io::Result<()> {
        self.put(ns, fmt, key, *id, true).await
    }
}
