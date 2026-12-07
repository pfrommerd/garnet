//! The files of one checkout, and the lock that serializes changes to them.
use std::future::Future;

use jj_lib::merge::Merge;
pub use jj_lib::working_copy::CheckoutStats;

use crate::Result;
use crate::ids::Id;
use crate::workspaces::WorkspaceKey;

/// A possibly conflicted root tree with one label per term.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckoutTree<T> {
    pub tree: Merge<T>,
    /// Empty when resolved.
    pub conflict_labels: Vec<String>,
}

/// What a checkout shows and which operation it corresponds to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkingCopyState<W, O, T> {
    /// Absent while the checkout serves no workspace.
    pub workspace: Option<W>,
    /// The name the workspace has in jj's view.
    pub workspace_name: String,
    pub operation: O,
    pub tree: CheckoutTree<T>,
    /// The checkout is pinned to `operation` and cannot be changed.
    pub detached: bool,
}

/// The state of working copy `C`.
pub type StateOf<C> = WorkingCopyState<
    <C as WorkingCopy>::WorkspaceId,
    <C as WorkingCopy>::OperationId,
    <C as WorkingCopy>::TreeId,
>;

/// A checkout of one workspace. jj sees it through [`crate::JjWorkingCopy`].
pub trait WorkingCopy: Send + Sync + 'static {
    /// The name jj reports for this working copy.
    const NAME: &'static str;
    type WorkspaceId: WorkspaceKey;
    type OperationId: Id;
    type CommitId: Id;
    type TreeId: Id;
    type Locked: LockedWorkingCopy<Unlocked = Self>;

    fn state(&self) -> impl Future<Output = Result<StateOf<Self>>> + Send;
    /// Waits for the lock. Dropping the result releases it without recording
    /// an operation.
    fn lock(&self) -> impl Future<Output = Result<Self::Locked>> + Send;
}

pub trait LockedWorkingCopy: Send + Sized + 'static {
    type Unlocked: WorkingCopy<Locked = Self>;

    /// The state when the lock was taken.
    fn state(&self) -> &StateOf<Self::Unlocked>;
    /// Stores what was written to the files and returns their tree.
    fn snapshot(
        &mut self,
    ) -> impl Future<Output = Result<CheckoutTree<<Self::Unlocked as WorkingCopy>::TreeId>>> + Send;
    /// Makes the files show `commit`.
    fn check_out(
        &mut self,
        commit: &<Self::Unlocked as WorkingCopy>::CommitId,
    ) -> impl Future<Output = Result<CheckoutStats>> + Send;
    /// Records `commit` as what the files are based on without changing any.
    fn reset(
        &mut self,
        commit: &<Self::Unlocked as WorkingCopy>::CommitId,
    ) -> impl Future<Output = Result<()>> + Send;
    fn rename_workspace(&mut self, name: &str) -> impl Future<Output = Result<()>> + Send;
    /// Records the operation the files now correspond to and releases the lock.
    fn finish(
        self,
        operation: <Self::Unlocked as WorkingCopy>::OperationId,
    ) -> impl Future<Output = Result<()>> + Send;
}
