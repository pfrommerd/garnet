use std::io::Write as _;
use std::path::Path;
use std::sync::Arc;

use crate::cli_util::CommandHelper;
use crate::command_error::{CommandError, user_error};
use crate::ui::Ui;
use garnet_git::{
    GitBridge,
    sync::{self, PushSelection},
};
use garnet_repo::records::CommitAliases;

#[derive(clap::Subcommand, Clone, Debug)]
pub enum GitCommand {
    Fetch(FetchArgs),
    Push(PushArgs),
}

/// Fetch from a git remote and import new commits into the store
///
/// Every branch of the remote becomes a tracked bookmark, so local bookmarks
/// follow the remote.
#[derive(clap::Args, Clone, Debug)]
pub struct FetchArgs {
    /// Git repository URL or local path
    #[arg(long, value_name = "URL")]
    remote: String,
    /// Update the trunk log, which new workspaces start from, instead of
    /// this workspace
    #[arg(long)]
    trunk: bool,
}

/// Push bookmarks to a git remote
///
/// By default, pushes the bookmarks already tracked with the remote. A
/// bookmark is only moved if the remote still has it where the last fetch or
/// push left it.
#[derive(clap::Args, Clone, Debug)]
pub struct PushArgs {
    /// Git repository URL or local path
    #[arg(long, value_name = "URL")]
    remote: String,
    /// Push this bookmark (can be repeated); deletes it on the remote if it
    /// was deleted locally
    #[arg(long, short)]
    bookmark: Vec<String>,
    /// Push all bookmarks, including new ones
    #[arg(long, conflicts_with = "bookmark")]
    all: bool,
}

fn open_bridge(
    repo_path: &Path,
    store: Arc<jj_lib::store::Store>,
    aliases: Arc<dyn CommitAliases>,
) -> Result<GitBridge, CommandError> {
    let path = repo_path.join("garnet_git");
    std::fs::create_dir_all(&path).map_err(user_error)?;
    Ok(GitBridge::from_repository(&path, store, aliases))
}

fn describe_fetch(ui: &Ui, stats: &sync::FetchStats) -> Result<(), CommandError> {
    writeln!(
        ui.status(),
        "Imported {} commits, {} trees, {} files",
        stats.commits,
        stats.trees,
        stats.blobs
    )?;
    for name in &stats.updated_bookmarks {
        writeln!(ui.status(), "bookmark: {name} [updated]")?;
    }
    for name in &stats.deleted_bookmarks {
        writeln!(ui.status(), "bookmark: {name} [deleted]")?;
    }
    Ok(())
}

pub async fn cmd_git(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &GitCommand,
) -> Result<(), CommandError> {
    let session = command.workspace_loader()?;
    let repository = session.repository();
    let bridge = open_bridge(
        session.repo_path(),
        repository
            .import_store(command.settings())
            .map_err(user_error)?,
        repository.aliases(),
    )?;
    match args {
        GitCommand::Fetch(args) if args.trunk => {
            let repo = repository
                .loader(command.settings(), garnet_repo::session::Heads::Trunk)
                .map_err(user_error)?
                .load_at_head(None)
                .await
                .map_err(user_error)?;
            let mut tx = repo.start_transaction();
            let stats = sync::fetch(&bridge, tx.repo_mut(), &args.remote)
                .await
                .map_err(user_error)?;
            if tx.repo().has_changes() {
                tx.commit("fetch Git branches into trunk")
                    .await
                    .map_err(user_error)?;
            }
            describe_fetch(ui, &stats)
        }
        GitCommand::Fetch(args) => {
            let mut workspace = command.workspace_helper(ui).await?;
            let mut tx = workspace.start_transaction();
            let stats = sync::fetch(&bridge, tx.repo_mut(), &args.remote)
                .await
                .map_err(user_error)?;
            describe_fetch(ui, &stats)?;
            if tx.repo().has_changes() {
                tx.finish(ui, "fetch Git branches").await?;
            } else {
                writeln!(ui.status(), "Nothing changed.")?;
            }
            Ok(())
        }
        GitCommand::Push(args) => {
            let mut workspace = command.workspace_helper(ui).await?;
            let selection = if args.all {
                PushSelection::All
            } else if args.bookmark.is_empty() {
                PushSelection::Tracked
            } else {
                PushSelection::Bookmarks(args.bookmark.clone())
            };
            let mut tx = workspace.start_transaction();
            let stats =
                sync::push(&bridge, tx.repo_mut(), &args.remote, &selection).map_err(user_error)?;
            for name in &stats.updated_bookmarks {
                writeln!(ui.status(), "bookmark: {name} [pushed]")?;
            }
            for name in &stats.deleted_bookmarks {
                writeln!(ui.status(), "bookmark: {name} [deleted on remote]")?;
            }
            if tx.repo().has_changes() {
                tx.finish(ui, "push Git bookmarks").await?;
            } else {
                writeln!(ui.status(), "Nothing changed.")?;
            }
            Ok(())
        }
    }
}
