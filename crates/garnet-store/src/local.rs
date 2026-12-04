//! Local state directories that point at a remote Garnet repository.
//!
//! A state directory holds only a pointer to the store (URL and operation
//! log) and jj's rebuildable commit index. All commits, operations and
//! operation heads live in the object store, and there is no on-disk working
//! copy: files are only ever presented through a mount.

use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use jj_lib::backend::BackendLoadError;
use jj_lib::default_index::DefaultIndexStore;
use jj_lib::default_submodule_store::DefaultSubmoduleStore;
use jj_lib::ref_name::WorkspaceName;
use jj_lib::repo::ReadonlyRepo;
use jj_lib::repo::Repo as _;
use jj_lib::repo::RepoLoader;
use jj_lib::repo::StoreFactories;
use jj_lib::settings::UserSettings;
use jj_lib::simple_workspace_store::SimpleWorkspaceStore;
use rand::Rng as _;
use thiserror::Error;

use crate::backend::S3Backend;
use crate::op_heads::S3OpHeadsStore;
use crate::op_heads::workspace_log;
use crate::op_store::S3OpStore;
use crate::remote::Remote;

/// File in each store directory that holds the store URL.
const URL_FILE: &str = "garnet_url";
/// File in the `op_heads` directory that names the operation log.
const LOG_FILE: &str = "garnet_log";

#[derive(Debug, Error)]
pub enum LocalError {
    #[error("Invalid workspace id '{0}': use letters, digits, '-' and '_'")]
    InvalidWorkspaceId(String),
    #[error(
        "Invalid workspace name '{0}': use up to 64 letters, digits, '-', '_' or '/', with no empty slash-separated segments"
    )]
    InvalidWorkspaceName(String),
    #[error("Workspace '{0}' does not exist in the store")]
    NoSuchWorkspace(String),
    #[error("I/O error at {path}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error(transparent)]
    Other(Box<dyn std::error::Error + Send + Sync>),
}

fn other(err: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> LocalError {
    LocalError::Other(err.into())
}

fn io_at(path: &Path) -> impl FnOnce(std::io::Error) -> LocalError + '_ {
    move |source| LocalError::Io {
        path: path.to_owned(),
        source,
    }
}

fn read_config(dir: &Path, file: &str) -> Result<String, BackendLoadError> {
    let path = dir.join(file);
    let text = fs::read_to_string(&path)
        .map_err(|err| BackendLoadError::new(format!("Cannot read {}: {err}", path.display())))?;
    Ok(text.trim().to_owned())
}

fn open_remote(dir: &Path) -> Result<Arc<Remote>, BackendLoadError> {
    let remote = Remote::open(&read_config(dir, URL_FILE)?).map_err(BackendLoadError::new)?;
    pollster::block_on(remote.ensure_repository_format()).map_err(BackendLoadError::new)?;
    Ok(remote)
}

/// Registers the Garnet stores on top of jj's default store factories.
pub fn store_factories() -> StoreFactories {
    let mut factories = StoreFactories::empty();
    factories.add_backend(
        S3Backend::NAME,
        Box::new(|_settings, store_path| Ok(Box::new(S3Backend::new(open_remote(store_path)?)))),
    );
    factories.add_op_store(
        S3OpStore::NAME,
        Box::new(|_settings, store_path, root_data| {
            Ok(Box::new(S3OpStore::new(
                open_remote(store_path)?,
                root_data,
            )))
        }),
    );
    factories.add_op_heads_store(
        S3OpHeadsStore::NAME,
        Box::new(|_settings, store_path| {
            let log = read_config(store_path, LOG_FILE)?;
            Ok(Box::new(S3OpHeadsStore::new(open_remote(store_path)?, log)))
        }),
    );
    factories
}

/// All store factories needed to load a Garnet repository.
pub fn all_store_factories() -> StoreFactories {
    let mut factories = jj_lib::default_backend_factories::default_backend_factories();
    factories.merge(store_factories());
    factories
}

/// Generates a fresh workspace id.
pub fn new_workspace_id() -> String {
    let bytes: [u8; 8] = rand::rng().random();
    crate::gitfmt::hex(&bytes)
}

/// Validate a display name independently of filesystem IDs and operation logs.
pub fn validate_workspace_name(name: &str) -> Result<(), LocalError> {
    if name.len() <= 64
        && name.split('/').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        })
    {
        Ok(())
    } else {
        Err(LocalError::InvalidWorkspaceName(name.to_owned()))
    }
}

pub fn validate_workspace_id(id: &str) -> Result<(), LocalError> {
    let ok = !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if ok {
        Ok(())
    } else {
        Err(LocalError::InvalidWorkspaceId(id.to_owned()))
    }
}

/// Creates the `repo` directory that points jj at the store and the given
/// operation log.
pub fn write_repo_dir(repo_dir: &Path, url: &str, log: &str) -> Result<(), LocalError> {
    let write = |path: PathBuf, contents: &str| fs::write(&path, contents).map_err(io_at(&path));
    fs::create_dir_all(repo_dir).map_err(io_at(repo_dir))?;
    let stores = [
        ("store", S3Backend::NAME),
        ("op_store", S3OpStore::NAME),
        ("op_heads", S3OpHeadsStore::NAME),
        ("index", DefaultIndexStore::NAME),
        ("submodule_store", DefaultSubmoduleStore::NAME),
        ("workspace_store", SimpleWorkspaceStore::NAME),
    ];
    for (dir, type_name) in stores {
        let path = repo_dir.join(dir);
        fs::create_dir(&path).map_err(io_at(&path))?;
        write(path.join("type"), type_name)?;
    }
    for dir in ["store", "op_store", "op_heads"] {
        write(repo_dir.join(dir).join(URL_FILE), url)?;
    }
    write(repo_dir.join("op_heads").join(LOG_FILE), log)?;
    DefaultIndexStore::init(&repo_dir.join("index")).map_err(other)?;
    DefaultSubmoduleStore::init(&repo_dir.join("submodule_store"));
    SimpleWorkspaceStore::init(&repo_dir.join("workspace_store")).map_err(other)?;
    Ok(())
}

/// Loads a repository from a `repo` directory written by [`write_repo_dir`].
pub fn load_repo_loader(
    settings: &UserSettings,
    repo_dir: &Path,
) -> Result<RepoLoader, LocalError> {
    RepoLoader::init_from_file_system(
        &garnet_repo::revision_settings(settings).map_err(other)?,
        repo_dir,
        &all_store_factories(),
    )
    .map_err(other)
}

/// How to choose the workspace when setting up a local directory.
#[derive(Debug, Clone)]
pub enum WorkspaceChoice {
    /// Create a workspace with a generated id.
    New,
    /// Attach to this workspace, creating it if the store doesn't have it.
    Named(String),
    /// Attach to this workspace, failing if the store doesn't have it.
    Existing(String),
}

/// Makes sure the workspace's operation log exists and returns the workspace
/// id and whether it was created. A new workspace starts at the root.
pub async fn ensure_workspace_log(
    remote: &Arc<Remote>,
    choice: &WorkspaceChoice,
) -> Result<(String, bool), LocalError> {
    let id = match choice {
        WorkspaceChoice::New => new_workspace_id(),
        WorkspaceChoice::Named(id) | WorkspaceChoice::Existing(id) => id.clone(),
    };
    validate_workspace_id(&id)?;
    let heads = S3OpHeadsStore::new(remote.clone(), workspace_log(&id));
    if !heads.stored_heads().await.map_err(other)?.is_empty() {
        return Ok((id, false));
    }
    if matches!(choice, WorkspaceChoice::Existing(_)) {
        return Err(LocalError::NoSuchWorkspace(id));
    }
    heads
        .add_head(&S3OpStore::root_operation_id_value())
        .await
        .map_err(other)?;
    Ok((id, true))
}

/// A workspace opened from the store, without any working copy.
pub struct OpenedWorkspace {
    /// The workspace id.
    pub id: String,
    pub loader: RepoLoader,
    /// The repo at the workspace's current operation.
    pub repo: Arc<ReadonlyRepo>,
}

/// Opens a workspace in the store at `url`, keeping local state (the commit
/// index) in `repo_dir`. The directory is created on first use and is a
/// cache: it can be deleted and will be rebuilt.
///
/// A workspace that has no working-copy commit yet gets an empty one on top
/// of the root commit.
pub async fn open_workspace(
    settings: &UserSettings,
    repo_dir: &Path,
    url: &str,
    choice: &WorkspaceChoice,
) -> Result<OpenedWorkspace, LocalError> {
    let remote = Remote::open(url).map_err(other)?;
    remote.ensure_repository_format().await.map_err(other)?;
    let (id, _created) = ensure_workspace_log(&remote, choice).await?;

    if !repo_dir.join("store").exists() {
        write_repo_dir(repo_dir, url, &workspace_log(&id))?;
    }
    let repo_dir = fs::canonicalize(repo_dir).map_err(io_at(repo_dir))?;
    let loader = load_repo_loader(settings, &repo_dir)?;

    let name = WorkspaceName::DEFAULT;
    let mut repo = loader.load_at_head(Some(name)).await.map_err(other)?;
    if repo.view().get_wc_commit_id(name).is_none() {
        let mut tx = repo.start_transaction();
        tx.set_workspace_name(name);
        let root_commit = repo.store().root_commit();
        tx.repo_mut()
            .check_out(name.to_owned(), &root_commit)
            .await
            .map_err(other)?;
        repo = tx
            .commit(format!("create workspace {id}"))
            .await
            .map_err(other)?;
    }
    Ok(OpenedWorkspace { id, loader, repo })
}
