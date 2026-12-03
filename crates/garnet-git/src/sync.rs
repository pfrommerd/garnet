//! Fetch from and push to a git remote.

use sha2::{Digest as _, Sha256};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::path::Path;

use garnet_store::gitfmt;
use jj_lib::backend::CommitId;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::RefTarget;
use jj_lib::op_store::RemoteRef;
use jj_lib::op_store::RemoteRefState;
use jj_lib::ref_name::RefName;
use jj_lib::ref_name::RefNameBuf;
use jj_lib::ref_name::RemoteName;
use jj_lib::repo::MutableRepo;
use jj_lib::repo::Repo as _;
use thiserror::Error;

use crate::scratch::GitBridge;

#[derive(Debug, Error)]
pub enum GitSyncError {
    #[error("Git error: {0}")]
    Git(#[from] gix::Error),
    #[error(transparent)]
    Format(#[from] garnet_store::gitfmt::FormatError),
    #[error("Bookmark '{0}' doesn't exist")]
    NoSuchBookmark(String),
    #[error("Bookmark '{0}' is conflicted; resolve it before pushing")]
    ConflictedBookmark(String),
    #[error("Bookmark '{0}' points at the root commit, which git cannot represent")]
    RootCommit(String),
    #[error(
        "Remote bookmark '{bookmark}' moved since the last fetch (expected {expected}, found \
         {actual}); fetch and try again"
    )]
    RemoteMoved {
        bookmark: String,
        expected: String,
        actual: String,
    },
    #[error("Remote rejected '{reference}': {reason}")]
    Rejected { reference: String, reason: String },
    #[error("I/O error")]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Other(#[from] Box<dyn std::error::Error + Send + Sync>),
}

pub(crate) fn other(err: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> GitSyncError {
    GitSyncError::Other(err.into())
}

/// What a fetch changed.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct FetchStats {
    pub commits: usize,
    pub trees: usize,
    pub blobs: usize,
    pub updated_bookmarks: Vec<String>,
    pub deleted_bookmarks: Vec<String>,
}

/// What a push changed.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PushStats {
    pub updated_bookmarks: Vec<String>,
    pub deleted_bookmarks: Vec<String>,
}

/// Which bookmarks to push.
#[derive(Debug, Clone)]
pub enum PushSelection {
    /// Bookmarks already tracked with the remote, including ones deleted
    /// locally.
    Tracked,
    /// These bookmarks. A named bookmark that no longer exists locally is
    /// deleted on the remote.
    Bookmarks(Vec<String>),
    /// Every local bookmark, plus deletion of tracked bookmarks that were
    /// deleted locally.
    All,
}

/// Normalize local endpoints so relative paths, absolute paths, and file URLs
/// for the same repository share tracking state. Network URLs retain their
/// original spelling, including scp-style SSH aliases.
fn endpoint(input: &str) -> Result<Cow<'_, str>, GitSyncError> {
    let path = if input.starts_with("file://") {
        url::Url::parse(input)
            .map_err(other)?
            .to_file_path()
            .map_err(|_| other("Invalid file URL"))?
    } else if Path::new(input).exists() {
        input.into()
    } else {
        return Ok(Cow::Borrowed(input));
    };
    Ok(Cow::Owned(
        path.canonicalize()?
            .into_os_string()
            .into_string()
            .map_err(|_| other("Non-UTF-8 Git path"))?,
    ))
}

/// A URL is not a safe Git ref component. This key scopes both scratch refs
/// and jj's last-seen bookmark positions without a name-to-URL registry.
fn tracking_key(endpoint: &str) -> String {
    format!("url-{:x}", Sha256::digest(endpoint.as_bytes()))
}

/// Fetches every branch of the git remote at `url` and records them as the
/// bookmarks for that endpoint. New commits are imported into the store.
///
/// Remote bookmarks are tracked, so local bookmarks follow them (as with
/// `jj git clone`). The changes are made in `repo`; the caller commits the
/// transaction.
pub async fn fetch(
    bridge: &GitBridge,
    repo: &mut MutableRepo,
    url: &str,
) -> Result<FetchStats, GitSyncError> {
    let root = bridge.path();
    let endpoint = endpoint(url)?;
    let url = endpoint.as_ref();
    let key = tracking_key(url);
    let (git, advertised) = if let Some(network) = crate::network::Network::for_url(url) {
        network.fetch(root, url, &key)?
    } else {
        let git = gix::open(url)?;
        let mut refs = BTreeMap::new();
        for r in git.references()?.local_branches()? {
            let mut branch = r?;
            let name = std::str::from_utf8(branch.name().shorten().as_ref())
                .map_err(other)?
                .to_owned();
            refs.insert(name, branch.peel_to_commit()?.id);
        }
        (git, refs)
    };
    let tips = advertised.values().copied().collect::<Vec<_>>();
    let (mapping, mut stats) = crate::translate::import(bridge, &git, &tips)?;
    let branches: BTreeMap<_, _> = advertised
        .into_iter()
        .map(|(name, id)| (name, mapping[&id]))
        .collect();
    let remote = RemoteName::new(&key);
    let mut new_heads = Vec::new();
    for oid in branches.values() {
        let id = CommitId::from_bytes(oid);
        new_heads.push(repo.store().get_commit_async(&id).await.map_err(other)?);
    }
    repo.add_heads(&new_heads).await.map_err(other)?;

    let known: Vec<(RefNameBuf, RemoteRef)> = repo
        .view()
        .remote_bookmarks(remote)
        .map(|(name, remote_ref)| (name.to_owned(), remote_ref.clone()))
        .collect();
    for (name, oid) in &branches {
        let name = RefName::new(name);
        let symbol = name.to_remote_symbol(remote);
        let old = repo.view().get_remote_bookmark(symbol).clone();
        let new_target = RefTarget::normal(CommitId::from_bytes(oid));
        if old.target == new_target && old.is_tracked() {
            continue;
        }
        repo.merge_local_bookmark(name, old.tracked_target(), &new_target)
            .await
            .map_err(other)?;
        repo.set_remote_bookmark(
            symbol,
            RemoteRef {
                target: new_target,
                state: RemoteRefState::Tracked,
            },
        );
        stats.updated_bookmarks.push(name.as_str().to_owned());
    }
    for (name, old) in &known {
        if branches.contains_key(name.as_str()) || old.target.is_absent() {
            continue;
        }
        let symbol = name.to_remote_symbol(remote);
        repo.merge_local_bookmark(name, old.tracked_target(), &RefTarget::absent())
            .await
            .map_err(other)?;
        repo.set_remote_bookmark(
            symbol,
            RemoteRef {
                target: RefTarget::absent(),
                state: old.state,
            },
        );
        stats.deleted_bookmarks.push(name.as_str().to_owned());
    }

    Ok(stats)
}

struct PushTarget {
    name: RefNameBuf,
    /// The commit to push, or `None` to delete the remote bookmark.
    new: Option<CommitId>,
    /// Where we believe the remote bookmark is.
    expected: Option<CommitId>,
}

fn resolve_push_targets(
    repo: &MutableRepo,
    remote: &RemoteName,
    selection: &PushSelection,
) -> Result<Vec<PushTarget>, GitSyncError> {
    let view = repo.view();
    let root = repo.store().root_commit_id();
    let names: Vec<RefNameBuf> = match selection {
        PushSelection::Bookmarks(names) => names.iter().map(RefNameBuf::from).collect(),
        PushSelection::Tracked | PushSelection::All => {
            let mut names: Vec<RefNameBuf> = if matches!(selection, PushSelection::All) {
                view.local_bookmarks()
                    .map(|(name, _)| name.to_owned())
                    .collect()
            } else {
                Vec::new()
            };
            for (name, remote_ref) in view.remote_bookmarks(remote) {
                if remote_ref.is_tracked() && remote_ref.target.is_present() {
                    names.push(name.to_owned());
                }
            }
            names.sort();
            names.dedup();
            names
        }
    };
    let mut targets = Vec::new();
    for name in names {
        let name_ref: &RefName = &name;
        let local = view.get_local_bookmark(name_ref);
        let remote_ref = view.get_remote_bookmark(name_ref.to_remote_symbol(remote));
        if local.is_absent() && remote_ref.target.is_absent() {
            return Err(GitSyncError::NoSuchBookmark(name.as_str().to_owned()));
        }
        let new = match local.as_normal() {
            Some(id) if id == root => {
                return Err(GitSyncError::RootCommit(name.as_str().to_owned()));
            }
            Some(id) => Some(id.clone()),
            None if local.is_absent() => None,
            None => return Err(GitSyncError::ConflictedBookmark(name.as_str().to_owned())),
        };
        let expected = remote_ref.target.as_normal().cloned();
        if new == expected {
            continue;
        }
        targets.push(PushTarget {
            name,
            new,
            expected,
        });
    }
    Ok(targets)
}

/// Pushes bookmarks to the git remote at `url`.
///
/// A bookmark is only moved if the remote still has it where the last fetch
/// or push left it, the same rule as `jj git push`. The new remote bookmark
/// positions are recorded in `repo`; the caller commits the transaction.
pub fn push(
    bridge: &GitBridge,
    repo: &mut MutableRepo,
    url: &str,
    selection: &PushSelection,
) -> Result<PushStats, GitSyncError> {
    let endpoint = endpoint(url)?;
    let url = endpoint.as_ref();
    let key = tracking_key(url);
    let remote = RemoteName::new(&key);
    let targets = resolve_push_targets(repo, remote, selection)?;
    let mut stats = PushStats::default();
    if targets.is_empty() {
        return Ok(stats);
    }
    let network = crate::network::Network::for_url(url);
    let mut dest = match network {
        Some(n) => crate::scratch::scratch(bridge.path(), n.format(bridge.path(), url)?)?,
        None => gix::open(url)?,
    };
    if network.is_none() && !dest.is_bare() {
        return Err(other("local push destination must be bare"));
    }
    dest.committer_or_set_generic_fallback()?;
    let sink = crate::translate::GitTarget(&dest);
    let mut export = garnet_store::git_projection::Projector::new(
        bridge.store.backend(),
        bridge.aliases.as_ref(),
        dest.object_hash(),
        Some(&sink),
    );
    let mut refspecs = Vec::new();
    let mut expected = HashMap::new();
    let mut edits = Vec::new();
    use gix::refs::transaction::{PreviousValue, RefEdit};
    for target in &targets {
        let dst = format!("refs/heads/{}", target.name.as_str());
        let mut convert = |id: &CommitId| export.commit(gitfmt::oid_from_slice(id.as_bytes())?);
        let old = target.expected.as_ref().map(&mut convert).transpose()?;
        let new = target.new.as_ref().map(convert).transpose()?;
        if network.is_some() {
            refspecs.push(format!(
                "{}:{dst}",
                new.map(|id| id.to_string()).unwrap_or_default()
            ));
            expected.insert(dst, old);
        } else {
            let actual = dest
                .try_find_reference(dst.as_str())?
                .and_then(|r| r.try_id().map(|id| id.detach()));
            if actual != old {
                let display = |id: Option<gix::ObjectId>| {
                    id.map(|i| i.to_string()).unwrap_or_else(|| "absent".into())
                };
                return Err(GitSyncError::RemoteMoved {
                    bookmark: target.name.as_str().into(),
                    expected: display(old),
                    actual: display(actual),
                });
            }
            let prev = old.map_or(PreviousValue::MustNotExist, |id| {
                PreviousValue::MustExistAndMatch(id.into())
            });
            let name = dst.as_str().try_into().map_err(other)?;
            edits.push(match new {
                Some(id) => RefEdit::update(name, id, prev, "push"),
                None => RefEdit::delete(name, prev),
            });
        }
    }
    if let Some(network) = network {
        network.push(&dest, url, &refspecs, &expected)?;
    } else {
        dest.edit_references(edits)?;
    }

    for target in &targets {
        let symbol = target.name.to_remote_symbol(remote);
        let remote_ref = RemoteRef {
            target: match &target.new {
                Some(id) => RefTarget::normal(id.clone()),
                None => RefTarget::absent(),
            },
            state: RemoteRefState::Tracked,
        };
        repo.set_remote_bookmark(symbol, remote_ref);
        let name = target.name.as_str().to_owned();
        match target.new {
            Some(_) => stats.updated_bookmarks.push(name),
            None => stats.deleted_bookmarks.push(name),
        }
    }
    Ok(stats)
}
