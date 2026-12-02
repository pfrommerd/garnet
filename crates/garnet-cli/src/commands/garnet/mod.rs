//! Commands specific to repositories stored in an object store.

mod git;

use crate::cli_util::CommandHelper;
use crate::command_error::CommandError;
use crate::ui::Ui;

/// Commands for repositories stored in an object store
#[derive(clap::Subcommand, Clone, Debug)]
pub enum GarnetCommand {
    /// Sync with a SHA-256 git remote, for archival and restoration
    #[command(subcommand)]
    Git(git::GitCommand),
}

pub async fn cmd_garnet(
    ui: &mut Ui,
    command: &CommandHelper,
    subcommand: &GarnetCommand,
) -> Result<(), CommandError> {
    match subcommand {
        GarnetCommand::Git(args) => git::cmd_git(ui, command, args).await,
    }
}
