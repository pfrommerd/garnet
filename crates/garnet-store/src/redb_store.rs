//! A single-file object store shared by Garnet processes through redb.

use std::collections::BTreeSet;
use std::fmt;
use std::ops::{Bound, Range};
use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use async_trait::async_trait;
use bytes::Bytes;
use chrono::{DateTime, Utc};
use futures::{StreamExt as _, TryStreamExt as _, stream, stream::BoxStream};
use object_store::{
    Attribute, Attributes, CopyMode, CopyOptions, Error, GetOptions, GetRange, GetResult,
    GetResultPayload, ListResult, MultipartUpload, ObjectMeta, ObjectStore, PutMode,
    PutMultipartOptions, PutOptions, PutPayload, PutResult, RenameOptions, RenameTargetMode,
    Result, UploadPart, path::Path,
};
use redb::{ConcurrencyMode, Database, ReadableDatabase as _, ReadableTable as _, TableDefinition};
use serde::{Deserialize, Serialize};

const DATA: TableDefinition<&str, &[u8]> = TableDefinition::new("object-data-v1");
// Keep HEAD and LIST out of the (potentially much larger) data table.
const META: TableDefinition<&str, &[u8]> = TableDefinition::new("object-meta-v1");
const LIST_PAGE_SIZE: usize = 256;

#[derive(Clone, Debug)]
pub(crate) struct RedbStore {
    path: PathBuf,
    db: Arc<Database>,
}

fn generic(source: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> Error {
    Error::Generic {
        store: "redb",
        source: source.into(),
    }
}

fn missing(path: &Path) -> Error {
    Error::NotFound {
        path: path.to_string(),
        source: "object does not exist".into(),
    }
}

fn exists(path: &Path) -> Error {
    Error::AlreadyExists {
        path: path.to_string(),
        source: "object already exists".into(),
    }
}

#[derive(Serialize, Deserialize)]
enum StoredAttribute {
    ContentDisposition,
    ContentEncoding,
    ContentLanguage,
    ContentType,
    CacheControl,
    StorageClass,
    Metadata(String),
}

#[derive(Serialize, Deserialize)]
struct Metadata {
    size: u64,
    modified: SystemTime,
    etag: [u8; 16],
    attributes: Vec<(StoredAttribute, String)>,
}

impl Metadata {
    fn new(size: usize, attrs: Attributes) -> Result<Self> {
        let attributes = attrs
            .iter()
            .map(|(attr, value)| {
                let attr = match attr {
                    Attribute::ContentDisposition => StoredAttribute::ContentDisposition,
                    Attribute::ContentEncoding => StoredAttribute::ContentEncoding,
                    Attribute::ContentLanguage => StoredAttribute::ContentLanguage,
                    Attribute::ContentType => StoredAttribute::ContentType,
                    Attribute::CacheControl => StoredAttribute::CacheControl,
                    Attribute::StorageClass => StoredAttribute::StorageClass,
                    Attribute::Metadata(key) => StoredAttribute::Metadata(key.to_string()),
                    _ => return Err(generic(format!("unsupported object attribute {attr:?}"))),
                };
                Ok((attr, value.to_string()))
            })
            .collect::<Result<_>>()?;
        Ok(Self {
            size: size as u64,
            modified: SystemTime::now(),
            etag: rand::random(),
            attributes,
        })
    }

    fn object_meta(&self, location: Path) -> ObjectMeta {
        ObjectMeta {
            location,
            size: self.size,
            last_modified: DateTime::<Utc>::from(self.modified),
            e_tag: Some(self.etag()),
            version: None,
        }
    }

    fn etag(&self) -> String {
        format!("\"{}\"", crate::gitfmt::hex(&self.etag))
    }

    fn into_attributes(self) -> Attributes {
        self.attributes
            .into_iter()
            .map(|(attr, value)| {
                let attr = match attr {
                    StoredAttribute::ContentDisposition => Attribute::ContentDisposition,
                    StoredAttribute::ContentEncoding => Attribute::ContentEncoding,
                    StoredAttribute::ContentLanguage => Attribute::ContentLanguage,
                    StoredAttribute::ContentType => Attribute::ContentType,
                    StoredAttribute::CacheControl => Attribute::CacheControl,
                    StoredAttribute::StorageClass => Attribute::StorageClass,
                    StoredAttribute::Metadata(key) => Attribute::Metadata(key.into()),
                };
                (attr, value)
            })
            .collect()
    }
}

impl RedbStore {
    pub(crate) fn open(path: &FsPath) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(generic)?;
        }
        let db = Database::builder()
            .set_concurrency_mode(ConcurrencyMode::MultiWriter)
            .create(path)
            .map_err(generic)?;
        // Existing repositories need not contend for the write lock on open.
        let read = db.begin_read().map_err(generic)?;
        let initialized = match read.open_table(META) {
            Ok(_) => true,
            Err(redb::TableError::TableDoesNotExist(_)) => false,
            Err(err) => return Err(generic(err)),
        };
        drop(read);
        if !initialized {
            let write = db.begin_write().map_err(generic)?;
            write.open_table(DATA).map_err(generic)?;
            write.open_table(META).map_err(generic)?;
            write.commit().map_err(generic)?;
        }
        Ok(Self {
            path: path.to_owned(),
            db: Arc::new(db),
        })
    }

    async fn blocking<T: Send + 'static>(
        &self,
        op: impl FnOnce(&Database) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let db = self.db.clone();
        crate::remote::runtime()
            .spawn_blocking(move || op(&db))
            .await
            .map_err(generic)?
    }

    fn list_from(
        &self,
        prefix: Option<&Path>,
        offset: Option<&Path>,
    ) -> BoxStream<'static, Result<ObjectMeta>> {
        let prefix = prefix
            .filter(|p| !p.as_ref().is_empty())
            .map_or_else(String::new, |p| format!("{p}/"));
        let offset = offset.map(ToString::to_string);
        stream::try_unfold(
            (self.clone(), prefix, offset),
            |(store, prefix, offset)| async move {
                let scan_prefix = prefix.clone();
                let page = store
                    .blocking(move |db| {
                        let read = db.begin_read().map_err(generic)?;
                        let table = read.open_table(META).map_err(generic)?;
                        let start = match offset.as_deref() {
                            Some(offset) if offset >= scan_prefix.as_str() => {
                                Bound::Excluded(offset)
                            }
                            _ => Bound::Included(scan_prefix.as_str()),
                        };
                        let mut page = Vec::new();
                        for entry in table.range((start, Bound::Unbounded)).map_err(generic)? {
                            let (key, value) = entry.map_err(generic)?;
                            if !key.value().starts_with(&scan_prefix) {
                                break;
                            }
                            let location = Path::parse(key.value())?;
                            let meta: Metadata =
                                bincode::deserialize(value.value()).map_err(generic)?;
                            page.push(meta.object_meta(location));
                            if page.len() == LIST_PAGE_SIZE {
                                break;
                            }
                        }
                        Ok(page)
                    })
                    .await?;
                let Some(last) = page.last() else {
                    return Ok::<_, Error>(None);
                };
                let offset = Some(last.location.to_string());
                Ok(Some((
                    stream::iter(page.into_iter().map(Ok)),
                    (store, prefix, offset),
                )))
            },
        )
        .try_flatten()
        .boxed()
    }

    async fn copy_or_rename(
        &self,
        from: &Path,
        to: &Path,
        create: bool,
        rename: bool,
    ) -> Result<()> {
        let (from, to) = (from.clone(), to.clone());
        self.blocking(move |db| {
            let write = db.begin_write().map_err(generic)?;
            {
                let mut table = write.open_table(META).map_err(generic)?;
                let mut meta: Metadata = bincode::deserialize(
                    table
                        .get(from.as_ref())
                        .map_err(generic)?
                        .ok_or_else(|| missing(&from))?
                        .value(),
                )
                .map_err(generic)?;
                if create && table.get(to.as_ref()).map_err(generic)?.is_some() {
                    return Err(exists(&to));
                }
                if rename && from == to {
                    return Ok(());
                }
                if !rename {
                    meta.modified = SystemTime::now();
                    meta.etag = rand::random();
                }
                let mut data = write.open_table(DATA).map_err(generic)?;
                let payload = data
                    .get(from.as_ref())
                    .map_err(generic)?
                    .ok_or_else(|| generic("object metadata has no data"))?
                    .value()
                    .to_vec();
                data.insert(to.as_ref(), payload.as_slice())
                    .map_err(generic)?;
                let header = bincode::serialize(&meta).map_err(generic)?;
                table
                    .insert(to.as_ref(), header.as_slice())
                    .map_err(generic)?;
                if rename {
                    data.remove(from.as_ref()).map_err(generic)?;
                    table.remove(from.as_ref()).map_err(generic)?;
                }
            }
            write.commit().map_err(generic)
        })
        .await
    }
}

impl fmt::Display for RedbStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "redb({})", self.path.display())
    }
}

#[async_trait]
impl ObjectStore for RedbStore {
    async fn put_opts(
        &self,
        path: &Path,
        payload: PutPayload,
        opts: PutOptions,
    ) -> Result<PutResult> {
        let path = path.clone();
        self.blocking(move |db| {
            let payload = Bytes::from(payload);
            let meta = Metadata::new(payload.len(), opts.attributes)?;
            let write = db.begin_write().map_err(generic)?;
            {
                let mut table = write.open_table(META).map_err(generic)?;
                match opts.mode {
                    PutMode::Overwrite => {}
                    PutMode::Create => {
                        if table.get(path.as_ref()).map_err(generic)?.is_some() {
                            return Err(exists(&path));
                        }
                    }
                    PutMode::Update(version) => {
                        let current = table
                            .get(path.as_ref())
                            .map_err(generic)?
                            .map(|entry| bincode::deserialize::<Metadata>(entry.value()))
                            .transpose()
                            .map_err(generic)?;
                        if version.version.is_some()
                            || !current.is_some_and(|meta| {
                                version
                                    .e_tag
                                    .as_ref()
                                    .is_some_and(|etag| *etag == meta.etag())
                            })
                        {
                            return Err(Error::Precondition {
                                path: path.to_string(),
                                source: "object ETag does not match".into(),
                            });
                        }
                    }
                }
                let header = bincode::serialize(&meta).map_err(generic)?;
                table
                    .insert(path.as_ref(), header.as_slice())
                    .map_err(generic)?;
                write
                    .open_table(DATA)
                    .map_err(generic)?
                    .insert(path.as_ref(), payload.as_ref())
                    .map_err(generic)?;
            }
            write.commit().map_err(generic)?;
            Ok(PutResult {
                e_tag: Some(meta.etag()),
                version: None,
                extensions: Default::default(),
            })
        })
        .await
    }

    async fn put_multipart_opts(
        &self,
        path: &Path,
        opts: PutMultipartOptions,
    ) -> Result<Box<dyn MultipartUpload>> {
        Ok(Box::new(RedbUpload {
            store: self.clone(),
            path: path.clone(),
            parts: Some(Vec::new()),
            attributes: opts.attributes,
        }))
    }

    async fn get_opts(&self, path: &Path, opts: GetOptions) -> Result<GetResult> {
        let path = path.clone();
        self.blocking(move |db| {
            if opts.version.is_some() {
                return Err(missing(&path));
            }
            let read = db.begin_read().map_err(generic)?;
            let table = read.open_table(META).map_err(generic)?;
            let entry = table
                .get(path.as_ref())
                .map_err(generic)?
                .ok_or_else(|| missing(&path))?;
            let stored: Metadata = bincode::deserialize(entry.value()).map_err(generic)?;
            let meta = stored.object_meta(path);
            opts.check_preconditions(&meta)?;
            let range = match opts.range {
                Some(range) => range.as_range(meta.size).map_err(generic)?,
                None => 0..meta.size,
            };
            let payload = if opts.head {
                GetResultPayload::Stream(stream::empty().boxed())
            } else {
                let table = read.open_table(DATA).map_err(generic)?;
                let entry = table
                    .get(meta.location.as_ref())
                    .map_err(generic)?
                    .ok_or_else(|| generic("object metadata has no data"))?;
                let data = entry.value();
                if data.len() as u64 != meta.size {
                    return Err(generic("object size does not match its metadata"));
                }
                let data = Bytes::copy_from_slice(&data[range.start as usize..range.end as usize]);
                GetResultPayload::Stream(stream::iter([Ok(data)]).boxed())
            };
            Ok(GetResult {
                payload,
                meta,
                range,
                attributes: stored.into_attributes(),
                extensions: Default::default(),
            })
        })
        .await
    }

    async fn get_ranges(&self, path: &Path, ranges: &[Range<u64>]) -> Result<Vec<Bytes>> {
        let (path, ranges) = (path.clone(), ranges.to_vec());
        self.blocking(move |db| {
            let read = db.begin_read().map_err(generic)?;
            let table = read.open_table(DATA).map_err(generic)?;
            let entry = table
                .get(path.as_ref())
                .map_err(generic)?
                .ok_or_else(|| missing(&path))?;
            let data = entry.value();
            ranges
                .into_iter()
                .map(|range| {
                    let range = GetRange::Bounded(range)
                        .as_range(data.len() as u64)
                        .map_err(generic)?;
                    Ok(Bytes::copy_from_slice(
                        &data[range.start as usize..range.end as usize],
                    ))
                })
                .collect()
        })
        .await
    }

    fn delete_stream(
        &self,
        paths: BoxStream<'static, Result<Path>>,
    ) -> BoxStream<'static, Result<Path>> {
        let store = self.clone();
        paths
            .and_then(move |path| {
                let store = store.clone();
                async move {
                    store
                        .blocking(move |db| {
                            let write = db.begin_write().map_err(generic)?;
                            write
                                .open_table(META)
                                .map_err(generic)?
                                .remove(path.as_ref())
                                .map_err(generic)?;
                            write
                                .open_table(DATA)
                                .map_err(generic)?
                                .remove(path.as_ref())
                                .map_err(generic)?;
                            write.commit().map_err(generic)?;
                            Ok(path)
                        })
                        .await
                }
            })
            .boxed()
    }

    fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, Result<ObjectMeta>> {
        self.list_from(prefix, None)
    }

    fn list_with_offset(
        &self,
        prefix: Option<&Path>,
        offset: &Path,
    ) -> BoxStream<'static, Result<ObjectMeta>> {
        self.list_from(prefix, Some(offset))
    }

    async fn list_with_delimiter(&self, prefix: Option<&Path>) -> Result<ListResult> {
        let root = Path::default();
        let prefix = prefix.unwrap_or(&root);
        let mut entries = self.list(Some(prefix));
        let mut objects = Vec::new();
        let mut common_prefixes = BTreeSet::new();
        while let Some(meta) = entries.try_next().await? {
            let mut parts = meta
                .location
                .prefix_match(prefix)
                .expect("listed below prefix");
            if let Some(first) = parts.next()
                && parts.next().is_some()
            {
                common_prefixes.insert(prefix.clone().join(first));
            } else {
                drop(parts);
                objects.push(meta);
            }
        }
        Ok(ListResult {
            objects,
            common_prefixes: common_prefixes.into_iter().collect(),
            extensions: Default::default(),
        })
    }

    async fn copy_opts(&self, from: &Path, to: &Path, opts: CopyOptions) -> Result<()> {
        self.copy_or_rename(from, to, opts.mode == CopyMode::Create, false)
            .await
    }

    async fn rename_opts(&self, from: &Path, to: &Path, opts: RenameOptions) -> Result<()> {
        self.copy_or_rename(from, to, opts.target_mode == RenameTargetMode::Create, true)
            .await
    }
}

// redb writes an object as one value, so parts are buffered until completion.
#[derive(Debug)]
struct RedbUpload {
    store: RedbStore,
    path: Path,
    parts: Option<Vec<PutPayload>>,
    attributes: Attributes,
}

#[async_trait]
impl MultipartUpload for RedbUpload {
    fn put_part(&mut self, data: PutPayload) -> UploadPart {
        let result = match &mut self.parts {
            Some(parts) => {
                parts.push(data);
                Ok(())
            }
            None => Err(generic("multipart upload already closed")),
        };
        Box::pin(std::future::ready(result))
    }

    async fn complete(&mut self) -> Result<PutResult> {
        let parts = self
            .parts
            .take()
            .ok_or_else(|| generic("multipart upload already closed"))?;
        let payload = parts.into_iter().flatten().collect();
        self.store
            .put_opts(
                &self.path,
                payload,
                PutOptions {
                    attributes: std::mem::take(&mut self.attributes),
                    ..Default::default()
                },
            )
            .await
    }

    async fn abort(&mut self) -> Result<()> {
        self.parts = None;
        Ok(())
    }
}
