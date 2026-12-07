//! FUSE adapter: translates kernel requests into [`Filesystem`] operations
//! and adds the mount's virtual `.gn` directory. Started from the callbacks
//! of Ralith/jj-fuse (228b1b01); see `licenses/jj-fuse`.

use std::ffi::OsStr;
use std::future::Future;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use fractal_fuse::abi::FUSE_ROOT_ID;
use fractal_fuse::{
    DirectoryEntry, DirectoryEntryPlus, EEXIST, EINVAL, EIO, ENOENT, ENOTDIR, EPERM, FileAttr,
    FileHandleId, FileType, FsResult, InodeId, MountOptions, ReplyAttr, ReplyCreate, ReplyEntry,
    ReplyInit, ReplyOpen, ReplyReadlink, ReplyStatfs, Request, Session, SessionShutdownHandle,
    SetAttrTime, Timestamp,
};
use tokio::runtime::Handle;
use tokio::task::JoinHandle;

use crate::{Attr, Filesystem, NodeKind, SetAttr};

const ROOT: InodeId = InodeId(FUSE_ROOT_ID);
const DOT: InodeId = InodeId(2);
/// Virtual sockets take the inodes from here up to the first tracked one.
const FIRST_SOCKET: u64 = 3;
const MAX_SOCKETS: usize = 8;
// Lookups revalidate against the current checkout. A checkout gives a changed
// file a new inode and nothing but the kernel's own writes changes an
// existing one, so the kernel may keep an inode's pages across opens.
const TTL: Duration = Duration::ZERO;

pub struct Mount {
    shutdown: SessionShutdownHandle,
    task: Option<JoinHandle<io::Result<()>>>,
}

impl Mount {
    /// Starts the io_uring session. A successful filesystem operation through
    /// the mount (e.g. binding a daemon socket) also proves initialization.
    /// `socket_names` are the sockets that may be bound in the virtual
    /// `dot_name` directory.
    pub async fn start<B: garnet_core::RepositoryExt>(
        path: PathBuf,
        filesystem: Arc<Filesystem<B>>,
        dot_name: &'static str,
        socket_names: &[&'static str],
    ) -> io::Result<Self> {
        if socket_names.len() > MAX_SOCKETS {
            return Err(io::Error::other("too many virtual sockets"));
        }
        let path = tokio::task::spawn_blocking(move || path.canonicalize()).await??;
        let mount_path = path.clone();
        let options = MountOptions::new()
            .fs_name("garnet")
            .default_permissions(true);
        // Each possible CPU gets a queue with one payload buffer per entry.
        let session = tokio::task::spawn_blocking(move || {
            Session::new(path, options).map(|session| session.with_queue_depth(16))
        })
        .await??;
        let shutdown = session.shutdown_handle();
        let fs = Binding {
            filesystem,
            runtime: Handle::current(),
            dot_name,
            sockets: (socket_names.iter())
                .map(|name| (*name, AtomicBool::new(false)))
                .collect(),
            // SAFETY: These libc functions have no preconditions.
            uid: unsafe { libc::geteuid() },
            gid: unsafe { libc::getegid() },
        };
        let task = tokio::task::spawn_blocking(move || {
            let result = session.run(fs);
            // fractal-fuse attempts a normal unmount. An open fd (including
            // an active RPC connection) or a shell's cwd can make it busy.
            // Detach it then. Whether it is still there is read from the
            // mount table: asking the mount itself gives a different error
            // depending on how far the kernel has got with tearing the
            // connection down.
            if is_mounted(&mount_path) {
                let status = std::process::Command::new("fusermount3")
                    .args(["-uz", "--"])
                    .arg(&mount_path)
                    .status()?;
                if !status.success() {
                    return Err(result
                        .err()
                        .unwrap_or_else(|| io::Error::other("fusermount3 -uz failed")));
                }
            }
            result
        });
        Ok(Self {
            shutdown,
            task: Some(task),
        })
    }

    pub fn shutdown(&self) {
        self.shutdown.shutdown();
    }

    pub async fn stopped(&mut self) -> io::Result<()> {
        let result = self.task.as_mut().expect("mount already joined").await;
        self.task = None;
        result?
    }
}

/// Whether something is mounted at `path`, which must be canonical.
fn is_mounted(path: &std::path::Path) -> bool {
    use std::os::unix::ffi::OsStrExt as _;
    let Ok(mounts) = std::fs::read("/proc/self/mountinfo") else {
        return false;
    };
    mounts.split(|byte| *byte == b'\n').any(|line| {
        // The fifth field is the mount point, with space, tab, newline and
        // backslash written as octal escapes.
        let Some(field) = line.split(|byte| *byte == b' ').nth(4) else {
            return false;
        };
        let mut point = Vec::with_capacity(field.len());
        let mut rest = field;
        while let Some((&byte, tail)) = rest.split_first() {
            let escape = (byte == b'\\' && tail.len() >= 3)
                .then(|| std::str::from_utf8(&tail[..3]).ok())
                .flatten()
                .and_then(|digits| u8::from_str_radix(digits, 8).ok());
            match escape {
                Some(decoded) => {
                    point.push(decoded);
                    rest = &tail[3..];
                }
                None => {
                    point.push(byte);
                    rest = tail;
                }
            }
        }
        point == path.as_os_str().as_bytes()
    })
}

impl Drop for Mount {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct Binding<B> {
    filesystem: Arc<Filesystem<B>>,
    // fractal-fuse runs on compio threads. The object store uses Tokio IO.
    runtime: Handle,
    dot_name: &'static str,
    /// Each virtual socket and whether it has been bound.
    sockets: Vec<(&'static str, AtomicBool)>,
    uid: u32,
    gid: u32,
}

fn file_type(kind: NodeKind) -> FileType {
    match kind {
        NodeKind::Directory => FileType::Directory,
        NodeKind::File => FileType::RegularFile,
        NodeKind::Symlink => FileType::Symlink,
    }
}

fn name_of(name: &OsStr) -> FsResult<String> {
    name.to_str().map(str::to_owned).ok_or(EINVAL)
}

impl<B: garnet_core::RepositoryExt> Binding<B> {
    /// Runs a filesystem operation on the Tokio runtime.
    async fn run<T, F>(&self, operation: impl FnOnce(Arc<Filesystem<B>>) -> F) -> FsResult<T>
    where
        T: Send + 'static,
        F: Future<Output = FsResult<T>> + Send + 'static,
    {
        self.runtime
            .spawn(operation(self.filesystem.clone()))
            .await
            .map_err(|err| {
                tracing::warn!(%err, "mount operation did not finish");
                EIO
            })?
    }

    fn raw_attr(
        &self,
        kind: FileType,
        ino: u64,
        perm: u32,
        size: u64,
        mtime: Timestamp,
    ) -> FileAttr {
        FileAttr {
            ino,
            size,
            blocks: size.div_ceil(512),
            atime: mtime,
            mtime,
            ctime: mtime,
            mode: kind.to_mode() | perm,
            nlink: if kind == FileType::Directory { 2 } else { 1 },
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            blksize: 4096,
        }
    }

    fn attr(&self, attr: Attr) -> FileAttr {
        self.raw_attr(
            file_type(attr.kind),
            attr.ino,
            attr.perm,
            attr.size,
            attr.mtime.into(),
        )
    }

    fn dot_attr(&self) -> FileAttr {
        self.raw_attr(FileType::Directory, DOT.0, 0o700, 0, Timestamp::default())
    }

    fn socket_attr(&self, socket: usize) -> FileAttr {
        let inode = FIRST_SOCKET + socket as u64;
        self.raw_attr(FileType::Socket, inode, 0o600, 0, Timestamp::default())
    }

    /// Which virtual socket `inode` is, bound or not.
    fn socket(&self, inode: InodeId) -> Option<usize> {
        let socket = inode.0.checked_sub(FIRST_SOCKET)? as usize;
        (socket < self.sockets.len()).then_some(socket)
    }

    fn socket_named(&self, name: &OsStr) -> Option<usize> {
        self.sockets.iter().position(|(socket, _)| name == *socket)
    }

    fn bound(&self, socket: usize) -> bool {
        self.sockets[socket].1.load(Ordering::Acquire)
    }

    fn is_virtual(&self, inode: InodeId) -> bool {
        inode == DOT || self.socket(inode).is_some()
    }

    /// Refuses to create, remove or rename the virtual entries or anything
    /// inside the virtual directory.
    fn tracked(&self, parent: InodeId, name: &OsStr) -> FsResult<()> {
        if self.is_virtual(parent) || (parent == ROOT && name == self.dot_name) {
            Err(EPERM)
        } else {
            Ok(())
        }
    }
}

fn entry(attr: FileAttr) -> ReplyEntry {
    ReplyEntry {
        ttl: TTL,
        attr,
        generation: 0,
    }
}

impl<B: garnet_core::RepositoryExt> fractal_fuse::Filesystem for Binding<B> {
    async fn init(&self, _: Request) -> FsResult<ReplyInit> {
        Ok(ReplyInit {
            max_write: 128 * 1024,
            ..ReplyInit::default()
        })
    }

    async fn lookup(&self, _: Request, parent: InodeId, name: &OsStr) -> FsResult<ReplyEntry> {
        if parent == DOT {
            return match self.socket_named(name) {
                Some(socket) if self.bound(socket) => Ok(entry(self.socket_attr(socket))),
                _ => Err(ENOENT),
            };
        }
        if parent == ROOT && name == self.dot_name {
            return Ok(entry(self.dot_attr()));
        }
        let name = name.to_str().ok_or(ENOENT)?.to_owned();
        let attr = self
            .run(|fs| async move { fs.lookup(parent.0, &name).await })
            .await?;
        Ok(entry(self.attr(attr)))
    }

    fn forget(&self, _: Request, inode: InodeId, count: u64) {
        if inode != ROOT && !self.is_virtual(inode) {
            self.filesystem.forget(inode.0, count);
        }
    }

    async fn getattr(
        &self,
        _: Request,
        inode: InodeId,
        _: Option<FileHandleId>,
        _: u32,
    ) -> FsResult<ReplyAttr> {
        let attr = if inode == DOT {
            self.dot_attr()
        } else if let Some(socket) = self.socket(inode) {
            if !self.bound(socket) {
                return Err(ENOENT);
            }
            self.socket_attr(socket)
        } else {
            self.attr(
                self.run(|fs| async move { fs.getattr(inode.0).await })
                    .await?,
            )
        };
        Ok(ReplyAttr { ttl: TTL, attr })
    }

    async fn setattr(
        &self,
        _: Request,
        inode: InodeId,
        _: Option<FileHandleId>,
        set: fractal_fuse::SetAttr,
    ) -> FsResult<ReplyAttr> {
        if self.is_virtual(inode) {
            return Err(EPERM);
        }
        // Files belong to whoever mounted the workspace.
        if set.uid.is_some_and(|uid| uid != self.uid) || set.gid.is_some_and(|gid| gid != self.gid)
        {
            return Err(EPERM);
        }
        let set = SetAttr {
            size: set.size,
            mode: set.mode,
            mtime: set.mtime.map(|time| match time {
                SetAttrTime::Now => crate::node::now(),
                SetAttrTime::Specific(time) => Duration::new(time.sec, time.nsec),
            }),
        };
        let attr = self
            .run(|fs| async move { fs.setattr(inode.0, set).await })
            .await?;
        Ok(ReplyAttr {
            ttl: TTL,
            attr: self.attr(attr),
        })
    }

    // bind(2) creates a virtual socket via FUSE MKNOD. Its fixed inode
    // survives FORGET and checkouts, and `.gn` never enters the repo tree.
    async fn mknod(
        &self,
        req: Request,
        parent: InodeId,
        name: &OsStr,
        mode: u32,
        _: u32,
    ) -> FsResult<ReplyEntry> {
        if parent == DOT {
            let socket = self.socket_named(name);
            let Some(socket) =
                socket.filter(|_| req.uid == self.uid && mode & libc::S_IFMT == libc::S_IFSOCK)
            else {
                return Err(EPERM);
            };
            if self.sockets[socket].1.swap(true, Ordering::AcqRel) {
                return Err(EEXIST);
            }
            return Ok(entry(self.socket_attr(socket)));
        }
        self.tracked(parent, name)?;
        // The tree holds files, directories and symlinks only.
        if mode & libc::S_IFMT != libc::S_IFREG {
            return Err(EPERM);
        }
        let name = name_of(name)?;
        let attr = self
            .run(|fs| async move { fs.create(parent.0, &name, mode, libc::O_EXCL, false).await })
            .await?;
        Ok(entry(self.attr(attr)))
    }

    async fn mkdir(
        &self,
        _: Request,
        parent: InodeId,
        name: &OsStr,
        _: u32,
        _: u32,
    ) -> FsResult<ReplyEntry> {
        if parent == ROOT && name == self.dot_name {
            return Err(EEXIST);
        }
        self.tracked(parent, name)?;
        let name = name_of(name)?;
        let attr = self
            .run(|fs| async move { fs.mkdir(parent.0, &name).await })
            .await?;
        Ok(entry(self.attr(attr)))
    }

    async fn symlink(
        &self,
        _: Request,
        parent: InodeId,
        name: &OsStr,
        link: &OsStr,
    ) -> FsResult<ReplyEntry> {
        self.tracked(parent, name)?;
        let name = name_of(name)?;
        let link = name_of(link)?;
        let attr = self
            .run(|fs| async move { fs.symlink(parent.0, &name, &link).await })
            .await?;
        Ok(entry(self.attr(attr)))
    }

    async fn unlink(&self, _: Request, parent: InodeId, name: &OsStr) -> FsResult<()> {
        self.tracked(parent, name)?;
        let name = name.to_str().ok_or(ENOENT)?.to_owned();
        self.run(|fs| async move { fs.remove(parent.0, &name, false).await })
            .await
    }

    async fn rmdir(&self, _: Request, parent: InodeId, name: &OsStr) -> FsResult<()> {
        self.tracked(parent, name)?;
        let name = name.to_str().ok_or(ENOENT)?.to_owned();
        self.run(|fs| async move { fs.remove(parent.0, &name, true).await })
            .await
    }

    async fn rename(
        &self,
        _: Request,
        parent: InodeId,
        name: &OsStr,
        new_parent: InodeId,
        new_name: &OsStr,
        flags: u32,
    ) -> FsResult<()> {
        self.tracked(parent, name)?;
        self.tracked(new_parent, new_name)?;
        let name = name.to_str().ok_or(ENOENT)?.to_owned();
        let new_name = name_of(new_name)?;
        self.run(|fs| async move {
            fs.rename(parent.0, &name, new_parent.0, &new_name, flags)
                .await
        })
        .await
    }

    // A tree entry has one path, so there is nothing to record a hard link
    // as.
    async fn link(&self, _: Request, _: InodeId, _: InodeId, _: &OsStr) -> FsResult<ReplyEntry> {
        Err(EPERM)
    }

    async fn open(&self, _: Request, inode: InodeId, flags: u32) -> FsResult<ReplyOpen> {
        if self.is_virtual(inode) {
            return Err(libc::ENXIO);
        }
        self.run(|fs| async move { fs.open(inode.0, flags as i32).await })
            .await?;
        Ok(ReplyOpen {
            fh: FileHandleId(0),
            flags: fractal_fuse::abi::FOPEN_KEEP_CACHE,
            backing_id: 0,
        })
    }

    async fn create(
        &self,
        _: Request,
        parent: InodeId,
        name: &OsStr,
        mode: u32,
        flags: u32,
    ) -> FsResult<ReplyCreate> {
        self.tracked(parent, name)?;
        let name = name_of(name)?;
        let attr = self
            .run(|fs| async move { fs.create(parent.0, &name, mode, flags as i32, true).await })
            .await?;
        Ok(ReplyCreate {
            ttl: TTL,
            attr: self.attr(attr),
            generation: 0,
            fh: FileHandleId(0),
            flags: fractal_fuse::abi::FOPEN_KEEP_CACHE,
        })
    }

    async fn release(
        &self,
        _: Request,
        inode: InodeId,
        _: FileHandleId,
        _: u32,
        _: u64,
        _: bool,
        _: bool,
    ) -> FsResult<()> {
        self.filesystem.release(inode.0);
        Ok(())
    }

    async fn read(
        &self,
        _: Request,
        inode: InodeId,
        _: FileHandleId,
        offset: u64,
        buf: &mut [u8],
    ) -> FsResult<usize> {
        let len = buf.len();
        let data = self
            .run(|fs| async move { fs.read(inode.0, offset, len).await })
            .await?;
        buf[..data.len()].copy_from_slice(&data);
        Ok(data.len())
    }

    async fn write(
        &self,
        _: Request,
        inode: InodeId,
        _: FileHandleId,
        offset: u64,
        data: &[u8],
        _: u32,
        _: u32,
    ) -> FsResult<usize> {
        let data = data.to_vec();
        self.run(|fs| async move { fs.write(inode.0, offset, &data).await })
            .await
    }

    // `flush` is deliberately left unimplemented. Written data is uploaded
    // by snapshots and fsync, not when a file is closed, and the first
    // ENOSYS makes the kernel stop sending FLUSH. That matters at shutdown:
    // a FLUSH for a file some process still has open would wait for an
    // answer from a session that no longer serves requests.
    async fn fsync(&self, _: Request, inode: InodeId, _: FileHandleId, _: bool) -> FsResult<()> {
        self.run(|fs| async move { fs.fsync(inode.0).await }).await
    }

    async fn fsyncdir(&self, _: Request, inode: InodeId, _: FileHandleId, _: bool) -> FsResult<()> {
        if self.is_virtual(inode) {
            return Ok(());
        }
        self.run(|fs| async move { fs.fsync(inode.0).await }).await
    }

    async fn readlink(&self, _: Request, inode: InodeId) -> FsResult<ReplyReadlink> {
        let target = self
            .run(|fs| async move { fs.readlink(inode.0).await })
            .await?;
        Ok(ReplyReadlink {
            data: target.into_bytes(),
        })
    }

    async fn opendir(&self, _: Request, inode: InodeId, _: u32) -> FsResult<ReplyOpen> {
        if inode != DOT {
            let attr = self
                .run(|fs| async move { fs.getattr(inode.0).await })
                .await?;
            if attr.kind != NodeKind::Directory {
                return Err(ENOTDIR);
            }
        }
        Ok(ReplyOpen {
            fh: FileHandleId(0),
            flags: 0,
            backing_id: 0,
        })
    }

    async fn readdir(
        &self,
        _: Request,
        inode: InodeId,
        _: FileHandleId,
        offset: u64,
        _: u32,
    ) -> FsResult<Vec<DirectoryEntry>> {
        // Each entry with its inode; zero leaves the kernel to look it up.
        let mut entries = vec![
            (b".".to_vec(), FileType::Directory, inode.0),
            (b"..".to_vec(), FileType::Directory, 0),
        ];
        if inode == ROOT || inode == DOT {
            entries[1].2 = ROOT.0;
        }
        if inode == DOT {
            for (socket, (name, _)) in self.sockets.iter().enumerate() {
                if self.bound(socket) {
                    let inode = FIRST_SOCKET + socket as u64;
                    entries.push((name.as_bytes().to_vec(), FileType::Socket, inode));
                }
            }
        } else {
            let children = self
                .run(|fs| async move { fs.readdir(inode.0).await })
                .await?;
            if inode == ROOT {
                entries.push((
                    self.dot_name.as_bytes().to_vec(),
                    FileType::Directory,
                    DOT.0,
                ));
            }
            entries.extend(
                children
                    .into_iter()
                    .filter(|(name, _)| inode != ROOT || name != self.dot_name)
                    .map(|(name, kind)| (name.into_bytes(), file_type(kind), 0)),
            );
        }
        Ok(entries
            .into_iter()
            .enumerate()
            .filter_map(|(i, (name, kind, ino))| {
                let next = i as u64 + 1;
                (next > offset).then_some(DirectoryEntry {
                    ino,
                    offset: next,
                    kind,
                    name,
                })
            })
            .collect())
    }

    async fn readdirplus(
        &self,
        req: Request,
        inode: InodeId,
        fh: FileHandleId,
        offset: u64,
        size: u32,
    ) -> FsResult<Vec<DirectoryEntryPlus>> {
        // fractal-fuse negotiates READDIRPLUS. A zero entry inode tells the
        // kernel to use the directory entry but look up attributes separately.
        Ok(self
            .readdir(req, inode, fh, offset, size)
            .await?
            .into_iter()
            .map(|dirent| DirectoryEntryPlus {
                ino: 0,
                offset: dirent.offset,
                kind: dirent.kind,
                name: dirent.name,
                entry_ttl: TTL,
                attr: self.raw_attr(dirent.kind, 0, 0, 0, Timestamp::default()),
                generation: 0,
            })
            .collect())
    }

    // Space is the object store's; report plenty so that tools which check
    // before writing go ahead.
    async fn statfs(&self, _: Request, _: InodeId) -> FsResult<ReplyStatfs> {
        Ok(ReplyStatfs {
            blocks: 1 << 40,
            bfree: 1 << 39,
            bavail: 1 << 39,
            files: 1 << 32,
            ffree: 1 << 31,
            bsize: 4096,
            namelen: 255,
            frsize: 4096,
        })
    }
}
