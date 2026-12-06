//! File contents: immutable blobs in the store, and local scratch files that
//! hold the bytes written since the last snapshot.

use std::fs::File;
use std::io;
use std::ops::Range;
use std::os::unix::fs::FileExt as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use futures::future::BoxFuture;
use garnet_core::{JjBackend, JjId, MappedFile};
use jj_lib::backend::FileId;
use jj_lib::repo_path::RepoPathBuf;

use tokio::sync::{OnceCell, RwLock, RwLockReadGuard};

/// Granularity at which a scratch file copies bytes from its base blob.
const BLOCK: u64 = 128 * 1024;

fn other(err: impl std::fmt::Display) -> io::Error {
    io::Error::other(err.to_string())
}

/// Ranged reads of a stored file, whatever the backend maps it as.
trait Mapping: Send + Sync {
    fn map(&self, range: Range<u64>) -> BoxFuture<'_, io::Result<Vec<bytes::Bytes>>>;
}
impl<M: MappedFile> Mapping for M {
    fn map(&self, range: Range<u64>) -> BoxFuture<'_, io::Result<Vec<bytes::Bytes>>> {
        Box::pin(MappedFile::map(self, range))
    }
}

/// A file's contents as stored. Mapped on first read and kept for ranged
/// reads afterwards.
pub(crate) struct Blob<B> {
    store: Arc<B>,
    path: RepoPathBuf,
    id: FileId,
    size: u64,
    mapped: OnceCell<Box<dyn Mapping>>,
}

impl<B: JjBackend> Blob<B> {
    pub fn new(store: Arc<B>, path: RepoPathBuf, id: &FileId) -> io::Result<Arc<Self>> {
        let size = (store.file_size(&JjId::from_jj(id.clone())))
            .ok_or_else(|| other("invalid file ID"))?;
        Ok(Arc::new(Self {
            store,
            path,
            id: id.clone(),
            size,
            mapped: OnceCell::new(),
        }))
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    /// Reads `range`, clamped to the file, into `out`.
    pub async fn read(&self, range: Range<u64>, out: &mut Vec<u8>) -> io::Result<()> {
        let range = range.start.min(self.size)..range.end.min(self.size);
        if range.is_empty() {
            return Ok(());
        }
        let mapped = self
            .mapped
            .get_or_try_init(|| async {
                let id = JjId::from_jj(self.id.clone());
                let mapped = self.store.map_file(&self.path, &id).await.map_err(other)?;
                if mapped.size() != self.size {
                    return Err(other("file size does not match its ID"));
                }
                Ok(Box::new(mapped) as Box<dyn Mapping>)
            })
            .await?;
        for part in mapped.map(range).await? {
            out.extend_from_slice(&part);
        }
        Ok(())
    }
}

/// Where scratch files are created.
pub(crate) struct Scratch {
    dir: PathBuf,
    space: Mutex<Option<Arc<ScratchSpace>>>,
}

/// Named files can be closed between requests. Hold one lease for the whole
/// directory so another mount can reclaim it after a crash, but not before.
struct ScratchSpace {
    dir: tempfile::TempDir,
    _lease: File,
}

impl Scratch {
    pub fn new(dir: PathBuf) -> Self {
        Self {
            dir: dir.join("dirty-files-v1"),
            space: Mutex::new(None),
        }
    }

    fn space(&self) -> io::Result<Arc<ScratchSpace>> {
        let mut slot = self.space.lock().unwrap();
        if let Some(space) = slot.as_ref() {
            return Ok(space.clone());
        }
        const PREFIX: &str = "gn-dirty-";
        std::fs::create_dir_all(&self.dir)?;
        // Serialize discovery and publication of a leased directory.
        let parent = File::open(&self.dir)?;
        parent.lock()?;
        for entry in std::fs::read_dir(&self.dir)? {
            let entry = entry?;
            if entry
                .file_name()
                .as_encoded_bytes()
                .starts_with(PREFIX.as_bytes())
                && entry.file_type()?.is_dir()
            {
                match File::open(entry.path()) {
                    Ok(lease) if lease.try_lock().is_ok() => {
                        if let Err(e) = std::fs::remove_dir_all(entry.path())
                            && e.kind() != io::ErrorKind::NotFound
                        {
                            return Err(e);
                        }
                    }
                    Ok(_) => (), // another live mount
                    Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                    Err(e) => return Err(e),
                }
            }
        }
        let dir = tempfile::Builder::new()
            .prefix(PREFIX)
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in(&self.dir)?;
        let lease = File::open(dir.path())?;
        lease.lock()?;
        let space = Arc::new(ScratchSpace { dir, _lease: lease });
        *slot = Some(space.clone());
        Ok(space)
    }

    /// An empty file with no stored contents.
    pub fn empty<B: JjBackend>(&self) -> io::Result<Arc<DirtyFile<B>>> {
        self.over(None)
    }

    /// A file that starts out with the contents of `base`.
    pub fn over<B: JjBackend>(&self, base: Option<Arc<Blob<B>>>) -> io::Result<Arc<DirtyFile<B>>> {
        let space = self.space()?;
        let file = tempfile::NamedTempFile::new_in(space.dir.path())?;
        let size = base.as_ref().map_or(0, |blob| blob.size());
        file.as_file().set_len(size)?;
        Ok(Arc::new(DirtyFile {
            size: AtomicU64::new(size),
            pending: AtomicU64::new(0),
            writes: AtomicU64::new(0),
            io: RwLock::new(Io {
                path: file.into_temp_path(),
                _space: space,
                present: vec![false; size.div_ceil(BLOCK) as usize],
                base_len: size,
                base,
            }),
        }))
    }
}

/// Contents that differ from the store. Blocks never written are still read
/// from the base blob; the rest live in a sparse local file.
pub(crate) struct DirtyFile<B> {
    size: AtomicU64,
    /// Writers that have the file but may not have written yet.
    pending: AtomicU64,
    /// Completed changes, so a snapshot can tell whether it is still current.
    writes: AtomicU64,
    io: RwLock<Io<B>>,
}

struct Io<B> {
    path: tempfile::TempPath,
    _space: Arc<ScratchSpace>,
    base: Option<Arc<Blob<B>>>,
    /// Bytes of the base that are still part of the file. Only shrinks.
    base_len: u64,
    /// Which blocks below `base_len` have been copied into `file`.
    present: Vec<bool>,
}

impl<B: JjBackend> Io<B> {
    fn open_write(&self) -> io::Result<File> {
        File::options().read(true).write(true).open(&self.path)
    }
    fn is_local(&self, block: u64) -> bool {
        block * BLOCK >= self.base_len || self.present.get(block as usize).copied().unwrap_or(true)
    }

    /// Copies a block of the base into the local file.
    async fn fetch(&mut self, file: &File, block: u64) -> io::Result<()> {
        if self.is_local(block) {
            return Ok(());
        }
        let start = block * BLOCK;
        let end = (start + BLOCK).min(self.base_len);
        let mut bytes = Vec::with_capacity((end - start) as usize);
        let base = self.base.as_ref().expect("a base while base_len > 0");
        base.read(start..end, &mut bytes).await?;
        file.write_all_at(&bytes, start)?;
        self.present[block as usize] = true;
        Ok(())
    }
}

impl<B: JjBackend> DirtyFile<B> {
    pub fn size(&self) -> u64 {
        self.size.load(Ordering::Acquire)
    }

    pub async fn read(&self, offset: u64, len: usize) -> io::Result<Vec<u8>> {
        let io = self.io.read().await;
        let size = self.size();
        let end = offset.saturating_add(len as u64).min(size);
        let mut out = Vec::with_capacity(end.saturating_sub(offset) as usize);
        let mut at = offset;
        let mut local = None;
        while at < end {
            let block = at / BLOCK;
            let stop = ((block + 1) * BLOCK).min(end);
            let filled = out.len();
            if io.is_local(block) {
                let file = match &local {
                    Some(file) => file,
                    None => local.insert(File::open(&io.path)?),
                };
                out.resize(filled + (stop - at) as usize, 0);
                let mut done = 0;
                // A short read is a hole at the end of the sparse file.
                while done < out.len() - filled {
                    let n = file.read_at(&mut out[filled + done..], at + done as u64)?;
                    if n == 0 {
                        break;
                    }
                    done += n;
                }
            } else {
                let base = io.base.as_ref().expect("a base while base_len > 0");
                base.read(at..stop.min(io.base_len), &mut out).await?;
                out.resize(filled + (stop - at) as usize, 0);
            }
            at = stop;
        }
        Ok(out)
    }

    /// Whether the contents are still what a snapshot read at `writes`,
    /// with nobody about to change them. Call with the state lock held:
    /// writers are handed out under it.
    pub fn unchanged_since(&self, writes: u64) -> bool {
        self.pending.load(Ordering::Acquire) == 0 && self.writes.load(Ordering::Acquire) == writes
    }

    async fn write(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        let end = offset
            .checked_add(data.len() as u64)
            .ok_or_else(|| io::Error::from_raw_os_error(libc::EFBIG))?;
        let mut io = self.io.write().await;
        let file = io.open_write()?;
        let first = offset / BLOCK;
        let last = (end - 1) / BLOCK;
        // Only blocks the write covers in part need their old bytes.
        if offset % BLOCK != 0 || first == last && end % BLOCK != 0 {
            io.fetch(&file, first).await?;
        }
        if last != first && end % BLOCK != 0 {
            io.fetch(&file, last).await?;
        }
        self.writes.fetch_add(1, Ordering::AcqRel);
        file.write_all_at(data, offset)?;
        for block in first..=last {
            if let Some(present) = io.present.get_mut(block as usize) {
                *present = true;
            }
        }
        if end > self.size() {
            self.size.store(end, Ordering::Release);
        }
        Ok(())
    }

    async fn truncate(&self, size: u64) -> io::Result<()> {
        let mut io = self.io.write().await;
        io.open_write()?.set_len(size)?;
        self.writes.fetch_add(1, Ordering::AcqRel);
        io.base_len = io.base_len.min(size);
        self.size.store(size, Ordering::Release);
        Ok(())
    }

    /// Brings the whole file local and returns a reader over it. Writers wait
    /// until the reader is dropped, so what it reads is one consistent state.
    pub async fn freeze(&self) -> io::Result<Frozen<'_, B>> {
        let mut io = self.io.write().await;
        let file = io.open_write()?;
        for block in 0..io.base_len.div_ceil(BLOCK) {
            io.fetch(&file, block).await?;
        }
        io.base_len = 0;
        io.base = None;
        Ok(Frozen {
            size: self.size(),
            writes: self.writes.load(Ordering::Acquire),
            _guard: io.downgrade(),
            file,
            offset: 0,
        })
    }
}

/// The right to change a [`DirtyFile`]. Taken under the filesystem's state
/// lock, so a snapshot that sees none outstanding knows no write is on its
/// way to a file it is about to drop.
pub(crate) struct Writer<B>(Arc<DirtyFile<B>>);

impl<B: JjBackend> Writer<B> {
    pub fn new(file: Arc<DirtyFile<B>>) -> Self {
        file.pending.fetch_add(1, Ordering::AcqRel);
        Self(file)
    }

    pub async fn write(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        self.0.write(offset, data).await
    }

    pub async fn truncate(&self, size: u64) -> io::Result<()> {
        self.0.truncate(size).await
    }
}

impl<B> Drop for Writer<B> {
    fn drop(&mut self) {
        self.0.pending.fetch_sub(1, Ordering::AcqRel);
    }
}

/// A consistent view of a [`DirtyFile`], read from the start.
pub(crate) struct Frozen<'a, B> {
    _guard: RwLockReadGuard<'a, Io<B>>,
    file: File,
    /// The file's change count when it was frozen.
    pub writes: u64,
    pub(crate) size: u64,
    offset: u64,
}

impl<B> futures::io::AsyncRead for Frozen<'_, B> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        let left = (self.size - self.offset).min(buf.len() as u64) as usize;
        if left == 0 {
            return Poll::Ready(Ok(0));
        }
        // The file is local and usually in the page cache.
        let n = self.file.read_at(&mut buf[..left], self.offset)?;
        if n == 0 {
            // A hole at the end of the sparse file reads as zeros.
            buf[..left].fill(0);
            self.offset += left as u64;
            return Poll::Ready(Ok(left));
        }
        self.offset += n as u64;
        Poll::Ready(Ok(n))
    }
}
