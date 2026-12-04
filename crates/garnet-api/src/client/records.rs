//! External commit aliases share the socket session with jj's stores.
use super::Connection;
use async_trait::async_trait;
use garnet_repo::native::{HistoryId, MetaId, Metadata};
use garnet_repo::records::{CommitAliases, RecordId};
use std::io;

#[async_trait]
impl CommitAliases for Connection {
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
#[async_trait]
impl garnet_repo::records::NativeObjects for Connection {
    async fn read_history(&self, id: HistoryId) -> io::Result<Vec<u8>> {
        self.call(move |rpc, ctx| async move { rpc.read_history(ctx, id).await })
            .await
            .map_err(io::Error::other)
    }
    async fn write_history(&self, bytes: Vec<u8>) -> io::Result<HistoryId> {
        self.call(move |rpc, ctx| async move { rpc.write_history(ctx, bytes).await })
            .await
            .map_err(io::Error::other)
    }
    async fn read_meta(&self, id: MetaId) -> io::Result<Metadata> {
        self.call(move |rpc, ctx| async move { rpc.read_meta(ctx, id).await })
            .await
            .map_err(io::Error::other)
    }
}
