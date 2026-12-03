//! Scratch repositories contain only Git-facing objects; caches may be deleted.
use garnet_store::{S3Backend, aliases::CommitAliases, odb::Odb};
use git2::{ObjectFormat, Repository, RepositoryInitOptions};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

pub struct GitBridge {
    pub(crate) store: Arc<Odb>,
    pub(crate) aliases: Arc<dyn CommitAliases>,
    path: PathBuf,
}
impl GitBridge {
    pub fn open(path: &Path, store: Arc<Odb>) -> Result<Self, git2::Error> {
        let backend = S3Backend::from_odb(store.clone());
        Ok(Self {
            store,
            aliases: Arc::new(backend),
            path: path.into(),
        })
    }
    pub fn with_aliases(mut self, aliases: Arc<dyn CommitAliases>) -> Self {
        self.aliases = aliases;
        self
    }
    pub fn path(&self) -> &Path {
        &self.path
    }
    pub(crate) fn format(&self, url: &str) -> Result<ObjectFormat, git2::Error> {
        if let Ok(repo) = Repository::open(url.strip_prefix("file://").unwrap_or(url)) {
            return Ok(repo.object_format());
        }
        let mut remote = git2::Remote::create_detached(url)?;
        let mut connection = remote.connect_auth(
            git2::Direction::Fetch,
            Some(crate::sync::base_callbacks()),
            None,
        )?;
        connection.remote().object_format()
    }
    pub(crate) fn scratch(&self, format: ObjectFormat) -> Result<Repository, git2::Error> {
        let path = self.path.join(format_name(format));
        if path.join("HEAD").exists() {
            return Repository::open_bare(path);
        }
        Repository::init_opts(
            path,
            RepositoryInitOptions::new()
                .bare(true)
                .object_format(format),
        )
    }
}
pub(crate) fn format_name(fmt: ObjectFormat) -> &'static str {
    if fmt == ObjectFormat::Sha256 {
        "sha256"
    } else {
        "sha1"
    }
}
