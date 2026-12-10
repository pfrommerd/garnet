//! Things built on Garnet's repository contracts that more than one
//! application needs. Nothing here knows what kind of store it runs over.
//!
//! An edit is a value describing one change to a workspace, together with
//! what its author was looking at. Applying it to the jj loader of that
//! workspace merges any divergent heads, refuses if the workspace no longer
//! matches what the author saw, and publishes one operation.

mod checkout_edit;
mod file_edit;

pub use checkout_edit::{CheckoutAction, CheckoutEdit, Updated};
pub use file_edit::{
    FileEdit, REBASE_COUNT_CHANGED, RelatedPath, Rename, Saved, descendant_count,
    file_edit_rebase_count,
};

use garnet_core::Result;
use jj_lib::backend::CommitId;
use jj_lib::op_store::View;
use jj_lib::ref_name::WorkspaceName;

/// The working-copy commit a view records. A Garnet workspace has one
/// working copy, under jj's default name.
fn working_copy_commit(view: &View) -> Result<&CommitId> {
    view.wc_commit_ids
        .get(WorkspaceName::DEFAULT)
        .ok_or_else(|| "Workspace has no working-copy commit (@)".into())
}
