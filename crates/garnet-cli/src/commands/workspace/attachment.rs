use std::io::Write as _;
use std::sync::Arc;

use garnet_api::client::Connection;

use crate::cli_util::CommandHelper;
use crate::command_error::{CommandError, user_error};
use crate::formatter::FormatterExt as _;
use crate::ui::Ui;

/// Change the workspace served at this mount without remounting
#[derive(clap::Args, Clone, Debug)]
pub(crate) struct SwitchArgs {
    /// Workspace ID or name (an unambiguous prefix is enough)
    id: String,
    /// Open the workspace in this store instead of selecting by name
    #[arg(long, value_name = "URL")]
    store: Option<String>,
    /// Show this full commit ID as a detached, read-only checkout
    #[arg(long, value_name = "COMMIT_ID")]
    revision: Option<String>,
}

/// Fork a workspace, leaving the mount on its current workspace
#[derive(clap::Args, Clone, Debug)]
pub(crate) struct ForkArgs {
    /// Name for the new workspace (use local/NAME for the secondary provider)
    name: String,
    /// Source workspace ID or name prefix (defaults to the mounted workspace)
    #[arg(long)]
    from: Option<String>,
}

/// Create a shared workspace from trunk and switch this mount to it
#[derive(clap::Args, Clone, Debug)]
pub(crate) struct CreateArgs {
    name: String,
}

/// Remove a workspace from the list, preserving its history
#[derive(clap::Args, Clone, Debug)]
pub(crate) struct AbandonArgs {
    /// Workspace ID or name prefix (defaults to the mounted workspace)
    target: Option<String>,
}

#[derive(clap::Args, Clone, Debug)]
pub(crate) struct ListArgs {
    /// Print full workspace IDs
    #[arg(long)]
    full: bool,
}

fn connection(command: &CommandHelper) -> Result<Arc<Connection>, CommandError> {
    let root = command.workspace_loader()?.workspace_root();
    Connection::connect(&garnet_api::socket_path(root)).map_err(user_error)
}

async fn resolve(
    conn: &Connection,
    selector: &str,
    store: Option<String>,
) -> Result<garnet_repo::WorkspaceId, CommandError> {
    if let Ok(id) = selector.parse() {
        return Ok(id);
    }
    let entries = conn
        .call(move |rpc, ctx| async move { rpc.list_workspaces(ctx, store).await })
        .await
        .map_err(user_error)?;
    garnet_repo::match_workspace(&entries, selector)
        .map_err(user_error)?
        .ok_or_else(|| user_error(format!("No workspace matching '{selector}'")))
}

pub(crate) async fn list(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &ListArgs,
) -> Result<(), CommandError> {
    let conn = connection(command)?;
    let entries = conn
        .call(|rpc, ctx| async move { rpc.list_workspaces(ctx, None).await })
        .await
        .map_err(user_error)?;
    let ids: Vec<_> = entries.iter().map(|e| e.id.to_string()).collect();
    let mut selectors: Vec<_> = entries
        .iter()
        .zip(&ids)
        .flat_map(|(entry, id)| [(entry.name.as_str(), entry.id), (id.as_str(), entry.id)])
        .collect();
    selectors.sort_unstable();
    let mut out = ui.stdout_formatter();
    for (entry, id) in entries.iter().zip(&ids) {
        // Only the nearest other selector on either side can share the longest prefix.
        let pos = selectors.partition_point(|(text, _)| *text < id.as_str());
        let neighbors = [
            selectors[..pos]
                .iter()
                .rev()
                .find(|(_, key)| *key != entry.id),
            selectors[pos..].iter().find(|(_, key)| *key != entry.id),
        ];
        let unique = neighbors
            .into_iter()
            .flatten()
            .map(|(other, _)| {
                1 + id
                    .bytes()
                    .zip(other.bytes())
                    .take_while(|(a, b)| a == b)
                    .count()
            })
            .max()
            .unwrap_or(1)
            .min(id.len());
        let end = if args.full { id.len() } else { unique.max(8) };
        let current = Some(entry.id) == conn.info().workspace_id;
        write!(out, "{} ", if current { "@" } else { " " })?;
        {
            let mut formatted = out.labeled("change_id");
            write!(formatted.labeled("prefix"), "{}", &id[..unique])?;
            write!(formatted.labeled("rest"), "{}", &id[unique..end])?;
        }
        let status = if entry.reachable {
            "reachable"
        } else {
            "unreachable"
        };
        write!(out, "\t{}\t", entry.name)?;
        writeln!(
            out.labeled(if entry.reachable { "rest" } else { "warning" }),
            "{status}"
        )?;
    }
    Ok(())
}

pub(crate) async fn create(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &CreateArgs,
) -> Result<(), CommandError> {
    let name = args.name.clone();
    connection(command)?
        .call(move |rpc, ctx| async move { rpc.create_workspace(ctx, name).await })
        .await
        .map_err(user_error)?;
    writeln!(ui.status(), "Created and mounted workspace {}", args.name)?;
    Ok(())
}

pub(crate) async fn abandon(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &AbandonArgs,
) -> Result<(), CommandError> {
    let conn = connection(command)?;
    let target = match &args.target {
        Some(selector) => resolve(&conn, selector, None).await?,
        None => conn
            .info()
            .workspace_id
            .ok_or_else(|| user_error("No workspace selected; specify the workspace to abandon"))?,
    };
    conn.call(move |rpc, ctx| async move { rpc.abandon_workspace(ctx, target).await })
        .await
        .map_err(user_error)?;
    writeln!(ui.status(), "Abandoned workspace {target}")?;
    Ok(())
}

pub(crate) async fn switch(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &SwitchArgs,
) -> Result<(), CommandError> {
    let args = args.clone();
    let conn = connection(command)?;
    let id = resolve(&conn, &args.id, args.store.clone()).await?;
    let selected = conn
        .call(move |rpc, ctx| async move {
            rpc.switch_workspace(ctx, id, args.store, args.revision)
                .await
        })
        .await
        .map_err(user_error)?;
    if let Some(mut status) = ui.status_formatter() {
        write!(status, "Switch to workspace {} (", selected.name)?;
        write!(
            status.labeled("change_id").labeled("prefix"),
            "{}",
            &selected.id.to_string()[..8]
        )?;
        writeln!(status, ")")?;
    }
    Ok(())
}

pub(crate) async fn fork(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &ForkArgs,
) -> Result<(), CommandError> {
    let name = args.name.clone();
    let conn = connection(command)?;
    let from = match &args.from {
        Some(selector) => resolve(&conn, selector, None).await?,
        None => conn.info().workspace_id.ok_or_else(|| {
            user_error("No workspace selected; switch to or create a workspace first")
        })?,
    };
    let fork = conn
        .call(move |rpc, ctx| async move { rpc.fork_workspace(ctx, name, from).await })
        .await
        .map_err(user_error)?;
    writeln!(
        ui.status(),
        "Created fork {}; switch to it with `gn workspace switch {}`",
        fork.name,
        fork.id
    )?;
    Ok(())
}
