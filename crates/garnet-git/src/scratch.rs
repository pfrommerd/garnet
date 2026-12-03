//! Scratch repositories contain only Git-facing objects; caches may be deleted.
use garnet_repo::records::CommitAliases;
use gix::{Repository, hash::Kind as ObjectFormat};
use jj_lib::store::Store;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

pub struct GitBridge {
    pub(crate) store: Arc<Store>,
    pub(crate) aliases: Arc<dyn CommitAliases>,
    path: PathBuf,
}
impl GitBridge {
    pub fn from_repository(
        path: &Path,
        store: Arc<Store>,
        aliases: Arc<dyn CommitAliases>,
    ) -> Self {
        Self {
            aliases,
            store,
            path: path.into(),
        }
    }
    pub fn path(&self) -> &Path {
        &self.path
    }
}
pub(crate) fn scratch(root: &Path, format: ObjectFormat) -> gix::Result<Repository> {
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
