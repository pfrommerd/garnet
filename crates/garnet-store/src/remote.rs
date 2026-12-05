//! Connection to the object store that holds a repository.
//!
//! All I/O runs on a dedicated tokio runtime so that callers may use any
//! executor (jj polls backend futures from arbitrary contexts).

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::Mutex;

use bytes::Bytes;
use futures::TryStreamExt as _;
use object_store::ObjectStore;
use object_store::ObjectStoreExt as _;
use object_store::PutMode;
use object_store::PutOptions;
use object_store::PutPayload;
use object_store::memory::InMemory;
use object_store::path::Path as ObjPath;
use sha2::{Digest as _, Sha256};
use thiserror::Error;
use tokio::sync::broadcast;
use url::Url;

use crate::mmap_store::{MapObjectError, MappableObjectStore, MappingCache, MmapStore};
use crate::redb_store::RedbStore;

#[derive(Debug, Error)]
pub enum RemoteError {
    #[error("Unsupported Garnet store format; expected a BLAKE3 store or an empty store")]
    UnsupportedFormat,
    #[error("Invalid store URL '{url}'")]
    InvalidUrl {
        url: String,
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },
    #[error("Object store error at '{key}'")]
    Store {
        key: String,
        #[source]
        source: object_store::Error,
    },
    #[error("Object store task failed")]
    Join(#[source] tokio::task::JoinError),
    #[error("Could not map object '{key}'")]
    Map {
        key: String,
        #[source]
        source: MapObjectError,
    },
}

impl RemoteError {
    /// Whether the error means the object doesn't exist.
    pub fn is_not_found(&self) -> bool {
        matches!(
            self,
            Self::Store {
                source: object_store::Error::NotFound { .. },
                ..
            }
        )
    }
}

pub type RemoteResult<T> = Result<T, RemoteError>;

static RUNTIME: LazyLock<tokio::runtime::Runtime> = LazyLock::new(|| {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .thread_name("garnet-io")
        .enable_all()
        .build()
        .expect("failed to start garnet I/O runtime")
});

/// Handle to the runtime that performs object store I/O.
pub fn runtime() -> &'static tokio::runtime::Handle {
    RUNTIME.handle()
}

/// Runs `fut` on the I/O runtime and waits for it from any executor.
pub async fn on_runtime<T, F>(fut: F) -> RemoteResult<T>
where
    F: Future<Output = RemoteResult<T>> + Send + 'static,
    T: Send + 'static,
{
    RUNTIME.spawn(fut).await.map_err(RemoteError::Join)?
}

static MEMORY_STORES: LazyLock<Mutex<HashMap<String, Arc<InMemory>>>> =
    LazyLock::new(Default::default);
static OPEN_REMOTES: LazyLock<Mutex<HashMap<String, Arc<Remote>>>> =
    LazyLock::new(Default::default);
static MEMORY_EVENTS: LazyLock<Mutex<HashMap<String, broadcast::Sender<ObjPath>>>> =
    LazyLock::new(Default::default);

/// A repository location inside an object store.
#[derive(Debug)]
pub struct Remote {
    url: String,
    store: Arc<dyn MappableObjectStore>,
    prefix: ObjPath,
    events: Option<broadcast::Sender<ObjPath>>,
    redb_coordination: Option<PathBuf>,
}

fn is_redb_path(url: &Url, path: &Path) -> bool {
    url.scheme() == "file"
        && !url.path().ends_with('/')
        && path
            .file_name()
            .is_some_and(|name| name.as_encoded_bytes().ends_with(b".gndb"))
}

impl Remote {
    /// An unmarked, nonempty store must not acquire new-format objects: the
    /// previous SHA-256 IDs have the same width as native BLAKE3 IDs.
    pub(crate) async fn ensure_repository_format(&self) -> RemoteResult<()> {
        const KEY: &str = "schema-version";
        const FORMAT: &[u8] = b"garnet-blake3-v1\n";
        let check = |marker: Option<Bytes>| match marker.as_deref() {
            Some(FORMAT) => Ok(()),
            _ => Err(RemoteError::UnsupportedFormat),
        };
        if let Some(marker) = self.get(KEY).await? {
            return check(Some(marker));
        }
        let store = self.store.clone();
        let prefix = self.prefix.clone();
        let empty = on_runtime(async move {
            store
                .list(Some(&prefix))
                .try_next()
                .await
                .map(|first| first.is_none())
                .map_err(|source| RemoteError::Store {
                    key: prefix.to_string(),
                    source,
                })
        })
        .await?;
        if empty && self.put_if_absent(KEY, Bytes::from_static(FORMAT)).await? {
            return Ok(());
        }
        // A concurrent initializer may have won between the GET and LIST/PUT.
        check(self.get(KEY).await?)
    }

    /// Opens the store named by `url`. Remotes are shared per URL within a
    /// process so that caches and connections are reused.
    ///
    /// Supported schemes are whatever `object_store` was built with (`s3://`,
    /// `file://`), plus `memory://<name>[/<prefix>]` for in-process stores.
    /// `file://` paths ending in `.gndb` use redb instead of a directory.
    /// A `file://` directory must be trusted: never edit or truncate published
    /// object files in place while Garnet is using the store.
    pub fn open(url: &str) -> RemoteResult<Arc<Self>> {
        let mut open = OPEN_REMOTES.lock().unwrap();
        if let Some(remote) = open.get(url) {
            return Ok(remote.clone());
        }
        let store = open_object_store(url)?;
        let remote = Self::for_objects(url, store);
        open.insert(url.to_owned(), remote.clone());
        Ok(remote)
    }

    pub(crate) fn for_objects(url: &str, store: Arc<dyn MappableObjectStore>) -> Arc<Self> {
        let parsed = Url::parse(url).ok();
        let redb_coordination = parsed
            .as_ref()
            .and_then(|url| {
                url.to_file_path()
                    .ok()
                    .filter(|path| is_redb_path(url, path))
            })
            .map(|path| {
                path.canonicalize()
                    .unwrap_or(path)
                    .with_added_extension("coord")
            });
        Arc::new(Self {
            url: url.to_owned(),
            store,
            prefix: ObjPath::default(),
            redb_coordination,
            events: parsed.filter(|url| url.scheme() == "memory").map(|url| {
                let prefix = ObjPath::parse(url.path()).expect("valid memory prefix");
                let key = format!("{}/{}", url.host_str().unwrap_or_default(), prefix);
                MEMORY_EVENTS
                    .lock()
                    .unwrap()
                    .entry(key)
                    .or_insert_with(|| broadcast::channel(256).0)
                    .clone()
            }),
        })
    }

    /// Wraps an existing store. Intended for tests.
    pub fn with_store(url: &str, store: Arc<dyn ObjectStore>, prefix: &str) -> Arc<Self> {
        Self::with_mappable_store(url, Arc::new(MmapStore::new(store, None)), prefix)
    }

    pub fn with_mappable_store(
        url: &str,
        store: Arc<dyn MappableObjectStore>,
        prefix: &str,
    ) -> Arc<Self> {
        Arc::new(Self {
            url: url.to_owned(),
            store,
            prefix: ObjPath::from(prefix),
            events: None,
            redb_coordination: None,
        })
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn object_store(&self) -> &Arc<dyn MappableObjectStore> {
        &self.store
    }

    fn path(&self, key: &str) -> ObjPath {
        let mut path = self.prefix.clone();
        for part in key.split('/').filter(|part| !part.is_empty()) {
            path = path.join(part);
        }
        path
    }

    pub(crate) fn local_path(&self, key: &str) -> Option<PathBuf> {
        let url = Url::parse(&self.url).ok()?;
        let root = url.to_file_path().ok()?;
        (!is_redb_path(&url, &root)).then(|| root.join(key))
    }

    pub(crate) fn lock_path(&self, key: &str) -> Option<PathBuf> {
        self.redb_coordination
            .as_ref()
            .map(|root| root.join(key))
            .or_else(|| self.local_path(key))
    }

    pub(crate) fn subscribe(
        &self,
        key: &str,
    ) -> garnet_repo::Result<Option<garnet_repo::HeadSubscription>> {
        if let Some(events) = &self.events {
            Ok(Some(crate::watch::memory_stream(
                events.subscribe(),
                self.path(key),
            )))
        } else if let Some(root) = &self.redb_coordination {
            Ok(Some(crate::watch::signal_directory(&root.join(key))?))
        } else if let Some(path) = self.local_path(key) {
            Ok(Some(crate::watch::filesystem(&path)?))
        } else {
            Ok(None)
        }
    }

    pub(crate) async fn changed(&self, dir: &str, key: &str) {
        if let Some(events) = &self.events {
            let _ = events.send(self.path(key));
        } else if let Some(root) = &self.redb_coordination {
            let path = root.join(dir);
            match runtime()
                .spawn_blocking(move || crate::watch::signal(&path))
                .await
            {
                Ok(Ok(())) => {}
                Ok(Err(err)) => tracing::warn!(%err, %dir, "could not notify workspace watchers"),
                Err(err) => tracing::warn!(%err, %dir, "workspace notification task failed"),
            }
        }
    }

    /// Reads a whole object, or `None` if it doesn't exist.
    pub async fn get(&self, key: &str) -> RemoteResult<Option<Bytes>> {
        let store = self.store.clone();
        let path = self.path(key);
        let key = key.to_owned();
        on_runtime(async move {
            match store.get(&path).await {
                Ok(result) => match result.bytes().await {
                    Ok(bytes) => Ok(Some(bytes)),
                    Err(source) => Err(RemoteError::Store { key, source }),
                },
                Err(object_store::Error::NotFound { .. }) => Ok(None),
                Err(source) => Err(RemoteError::Store { key, source }),
            }
        })
        .await
    }

    /// Reads immutable contents, using mmap where the backend supports it.
    pub async fn get_immutable(&self, key: &str) -> RemoteResult<Option<Bytes>> {
        // redb read guards are tied to a transaction. Use the owned copy
        // directly instead of asking the filesystem mapping wrapper first.
        if self.redb_coordination.is_some() {
            return self.get(key).await;
        }
        let store = self.store.clone();
        let path = self.path(key);
        let owned_key = key.to_owned();
        match on_runtime(async move {
            store
                .map_immutable(&path)
                .await
                .map_err(|source| RemoteError::Map {
                    key: owned_key,
                    source,
                })
        })
        .await
        {
            Err(RemoteError::Map {
                source: MapObjectError::Io(_) | MapObjectError::CacheDisabled,
                ..
            }) => self.get(key).await,
            result => result,
        }
    }

    /// Reads a byte range of an object.
    pub async fn get_range(&self, key: &str, range: std::ops::Range<u64>) -> RemoteResult<Bytes> {
        let store = self.store.clone();
        let path = self.path(key);
        let key = key.to_owned();
        on_runtime(async move {
            store
                .get_range(&path, range)
                .await
                .map_err(|source| RemoteError::Store { key, source })
        })
        .await
    }

    /// Checks for an object without downloading its body.
    pub async fn exists(&self, key: &str) -> RemoteResult<bool> {
        let store = self.store.clone();
        let path = self.path(key);
        let key = key.to_owned();
        on_runtime(async move {
            match store.head(&path).await {
                Ok(_) => Ok(true),
                Err(object_store::Error::NotFound { .. }) => Ok(false),
                Err(source) => Err(RemoteError::Store { key, source }),
            }
        })
        .await
    }

    /// Writes an object, replacing any existing one.
    pub async fn put(&self, key: &str, data: Bytes) -> RemoteResult<()> {
        let store = self.store.clone();
        let path = self.path(key);
        let key = key.to_owned();
        on_runtime(async move {
            store
                .put(&path, PutPayload::from_bytes(data))
                .await
                .map(|_| ())
                .map_err(|source| RemoteError::Store { key, source })
        })
        .await
    }

    /// Writes an object only if none exists at `key`. Returns whether this
    /// call created it.
    pub async fn put_if_absent(&self, key: &str, data: Bytes) -> RemoteResult<bool> {
        let store = self.store.clone();
        let path = self.path(key);
        let key = key.to_owned();
        on_runtime(async move {
            let options = PutOptions {
                mode: PutMode::Create,
                ..Default::default()
            };
            match store
                .put_opts(&path, PutPayload::from_bytes(data), options)
                .await
            {
                Ok(_) => Ok(true),
                Err(object_store::Error::AlreadyExists { .. }) => Ok(false),
                Err(source) => Err(RemoteError::Store { key, source }),
            }
        })
        .await
    }

    /// Deletes an object. Deleting a missing object is not an error.
    pub async fn delete(&self, key: &str) -> RemoteResult<()> {
        let store = self.store.clone();
        let path = self.path(key);
        let key = key.to_owned();
        on_runtime(async move {
            match store.delete(&path).await {
                Ok(()) | Err(object_store::Error::NotFound { .. }) => Ok(()),
                Err(source) => Err(RemoteError::Store { key, source }),
            }
        })
        .await
    }

    /// Lists the keys below the directory `dir`, relative to `dir`.
    pub async fn list(&self, dir: &str) -> RemoteResult<Vec<String>> {
        let store = self.store.clone();
        let path = self.path(dir);
        let dir = dir.to_owned();
        on_runtime(async move {
            let metas: Vec<_> = store
                .list(Some(&path))
                .try_collect()
                .await
                .map_err(|source| RemoteError::Store {
                    key: dir.clone(),
                    source,
                })?;
            let base_len = path.as_ref().len();
            Ok(metas
                .into_iter()
                .map(|meta| {
                    let full: &str = meta.location.as_ref();
                    full[base_len..].trim_start_matches('/').to_owned()
                })
                .collect())
        })
        .await
    }
}

/// Configure an object store with repo-relative keys and mmap support.
pub fn open_object_store(url: &str) -> RemoteResult<Arc<MmapStore>> {
    let invalid = |source: Box<dyn std::error::Error + Send + Sync>| RemoteError::InvalidUrl {
        url: url.to_owned(),
        source,
    };
    let parsed = Url::parse(url).map_err(|err| invalid(err.into()))?;
    if parsed.scheme() == "file" {
        match parsed.to_file_path() {
            Ok(path) if is_redb_path(&parsed, &path) => {
                let store = RedbStore::open(&path).map_err(|source| RemoteError::Store {
                    key: path.display().to_string(),
                    source,
                })?;
                return Ok(Arc::new(MmapStore::new(Arc::new(store), None)));
            }
            Err(()) if parsed.path().ends_with(".gndb") => {
                return Err(invalid("expected a local file path".into()));
            }
            _ => {}
        }
    }
    let (store, prefix): (Arc<dyn ObjectStore>, ObjPath) = if parsed.scheme() == "memory" {
        let name = parsed.host_str().unwrap_or("").to_owned();
        let store = MEMORY_STORES
            .lock()
            .unwrap()
            .entry(name)
            .or_insert_with(|| Arc::new(InMemory::new()))
            .clone();
        let prefix = ObjPath::parse(parsed.path()).map_err(|err| invalid(err.into()))?;
        (store, prefix)
    } else {
        // Credentials and endpoints come from the environment, using the
        // same variable names the cloud SDKs use.
        let options = std::env::vars().filter_map(|(key, value)| {
            let lower = key.to_ascii_lowercase();
            ["aws_", "google_", "azure_"]
                .iter()
                .any(|p| lower.starts_with(p))
                .then_some((lower, value))
        });
        let _guard = RUNTIME.enter();
        let (store, prefix) =
            object_store::parse_url_opts(&parsed, options).map_err(|err| invalid(err.into()))?;
        (Arc::from(store), prefix)
    };
    let cache = if matches!(parsed.scheme(), "file" | "memory") {
        None
    } else {
        std::env::var_os("XDG_CACHE_HOME")
            .map(std::path::PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME").map(|dir| std::path::PathBuf::from(dir).join(".cache"))
            })
            .map(|dir| MappingCache {
                directory: dir
                    .join("garnet")
                    .join("objects")
                    .join(crate::gitfmt::hex(&Sha256::digest(url.as_bytes()))),
                max_bytes: 4 * 1024 * 1024 * 1024,
                max_files: 65_536,
            })
    };
    let store = Arc::new(object_store::prefix::PrefixStore::new(store, prefix));
    let mut store = MmapStore::new(store, cache);
    if parsed.scheme() == "file" {
        store = store.trust_local_files();
    }
    Ok(Arc::new(store))
}
