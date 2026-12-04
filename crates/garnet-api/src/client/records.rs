//! External commit aliases share the socket session with jj's stores.
use super::Connection;
use async_trait::async_trait;
use garnet_repo::native::{HistoryId, MetaId, Metadata};
use garnet_repo::records::{CommitAliases, DirectoryIndex, DirectoryQuery, DirectoryRow, RecordId};
use std::io;

#[async_trait]
impl garnet_repo::BaseObjectWriter for Connection {
    async fn write_tree_from_base(
        &self,
        tree: &jj_lib::backend::Tree,
        base: &jj_lib::backend::TreeId,
    ) -> io::Result<jj_lib::backend::TreeId> {
        let tree = crate::wire::WireTree::from(tree);
        let base = crate::wire::Id::of(base);
        Ok(self
            .call(move |rpc, ctx| async move { rpc.write_tree_from_base(ctx, tree, base).await })
            .await
            .map_err(io::Error::other)?
            .tree())
    }
    async fn write_sized_blob(
        &self,
        input: &mut (dyn futures::AsyncRead + Send + Unpin),
        size: u64,
        base: Option<&garnet_repo::BlobId>,
    ) -> io::Result<jj_lib::backend::FileId> {
        use futures::AsyncReadExt as _;
        let mut bytes = vec![];
        input.read_to_end(&mut bytes).await?;
        if bytes.len() as u64 != size {
            return Err(io::Error::other("blob length mismatch"));
        }
        let base = base.copied();
        let data = serde_bytes::ByteBuf::from(bytes);
        Ok(self
            .call(move |rpc, ctx| async move {
                match base {
                    Some(base) => rpc.write_blob_from_base(ctx, base, data).await,
                    None => rpc.write_file(ctx, String::new(), data).await,
                }
            })
            .await
            .map_err(io::Error::other)?
            .file())
    }
}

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
    async fn read_directory(
        &self,
        index: DirectoryIndex,
        id: RecordId,
        query: DirectoryQuery,
    ) -> io::Result<Vec<DirectoryRow>> {
        self.call(move |rpc, ctx| async move { rpc.read_directory(ctx, index, id, query).await })
            .await
            .map_err(io::Error::other)
    }
    async fn write_history(
        &self,
        rows: garnet_repo::records::DirectoryRows<'_>,
        base: Option<HistoryId>,
    ) -> io::Result<HistoryId> {
        use futures::TryStreamExt as _;
        let rows = rows.try_collect().await?;
        self.call(move |rpc, ctx| async move { rpc.write_history(ctx, rows, base).await })
            .await
            .map_err(io::Error::other)
    }
    async fn read_meta(&self, id: MetaId) -> io::Result<Metadata> {
        self.call(move |rpc, ctx| async move { rpc.read_meta(ctx, id).await })
            .await
            .map_err(io::Error::other)
    }
}
