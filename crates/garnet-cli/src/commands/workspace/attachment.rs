use std::io::Write as _;
use std::sync::Arc;

use garnet_api::client::Connection;

use crate::cli_util::CommandHelper;
use crate::command_error::{CommandError, user_error};
use crate::ui::Ui;

/// Change the workspace served at this mount without remounting
#[derive(clap::Args, Clone, Debug)]
pub(crate) struct SwitchArgs {
    /// Existing workspace by full ID or unambiguous name
    id: String,
    /// Open the workspace in this store instead of selecting by name
    #[arg(long, value_name = "URL")]
    store: Option<String>,
    /// Show this full commit ID as a detached, read-only checkout
    #[arg(long, value_name = "COMMIT_ID")]
    revision: Option<String>,
}

/// Prepare a local fork of the mounted workspace for offline use
#[derive(clap::Args, Clone, Debug)]
pub(crate) struct ForkArgs {
    /// Name for the local fork
    name: String,
}

fn connection(command: &CommandHelper) -> Result<Arc<Connection>, CommandError> {
    let root = command.workspace_loader()?.workspace_root();
    Connection::connect(&garnet_api::socket_path(root)).map_err(user_error)
}

pub(crate) async fn list(ui: &mut Ui, command: &CommandHelper) -> Result<(), CommandError> {
    let conn = connection(command)?;
    let entries = conn
        .call(|rpc, ctx| async move { rpc.list_workspaces(ctx).await })
        .await
        .map_err(user_error)?;
    for entry in entries {
        let status = if entry.reachable {
            "reachable"
        } else {
            "unreachable"
        };
        writeln!(ui.stdout(), "{}\t{}\t{status}", entry.id, entry.name)?;
    }
    Ok(())
}

pub(crate) async fn switch(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &SwitchArgs,
) -> Result<(), CommandError> {
    let args = args.clone();
    let id = args.id.clone();
    connection(command)?
        .call(move |rpc, ctx| async move {
            rpc.switch_workspace(ctx, args.id, args.store, args.revision)
                .await
        })
        .await
        .map_err(user_error)?;
    writeln!(ui.status(), "Mounted workspace {id}")?;
    Ok(())
}

pub(crate) async fn fork(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &ForkArgs,
) -> Result<(), CommandError> {
    let name = args.name.clone();
    let fork = connection(command)?
        .call(move |rpc, ctx| async move { rpc.fork_local(ctx, name).await })
        .await
        .map_err(user_error)?;
    writeln!(
        ui.status(),
        "Prepared offline fork {}; switch to it with `garnet workspace switch {}`",
        fork.name,
        fork.id
    )?;
    Ok(())
}
