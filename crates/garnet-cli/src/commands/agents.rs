use std::io::Write as _;

use jj_lib::repo::Repo as _;

use crate::{
    cli_util::{CommandHelper, RevisionArg},
    command_error::{CommandError, user_error},
    ui::Ui,
};

/// Browse revision-scoped agent profiles
#[derive(clap::Args, Clone, Debug)]
pub(crate) struct AgentsArgs {
    /// Workspace checkout, bookmark, or revision to use
    #[arg(short = 'r', long, global = true)]
    revision: Option<RevisionArg>,
    #[command(subcommand)]
    command: Option<AgentsCommand>,
}

#[derive(clap::Subcommand, Clone, Debug)]
enum AgentsCommand {
    /// List the agents in this revision (the default)
    List,
    /// Show an agent by exact username
    Show { username: String },
}

pub(crate) async fn run(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &AgentsArgs,
) -> Result<(), CommandError> {
    let session = command.workspace_loader()?;
    let ws = session
        .selected()
        .ok_or_else(|| user_error("Select a workspace to browse agents"))?;
    let wc = command.workspace_helper_no_snapshot(ui).await?;
    let commit = match &args.revision {
        Some(rev) if AsRef::<str>::as_ref(rev) != "@" => wc.resolve_single_rev(ui, rev).await?,
        _ => {
            let repo = wc.repo();
            let id = ws
                .default_commit(repo.view().store_view())
                .map_err(user_error)?;
            repo.store().get_commit_async(id).await?
        }
    };
    let agents = match &args.command {
        None | Some(AgentsCommand::List) => {
            garnet_agents::list(&commit).await.map_err(user_error)?
        }
        Some(AgentsCommand::Show { username }) => vec![
            garnet_agents::resolve(&commit, username)
                .await
                .map_err(user_error)?
                .ok_or_else(|| user_error("No agent with that username in this revision"))?,
        ],
    };
    for agent in agents {
        let mut out = ui.stdout();
        write!(out, "{}  {} <{}>", agent.username, agent.name, agent.email)?;
        if let Some(kind) = agent.kind {
            write!(out, "  {}", kind.as_str())?;
        }
        writeln!(out)?;
    }
    Ok(())
}
