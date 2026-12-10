//! Garnet's operation store contract. jj sees it through [`crate::Jj`].
use std::fmt::Debug;
use std::future::Future;
use std::time::SystemTime;

use jj_lib::object_id::PrefixResolution;
use jj_lib::op_store::{OpStoreResult, View};

use crate::ids::Id;
use crate::objects::Operation;

/// Operations and the views they produce. A view is jj's own record of
/// bookmarks, remotes and working copies; only its address is the store's.
pub trait OperationStore: Sized + Send + Sync + Debug + 'static {
    /// The name jj reports for this operation store.
    const NAME: &'static str;
    type OperationId: Id;
    type ViewId: Id;

    fn root_operation_id(&self) -> &Self::OperationId;
    fn read_view(&self, id: &Self::ViewId) -> impl Future<Output = OpStoreResult<View>> + Send;
    fn write_view(&self, view: &View) -> impl Future<Output = OpStoreResult<Self::ViewId>> + Send;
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
