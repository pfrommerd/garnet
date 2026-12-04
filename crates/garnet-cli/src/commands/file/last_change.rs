use std::io::Write as _;

use clap_complete::ArgValueCompleter;
use jj_lib::object_id::ObjectId as _;

use crate::{
    cli_util::{CommandHelper, RevisionArg},
    command_error::{CommandError, user_error},
    complete,
    ui::Ui,
};

/// Print the commit ID that last changed a file or directory at this path.
#[derive(clap::Args, Clone, Debug)]
pub(crate) struct Args {
    /// Follow unambiguous moves and ignore permission-only changes.
    #[arg(long)]
    content: bool,
    #[arg(long, short, default_value = "@", value_name = "REVSET")]
    #[arg(add = ArgValueCompleter::new(complete::revset_expression_all))]
    revision: RevisionArg,
    #[arg(value_hint = clap::ValueHint::AnyPath)]
    #[arg(add = ArgValueCompleter::new(complete::all_revision_files))]
    path: String,
}

pub(super) async fn run(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &Args,
) -> Result<(), CommandError> {
    let ws = command.workspace_helper(ui).await?;
    let commit = ws.resolve_single_rev(ui, &args.revision).await?;
    let path = ws.parse_file_path(&args.path)?;
    let changed = if let Some((parent, name)) = path.split() {
        let objects = command.workspace_loader()?.repository().aliases();
        let tree = commit.tree();
        let value = if let Some(root) = tree.tree_ids().as_resolved() {
            jj_lib::merge::Merge::resolved(
                garnet_store::content_archive::lookup_path(objects.as_ref(), root, &path)
                    .await
                    .map_err(user_error)?,
            )
        } else {
            tree.path_value(&path).await?
        };
        if value.is_absent() {
            return Err(user_error(format!("No such path: {}", args.path)));
        }
        let kind = if args.content {
            garnet_repo::history::Origin::Content
        } else {
            garnet_repo::history::Origin::Path
        };
        garnet_repo::history::last_changes(
            Some(objects.as_ref()),
            &commit,
            parent,
            &[(name.as_internal_str(), &value)],
            kind,
        )
        .await?
        .remove(0)
    } else {
        garnet_repo::history::root_change(&commit).await?
    };
    writeln!(ui.stdout(), "{}", changed.id().hex())?;
    Ok(())
}
