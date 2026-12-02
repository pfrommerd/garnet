//! Explicit mmap support for immutable object keys.

use std::fmt;
use std::fs::File;
use std::io;
use std::ops::Range;
use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use async_trait::async_trait;
use bytes::Bytes;
use futures::{TryStreamExt as _, stream::BoxStream};
use object_store::{
    CopyOptions, GetOptions, GetResult, GetResultPayload, ListResult, MultipartUpload, ObjectMeta,
    ObjectStore, ObjectStoreExt as _, PutMultipartOptions, PutOptions, PutPayload, PutResult,
    RenameOptions, path::Path,
};
use sha2::{Digest as _, Sha256};
use tokio::io::AsyncWriteExt as _;
use tokio::sync::{Mutex, OnceCell};

#[derive(Debug, thiserror::Error)]
pub enum MapObjectError {
    #[error(transparent)]
    Store(#[from] object_store::Error),
    #[error("mapping cache I/O: {0}")]
    Io(#[from] io::Error),
    #[error("object size {0} exceeds mapping limit")]
    TooLarge(u64),
    #[error("disk mapping cache is disabled")]
    CacheDisabled,
}

#[async_trait]
pub trait MappableObjectStore: ObjectStore {
    /// Map the entire object. The key must identify immutable bytes. The
    /// result owns the mapping; zero-length and missing objects are distinct.
    async fn map_immutable(&self, path: &Path) -> Result<Option<Bytes>, MapObjectError>;
}

#[derive(Debug, Clone)]
pub struct MappingCache {
    /// A private local directory owned by Garnet. Do not edit its files in place.
    pub directory: PathBuf,
    pub max_bytes: u64,
    pub max_files: usize,
}

#[derive(Debug)]
pub struct MmapStore {
    inner: Arc<dyn ObjectStore>,
    cache: Option<MappingCache>,
    trust_local_files: bool,
    // Striped single-flight locks keep lock storage bounded.
    fills: [Mutex<()>; 64],
    cache_ready: OnceCell<()>,
    publications: AtomicUsize,
    published_bytes: AtomicU64,
}

const MAX_MAPPING: u64 = 128 * 1024 * 1024;

impl MmapStore {
    pub fn new(inner: Arc<dyn ObjectStore>, cache: Option<MappingCache>) -> Self {
        Self {
            inner,
            cache,
            trust_local_files: false,
            fills: std::array::from_fn(|_| Mutex::new(())),
            cache_ready: OnceCell::new(),
            publications: AtomicUsize::new(0),
            published_bytes: AtomicU64::new(0),
        }
    }

    /// The store's directory must be trusted and published files must never
    /// be modified in place, including by other processes. Replacing a path
    /// via rename or unlinking it does not modify any open inode.
    pub(crate) fn trust_local_files(mut self) -> Self {
        self.trust_local_files = true;
        self
    }
}

impl fmt::Display for MmapStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "MmapStore({})", self.inner)
    }
}

fn map_file(file: &File, size: u64) -> Result<Bytes, MapObjectError> {
    if size > MAX_MAPPING {
        return Err(MapObjectError::TooLarge(size));
    }
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() != size {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "not a complete regular object file",
        )
        .into());
    }
    if size == 0 {
        return Ok(Bytes::new());
    }
    // SAFETY: this is either a private published cache inode or a file from
    // an explicitly trusted local store. Neither is ever modified in place.
    let mmap = unsafe { memmap2::MmapOptions::new().len(size as usize).map(file)? };
    Ok(Bytes::from_owner(mmap))
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, MapObjectError> + Send + 'static,
) -> Result<T, MapObjectError> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(io::Error::other)?
}

async fn cached(path: PathBuf) -> Result<Option<Bytes>, MapObjectError> {
    blocking(move || {
        let file = match File::open(&path) {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err.into()),
        };
        let bytes = map_file(&file, file.metadata()?.len())?;
        // Linux atime can be disabled; explicitly touch it for eviction.
        let _ =
            file.set_times(std::fs::FileTimes::new().set_accessed(std::time::SystemTime::now()));
        Ok(Some(bytes))
    })
    .await
}

fn trim(cache: &MappingCache, keep: &FsPath) -> io::Result<()> {
    let mut files = Vec::new();
    let mut bytes = 0u64;
    for entry in std::fs::read_dir(&cache.directory)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("obj") {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        if !meta.is_file() {
            continue;
        }
        bytes = bytes.saturating_add(meta.len());
        files.push((meta.accessed().ok(), meta.len(), path));
    }
    files.sort_unstable();
    let mut count = files.len();
    for (_, size, path) in files {
        if bytes <= cache.max_bytes && count <= cache.max_files {
            break;
        }
        if path == keep {
            continue;
        }
        if std::fs::remove_file(path).is_ok() {
            count -= 1;
            bytes -= size;
        }
    }
    Ok(())
}

#[async_trait]
impl MappableObjectStore for MmapStore {
    async fn map_immutable(&self, path: &Path) -> Result<Option<Bytes>, MapObjectError> {
        if let Some(cache) = &self.cache {
            self.cache_ready
                .get_or_try_init(|| {
                    let directory = cache.directory.clone();
                    blocking(move || {
                        let mut builder = std::fs::DirBuilder::new();
                        builder.recursive(true);
                        #[cfg(unix)]
                        {
                            use std::os::unix::fs::DirBuilderExt as _;
                            builder.mode(0o700);
                        }
                        builder.create(&directory)?;
                        let metadata = std::fs::symlink_metadata(&directory)?;
                        #[cfg(unix)]
                        let private = {
                            use std::os::unix::fs::PermissionsExt as _;
                            metadata.permissions().mode() & 0o077 == 0
                        };
                        #[cfg(not(unix))]
                        let private = true;
                        if !metadata.is_dir() || !private {
                            return Err(io::Error::new(
                                io::ErrorKind::PermissionDenied,
                                "mmap cache must be a private directory",
                            )
                            .into());
                        }
                        Ok(())
                    })
                })
                .await?;
        }
        let digest = Sha256::digest(path.as_ref().as_bytes());
        let target = self.cache.as_ref().map(|cache| {
            cache
                .directory
                .join(format!("{}.obj", crate::gitfmt::hex(&digest)))
        });
        if let Some(target) = &target {
            if let Some(bytes) = cached(target.clone()).await? {
                return Ok(Some(bytes));
            }
        }
        let _fill = self.fills[digest[0] as usize % self.fills.len()]
            .lock()
            .await;
        if let Some(target) = &target {
            if let Some(bytes) = cached(target.clone()).await? {
                return Ok(Some(bytes));
            }
        }
        let result = match self.inner.get(path).await {
            Ok(result) => result,
            Err(object_store::Error::NotFound { .. }) => return Ok(None),
            Err(err) => return Err(err.into()),
        };
        let size = result.meta.size;
        if size > MAX_MAPPING {
            return Err(MapObjectError::TooLarge(size));
        }
        if size == 0 {
            return Ok(Some(Bytes::new()));
        }
        if self.trust_local_files
            && let GetResultPayload::File(file, _) = result.payload
        {
            return blocking(move || map_file(&file, size).map(Some)).await;
        }
        let (Some(cache), Some(target)) = (&self.cache, target) else {
            return Err(MapObjectError::CacheDisabled);
        };
        if size > cache.max_bytes || cache.max_files == 0 {
            return Err(MapObjectError::TooLarge(size));
        }
        let directory = cache.directory.clone();
        let (mut file, temp) =
            blocking(move || Ok(tempfile::NamedTempFile::new_in(directory)?.into_parts()))
                .await
                .map(|(file, temp)| (tokio::fs::File::from_std(file), temp))?;
        let mut stream = result.into_stream();
        let mut written = 0;
        while let Some(piece) = stream.try_next().await? {
            written += piece.len() as u64;
            if written > size {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "object exceeds declared size",
                )
                .into());
            }
            file.write_all(&piece).await?;
        }
        if written != size {
            return Err(
                io::Error::new(io::ErrorKind::UnexpectedEof, "incomplete object download").into(),
            );
        }
        file.flush().await?;
        file.sync_data().await?;
        let file = file.into_std().await;
        let cache = cache.clone();
        let sweep = self
            .publications
            .fetch_add(1, Ordering::Relaxed)
            .is_multiple_of((cache.max_files / 32).clamp(1, 32))
            || self
                .published_bytes
                .fetch_add(size, Ordering::Relaxed)
                .saturating_add(size)
                > cache.max_bytes / 32;
        if sweep {
            self.published_bytes.store(0, Ordering::Relaxed);
        }
        blocking(move || {
            // Map our validated inode before publishing. Other processes may
            // win publication or evict the name without affecting this map.
            let bytes = map_file(&file, size)?;
            match temp.persist_noclobber(&target) {
                Ok(()) => (),
                Err(err) if err.error.kind() == io::ErrorKind::AlreadyExists => (),
                Err(err) => return Err(err.error.into()),
            }
            if sweep && let Err(err) = trim(&cache, &target) {
                tracing::warn!(%err, "could not trim mapping cache");
            }
            Ok(Some(bytes))
        })
        .await
    }
}

#[async_trait]
impl ObjectStore for MmapStore {
    async fn put_opts(
        &self,
        path: &Path,
        data: PutPayload,
        opts: PutOptions,
    ) -> object_store::Result<PutResult> {
        self.inner.put_opts(path, data, opts).await
    }
    async fn put_multipart_opts(
        &self,
        path: &Path,
        opts: PutMultipartOptions,
    ) -> object_store::Result<Box<dyn MultipartUpload>> {
        self.inner.put_multipart_opts(path, opts).await
    }
    async fn get_opts(&self, path: &Path, opts: GetOptions) -> object_store::Result<GetResult> {
        self.inner.get_opts(path, opts).await
    }
    async fn get_ranges(
        &self,
        path: &Path,
        ranges: &[Range<u64>],
    ) -> object_store::Result<Vec<Bytes>> {
        self.inner.get_ranges(path, ranges).await
    }
    fn delete_stream(
        &self,
        paths: BoxStream<'static, object_store::Result<Path>>,
    ) -> BoxStream<'static, object_store::Result<Path>> {
        self.inner.delete_stream(paths)
    }
    fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
        self.inner.list(prefix)
    }
    fn list_with_offset(
        &self,
        prefix: Option<&Path>,
        offset: &Path,
    ) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
        self.inner.list_with_offset(prefix, offset)
    }
    async fn list_with_delimiter(&self, prefix: Option<&Path>) -> object_store::Result<ListResult> {
        self.inner.list_with_delimiter(prefix).await
    }
    async fn copy_opts(
        &self,
        src: &Path,
        dst: &Path,
        opts: CopyOptions,
    ) -> object_store::Result<()> {
        self.inner.copy_opts(src, dst, opts).await
    }
    async fn rename_opts(
        &self,
        src: &Path,
        dst: &Path,
        opts: RenameOptions,
    ) -> object_store::Result<()> {
        self.inner.rename_opts(src, dst, opts).await
    }
}
