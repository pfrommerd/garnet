//! The inode table: what the mount shows, as a tree of nodes over the
//! checked-out tree. Everything here is synchronous and runs under the
//! filesystem's state lock.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use jj_lib::backend::{
    CopyId, FileId, MergedTreeValue, MergedTreeValueExt as _, SymlinkId, TreeValue,
};
use jj_lib::gitignore::GitIgnoreFile;
use jj_lib::merge::Merge;
use jj_lib::merged_tree::MergedTree;
use jj_lib::repo_path::{RepoPathBuf, RepoPathComponent};
use jj_lib::store::Store;

use crate::data::{Blob, DirtyFile};
use crate::{Attr, FsResult, Ino, NodeKind, ROOT_INO};

/// Inode numbers below this are reserved for the mount's virtual entries.
const FIRST_INO: Ino = 16;

pub(crate) fn now() -> Duration {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
}

pub(crate) fn root_value(tree: &MergedTree) -> MergedTreeValue {
    tree.tree_ids().map(|id| Some(TreeValue::Tree(id.clone())))
}

pub(crate) enum Entry {
    /// An entry of the directory's tree that nothing refers to yet.
    Clean {
        value: MergedTreeValue,
        mtime: Duration,
    },
    Node(Ino),
}

/// What decides a directory's `.gitignore` rules; they are rebuilt when it
/// changes.
#[derive(Clone, PartialEq, Eq)]
pub(crate) enum IgnoreSource {
    None,
    Stored(FileId),
    Node(Ino, u64),
}

pub(crate) struct IgnoreCache {
    pub parent: usize,
    pub source: IgnoreSource,
    pub rules: Arc<GitIgnoreFile>,
}

pub(crate) struct Dir {
    /// The tree the entries were last synchronised with; absent for a
    /// directory that is in no tree.
    pub tree: MergedTreeValue,
    /// `None` until the directory is first listed.
    pub entries: Option<BTreeMap<String, Entry>>,
    pub ignores: Option<IgnoreCache>,
}

pub(crate) struct File<B> {
    /// Contents in the store; `None` for a file never snapshotted.
    pub id: Option<FileId>,
    pub executable: bool,
    pub copy_id: CopyId,
    pub blob: Option<Arc<Blob<B>>>,
    /// Contents written since the last snapshot.
    pub data: Option<Arc<DirtyFile<B>>>,
}

pub(crate) struct Link {
    pub id: Option<SymlinkId>,
    pub target: Option<String>,
}

pub(crate) enum Kind<B> {
    Dir(Dir),
    File(File<B>),
    Link(Link),
    /// A conflict or another value the mount cannot present.
    Other(MergedTreeValue),
}

pub(crate) struct Inode<B> {
    /// `None` once unlinked (and for the root).
    pub parent: Option<Ino>,
    pub name: String,
    /// References the kernel holds.
    pub lookups: u64,
    pub opens: u64,
    pub mtime: Duration,
    /// Bumped by every change, so a snapshot can tell whether what it
    /// uploaded is still current.
    pub version: u64,
    /// Ignored by `.gitignore`: this node and everything below it stay on
    /// this machine.
    pub local: bool,
    pub kind: Kind<B>,
}

impl<B> Inode<B> {
    pub fn node_kind(&self) -> NodeKind {
        match &self.kind {
            Kind::Dir(_) => NodeKind::Directory,
            Kind::Link(_) => NodeKind::Symlink,
            Kind::File(_) | Kind::Other(_) => NodeKind::File,
        }
    }

    /// The node as a tree entry, ignoring unsnapshotted contents.
    pub fn value(&self) -> MergedTreeValue {
        match &self.kind {
            Kind::Dir(dir) => dir.tree.clone(),
            Kind::File(file) => Merge::resolved(file.id.clone().map(|id| TreeValue::File {
                id,
                executable: file.executable,
                copy_id: file.copy_id.clone(),
            })),
            Kind::Link(link) => Merge::resolved(link.id.clone().map(TreeValue::Symlink)),
            Kind::Other(value) => value.clone(),
        }
    }
}

fn kind_of<B>(value: &MergedTreeValue) -> Kind<B> {
    if value.is_tree() {
        return Kind::Dir(Dir {
            tree: value.clone(),
            entries: None,
            ignores: None,
        });
    }
    match value.as_resolved() {
        Some(Some(TreeValue::File {
            id,
            executable,
            copy_id,
        })) => Kind::File(File {
            id: Some(id.clone()),
            executable: *executable,
            copy_id: copy_id.clone(),
            blob: None,
            data: None,
        }),
        Some(Some(TreeValue::Symlink(id))) => Kind::Link(Link {
            id: Some(id.clone()),
            target: None,
        }),
        _ => Kind::Other(value.clone()),
    }
}

pub(crate) fn value_kind(value: &MergedTreeValue) -> NodeKind {
    if value.is_tree() {
        return NodeKind::Directory;
    }
    match value.as_resolved() {
        Some(Some(TreeValue::Symlink(_))) => NodeKind::Symlink,
        _ => NodeKind::File,
    }
}

pub(crate) struct State<B> {
    pub history: Option<jj_lib::commit::Commit>,
    pub root_time: Option<Duration>,
    pub directory_times: HashMap<RepoPathBuf, BTreeMap<String, Duration>>,
    pub explicit_times: HashMap<RepoPathBuf, Duration>,
    /// Pending mount renames, until the new signed snapshot takes over.
    pub time_renames: Vec<(RepoPathBuf, RepoPathBuf, bool)>,
    pub raw: Arc<B>,
    /// Bumped when the mount is pointed at another workspace; inodes from
    /// before are gone.
    pub generation: u64,
    pub read_only: bool,
    /// The tree jj believes the files correspond to.
    pub base: MergedTree,
    /// The tree the inodes were built from.
    pub visible: MergedTree,
    pub inodes: HashMap<Ino, Inode<B>>,
    next: Ino,
    /// Nodes that differ from `visible` and belong in the next snapshot.
    pub dirty: HashSet<Ino>,
}

impl<B: garnet_core::JjBackend> State<B> {
    pub fn select_history(&mut self, commit: Option<jj_lib::commit::Commit>) {
        if self.history.as_ref().map(|c| c.id()) != commit.as_ref().map(|c| c.id()) {
            self.directory_times.clear();
            self.root_time = None;
            self.explicit_times.clear();
            self.time_renames.clear();
        }
        self.history = commit;
    }

    pub fn history_path(&self, mut path: RepoPathBuf) -> Option<RepoPathBuf> {
        for (from, to, exchange) in self.time_renames.iter().rev() {
            if let Some(tail) = path.strip_prefix(to) {
                path = tail.components().fold(from.clone(), |p, n| p.join(n));
            } else if let Some(tail) = path.strip_prefix(from) {
                if !exchange {
                    return None;
                }
                path = tail.components().fold(to.clone(), |p, n| p.join(n));
            }
        }
        Some(path)
    }
    pub fn new(tree: MergedTree, raw: Arc<B>, read_only: bool) -> Self {
        let mut state = Self {
            history: None,
            root_time: None,
            directory_times: HashMap::new(),
            explicit_times: HashMap::new(),
            time_renames: vec![],
            generation: 0,
            raw,
            read_only,
            base: tree.clone(),
            visible: tree,
            inodes: HashMap::new(),
            next: FIRST_INO,
            dirty: HashSet::new(),
        };
        state.reset_inodes();
        state
    }

    pub fn store(&self) -> &Arc<Store> {
        self.visible.store()
    }

    /// Forgets every inode and starts again from `visible`.
    pub fn reset_inodes(&mut self) {
        self.inodes.clear();
        self.dirty.clear();
        self.inodes.insert(
            ROOT_INO,
            Inode {
                parent: None,
                name: String::new(),
                lookups: 1,
                opens: 0,
                mtime: now(),
                version: 0,
                local: false,
                kind: Kind::Dir(Dir {
                    tree: root_value(&self.visible),
                    entries: None,
                    ignores: None,
                }),
            },
        );
    }

    pub fn node(&self, ino: Ino) -> FsResult<&Inode<B>> {
        self.inodes.get(&ino).ok_or(libc::ESTALE)
    }

    pub fn node_mut(&mut self, ino: Ino) -> FsResult<&mut Inode<B>> {
        self.inodes.get_mut(&ino).ok_or(libc::ESTALE)
    }

    pub fn dir(&self, ino: Ino) -> FsResult<&Dir> {
        match &self.node(ino)?.kind {
            Kind::Dir(dir) => Ok(dir),
            _ => Err(libc::ENOTDIR),
        }
    }

    pub fn dir_mut(&mut self, ino: Ino) -> FsResult<&mut Dir> {
        match &mut self.node_mut(ino)?.kind {
            Kind::Dir(dir) => Ok(dir),
            _ => Err(libc::ENOTDIR),
        }
    }

    /// The entries of a directory that has been loaded.
    pub fn entries(&self, ino: Ino) -> FsResult<&BTreeMap<String, Entry>> {
        self.dir(ino)?.entries.as_ref().ok_or(libc::EIO)
    }

    pub fn entries_mut(&mut self, ino: Ino) -> FsResult<&mut BTreeMap<String, Entry>> {
        self.dir_mut(ino)?.entries.as_mut().ok_or(libc::EIO)
    }

    pub fn file(&self, ino: Ino) -> FsResult<&File<B>> {
        match &self.node(ino)?.kind {
            Kind::File(file) => Ok(file),
            Kind::Dir(_) => Err(libc::EISDIR),
            Kind::Link(_) => Err(libc::EINVAL),
            Kind::Other(_) => Err(libc::EOPNOTSUPP),
        }
    }

    pub fn file_mut(&mut self, ino: Ino) -> FsResult<&mut File<B>> {
        match &mut self.node_mut(ino)?.kind {
            Kind::File(file) => Ok(file),
            Kind::Dir(_) => Err(libc::EISDIR),
            Kind::Link(_) => Err(libc::EINVAL),
            Kind::Other(_) => Err(libc::EOPNOTSUPP),
        }
    }

    /// The node and its ancestors up to the root, or `None` if it has been
    /// unlinked.
    pub fn chain(&self, ino: Ino) -> Option<Vec<Ino>> {
        let mut chain = vec![ino];
        let mut at = ino;
        while at != ROOT_INO {
            at = self.inodes.get(&at)?.parent?;
            self.inodes.get(&at)?;
            chain.push(at);
        }
        Some(chain)
    }

    pub fn path(&self, ino: Ino) -> Option<RepoPathBuf> {
        let chain = self.chain(ino)?;
        let mut path = RepoPathBuf::root();
        for ino in chain.iter().rev().skip(1) {
            let name = RepoPathComponent::new(&self.inodes[ino].name).ok()?;
            path = path.join(name);
        }
        Some(path)
    }

    /// Whether the node is, or is inside, an ignored path.
    pub fn is_local(&self, ino: Ino) -> bool {
        let mut at = Some(ino);
        while let Some(ino) = at {
            let Some(node) = self.inodes.get(&ino) else {
                return false;
            };
            if node.local {
                return true;
            }
            at = node.parent;
        }
        false
    }

    /// Records a change to a node.
    pub fn touch(&mut self, ino: Ino) {
        if !self.explicit_times.is_empty()
            && let Some(path) = self.path(ino)
        {
            self.explicit_times.remove(&path);
        }
        if let Some(node) = self.inodes.get_mut(&ino) {
            node.version += 1;
            node.mtime = now();
        }
        if !self.is_local(ino) && self.chain(ino).is_some() {
            self.dirty.insert(ino);
        }
    }

    pub fn attr(&self, ino: Ino) -> FsResult<Attr> {
        let node = self.node(ino)?;
        let (perm, size) = match &node.kind {
            Kind::Dir(_) => (0o755, 0),
            Kind::File(file) => {
                let size = match (&file.data, &file.id) {
                    (Some(data), _) => data.size(),
                    (None, Some(id)) => {
                        let id = garnet_core::JjId::from_jj(id.clone());
                        self.raw.file_size(&id).ok_or(libc::EIO)?
                    }
                    (None, None) => 0,
                };
                (if file.executable { 0o755 } else { 0o644 }, size)
            }
            Kind::Link(link) => (0o777, link.target.as_ref().map_or(0, |t| t.len() as u64)),
            Kind::Other(_) => (0, 0),
        };
        Ok(Attr {
            ino,
            kind: node.node_kind(),
            size,
            perm,
            mtime: node.mtime,
        })
    }

    pub fn insert(&mut self, parent: Ino, name: &str, kind: Kind<B>, mtime: Duration) -> Ino {
        let ino = self.next;
        self.next += 1;
        self.inodes.insert(
            ino,
            Inode {
                parent: Some(parent),
                name: name.to_owned(),
                lookups: 0,
                opens: 0,
                mtime,
                version: 0,
                local: false,
                kind,
            },
        );
        ino
    }

    /// The inode for an entry of a loaded directory, created if the entry
    /// had none.
    pub fn child(&mut self, parent: Ino, name: &str) -> FsResult<Option<Ino>> {
        let (kind, mtime) = match self.entries(parent)?.get(name) {
            None => return Ok(None),
            Some(Entry::Node(ino)) => return Ok(Some(*ino)),
            Some(Entry::Clean { value, mtime }) => (kind_of(value), *mtime),
        };
        let ino = self.insert(parent, name, kind, mtime);
        self.entries_mut(parent)?
            .insert(name.to_owned(), Entry::Node(ino));
        Ok(Some(ino))
    }

    /// Unlinks a node from the tree. It lives on while something has it
    /// open.
    pub fn detach(&mut self, ino: Ino) {
        if let Some(node) = self.inodes.get_mut(&ino) {
            node.parent = None;
        }
        self.dirty.remove(&ino);
        self.release(ino);
    }

    /// Drops a node nobody refers to, turning it back into a plain entry of
    /// its directory.
    pub fn release(&mut self, ino: Ino) {
        let mut at = ino;
        loop {
            if at == ROOT_INO {
                return;
            }
            let Some(node) = self.inodes.get(&at) else {
                return;
            };
            if node.lookups > 0 || node.opens > 0 {
                return;
            }
            let parent = node.parent.filter(|_| self.chain(at).is_some());
            let Some(parent) = parent else {
                // Unlinked, or below something unlinked.
                self.inodes.remove(&at);
                self.dirty.remove(&at);
                return;
            };
            if node.local || self.dirty.contains(&at) {
                return;
            }
            let mut mtime = node.mtime;
            match &node.kind {
                Kind::Dir(dir) => {
                    if !dir.tree.is_tree() {
                        return;
                    }
                    for entry in dir.entries.iter().flat_map(|entries| entries.values()) {
                        match entry {
                            Entry::Node(_) => return,
                            Entry::Clean { mtime: child, .. } => mtime = mtime.max(*child),
                        }
                    }
                }
                Kind::File(file) => {
                    if file.data.is_some() || file.id.is_none() {
                        return;
                    }
                }
                Kind::Link(link) => {
                    if link.id.is_none() {
                        return;
                    }
                }
                Kind::Other(_) => {}
            }
            let node = self.inodes.remove(&at).unwrap();
            if let Ok(entries) = self.entries_mut(parent) {
                entries.insert(
                    node.name.clone(),
                    Entry::Clean {
                        value: node.value(),
                        mtime,
                    },
                );
            }
            at = parent;
        }
    }

    /// Marks everything loaded below `ino` as needing a snapshot. Used when
    /// an ignored subtree is moved to a tracked path.
    pub fn mark_subtree(&mut self, ino: Ino) {
        let mut stack = vec![ino];
        while let Some(ino) = stack.pop() {
            let Some(node) = self.inodes.get(&ino) else {
                continue;
            };
            if node.local {
                continue;
            }
            if let Kind::Dir(dir) = &node.kind {
                stack.extend(
                    dir.entries
                        .iter()
                        .flat_map(|e| e.values())
                        .filter_map(|entry| match entry {
                            Entry::Node(child) => Some(*child),
                            Entry::Clean { .. } => None,
                        }),
                );
            }
            self.dirty.insert(ino);
        }
    }
}
