//! External commit aliases share the socket session with jj's stores.
use super::Connection;
use async_trait::async_trait;
use garnet_repo::records::{CommitAliases, RecordId};
use std::io;

#[async_trait]
impl CommitAliases for Connection {
    async fn git_signature(&self, id: &RecordId) -> io::Result<Option<(Vec<u8>, Vec<u8>)>> {
        let id = *id;
        Ok(self
            .call(move |rpc, ctx| async move { rpc.git_signature(ctx, id).await })
            .await
            .map_err(io::Error::other)?
            .map(|(data, sig)| (data.into_vec(), sig.into_vec())))
    }
    async fn resolve(&self, ns: &str, fmt: &str, key: &str) -> io::Result<Option<RecordId>> {
        let (ns, fmt, key) = (ns.to_owned(), fmt.to_owned(), key.to_owned());
        self.call(move |rpc, ctx| async move { rpc.resolve_alias(ctx, ns, fmt, key).await })
            .await
            .map_err(io::Error::other)
    }
    async fn reverse(&self, ns: &str, fmt: &str, id: &RecordId) -> io::Result<Option<String>> {
        let (ns, fmt, id) = (ns.to_owned(), fmt.to_owned(), *id);
        self.call(move |rpc, ctx| async move { rpc.reverse_alias(ctx, ns, fmt, id).await })
            .await
            .map_err(io::Error::other)
    }
    async fn register(&self, ns: &str, fmt: &str, key: &str, id: &RecordId) -> io::Result<()> {
        self.put_alias(ns, fmt, key, *id, false).await
    }
    async fn cache_reverse(&self, ns: &str, fmt: &str, key: &str, id: &RecordId) -> io::Result<()> {
        self.put_alias(ns, fmt, key, *id, true).await
    }
}
impl Connection {
    async fn put_alias(
        &self,
        ns: &str,
        fmt: &str,
        key: &str,
        id: RecordId,
        reverse: bool,
    ) -> io::Result<()> {
        let (ns, fmt, key) = (ns.to_owned(), fmt.to_owned(), key.to_owned());
        self.call(move |rpc, ctx| async move {
            rpc.register_alias(ctx, ns, fmt, key, id, reverse).await
        })
        .await
        .map_err(io::Error::other)
    }
}
