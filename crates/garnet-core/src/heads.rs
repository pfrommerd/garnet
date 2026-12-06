//! The operation heads of one workspace, and notification of their changes.
use std::fmt::Debug;
use std::future::Future;

use async_trait::async_trait;
use futures::stream::BoxStream;
use jj_lib::op_heads_store::{OpHeadsStore, OpHeadsStoreError, OpHeadsStoreLock};
use jj_lib::op_store::OperationId;

use crate::Result;
use crate::ids::Id;
use crate::jj::JjId;

pub type HeadSubscription = BoxStream<'static, HeadEvent>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeadEvent {
    Changed,
    /// Notifications may have been lost. Re-read the authoritative head set.
    ResyncRequired,
}

/// One independently advancing head log. jj sees it through [`crate::Jj`].
pub trait HeadLog: Send + Sync + Debug + 'static {
    /// The name jj reports for this head store.
    const NAME: &'static str;
    type OperationId: Id;

    fn heads(
        &self,
    ) -> impl Future<Output = std::result::Result<Vec<Self::OperationId>, OpHeadsStoreError>> + Send;
    fn update_heads(
        &self,
        old: &[Self::OperationId],
        new: &Self::OperationId,
    ) -> impl Future<Output = std::result::Result<(), OpHeadsStoreError>> + Send;
    fn lock(
        &self,
    ) -> impl Future<Output = std::result::Result<Box<dyn OpHeadsStoreLock + '_>, OpHeadsStoreError>>
    + Send;
    /// Registers before returning. Callers must read the initial heads after
    /// registration. `None` means unsupported, never a polling fallback.
    fn subscribe(&self) -> impl Future<Output = Result<Option<HeadSubscription>>> + Send;
}

/// The type-erased form of a [`HeadLog`]: jj's head store plus notifications.
#[async_trait]
pub trait WatchableOpHeadsStore: OpHeadsStore {
    /// See [`HeadLog::subscribe`].
    async fn subscribe(&self) -> Result<Option<HeadSubscription>>;
}
pub type HeadsHandle = std::sync::Arc<dyn WatchableOpHeadsStore>;

/// A loader for an unattached session needs heads, but must not publish
/// operations. No catalog entry or head objects exist for this log.
#[derive(Debug, Clone)]
pub struct RootHeads<O>(pub O);

struct NoLock;
impl OpHeadsStoreLock for NoLock {}

impl<O: Id + JjId<OperationId>> HeadLog for RootHeads<O> {
    const NAME: &'static str = "root";
    type OperationId = O;

    async fn heads(&self) -> std::result::Result<Vec<O>, OpHeadsStoreError> {
        Ok(vec![self.0.clone()])
    }
    async fn update_heads(&self, _: &[O], id: &O) -> std::result::Result<(), OpHeadsStoreError> {
        Err(OpHeadsStoreError::Write {
            new_op_id: id.as_jj().clone(),
            source: "Select a workspace before publishing an operation".into(),
        })
    }
    async fn lock(&self) -> std::result::Result<Box<dyn OpHeadsStoreLock + '_>, OpHeadsStoreError> {
        Ok(Box::new(NoLock))
    }
    async fn subscribe(&self) -> Result<Option<HeadSubscription>> {
        Ok(None)
    }
}
