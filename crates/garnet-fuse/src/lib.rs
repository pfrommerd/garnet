//! The filesystem a mount daemon presents.
//!
//! [`Filesystem`] is the working copy: a tree of inodes over the checked-out
//! tree, with local changes kept until the next snapshot. [`Mount`] exposes
//! it to Linux through io_uring FUSE.
//!
//! File contents written through the mount go to sparse scratch files and
//! reach the store when [`Filesystem::snapshot`] runs. Paths ignored by
//! `.gitignore` are kept in the same way but never snapshotted.

mod checkout;
mod data;
mod mount;
mod node;
mod ops;
mod snapshot;

pub use mount::Mount;

use garnet_core::JjBackend;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use jj_lib::backend::{BackendResult, MergedTreeValue, MergedTreeValueExt as _};
use jj_lib::gitignore::GitIgnoreFile;
use jj_lib::merge::Merge;
use jj_lib::merged_tree::{MergedTree, all_merged_tree_entries};
use jj_lib::repo_path::RepoPath;
use jj_lib::store::Store;
use jj_lib::tree::ToTreeMergeExt as _;
use tokio::sync::{mpsc, oneshot, watch};

use crate::data::Scratch;
use crate::node::State;

/// An inode number. Stable for as long as the kernel or an open file refers
/// to the node.
pub type Ino = u64;

/// The inode of the mount's root directory.
pub const ROOT_INO: Ino = 1;

/// Operations fail with an errno.
pub type FsResult<T> = Result<T, i32>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeKind {
    Directory,
    File,
    Symlink,
}

#[derive(Debug, Clone, Copy)]
pub struct Attr {
    pub ino: Ino,
    pub kind: NodeKind,
    pub size: u64,
    /// Permission bits. Only the owner's execute bit of a file is stored.
    pub perm: u32,
    /// Since the Unix epoch.
    pub mtime: Duration,
}

/// Attributes to change; `None` leaves one as it is.
#[derive(Debug, Clone, Copy, Default)]
pub struct SetAttr {
    pub size: Option<u64>,
    pub mode: Option<u32>,
    pub mtime: Option<Duration>,
}

/// Counts of paths changed by [`Filesystem::check_out`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CheckoutCounts {
    pub updated_files: u32,
    pub added_files: u32,
    pub removed_files: u32,
    /// Paths left alone because they had changes that are not in a snapshot.
    pub skipped_files: u32,
}

/// An `fsync` waiting for the mount's contents to be made durable. Answer
/// it once they are, or with why they could not be.
pub type SyncRequest = oneshot::Sender<Result<(), String>>;

/// The state of one mounted tree.
pub struct Filesystem<B> {
    state: Mutex<State<B>>,
    scratch: Scratch,
    /// Snapshots and checkouts take turns.
    serial: tokio::sync::Mutex<()>,
    changes: watch::Sender<u64>,
    sync: Mutex<Option<mpsc::UnboundedSender<SyncRequest>>>,
    /// The empty rule set every directory's `.gitignore` rules start from.
    root_rules: Arc<GitIgnoreFile>,
    change_time: ChangeTime,
}

/// When the change a commit records was made, which is what a clean file's
/// modification time shows.
pub type ChangeTime =
    Arc<dyn Fn(&jj_lib::commit::Commit) -> jj_lib::backend::Timestamp + Send + Sync>;

impl<B: JjBackend> Filesystem<B> {
    /// Creates a filesystem that shows `tree`. Unsnapshotted file contents
    /// are kept in anonymous files under `scratch_dir`.
    pub fn new(tree: MergedTree, raw: Arc<B>, scratch_dir: PathBuf, read_only: bool) -> Self {
        Self {
            state: Mutex::new(State::new(tree, raw, read_only)),
            scratch: Scratch::new(scratch_dir),
            serial: tokio::sync::Mutex::new(()),
            changes: watch::channel(0).0,
            sync: Mutex::new(None),
            root_rules: GitIgnoreFile::empty(),
            change_time: Arc::new(|commit| commit.committer().timestamp),
        }
    }

    /// Read change times with `change_time` rather than from the committer.
    /// A store that takes in commits made elsewhere may know of a time
    /// before it wrote them.
    pub fn with_change_time(mut self, change_time: ChangeTime) -> Self {
        self.change_time = change_time;
        self
    }

    /// The tree the files were last synchronised with.
    pub fn tree(&self) -> MergedTree {
        self.state.lock().unwrap().base.clone()
    }

    /// Select the signed snapshot that supplies clean inode timestamps. Tree
    /// IDs alone are insufficient: two revisions can contain identical files.
    pub fn set_history(&self, commit: jj_lib::commit::Commit) {
        let mut state = self.state.lock().unwrap();
        if state.visible.tree_ids() == commit.tree().tree_ids() {
            state.select_history(Some(commit));
        }
    }

    /// Whether there are changes a snapshot would record.
    pub fn is_dirty(&self) -> bool {
        !self.state.lock().unwrap().dirty.is_empty()
    }

    /// Changes whenever a tracked path is modified through the mount.
    pub fn changes(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
    }

    /// Has `fsync` wait for whoever reads the returned requests. Without a
    /// reader, or once it is dropped, `fsync` succeeds at once.
    pub fn sync_requests(&self) -> mpsc::UnboundedReceiver<SyncRequest> {
        let (sender, receiver) = mpsc::unbounded_channel();
        *self.sync.lock().unwrap() = Some(sender);
        receiver
    }

    fn changed(&self) {
        self.changes.send_modify(|count| *count += 1);
    }

    /// Points the mount at another workspace. Existing inodes go stale, and
    /// changes that were never snapshotted are dropped.
    pub fn replace_attachment(&self, tree: MergedTree, raw: Arc<B>, read_only: bool) {
        let mut state = self.state.lock().unwrap();
        if !state.dirty.is_empty() {
            tracing::warn!("discarding unsnapshotted changes while switching workspaces");
        }
        state.generation += 1;
        // Workspaces of one repository share their file backend. Only a
        // cross-repository attachment (an explicit store switch) needs a new one.
        if !Arc::ptr_eq(&state.raw, &raw) {
            state.raw = raw;
        }
        state.read_only = read_only;
        state.select_history(None);
        state.base = tree.clone();
        state.visible = tree;
        state.reset_inodes();
    }

    /// Records `new_tree` as what the files correspond to, without changing
    /// any file.
    pub fn reset(&self, new_tree: MergedTree) {
        self.state.lock().unwrap().base = new_tree;
    }
}

/// The entries of the directory `value`, with trivially resolved conflicts
/// resolved. An absent or non-directory value has none.
pub(crate) async fn load_entries(
    store: &Arc<Store>,
    path: &RepoPath,
    value: &MergedTreeValue,
) -> BackendResult<BTreeMap<String, MergedTreeValue>> {
    if !value.is_tree() {
        return Ok(BTreeMap::new());
    }
    let Some(trees) = value.to_tree_merge(store, path).await? else {
        return Ok(BTreeMap::new());
    };
    let same_change = store.merge_options().same_change;
    Ok(all_merged_tree_entries(&trees)
        .filter_map(|(name, values)| {
            let value = match values.resolve_trivial(same_change) {
                Some(resolved) => Merge::resolved(resolved.cloned()),
                None => values.map(|term| term.cloned()),
            };
            value
                .is_present()
                .then(|| (name.as_internal_str().to_owned(), value))
        })
        .collect())
}
