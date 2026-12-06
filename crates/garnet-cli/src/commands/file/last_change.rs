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
    let kind = if args.content {
        garnet_core::graph_index::Origin::Content
    } else {
        garnet_core::graph_index::Origin::Path
    };
    let changed = (command.workspace_loader()?)
        .last_change(commit.id(), &path, kind)
        .await?
        .ok_or_else(|| user_error(format!("No such path: {}", args.path)))?;
    writeln!(ui.stdout(), "{}", changed.hex())?;
    Ok(())
}
