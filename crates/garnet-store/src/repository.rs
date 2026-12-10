//! The repository of one object store: its objects, operations, workspace
//! catalog, aliases and local commit index.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use garnet_core::data_index::NoDataIndex;
use garnet_core::{Backend as _, CompositeRepository, Result};

use crate::index::LocalGraphIndexStore;
use crate::mmap_store::MappableObjectStore;
use crate::remote::open_object_store;
use crate::workspaces::ObjectWorkspaceProvider;
use crate::{Remote, S3Aliases, S3Backend, S3OpStore};

/// One store's repository, searched through data index `D`.
pub type StoreRepository<D = NoDataIndex> = CompositeRepository<
    S3Backend,
    S3OpStore,
    ObjectWorkspaceProvider,
    S3Aliases,
    LocalGraphIndexStore,
    D,
>;

/// Open the store at `url`, keeping its catalog cache and commit index in
/// `state`. The result has no search; a caller that has a data index attaches
/// it with [`CompositeRepository::with_data_index`].
pub fn open(url: &str, state: &Path) -> Result<StoreRepository> {
    over(open_object_store(url)?, state, url)
}

/// [`open`] over objects the caller already holds. `location` names them in
/// URLs and cache keys, and may be empty.
pub fn over<S: MappableObjectStore + 'static>(
    objects: Arc<S>,
    state: &Path,
    location: &str,
) -> Result<StoreRepository> {
    let io = Remote::for_objects(location, objects);
    pollster::block_on(io.ensure_repository_format())?;
    let backend = S3Backend::new(io.clone());
    let operations = S3OpStore::new(
        io.clone(),
        jj_lib::op_store::RootOperationData {
            root_commit_id: backend.root_commit_id().0.clone(),
        },
    );
    let index = Arc::new(LocalGraphIndexStore::open(
        &state.join("index"),
        Arc::new(backend.clone()),
    )?);
    Ok(CompositeRepository::new(
        backend,
        operations,
        ObjectWorkspaceProvider::new(io.clone(), Some(state)),
        S3Aliases::new(io),
        index,
        Arc::new(NoDataIndex),
    ))
}

/// Where a search index for the store at `location` is kept: with the user's
/// caches when the store has a location, otherwise beside its other state.
pub fn search_dir(location: &str, state: &Path) -> PathBuf {
    use sha2::Digest as _;
    let cache = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|p| PathBuf::from(p).join(".cache")));
    cache.filter(|_| !location.is_empty()).map_or_else(
        || state.join("code-search"),
        |p| {
            p.join("garnet/code-search")
                .join(crate::gitfmt::hex(&sha2::Sha256::digest(
                    location.as_bytes(),
                )))
        },
    )
}
