//! `garnet acl`: the permissions `.owner` files describe.

use std::io::Write as _;

use clap_complete::ArgValueCompleter;
use futures::AsyncReadExt as _;
use garnet_acl::OWNER_FILE;
use garnet_acl::OwnerFile;
use garnet_acl::PermissionSet;
use garnet_acl::Policy;
use jj_lib::backend::MergedTreeValueExt as _;
use jj_lib::backend::TreeValue;
use jj_lib::merged_tree::MergedTree;
use jj_lib::repo::Repo as _;
use jj_lib::repo_path::RepoPath;
use jj_lib::repo_path::RepoPathComponent;
use jj_lib::store::Store;
use tracing::instrument;

use crate::cli_util::CommandHelper;
use crate::cli_util::RevisionArg;
use crate::command_error::CommandError;
use crate::command_error::user_error;
use crate::command_error::user_error_with_message;
use crate::complete;
use crate::ui::Ui;

/// Inspect the permissions set by `.owner` files
///
/// A directory may hold a `.owner` file that grants or restricts what
/// signing keys may do there, relative to its parent directory. These
/// commands only report what the files say: a store may or may not enforce
/// it.
#[derive(clap::Subcommand, Clone, Debug)]
pub enum AclCommand {
    Show(AclShowArgs),
}

/// Show what each signing key may do in a directory
///
/// Prints the permissions (read, write, create, own) that result from the
/// `.owner` files of the directory and of all its parents: first those of
/// any key that is not named in a file, then those of each key that
/// differs.
#[derive(clap::Args, Clone, Debug)]
pub struct AclShowArgs {
    /// The revision whose `.owner` files to use
    #[arg(long, short, default_value = "@", value_name = "REVSET")]
    #[arg(add = ArgValueCompleter::new(complete::revset_expression_all))]
    revision: RevisionArg,

    /// The directory to show; for a file, the directory that holds it
    #[arg(default_value = ".", value_hint = clap::ValueHint::AnyPath)]
    path: String,
}

pub async fn cmd_acl(
    ui: &mut Ui,
    command: &CommandHelper,
    subcommand: &AclCommand,
) -> Result<(), CommandError> {
    match subcommand {
        AclCommand::Show(args) => cmd_acl_show(ui, command, args).await,
    }
}

#[instrument(skip_all)]
async fn cmd_acl_show(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &AclShowArgs,
) -> Result<(), CommandError> {
    let workspace_command = command.workspace_helper(ui).await?;
    let commit = workspace_command
        .resolve_single_rev(ui, &args.revision)
        .await?;
    let tree = commit.tree();
    let path = workspace_command.parse_file_path(&args.path)?;
    // A path that is not in the revision is taken to be a directory, since
    // a new directory has the access of its parent.
    let value = tree.path_value(&path).await?;
    let directory = match path.parent() {
        Some(parent) if !value.is_absent() && !value.is_tree() => parent,
        _ => &path,
    };

    let store = workspace_command.repo().store();
    let mut policy = Policy::new();
    for ancestor in directory.ancestors() {
        if let Some(file) = read_owner_file(store, &tree, ancestor).await? {
            policy.insert(ancestor.as_internal_file_string(), file);
        }
    }
    let access = policy.access(directory.as_internal_file_string());

    let mut out = ui.stdout_formatter();
    writeln!(out, "everyone: {}", describe(access.everyone()))?;
    for (key, permissions) in access.keys() {
        writeln!(out, "{key}: {}", describe(permissions))?;
    }
    Ok(())
}

/// Reads the `.owner` file of `directory` in `tree`, if it has one.
async fn read_owner_file(
    store: &Store,
    tree: &MergedTree,
    directory: &RepoPath,
) -> Result<Option<OwnerFile>, CommandError> {
    let name = RepoPathComponent::new(OWNER_FILE).expect("a valid file name");
    let path = directory.join(name);
    let value = tree.path_value(&path).await?;
    if value.is_absent() {
        return Ok(None);
    }
    let shown = path.as_internal_file_string();
    let Some(Some(TreeValue::File { id, .. })) = value.as_resolved() else {
        return Err(user_error(format!(
            "'{shown}' is conflicted or is not a regular file"
        )));
    };
    let mut text = String::new();
    store
        .read_file(&path, id)
        .await?
        .read_to_string(&mut text)
        .await
        .map_err(|err| user_error_with_message(format!("Could not read '{shown}'"), err))?;
    let file = OwnerFile::parse(&text)
        .map_err(|err| user_error_with_message(format!("Invalid '{shown}'"), err))?;
    Ok(Some(file))
}

fn describe(permissions: PermissionSet) -> String {
    if permissions.is_empty() {
        return "none".to_owned();
    }
    let names: Vec<_> = permissions.iter().map(|p| p.name()).collect();
    names.join(" ")
}
