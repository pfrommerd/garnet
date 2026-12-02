//! The scratch git repository libgit2 works in.
//!
//! It is a bare SHA-256 repository on local disk that holds refs and, during
//! a fetch, the received pack. Its object database has an extra backend that
//! reads from the store, so libgit2 sees every object in the store without
//! any of them being copied to disk. The directory is a cache: it can be
//! deleted at any time and is rebuilt from the store's view.

use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use garnet_store::odb::Odb;
use git2::ObjectFormat;
use git2::Repository;
use git2::RepositoryInitOptions;

use crate::odb_backend;

pub struct GitBridge {
    /// Repository whose object database also reads from the store.
    pub(crate) repo: Repository,
    pub(crate) store: Arc<Odb>,
    path: PathBuf,
}

impl GitBridge {
    /// Opens the scratch repository at `path`, creating it if needed.
    pub fn open(path: &Path, store: Arc<Odb>) -> Result<Self, git2::Error> {
        if !path.join("HEAD").exists() {
            let mut opts = RepositoryInitOptions::new();
            opts.bare(true).object_format(ObjectFormat::Sha256);
            Repository::init_opts(path, &opts)?;
        }
        let repo = Repository::open_bare(path)?;
        if repo.object_format() != ObjectFormat::Sha256 {
            return Err(git2::Error::from_str(
                "scratch git repository is not a SHA-256 repository",
            ));
        }
        odb_backend::attach(&repo, store.clone())?;
        Ok(Self {
            repo,
            store,
            path: path.to_owned(),
        })
    }

    /// Opens the scratch repository without the store backend, to tell which
    /// objects are on local disk. Opened fresh each time because libgit2
    /// keeps serving packs it has mapped even after they are deleted.
    pub(crate) fn open_local(&self) -> Result<Repository, git2::Error> {
        Repository::open_bare(&self.path)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Deletes packs and loose objects from local disk. Call only after their
    /// contents have been imported into the store.
    pub(crate) fn clear_local_objects(&self) -> std::io::Result<()> {
        let objects = self.path.join("objects");
        for entry in std::fs::read_dir(&objects)? {
            let entry = entry?;
            let name = entry.file_name();
            if name == "info" {
                continue;
            }
            if name == "pack" {
                for pack in std::fs::read_dir(entry.path())? {
                    std::fs::remove_file(pack?.path())?;
                }
            } else if entry.file_type()?.is_dir() {
                std::fs::remove_dir_all(entry.path())?;
            }
        }
        Ok(())
    }
}
