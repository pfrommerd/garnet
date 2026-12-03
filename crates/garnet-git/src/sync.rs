//! Fetch from and push to a git remote.

use sha2::{Digest as _, Sha256};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use garnet_store::gitfmt;
use garnet_store::gitfmt::Oid;
use garnet_store::odb::Kind;
use garnet_store::odb::Odb;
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
    Git(#[from] git2::Error),
    #[error(transparent)]
    Store(#[from] garnet_store::odb::OdbError),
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
    Other(Box<dyn std::error::Error + Send + Sync>),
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

/// Callbacks shared by fetch and push. Credentials are only available when
/// a network transport is compiled in.
pub(crate) fn base_callbacks<'a>() -> git2::RemoteCallbacks<'a> {
    #[allow(unused_mut)]
    let mut callbacks = git2::RemoteCallbacks::new();
    #[cfg(any(feature = "https", feature = "ssh"))]
    {
        let mut attempts = 0;
        callbacks.credentials(move |url, username, allowed| {
            attempts += 1;
            if attempts > 4 {
                return Err(git2::Error::from_str("authentication failed"));
            }
            if allowed.contains(git2::CredentialType::SSH_KEY) {
                return git2::Cred::ssh_key_from_agent(username.unwrap_or("git"));
            }
            if allowed.contains(git2::CredentialType::USER_PASS_PLAINTEXT)
                && let Ok(config) = git2::Config::open_default()
            {
                return git2::Cred::credential_helper(&config, url, username);
            }
            git2::Cred::default()
        });
    }
    callbacks
}

/// Normalize local endpoints so relative paths, absolute paths, and file URLs
/// for the same repository share tracking state. Network URLs pass to libgit2
/// as given (including its scp-style SSH syntax).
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

/// Uploads imported objects with bounded concurrency.
pub(crate) struct Uploader {
    store: Arc<Odb>,
    pending: Vec<(Kind, Oid, u64, Vec<u8>)>,
    pending_bytes: usize,
}

impl Uploader {
    const MAX_OBJECTS: usize = 1024;
    const MAX_BYTES: usize = 64 << 20;

    pub(crate) fn new(store: Arc<Odb>) -> Self {
        Self {
            store,
            pending: Vec::new(),
            pending_bytes: 0,
        }
    }

    pub(crate) fn add(
        &mut self,
        kind: Kind,
        id: Oid,
        git_size: u64,
        payload: Vec<u8>,
    ) -> Result<(), GitSyncError> {
        self.pending_bytes += payload.len();
        self.pending.push((kind, id, git_size, payload));
        if self.pending.len() >= Self::MAX_OBJECTS || self.pending_bytes >= Self::MAX_BYTES {
            self.flush()?;
        }
        Ok(())
    }

    pub(crate) fn flush(&mut self) -> Result<(), GitSyncError> {
        let batch = std::mem::take(&mut self.pending);
        self.pending_bytes = 0;
        pollster::block_on(self.store.write_batch(batch))?;
        Ok(())
    }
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
    let endpoint = endpoint(url)?;
    let url = endpoint.as_ref();
    let key = tracking_key(url);
    let remote = RemoteName::new(&key);
    let mut advertised = BTreeMap::new();
    let git = if let Ok(local) = git2::Repository::open(url.strip_prefix("file://").unwrap_or(url))
    {
        for branch in local.branches(Some(git2::BranchType::Local))? {
            let (branch, _) = branch?;
            let name = branch
                .name()?
                .ok_or_else(|| other("non-UTF-8 branch name"))?;
            advertised.insert(RefNameBuf::from(name), branch.get().peel_to_commit()?.id());
        }
        local
    } else {
        let scratch = bridge.scratch(bridge.format(url)?)?;
        let prefix = format!("refs/remotes/{key}/");
        let mut git_remote = scratch.remote_anonymous(url)?;
        let mut options = git2::FetchOptions::new();
        options.remote_callbacks(base_callbacks());
        options.download_tags(git2::AutotagOption::None);
        git_remote.fetch(
            &[format!("+refs/heads/*:{prefix}*").as_str()],
            Some(&mut options),
            None,
        )?;
        for head in git_remote.list()? {
            if let Some(name) = head.name().strip_prefix("refs/heads/") {
                advertised.insert(RefNameBuf::from(name), head.oid());
            }
        }
        drop(git_remote);
        scratch
    };
    for id in advertised.values_mut() {
        *id = crate::translate::key_oid(*id);
    }
    let tips: Vec<_> = advertised.values().copied().collect();
    let (mapping, mut stats) = crate::translate::import(bridge, &git, &tips)?;
    let mut new_heads = Vec::new();
    for oid in &tips {
        let id = CommitId::from_bytes(&mapping[oid]);
        new_heads.push(repo.store().get_commit_async(&id).await.map_err(other)?);
    }
    repo.add_heads(&new_heads).await.map_err(other)?;

    let known: Vec<(RefNameBuf, RemoteRef)> = repo
        .view()
        .remote_bookmarks(remote)
        .map(|(name, remote_ref)| (name.to_owned(), remote_ref.clone()))
        .collect();
    for (name, oid) in &advertised {
        let symbol = name.to_remote_symbol(remote);
        let old = repo.view().get_remote_bookmark(symbol).clone();
        let new_target = RefTarget::normal(CommitId::from_bytes(&mapping[oid]));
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
        if advertised.contains_key(name) || old.target.is_absent() {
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
    let scratch = bridge.scratch(bridge.format(url)?)?;
    let mut export = crate::translate::Export::new(bridge, &scratch)?;

    let mut refspecs = Vec::new();
    let mut temp_refs = Vec::new();
    let mut expected: HashMap<String, Option<git2::Oid>> = HashMap::new();
    for (i, target) in targets.iter().enumerate() {
        let dst = format!("refs/heads/{}", target.name.as_str());
        expected.insert(
            dst.clone(),
            target
                .expected
                .as_ref()
                .map(|id| export.commit(gitfmt::oid_from_slice(id.as_bytes())?))
                .transpose()?,
        );
        match &target.new {
            Some(id) => {
                let src = format!("refs/garnet/push/{i}");
                scratch.reference(
                    &src,
                    export.commit(gitfmt::oid_from_slice(id.as_bytes())?)?,
                    true,
                    "push",
                )?;
                refspecs.push(format!("+{src}:{dst}"));
                temp_refs.push(src);
            }
            None => refspecs.push(format!(":{dst}")),
        }
    }

    let moved: std::cell::RefCell<Option<GitSyncError>> = Default::default();
    let rejected: std::cell::RefCell<Option<GitSyncError>> = Default::default();
    let result = {
        let mut callbacks = base_callbacks();
        callbacks.push_negotiation(|updates| {
            for update in updates {
                let dst = update.dst_refname().unwrap_or_default();
                let Some(expected) = expected.get(dst) else {
                    continue;
                };
                let actual = (!update.src().is_zero()).then(|| update.src());
                if actual != *expected {
                    let describe = |id: &Option<git2::Oid>| match id {
                        Some(id) => id.to_string(),
                        None => "absent".to_owned(),
                    };
                    *moved.borrow_mut() = Some(GitSyncError::RemoteMoved {
                        bookmark: dst.trim_start_matches("refs/heads/").to_owned(),
                        expected: describe(expected),
                        actual: describe(&actual),
                    });
                    return Err(git2::Error::from_str("remote bookmark moved"));
                }
            }
            Ok(())
        });
        callbacks.push_update_reference(|reference, status| {
            if let Some(reason) = status {
                *rejected.borrow_mut() = Some(GitSyncError::Rejected {
                    reference: reference.to_owned(),
                    reason: reason.to_owned(),
                });
            }
            Ok(())
        });
        let mut options = git2::PushOptions::new();
        options.remote_callbacks(callbacks);
        let mut git_remote = scratch.remote_anonymous(url)?;
        let refspecs: Vec<&str> = refspecs.iter().map(String::as_str).collect();
        git_remote.push(&refspecs, Some(&mut options))
    };
    for name in temp_refs {
        if let Ok(mut reference) = scratch.find_reference(&name) {
            reference.delete().ok();
        }
    }
    if let Some(err) = moved.into_inner() {
        return Err(err);
    }
    result?;
    if let Some(err) = rejected.into_inner() {
        return Err(err);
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
