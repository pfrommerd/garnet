//! Scratch repositories contain only Git-facing objects; caches may be deleted.
use garnet_repo::records::CommitAliases;
use gix::hash::Kind as ObjectFormat;
use jj_lib::store::Store;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

pub struct GitBridge {
    pub(crate) store: Arc<Store>,
    pub(crate) aliases: Arc<dyn CommitAliases>,
    pub(crate) writer: Arc<dyn garnet_repo::BaseObjectWriter>,
    path: PathBuf,
}
impl GitBridge {
    pub fn from_repository(
        path: &Path,
        store: Arc<Store>,
        aliases: Arc<dyn CommitAliases>,
        writer: Arc<dyn garnet_repo::BaseObjectWriter>,
    ) -> Self {
        Self {
            aliases,
            writer,
            store,
            path: path.into(),
        }
    }
    // A lease records the exact Git spelling observed for a bookmark. It must
    // not be recomputed using today's destination-dependent export preference.
    fn lease_path(&self, remote: &str, name: &str, native: &[u8]) -> PathBuf {
        use sha2::{Digest as _, Sha256};
        self.path.join("leases").join(remote).join(format!(
            "{:x}-{}",
            Sha256::digest(name.as_bytes()),
            garnet_store::gitfmt::hex(native)
        ))
    }
    pub(crate) fn remember(
        &self,
        remote: &str,
        name: &str,
        native: &[u8],
        git: gix::ObjectId,
    ) -> std::io::Result<()> {
        use std::io::Write as _;
        let path = self.lease_path(remote, name, native);
        let dir = path.parent().unwrap();
        std::fs::create_dir_all(dir)?;
        let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
        tmp.write_all(git.to_string().as_bytes())?;
        tmp.persist(path)?;
        Ok(())
    }
    pub(crate) fn observed(
        &self,
        remote: &str,
        name: &str,
        native: &[u8],
    ) -> std::io::Result<Option<gix::ObjectId>> {
        match std::fs::read(self.lease_path(remote, name, native)) {
            Ok(s) => gix::ObjectId::from_hex(&s)
                .map(Some)
                .map_err(std::io::Error::other),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }
    pub fn path(&self) -> &Path {
        &self.path
    }
}
pub(crate) fn scratch(root: &Path, format: ObjectFormat) -> gix::Result<gix::Repository> {
    let path = root.join(format_name(format));
    if path.join("HEAD").exists() {
        return gix::open(path);
    }
    Ok(gix::ThreadSafeRepository::init(
        path,
        gix::create::Kind::Bare,
        gix::create::Options {
            object_hash: Some(format),
            ..Default::default()
        },
    )?
    .to_thread_local())
}
pub(crate) fn format_name(fmt: ObjectFormat) -> &'static str {
    if fmt == ObjectFormat::Sha256 {
        "sha256"
    } else {
        "sha1"
    }
}
