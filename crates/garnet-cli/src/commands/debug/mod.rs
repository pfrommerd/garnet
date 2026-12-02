// Copyright 2023 The Jujutsu Authors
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

mod copy_detection;
mod fileset;
mod index;
mod index_changed_paths;
mod object;
mod reindex;
mod revset;
mod snapshot;
mod template;
mod tree;
mod working_copy;

use self::copy_detection::CopyDetectionArgs;
use self::copy_detection::cmd_debug_copy_detection;
use self::fileset::DebugFilesetArgs;
use self::fileset::cmd_debug_fileset;
use self::index::DebugIndexArgs;
use self::index::cmd_debug_index;
use self::index_changed_paths::DebugIndexChangedPathsArgs;
use self::index_changed_paths::cmd_debug_index_changed_paths;
use self::object::DebugObjectArgs;
use self::object::cmd_debug_object;
use self::reindex::DebugReindexArgs;
use self::reindex::cmd_debug_reindex;
use self::revset::DebugRevsetArgs;
use self::revset::cmd_debug_revset;
use self::snapshot::DebugSnapshotArgs;
use self::snapshot::cmd_debug_snapshot;
use self::template::DebugTemplateArgs;
use self::template::cmd_debug_template;
use self::tree::DebugTreeArgs;
use self::tree::cmd_debug_tree;
use self::working_copy::DebugWorkingCopyArgs;
use self::working_copy::cmd_debug_working_copy;
use crate::cli_util::CommandHelper;
use crate::command_error::CommandError;
use crate::ui::Ui;
use clap::Subcommand;

/// Low-level commands not intended for users
#[derive(Subcommand, Clone, Debug)]
#[command(hide = true)]
pub enum DebugCommand {
    CopyDetection(CopyDetectionArgs),
    Fileset(DebugFilesetArgs),
    Index(DebugIndexArgs),
    IndexChangedPaths(DebugIndexChangedPathsArgs),
    #[command(subcommand)]
    Object(DebugObjectArgs),
    Reindex(DebugReindexArgs),
    Revset(DebugRevsetArgs),
    Snapshot(DebugSnapshotArgs),
    Template(DebugTemplateArgs),
    Tree(DebugTreeArgs),
    WorkingCopy(DebugWorkingCopyArgs),
}

pub async fn cmd_debug(
    ui: &mut Ui,
    command: &CommandHelper,
    subcommand: &DebugCommand,
) -> Result<(), CommandError> {
    match subcommand {
        DebugCommand::CopyDetection(args) => cmd_debug_copy_detection(ui, command, args).await,
        DebugCommand::Fileset(args) => cmd_debug_fileset(ui, command, args).await,
        DebugCommand::Index(args) => cmd_debug_index(ui, command, args).await,
        DebugCommand::IndexChangedPaths(args) => {
            cmd_debug_index_changed_paths(ui, command, args).await
        }
        DebugCommand::Object(args) => cmd_debug_object(ui, command, args).await,
        DebugCommand::Reindex(args) => cmd_debug_reindex(ui, command, args).await,
        DebugCommand::Revset(args) => cmd_debug_revset(ui, command, args).await,
        DebugCommand::Snapshot(args) => cmd_debug_snapshot(ui, command, args).await,
        DebugCommand::Template(args) => cmd_debug_template(ui, command, args).await,
        DebugCommand::Tree(args) => cmd_debug_tree(ui, command, args).await,
        DebugCommand::WorkingCopy(args) => cmd_debug_working_copy(ui, command, args).await,
    }
}
