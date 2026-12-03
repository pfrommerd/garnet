//! Immutable external commit names. Components are validated before building
//! object-store paths; `of` is reserved for the derived reverse index.
use crate::{
    Remote, S3Backend,
    gitfmt::{self, Oid},
};
use async_trait::async_trait;
use bytes::Bytes;
use std::io;

pub use garnet_repo::records::CommitAliases;
fn component(s: &str) -> io::Result<&str> {
    if s.is_empty()
        || !s
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        Err(io::Error::other("invalid commit alias component"))
    } else {
        Ok(s)
    }
}
fn prefix(ns: &str, fmt: &str) -> io::Result<String> {
    if fmt == "of" {
        return Err(io::Error::other("reserved alias format"));
    }
    Ok(format!("refs/{}/{}", component(ns)?, component(fmt)?))
}
async fn immutable(remote: &Remote, path: &str, value: &[u8]) -> io::Result<()> {
    if !remote
        .put_if_absent(path, Bytes::copy_from_slice(value))
        .await
        .map_err(io::Error::other)?
        && remote.get(path).await.map_err(io::Error::other)?.as_deref() != Some(value)
    {
        return Err(io::Error::other(format!("commit alias conflict: {path}")));
    }
    Ok(())
}
#[async_trait]
impl CommitAliases for S3Backend {
    async fn git_signature(&self, id: &Oid) -> io::Result<Option<(Vec<u8>, Vec<u8>)>> {
        use crate::native::NativeCommit;
        let Some(data) = self.odb().map_commit(id).await.map_err(io::Error::other)? else {
            return Ok(None);
        };
        if !NativeCommit::is_native(&data) {
            return Ok(None);
        }
        Ok(NativeCommit::decode(&data)?
            .git_signature()?
            .map(|s| (s.data, s.sig)))
    }
    async fn resolve(&self, ns: &str, fmt: &str, key: &str) -> io::Result<Option<Oid>> {
        self.odb()
            .remote()
            .get(&format!("{}/{}", prefix(ns, fmt)?, component(key)?))
            .await
            .map_err(io::Error::other)?
            .map(|b| gitfmt::oid_from_slice(&b).map_err(io::Error::other))
            .transpose()
    }
    async fn register(&self, ns: &str, fmt: &str, key: &str, id: &Oid) -> io::Result<()> {
        let path = format!("{}/{}", prefix(ns, fmt)?, component(key)?);
        immutable(self.odb().remote(), &path, id).await
    }
    async fn reverse(&self, ns: &str, fmt: &str, id: &Oid) -> io::Result<Option<String>> {
        prefix(ns, fmt)?;
        self.odb()
            .remote()
            .get(&format!("refs/{ns}/of/{}/{fmt}", gitfmt::hex(id)))
            .await
            .map_err(io::Error::other)?
            .map(|b| String::from_utf8(b.to_vec()).map_err(io::Error::other))
            .transpose()
    }
    /// Populate only after computing an external representation. A crash before
    /// this write leaves a valid forward alias and a reconstructible cache miss.
    async fn cache_reverse(&self, ns: &str, fmt: &str, key: &str, id: &Oid) -> io::Result<()> {
        if let Some(old) = self.reverse(ns, fmt, id).await?
            && old != key
        {
            return Err(io::Error::other("reverse commit alias conflict"));
        }
        self.register(ns, fmt, key, id).await?;
        immutable(
            self.odb().remote(),
            &format!("refs/{ns}/of/{}/{fmt}", gitfmt::hex(id)),
            key.as_bytes(),
        )
        .await
    }
}
