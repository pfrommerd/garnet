use std::io::Write as _;
use std::path::Path;
use std::sync::Arc;

use crate::cli_util::CommandHelper;
use crate::command_error::CommandError;
use crate::command_error::user_error;
use crate::ui::Ui;
use garnet_api::client::DaemonBackend;
use garnet_git::GitBridge;
use garnet_git::remotes;
use garnet_git::sync;
use garnet_git::sync::PushSelection;
use garnet_store::Remote;
use garnet_store::S3Backend;
use garnet_store::odb::Odb;
use garnet_store::repository::ObjectStoreRepository;
use jj_lib::ref_name::RemoteName;
use jj_lib::repo::ReadonlyRepo;
use jj_lib::repo::Repo as _;

#[derive(clap::Subcommand, Clone, Debug)]
pub enum GitCommand {
    /// Manage the git remotes recorded in the store
    #[command(subcommand)]
    Remote(RemoteCommand),
    Fetch(FetchArgs),
    Push(PushArgs),
}

#[derive(clap::Subcommand, Clone, Debug)]
pub enum RemoteCommand {
    /// Add a git remote, or change its URL
    Add {
        /// Remote name, e.g. `origin`
        name: String,
        /// URL or path of a SHA-256 git repository
        url: String,
    },
    /// Remove a git remote and forget its bookmarks
    Remove {
        /// Remote name
        name: String,
    },
    /// List git remotes
    List,
}

/// Fetch from a git remote and import new commits into the store
///
/// Every branch of the remote becomes a tracked bookmark, so local bookmarks
/// follow the remote.
#[derive(clap::Args, Clone, Debug)]
pub struct FetchArgs {
    /// The remote to fetch from (defaults to the only remote, or `origin`)
    #[arg(long)]
    remote: Option<String>,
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
    /// The remote to push to (defaults to the only remote, or `origin`)
    #[arg(long)]
    remote: Option<String>,
    /// Push this bookmark (can be repeated); deletes it on the remote if it
    /// was deleted locally
    #[arg(long, short)]
    bookmark: Vec<String>,
    /// Push all bookmarks, including new ones
    #[arg(long, conflicts_with = "bookmark")]
    all: bool,
}

/// Git sync reads and writes the object store directly rather than through
/// the mount daemon, which only tells us where the store is.
fn store_of(repo: &ReadonlyRepo) -> Result<(Arc<Odb>, Arc<Remote>), CommandError> {
    let store = repo.store();
    if let Some(backend) = store.backend_impl::<S3Backend>() {
        return Ok((backend.odb().clone(), backend.odb().remote().clone()));
    }
    let backend = store
        .backend_impl::<DaemonBackend>()
        .ok_or_else(|| user_error("This repository is not stored in a Garnet object store"))?;
    let remote = Remote::open(&backend.connection().info().store_url).map_err(user_error)?;
    Ok((Arc::new(Odb::new(remote.clone())), remote))
}

fn open_bridge(repo_path: &Path, odb: Arc<Odb>) -> Result<GitBridge, CommandError> {
    let path = repo_path.join("garnet_git");
    std::fs::create_dir_all(&path).map_err(user_error)?;
    GitBridge::open(&path, odb).map_err(user_error)
}

/// Picks the remote to use and returns its name and URL.
async fn resolve_remote(
    store: &Remote,
    requested: Option<&str>,
) -> Result<(String, String), CommandError> {
    let all = remotes::list(store).await.map_err(user_error)?;
    let name = match requested {
        Some(name) => name.to_owned(),
        None if all.len() == 1 => all[0].0.clone(),
        None => "origin".to_owned(),
    };
    match all.into_iter().find(|(n, _)| *n == name) {
        Some(found) => Ok(found),
        None => Err(user_error(format!(
            "No git remote named '{name}'; add one with `garnet git remote add`"
        ))),
    }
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
    match args {
        GitCommand::Remote(args) => cmd_remote(ui, command, args).await,
        GitCommand::Fetch(args) => cmd_fetch(ui, command, args).await,
        GitCommand::Push(args) => cmd_push(ui, command, args).await,
    }
}

async fn cmd_remote(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &RemoteCommand,
) -> Result<(), CommandError> {
    let mut workspace_command = command.workspace_helper(ui).await?;
    let (_, store) = store_of(workspace_command.repo())?;
    match args {
        RemoteCommand::Add { name, url } => {
            if !remotes::is_valid_name(name) {
                return Err(user_error(format!("Invalid remote name '{name}'")));
            }
            remotes::set(&store, name, url).await.map_err(user_error)?;
        }
        RemoteCommand::Remove { name } => {
            if remotes::get(&store, name)
                .await
                .map_err(user_error)?
                .is_none()
            {
                return Err(user_error(format!("No git remote named '{name}'")));
            }
            remotes::remove(&store, name).await.map_err(user_error)?;
            let mut tx = workspace_command.start_transaction();
            tx.repo_mut().remove_remote(RemoteName::new(name));
            if tx.repo().has_changes() {
                tx.finish(ui, format!("remove git remote {name}")).await?;
            }
        }
        RemoteCommand::List => {
            for (name, url) in remotes::list(&store).await.map_err(user_error)? {
                writeln!(ui.stdout(), "{name} {url}")?;
            }
        }
    }
    Ok(())
}

async fn cmd_fetch(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &FetchArgs,
) -> Result<(), CommandError> {
    let mut workspace_command = command.workspace_helper(ui).await?;
    let (odb, store) = store_of(workspace_command.repo())?;
    let (name, url) = resolve_remote(&store, args.remote.as_deref()).await?;
    let remote = RemoteName::new(&name);
    let bridge = open_bridge(workspace_command.repo_path(), odb)?;

    if args.trunk {
        // The trunk log has no working copy, so it gets its own local repo
        // directory (for the commit index) next to the workspace's.
        let trunk_dir = workspace_command.repo_path().join("garnet_trunk");
        let repo_error =
            |err: garnet_repo::Error| user_error(garnet_api::wire::error_chain(err.as_ref()));
        let repository =
            Arc::new(ObjectStoreRepository::from_url(store.url(), &trunk_dir).map_err(repo_error)?);
        let trunk = repository.trunk();
        let loader = garnet_repo::repo_loader(command.settings(), repository, trunk, None)
            .map_err(repo_error)?;
        let repo = loader.load_at_head(None).await.map_err(user_error)?;
        let mut tx = repo.start_transaction();
        let stats = sync::fetch(&bridge, tx.repo_mut(), remote, &url)
            .await
            .map_err(user_error)?;
        if tx.repo().has_changes() {
            tx.commit(format!("fetch from git remote {name} into trunk"))
                .await
                .map_err(user_error)?;
        }
        return describe_fetch(ui, &stats);
    }

    let mut tx = workspace_command.start_transaction();
    let stats = sync::fetch(&bridge, tx.repo_mut(), remote, &url)
        .await
        .map_err(user_error)?;
    describe_fetch(ui, &stats)?;
    if tx.repo().has_changes() {
        tx.finish(ui, format!("fetch from git remote {name}"))
            .await?;
    } else {
        writeln!(ui.status(), "Nothing changed.")?;
    }
    Ok(())
}

async fn cmd_push(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &PushArgs,
) -> Result<(), CommandError> {
    let mut workspace_command = command.workspace_helper(ui).await?;
    let (odb, store) = store_of(workspace_command.repo())?;
    let (name, url) = resolve_remote(&store, args.remote.as_deref()).await?;
    let remote = RemoteName::new(&name);
    let bridge = open_bridge(workspace_command.repo_path(), odb)?;
    let selection = if args.all {
        PushSelection::All
    } else if !args.bookmark.is_empty() {
        PushSelection::Bookmarks(args.bookmark.clone())
    } else {
        PushSelection::Tracked
    };

    let mut tx = workspace_command.start_transaction();
    let stats = sync::push(&bridge, tx.repo_mut(), remote, &url, &selection).map_err(user_error)?;
    for bookmark in &stats.updated_bookmarks {
        writeln!(ui.status(), "bookmark: {bookmark} [pushed]")?;
    }
    for bookmark in &stats.deleted_bookmarks {
        writeln!(ui.status(), "bookmark: {bookmark} [deleted on remote]")?;
    }
    if tx.repo().has_changes() {
        tx.finish(ui, format!("push to git remote {name}")).await?;
    } else {
        writeln!(ui.status(), "Nothing changed.")?;
    }
    Ok(())
}
