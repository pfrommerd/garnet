//! Garnet's operation store contract. jj sees it through [`crate::Jj`].
use std::collections::BTreeMap;
use std::fmt::Debug;
use std::future::Future;
use std::slice;
use std::time::SystemTime;

use jj_lib::backend::CommitId;
use jj_lib::object_id::PrefixResolution;
use jj_lib::op_store::{OpStoreResult, RefTarget, RemoteRef, View};
use jj_lib::ref_name::{GitRefNameBuf, RefNameBuf, RemoteNameBuf, WorkspaceNameBuf};
use smallvec::SmallVec;

use crate::ids::Id;
use crate::objects::Operation;

/// Operations and the views they produce. A view is jj's own record of
/// bookmarks, remotes and working copies; only its address is the store's.
pub trait OperationStore: Sized + Send + Sync + Debug + 'static {
    /// The name jj reports for this operation store.
    const NAME: &'static str;
    type OperationId: Id;
    type ViewId: Id;

    fn read_view(&self, id: &Self::ViewId) -> impl Future<Output = OpStoreResult<View>> + Send;
    fn write_view(&self, view: &View) -> impl Future<Output = OpStoreResult<Self::ViewId>> + Send;
    /// Write a view derived from `base`, applying `deltas` in order.
    /// Stores may override this to update their representation without materializing a full view.
    fn write_view_delta(
        &self,
        base: Self::ViewId,
        deltas: ViewDeltas,
    ) -> impl Future<Output = OpStoreResult<Self::ViewId>> + Send {
        async move {
            let mut view = self.read_view(&base).await?;
            if deltas.is_empty() {
                return Ok(base);
            }
            deltas.apply_to(&mut view);
            self.write_view(&view).await
        }
    }
    fn read_operation(
        &self,
        id: &Self::OperationId,
    ) -> impl Future<Output = OpStoreResult<Operation<Self>>> + Send;
    fn write_operation(
        &self,
        operation: Operation<Self>,
    ) -> impl Future<Output = OpStoreResult<Self::OperationId>> + Send;
    fn resolve_operation_id_prefix(
        &self,
        prefix: &<Self::OperationId as Id>::Prefix,
    ) -> impl Future<Output = OpStoreResult<PrefixResolution<Self::OperationId>>> + Send;
    fn gc_operations(
        &self,
        heads: &[Self::OperationId],
        keep_newer: SystemTime,
    ) -> impl Future<Output = OpStoreResult<()>> + Send;
}

/// An edit to a jj view. For keyed edits, `None` removes the entry.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ViewDelta {
    AddHead(CommitId),
    RemoveHead(CommitId),
    WorkingCopy(WorkspaceNameBuf, Option<CommitId>),
    Bookmark(RefNameBuf, Option<RefTarget>),
    Tag(RefNameBuf, Option<RefTarget>),
    GitRef(GitRefNameBuf, Option<RefTarget>),
    GitHead(WorkspaceNameBuf, Option<RefTarget>),
    RemoteBookmark(RemoteNameBuf, RefNameBuf, Option<RemoteRef>),
    RemoteTag(RemoteNameBuf, RefNameBuf, Option<RemoteRef>),
    RemoveRemote(RemoteNameBuf),
}

/// An ordered batch of edits, with room for one edit inline.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ViewDeltas {
    edits: SmallVec<[ViewDelta; 1]>,
}

impl ViewDeltas {
    pub fn is_empty(&self) -> bool {
        self.edits.is_empty()
    }

    pub fn push(&mut self, edit: ViewDelta) {
        self.edits.push(edit);
    }

    pub fn iter(&self) -> slice::Iter<'_, ViewDelta> {
        self.edits.iter()
    }

    pub fn apply_to(self, view: &mut View) {
        fn update<K: Ord, V>(map: &mut BTreeMap<K, V>, name: K, value: Option<V>) {
            if let Some(value) = value {
                map.insert(name, value);
            } else {
                map.remove(&name);
            }
        }

        for edit in self.edits {
            match edit {
                ViewDelta::AddHead(id) => {
                    view.head_ids.insert(id);
                }
                ViewDelta::RemoveHead(id) => {
                    view.head_ids.remove(&id);
                }
                ViewDelta::WorkingCopy(name, id) => update(&mut view.wc_commit_ids, name, id),
                ViewDelta::Bookmark(name, target) => {
                    update(&mut view.local_bookmarks, name, target)
                }
                ViewDelta::Tag(name, target) => update(&mut view.local_tags, name, target),
                ViewDelta::GitRef(name, target) => update(&mut view.git_refs, name, target),
                ViewDelta::GitHead(name, target) => update(&mut view.git_heads, name, target),
                ViewDelta::RemoteBookmark(remote, name, target) => {
                    if target.is_some() {
                        update(
                            &mut view.remote_views.entry(remote).or_default().bookmarks,
                            name,
                            target,
                        );
                    } else if let Some(view) = view.remote_views.get_mut(&remote) {
                        view.bookmarks.remove(&name);
                    }
                }
                ViewDelta::RemoteTag(remote, name, target) => {
                    if target.is_some() {
                        update(
                            &mut view.remote_views.entry(remote).or_default().tags,
                            name,
                            target,
                        );
                    } else if let Some(view) = view.remote_views.get_mut(&remote) {
                        view.tags.remove(&name);
                    }
                }
                ViewDelta::RemoveRemote(remote) => {
                    view.remote_views.remove(&remote);
                }
            }
        }
    }
}

impl FromIterator<ViewDelta> for ViewDeltas {
    fn from_iter<T: IntoIterator<Item = ViewDelta>>(iter: T) -> Self {
        Self {
            edits: iter.into_iter().collect(),
        }
    }
}
