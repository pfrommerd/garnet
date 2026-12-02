//! Read-only FUSE adapter. The lookup/forget and read/readdir callbacks are
//! adapted from Ralith/jj-fuse (228b1b01); see `licenses/jj-fuse`.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fractal_fuse::abi::FUSE_ROOT_ID;
use fractal_fuse::{
    DirectoryEntry, DirectoryEntryPlus, EEXIST, EINVAL, EIO, EISDIR, ENOENT, ENOTDIR, FileAttr,
    FileHandleId, FileType, FsResult, InodeId, MountOptions, ReplyAttr, ReplyEntry, ReplyInit,
    ReplyOpen, ReplyReadlink, Request, Session, SessionShutdownHandle, Timestamp,
};
use garnet_store::{GarnetBackend, odb::BlobReader};
use jj_lib::backend::{FileId, MergedTreeValue, MergedTreeValueExt as _, SymlinkId, TreeValue};
use jj_lib::merged_tree::{MergedTree, all_merged_tree_entries};
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo_path::{RepoPath, RepoPathBuf, RepoPathComponent};
use jj_lib::tree::ToTreeMergeExt as _;
use tokio::runtime::Handle;
use tokio::sync::OnceCell;
use tokio::task::JoinHandle;

use crate::Filesystem;

const ROOT: InodeId = InodeId(FUSE_ROOT_ID);
const DOT: InodeId = InodeId(2);
const SOCKET: InodeId = InodeId(3);
// Lookups revalidate against the current checkout. File inodes are immutable,
// so the kernel may still cache their pages across opens.
const TTL: Duration = Duration::ZERO;

pub struct Mount {
    shutdown: SessionShutdownHandle,
    task: Option<JoinHandle<io::Result<()>>>,
}

impl Mount {
    /// Starts the io_uring session. A successful filesystem operation through
    /// the mount (e.g. binding the daemon socket) also proves initialization.
    pub async fn start(
        path: PathBuf,
        filesystem: Arc<Filesystem>,
        dot_name: &'static str,
        socket_name: &'static str,
    ) -> io::Result<Self> {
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
            socket_name,
            socket_exists: AtomicBool::new(false),
            inodes: Mutex::new(Inodes::default()),
            handles: Mutex::new(Handles::default()),
            // SAFETY: These libc functions have no preconditions.
            uid: unsafe { libc::geteuid() },
            gid: unsafe { libc::getegid() },
        };
        let task = tokio::task::spawn_blocking(move || {
            let result = session.run(fs);
            // fractal-fuse attempts a normal unmount. An open fd (including
            // an active RPC connection) or a shell's cwd can make it busy.
            // Detach only if the mount is still there and disconnected.
            if std::fs::metadata(&mount_path)
                .is_err_and(|err| err.raw_os_error() == Some(libc::ENOTCONN))
            {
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

impl Drop for Mount {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct Node {
    path: RepoPathBuf,
    kind: Kind,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
enum Kind {
    Directory,
    File { id: FileId, executable: bool },
    Symlink(SymlinkId),
    Unsupported,
}

impl Kind {
    fn from_value(value: &MergedTreeValue) -> Option<Self> {
        if value.is_tree() {
            return Some(Self::Directory);
        }
        match value.as_resolved() {
            Some(Some(TreeValue::File { id, executable, .. })) => Some(Self::File {
                id: id.clone(),
                executable: *executable,
            }),
            Some(Some(TreeValue::Symlink(id))) => Some(Self::Symlink(id.clone())),
            Some(None) => None,
            _ => Some(Self::Unsupported),
        }
    }

    fn file_type(&self) -> FileType {
        match self {
            Self::Directory => FileType::Directory,
            Self::Symlink(_) => FileType::Symlink,
            Self::File { .. } | Self::Unsupported => FileType::RegularFile,
        }
    }
}

#[derive(Default)]
struct Inodes {
    next: u64,
    by_node: HashMap<Node, InodeId>,
    by_id: HashMap<InodeId, (Node, u64)>,
}

impl Inodes {
    fn lookup(&mut self, node: Node) -> InodeId {
        if let Some(&id) = self.by_node.get(&node) {
            self.by_id.get_mut(&id).unwrap().1 += 1;
            return id;
        }
        self.next += 1;
        let id = InodeId(SOCKET.0 + self.next);
        self.by_node.insert(node.clone(), id);
        self.by_id.insert(id, (node, 1));
        id
    }

    fn forget(&mut self, id: InodeId, count: u64) {
        if let Some((_, refs)) = self.by_id.get_mut(&id) {
            *refs = refs.saturating_sub(count);
            if *refs == 0 {
                let (node, _) = self.by_id.remove(&id).unwrap();
                self.by_node.remove(&node);
            }
        }
    }
}

#[derive(Default)]
struct Handles {
    next: u64,
    files: HashMap<u64, Arc<OnceCell<BlobReader>>>,
}

struct Binding {
    filesystem: Arc<Filesystem>,
    // fractal-fuse runs on compio threads. The object store uses Tokio IO.
    runtime: Handle,
    dot_name: &'static str,
    socket_name: &'static str,
    socket_exists: AtomicBool,
    inodes: Mutex<Inodes>,
    handles: Mutex<Handles>,
    uid: u32,
    gid: u32,
}

fn io_error(err: impl std::fmt::Display) -> i32 {
    tracing::warn!(%err, "FUSE backing store request failed");
    EIO
}

impl Binding {
    fn node(&self, id: InodeId) -> FsResult<Node> {
        if id == ROOT {
            return Ok(Node {
                path: RepoPathBuf::root(),
                kind: Kind::Directory,
            });
        }
        self.inodes
            .lock()
            .unwrap()
            .by_id
            .get(&id)
            .map(|(node, _)| node.clone())
            .ok_or(ENOENT)
    }

    fn attr(&self, kind: FileType, ino: InodeId, perm: u32, size: u64) -> FileAttr {
        FileAttr {
            ino: ino.0,
            size,
            blocks: size.div_ceil(512),
            atime: Timestamp::default(),
            mtime: Timestamp::default(),
            ctime: Timestamp::default(),
            mode: kind.to_mode() | perm,
            nlink: if kind == FileType::Directory { 2 } else { 1 },
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            blksize: 4096,
        }
    }

    fn dot_attr(&self) -> FileAttr {
        self.attr(FileType::Directory, DOT, 0o700, 0)
    }

    fn socket_attr(&self) -> FileAttr {
        self.attr(FileType::Socket, SOCKET, 0o600, 0)
    }

    async fn symlink(&self, path: RepoPathBuf, id: SymlinkId) -> FsResult<String> {
        let tree = self.filesystem.visible_tree();
        self.runtime
            .spawn(async move {
                tree.store()
                    .read_symlink(&path, &id)
                    .await
                    .map_err(io_error)
            })
            .await
            .map_err(io_error)?
    }

    async fn node_attr(&self, node: &Node, ino: InodeId) -> FsResult<FileAttr> {
        let (perm, size) = match &node.kind {
            Kind::Directory => (0o555, 0),
            Kind::File { id, executable } => {
                let (_, size) = garnet_store::gitfmt::split_file_id(id).map_err(io_error)?;
                (if *executable { 0o555 } else { 0o444 }, size)
            }
            Kind::Symlink(id) => (
                0o777,
                self.symlink(node.path.clone(), id.clone()).await?.len() as u64,
            ),
            Kind::Unsupported => (0, 0),
        };
        Ok(self.attr(node.kind.file_type(), ino, perm, size))
    }

    /// Walks a resolved checkout using borrowed records. Conflicted trees
    /// still use jj's merged-tree logic.
    async fn mapped_directory(
        tree: &MergedTree,
        path: &RepoPath,
    ) -> FsResult<Option<garnet_store::content_archive::MappedTree>> {
        let Some(root) = tree.tree_ids().as_resolved() else {
            return Ok(None);
        };
        let Some(backend) = tree.store().backend().downcast_ref::<GarnetBackend>() else {
            return Ok(None);
        };
        let mut oid: garnet_store::gitfmt::Oid = root.as_bytes().try_into().map_err(|_| EIO)?;
        for component in path.components() {
            let dir = backend
                .odb()
                .tree_archive(&oid)
                .await
                .map_err(io_error)?
                .ok_or(EIO)?;
            let entry = dir
                .archive()
                .lookup(component.as_internal_str().as_bytes())
                .ok_or(ENOENT)?;
            if entry.mode.to_native() != garnet_store::gitfmt::MODE_TREE {
                return Err(ENOTDIR);
            }
            oid = entry.oid;
        }
        backend
            .odb()
            .tree_archive(&oid)
            .await
            .map_err(io_error)?
            .map(Some)
            .ok_or(EIO)
    }

    async fn list(tree: MergedTree, path: RepoPathBuf) -> FsResult<Vec<(Vec<u8>, FileType)>> {
        if let Some(directory) = Self::mapped_directory(&tree, &path).await? {
            return Ok(directory
                .archive()
                .entries
                .iter()
                .map(|entry| {
                    use garnet_store::gitfmt::{MODE_SYMLINK, MODE_TREE};
                    let kind = match entry.mode.to_native() {
                        MODE_TREE => FileType::Directory,
                        MODE_SYMLINK => FileType::Symlink,
                        _ => FileType::RegularFile,
                    };
                    (entry.name.to_vec(), kind)
                })
                .collect());
        }
        let trees = if path.as_ref() == RepoPath::root() {
            tree.trees().await.map_err(io_error)?
        } else {
            tree.path_value(&path)
                .await
                .map_err(io_error)?
                .to_tree_merge(tree.store(), &path)
                .await
                .map_err(io_error)?
                .ok_or(ENOENT)?
        };
        let same_change = tree.store().merge_options().same_change;
        Ok(all_merged_tree_entries(&trees)
            .filter_map(|(name, values)| {
                let value = if let Some(resolved) = values.resolve_trivial(same_change) {
                    jj_lib::merge::Merge::resolved(resolved.cloned())
                } else {
                    values.map(|term| term.cloned())
                };
                let kind = Kind::from_value(&value)?;
                Some((name.as_internal_str().as_bytes().to_vec(), kind.file_type()))
            })
            .collect())
    }
}

fn entry(attr: FileAttr) -> ReplyEntry {
    ReplyEntry {
        ttl: TTL,
        attr,
        generation: 0,
    }
}

fn open_reply(fh: u64, flags: u32) -> ReplyOpen {
    ReplyOpen {
        fh: FileHandleId(fh),
        flags,
        backing_id: 0,
    }
}

impl fractal_fuse::Filesystem for Binding {
    async fn init(&self, _: Request) -> FsResult<ReplyInit> {
        Ok(ReplyInit {
            max_write: 128 * 1024,
            ..ReplyInit::default()
        })
    }

    async fn lookup(&self, _: Request, parent: InodeId, name: &OsStr) -> FsResult<ReplyEntry> {
        if parent == DOT {
            return if name == self.socket_name && self.socket_exists.load(Ordering::Acquire) {
                Ok(entry(self.socket_attr()))
            } else {
                Err(ENOENT)
            };
        }
        if parent == ROOT && name == self.dot_name {
            return Ok(entry(self.dot_attr()));
        }
        let parent = self.node(parent)?;
        if parent.kind != Kind::Directory {
            return Err(ENOTDIR);
        }
        let name = RepoPathComponent::new(name.to_str().ok_or(ENOENT)?).map_err(|_| ENOENT)?;
        let path = parent.path.join(name);
        let tree = self.filesystem.visible_tree();
        let node = self
            .runtime
            .spawn(async move {
                if let Some(directory) =
                    Self::mapped_directory(&tree, path.parent().expect("non-root lookup")).await?
                {
                    let name = path.components().last().expect("non-root lookup");
                    let entry = directory
                        .archive()
                        .lookup(name.as_internal_str().as_bytes())
                        .ok_or(ENOENT)?;
                    let (_, value) = entry.to_jj().map_err(io_error)?;
                    let kind = Kind::from_value(&jj_lib::merge::Merge::resolved(Some(value)))
                        .ok_or(ENOENT)?;
                    return Ok(Node { path, kind });
                }
                let value = tree.path_value(&path).await.map_err(io_error)?;
                let kind = Kind::from_value(&value).ok_or(ENOENT)?;
                Ok::<_, i32>(Node { path, kind })
            })
            .await
            .map_err(io_error)??;
        let mut attr = self.node_attr(&node, InodeId(0)).await?;
        attr.ino = self.inodes.lock().unwrap().lookup(node).0;
        Ok(entry(attr))
    }

    fn forget(&self, _: Request, inode: InodeId, count: u64) {
        self.inodes.lock().unwrap().forget(inode, count);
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
        } else if inode == SOCKET && self.socket_exists.load(Ordering::Acquire) {
            self.socket_attr()
        } else {
            self.node_attr(&self.node(inode)?, inode).await?
        };
        Ok(ReplyAttr { ttl: TTL, attr })
    }

    // bind(2) creates the virtual socket via FUSE MKNOD. Its fixed inode
    // survives FORGET and checkouts, and `.gn` never enters the repo tree.
    async fn mknod(
        &self,
        req: Request,
        parent: InodeId,
        name: &OsStr,
        mode: u32,
        _: u32,
    ) -> FsResult<ReplyEntry> {
        if req.uid != self.uid
            || parent != DOT
            || name != self.socket_name
            || mode & libc::S_IFMT != libc::S_IFSOCK
        {
            return Err(libc::EROFS);
        }
        if self.socket_exists.swap(true, Ordering::AcqRel) {
            return Err(EEXIST);
        }
        Ok(entry(self.socket_attr()))
    }

    async fn open(&self, _: Request, inode: InodeId, flags: u32) -> FsResult<ReplyOpen> {
        if flags & (libc::O_ACCMODE | libc::O_TRUNC) as u32 != 0 {
            return Err(libc::EROFS);
        }
        match self.node(inode)?.kind {
            Kind::File { .. } => {
                let mut handles = self.handles.lock().unwrap();
                handles.next += 1;
                let fh = handles.next;
                handles.files.insert(fh, Arc::new(OnceCell::new()));
                Ok(open_reply(fh, fractal_fuse::abi::FOPEN_KEEP_CACHE))
            }
            Kind::Directory => Err(EISDIR),
            Kind::Symlink(_) => Err(EINVAL),
            Kind::Unsupported => Err(libc::EOPNOTSUPP),
        }
    }

    async fn release(
        &self,
        _: Request,
        _: InodeId,
        fh: FileHandleId,
        _: u32,
        _: u64,
        _: bool,
        _: bool,
    ) -> FsResult<()> {
        self.handles.lock().unwrap().files.remove(&fh.0);
        Ok(())
    }

    async fn read(
        &self,
        _: Request,
        inode: InodeId,
        fh: FileHandleId,
        offset: u64,
        buf: &mut [u8],
    ) -> FsResult<usize> {
        let Node {
            kind: Kind::File { id, .. },
            ..
        } = self.node(inode)?
        else {
            return Err(EINVAL);
        };
        let (oid, size) = garnet_store::gitfmt::split_file_id(&id).map_err(io_error)?;
        if offset >= size {
            return Ok(0);
        }
        let cache = self
            .handles
            .lock()
            .unwrap()
            .files
            .get(&fh.0)
            .cloned()
            .ok_or(libc::EBADF)?;
        let tree = self.filesystem.visible_tree();
        let end = offset.saturating_add(buf.len() as u64).min(size);
        let parts = self
            .runtime
            .spawn(async move {
                let reader = cache
                    .get_or_try_init(|| async {
                        let backend = tree
                            .store()
                            .backend()
                            .downcast_ref::<GarnetBackend>()
                            .ok_or(EIO)?;
                        backend
                            .odb()
                            .open_blob(&oid)
                            .await
                            .map_err(io_error)?
                            .ok_or(EIO)
                    })
                    .await?;
                if reader.size() != size {
                    return Err(EIO);
                }
                reader.read_range(offset..end).await.map_err(io_error)
            })
            .await
            .map_err(io_error)??;
        let mut written = 0;
        for part in parts {
            let end = written + part.len();
            buf[written..end].copy_from_slice(&part);
            written = end;
        }
        Ok(written)
    }

    async fn readlink(&self, _: Request, inode: InodeId) -> FsResult<ReplyReadlink> {
        let Node {
            path,
            kind: Kind::Symlink(id),
        } = self.node(inode)?
        else {
            return Err(EINVAL);
        };
        Ok(ReplyReadlink {
            data: self.symlink(path, id).await?.into_bytes(),
        })
    }

    async fn opendir(&self, _: Request, inode: InodeId, _: u32) -> FsResult<ReplyOpen> {
        if inode != DOT && self.node(inode)?.kind != Kind::Directory {
            return Err(ENOTDIR);
        }
        Ok(open_reply(0, 0))
    }

    async fn readdir(
        &self,
        _: Request,
        inode: InodeId,
        _: FileHandleId,
        offset: u64,
        _: u32,
    ) -> FsResult<Vec<DirectoryEntry>> {
        let mut entries = vec![
            (b".".to_vec(), FileType::Directory),
            (b"..".to_vec(), FileType::Directory),
        ];
        if inode == DOT {
            if self.socket_exists.load(Ordering::Acquire) {
                entries.push((self.socket_name.as_bytes().to_vec(), FileType::Socket));
            }
        } else {
            let node = self.node(inode)?;
            if node.kind != Kind::Directory {
                return Err(ENOTDIR);
            }
            let tree = self.filesystem.visible_tree();
            let children = self
                .runtime
                .spawn(Self::list(tree, node.path))
                .await
                .map_err(io_error)??;
            if inode == ROOT {
                entries.push((self.dot_name.as_bytes().to_vec(), FileType::Directory));
            }
            entries.extend(
                children
                    .into_iter()
                    .filter(|(name, _)| inode != ROOT || name != self.dot_name.as_bytes()),
            );
        }
        Ok(entries
            .into_iter()
            .enumerate()
            .filter_map(|(i, (name, kind))| {
                let next = i as u64 + 1;
                (next > offset).then_some(DirectoryEntry {
                    ino: match i {
                        0 => inode.0,
                        1 if inode == ROOT || inode == DOT => ROOT.0,
                        2 if inode == ROOT => DOT.0,
                        2 if inode == DOT => SOCKET.0,
                        _ => 0,
                    },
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
                attr: self.attr(dirent.kind, InodeId(0), 0, 0),
                generation: 0,
            })
            .collect())
    }
}
