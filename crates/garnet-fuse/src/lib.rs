//! The filesystem a mount daemon presents.
//!
//! [`Filesystem`] tracks the checked-out tree and [`Mount`] exposes it to
//! Linux through io_uring FUSE. Tracked files are read-only for now, so a
//! snapshot returns the tree last checked out.

mod mount;

pub use mount::Mount;

use std::sync::Mutex;

use futures::StreamExt as _;
use jj_lib::backend::BackendResult;
use jj_lib::matchers::EverythingMatcher;
use jj_lib::merged_tree::MergedTree;

/// Counts of paths changed by [`Filesystem::check_out`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CheckoutCounts {
    pub updated_files: u32,
    pub added_files: u32,
    pub removed_files: u32,
}

/// The state of one mounted tree.
pub struct Filesystem {
    state: Mutex<TreeState>,
}

struct TreeState {
    base: MergedTree,
    visible: MergedTree,
}

impl Filesystem {
    /// Creates a filesystem that shows `tree`.
    pub fn new(tree: MergedTree) -> Self {
        Self {
            state: Mutex::new(TreeState {
                base: tree.clone(),
                visible: tree,
            }),
        }
    }

    /// The tree the files were last synchronised with.
    pub fn tree(&self) -> MergedTree {
        self.state.lock().unwrap().base.clone()
    }

    fn visible_tree(&self) -> MergedTree {
        self.state.lock().unwrap().visible.clone()
    }

    /// Records the visible tree as the base and returns it. On a read-only
    /// mount there are no dirty buffers to flush.
    pub async fn snapshot(&self) -> BackendResult<MergedTree> {
        let mut state = self.state.lock().unwrap();
        state.base = state.visible.clone();
        Ok(state.base.clone())
    }

    /// Makes the filesystem show `new_tree` and reports what changed.
    pub async fn check_out(&self, new_tree: MergedTree) -> BackendResult<CheckoutCounts> {
        let old_tree = self.visible_tree();
        let mut counts = CheckoutCounts::default();
        let mut diff = old_tree.diff(&new_tree, &EverythingMatcher);
        while let Some(entry) = diff.next().await {
            let values = entry.values?;
            match (values.before.is_present(), values.after.is_present()) {
                (true, true) => counts.updated_files += 1,
                (false, true) => counts.added_files += 1,
                (true, false) => counts.removed_files += 1,
                (false, false) => {}
            }
        }
        *self.state.lock().unwrap() = TreeState {
            base: new_tree.clone(),
            visible: new_tree,
        };
        Ok(counts)
    }

    /// Records `new_tree` as what the files correspond to, without changing
    /// any file.
    pub fn reset(&self, new_tree: MergedTree) {
        self.state.lock().unwrap().base = new_tree;
    }
}
