// Copyright 2020 The Jujutsu Authors
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
// https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

mod attachment;
mod root;

use clap::Subcommand;
use tracing::instrument;

use self::root::WorkspaceRootArgs;
use self::root::cmd_workspace_root;
use crate::cli_util::CommandHelper;
use crate::command_error::CommandError;
use crate::ui::Ui;

/// Commands for the current workspace
///
/// A workspace is a mount of one working-copy commit. Workspaces are created
/// and attached to by mounting them; each has its own operation log in the
/// store.
#[derive(Subcommand, Clone, Debug)]
pub(crate) enum WorkspaceCommand {
    Root(WorkspaceRootArgs),
    /// List workspace IDs in the mounted repository and prepared local forks
    List,
    Switch(attachment::SwitchArgs),
    ForkLocal(attachment::ForkArgs),
}

#[instrument(skip_all)]
pub(crate) async fn cmd_workspace(
    ui: &mut Ui,
    command: &CommandHelper,
    subcommand: &WorkspaceCommand,
) -> Result<(), CommandError> {
    match subcommand {
        WorkspaceCommand::Root(args) => cmd_workspace_root(ui, command, args).await,
        WorkspaceCommand::List => attachment::list(ui, command).await,
        WorkspaceCommand::Switch(args) => attachment::switch(ui, command, args).await,
        WorkspaceCommand::ForkLocal(args) => attachment::fork(ui, command, args).await,
    }
}
