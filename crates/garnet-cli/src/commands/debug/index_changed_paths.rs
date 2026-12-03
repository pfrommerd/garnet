// Copyright 2025 The Jujutsu Authors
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


use crate::cli_util::CommandHelper;
use crate::command_error::CommandError;
use crate::command_error::user_error;
use crate::ui::Ui;

/// Build changed-path index
#[derive(clap::Args, Clone, Debug)]
pub struct DebugIndexChangedPathsArgs {
    /// Limit number of revisions to index
    #[arg(long, short = 'n', default_value_t = u32::MAX)]
    limit: u32,
}

pub async fn cmd_debug_index_changed_paths(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &DebugIndexChangedPathsArgs,
) -> Result<(), CommandError> {
    let workspace_command = command.workspace_helper(ui).await?;
    let repo = workspace_command.repo();
    let stats = command
        .workspace_loader()?
        .repository()
        .index_admin(
            repo.op_id().clone(),
            garnet_repo::index::IndexAction::ChangedPaths(args.limit),
        )
        .await
        .map_err(user_error)?;
    writeln!(
        ui.status(),
        "Finished indexing {:?} commits.",
        stats.changed_path_commits_range.unwrap_or(0..0)
    )?;
    Ok(())
}
