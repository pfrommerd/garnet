//! Exchange bookmark positions between views in the shared operation store.
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write as _;

use garnet_repo::WorkspaceId;
use jj_lib::config::ConfigGetResultExt as _;
use jj_lib::op_store::{RefTarget, RemoteRef, RemoteRefState};
use jj_lib::operation::Operation;
use jj_lib::ref_name::{RefName, RemoteName, WorkspaceName};
use jj_lib::repo::{MutableRepo, Repo as _, RepoLoader};
use serde::Deserialize;

use crate::cli_util::CommandHelper;
use crate::command_error::{CommandError, user_error};
use crate::ui::Ui;

/// Refresh workspace remote bookmarks without moving local bookmarks
#[derive(clap::Args, Clone, Debug)]
pub struct FetchArgs {
    /// Fetch only from this configured workspace remote
    #[arg(long)]
    remote: Option<String>,
    /// Fetch only this mapped bookmark (repeatable)
    #[arg(short, long, visible_alias = "branch")]
    bookmark: Vec<String>,
}

/// Push local bookmarks to a workspace remote
#[derive(clap::Args, Clone, Debug)]
pub struct PushArgs {
    /// Destination alias (optional if exactly one remote is configured)
    #[arg(long)]
    remote: Option<String>,
    /// Push this mapped bookmark (repeatable); defaults to tracked bookmarks
    #[arg(short, long)]
    bookmark: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
struct Mapping {
    workspace_id: WorkspaceId,
    // Local remote-ref name -> source bookmark name, or "@" for the working copy.
    bookmarks: BTreeMap<String, String>,
}

type Remotes = BTreeMap<String, Mapping>;

fn mappings(command: &CommandHelper, remote: Option<&str>) -> Result<Remotes, CommandError> {
    let session = command.workspace_loader()?;
    let current = session
        .selected()
        .filter(|_| !session.detached())
        .ok_or_else(|| user_error("Select a writable workspace first"))?;
    let mut mappings: Remotes = command
        .settings()
        .get(["workspace-remotes", &current.to_string()])
        .optional()?
        .unwrap_or_default();
    if let Some(alias) = remote {
        if !mappings.contains_key(alias) {
            return Err(user_error(format!("Unknown workspace remote '{alias}'")));
        }
        mappings.retain(|key, _| key == alias);
    }
    for (alias, mapping) in &mappings {
        if mapping.workspace_id == current
            || alias.is_empty()
            || mapping
                .bookmarks
                .iter()
                .any(|(name, source)| name.is_empty() || source.is_empty())
        {
            return Err(user_error(format!(
                "Invalid workspace remote '{alias}': expected another workspace and nonempty names"
            )));
        }
    }
    Ok(mappings)
}

// A fetch is read-only on the other workspace. Don't auto-merge divergent
// operation heads as a side effect of looking up a ref.
async fn head_operation(loader: &RepoLoader) -> Result<Operation, CommandError> {
    let heads = loader
        .op_heads_store()
        .get_op_heads()
        .await
        .map_err(user_error)?;
    let [head] = heads.as_slice() else {
        return Err(user_error(
            "Resolve divergent workspace heads before syncing bookmarks",
        ));
    };
    Ok(loader.load_operation(head).await?)
}

async fn expose(repo: &mut MutableRepo, target: &RefTarget) -> Result<(), CommandError> {
    let mut commits = Vec::new();
    for id in target.adds().flatten() {
        commits.push(repo.store().get_commit_async(id).await?);
    }
    repo.add_heads(&commits).await?;
    Ok(())
}

fn check_names(remotes: &Remotes, names: &[String]) -> Result<(), CommandError> {
    for name in names {
        if !remotes.values().any(|r| r.bookmarks.contains_key(name)) {
            return Err(user_error(format!(
                "No mapping for bookmark '{name}' on selected remote(s)"
            )));
        }
    }
    Ok(())
}

pub async fn fetch(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &FetchArgs,
) -> Result<(), CommandError> {
    let remotes = mappings(command, args.remote.as_deref())?;
    check_names(&remotes, &args.bookmark)?;
    let repository = command.workspace_loader()?.repository();
    let mut workspace = command.workspace_helper(ui).await?;
    let mut tx = workspace.start_transaction();
    let mut snapshots = BTreeMap::new();
    for (alias, mapping) in remotes {
        let remote = RemoteName::new(&alias);
        for (name, source) in mapping.bookmarks {
            if !args.bookmark.is_empty() && !args.bookmark.contains(&name) {
                continue;
            }
            let snapshot = match snapshots.entry(mapping.workspace_id) {
                std::collections::btree_map::Entry::Occupied(e) => e.into_mut(),
                std::collections::btree_map::Entry::Vacant(e) => {
                    let loader = repository
                        .loader(command.settings(), mapping.workspace_id.into())
                        .map_err(user_error)?;
                    e.insert(head_operation(&loader).await?.view().await?)
                }
            };
            let target = if source == "@" {
                RefTarget::normal(
                    snapshot
                        .get_wc_commit_id(WorkspaceName::DEFAULT)
                        .ok_or_else(|| {
                            user_error(format!(
                                "Workspace {} has no working-copy commit",
                                mapping.workspace_id
                            ))
                        })?
                        .clone(),
                )
            } else {
                snapshot.get_local_bookmark(RefName::new(&source)).clone()
            };
            let symbol = RefName::new(&name).to_remote_symbol(remote);
            let old = tx.repo().view().get_remote_bookmark(symbol).clone();
            if old.target != target {
                expose(tx.repo_mut(), &target).await?;
                tx.repo_mut().set_remote_bookmark(
                    symbol,
                    RemoteRef {
                        target,
                        state: old.state,
                    },
                );
            }
        }
    }
    if tx.repo().has_changes() {
        tx.finish(ui, "fetch workspace bookmarks").await?;
    } else {
        writeln!(ui.status(), "Nothing changed.")?;
    }
    Ok(())
}

pub async fn push(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &PushArgs,
) -> Result<(), CommandError> {
    if command.global_args().at_operation.is_some() || command.global_args().no_integrate_operation
    {
        return Err(user_error("Push requires the current workspace operation"));
    }
    let mut remotes = mappings(command, args.remote.as_deref())?;
    check_names(&remotes, &args.bookmark)?;
    if remotes.len() != 1 {
        return Err(user_error("Specify one configured workspace with --remote"));
    }
    let (alias, mapping) = remotes.pop_first().unwrap();
    let repository = command.workspace_loader()?.repository();
    let loader = repository
        .loader(command.settings(), mapping.workspace_id.into())
        .map_err(user_error)?;
    let mut workspace = command.workspace_helper(ui).await?;
    let mut local = workspace.start_transaction();
    let _guard = loader.op_heads_store().lock().await.map_err(user_error)?;
    let base = head_operation(&loader).await?;
    let dest = loader.load_at(&base).await?;
    let mut tx = dest.start_transaction();
    let remote = RemoteName::new(&alias);
    let mut destinations = BTreeSet::new();
    for (name, source) in &mapping.bookmarks {
        let symbol = RefName::new(name).to_remote_symbol(remote);
        let known = local.repo().view().get_remote_bookmark(symbol).clone();
        if args.bookmark.is_empty() {
            if !known.is_tracked() || source == "@" {
                continue;
            }
        } else if !args.bookmark.contains(name) {
            continue;
        }
        if source == "@" {
            return Err(user_error(format!(
                "{symbol} tracks a working copy and is fetch-only"
            )));
        }
        if !destinations.insert(source) {
            return Err(user_error(format!("Multiple bookmarks map to '{source}'")));
        }
        let target = local
            .repo()
            .view()
            .get_local_bookmark(RefName::new(name))
            .clone();
        if !target.is_resolved() {
            return Err(user_error(format!(
                "Resolve conflicted bookmark '{name}' before pushing"
            )));
        }
        let destination = RefName::new(source);
        let actual = dest.view().get_local_bookmark(destination);
        if *actual != known.target {
            return Err(user_error(format!(
                "{symbol} moved since last fetch; fetch before pushing"
            )));
        }
        if target.is_absent() && !known.is_tracked() {
            return Err(user_error(format!("No local bookmark '{name}' to push")));
        }
        if *actual != target {
            expose(tx.repo_mut(), &target).await?;
            tx.repo_mut()
                .set_local_bookmark_target(destination, target.clone());
        }
        local.repo_mut().set_remote_bookmark(
            symbol,
            RemoteRef {
                target,
                state: RemoteRefState::Tracked,
            },
        );
    }
    if tx.repo().has_changes() {
        let published = tx
            .write(format!("push bookmarks to {alias}"))
            .await?
            .leave_unpublished();
        if head_operation(&loader).await?.id() != base.id() {
            return Err(user_error(format!(
                "Workspace remote '{alias}' changed during push; fetch and retry"
            )));
        }
        loader
            .op_heads_store()
            .update_op_heads(published.operation().parent_ids(), published.op_id())
            .await
            .map_err(user_error)?;
    }
    drop(_guard);
    if local.repo().has_changes() {
        local.finish(ui, "push workspace bookmarks").await?;
    } else {
        writeln!(ui.status(), "Nothing changed.")?;
    }
    Ok(())
}
