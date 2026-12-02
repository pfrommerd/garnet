//! Fetch from and push to a git remote.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;

use garnet_store::content_archive::TreeRecord;
use garnet_store::gitfmt;
use garnet_store::gitfmt::GitCommit;
use garnet_store::gitfmt::Oid;
use garnet_store::gitfmt::StoredTree;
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
use jj_lib::view::View;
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

fn other(err: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> GitSyncError {
    GitSyncError::Other(err.into())
}

fn git_oid(id: &[u8]) -> Result<git2::Oid, git2::Error> {
    git2::Oid::from_bytes(id)
}

fn store_oid(id: git2::Oid) -> Oid {
    id.as_bytes().try_into().expect("SHA-256 object id")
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
fn base_callbacks<'a>() -> git2::RemoteCallbacks<'a> {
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

fn remote_ref_prefix(remote: &str) -> String {
    format!("refs/remotes/{remote}/")
}

/// Makes the scratch repository's remote-tracking refs match the view, so
/// libgit2 negotiates from what the store actually has.
fn sync_tracking_refs(
    bridge: &GitBridge,
    view: &View,
    remote: &RemoteName,
) -> Result<(), GitSyncError> {
    let prefix = remote_ref_prefix(remote.as_str());
    let mut wanted: BTreeMap<String, git2::Oid> = BTreeMap::new();
    for (name, remote_ref) in view.remote_bookmarks(remote) {
        if let Some(id) = remote_ref.target.as_normal() {
            wanted.insert(
                format!("{prefix}{}", name.as_str()),
                git_oid(id.as_bytes())?,
            );
        }
    }
    let mut stale = Vec::new();
    for reference in bridge.repo.references_glob(&format!("{prefix}*"))? {
        let reference = reference?;
        if let Ok(name) = reference.name()
            && !wanted.contains_key(name)
        {
            stale.push(name.to_owned());
        }
    }
    for name in stale {
        bridge.repo.find_reference(&name)?.delete()?;
    }
    for (name, oid) in wanted {
        bridge.repo.reference(&name, oid, true, "sync from store")?;
    }
    Ok(())
}

/// Uploads imported objects with bounded concurrency.
struct Uploader {
    store: Arc<Odb>,
    pending: Vec<(Kind, Oid, u64, Vec<u8>)>,
    pending_bytes: usize,
}

impl Uploader {
    const MAX_OBJECTS: usize = 1024;
    const MAX_BYTES: usize = 64 << 20;

    fn new(store: Arc<Odb>) -> Self {
        Self {
            store,
            pending: Vec::new(),
            pending_bytes: 0,
        }
    }

    fn add(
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

    fn flush(&mut self) -> Result<(), GitSyncError> {
        let batch = std::mem::take(&mut self.pending);
        self.pending_bytes = 0;
        pollster::block_on(self.store.write_batch(batch))?;
        Ok(())
    }
}

/// Copies commits that exist only in the scratch repository's local objects,
/// and everything they reference, into the store.
///
/// An object that is absent from local disk is already in the store: the
/// fetch only omitted it because the store's refs said we had it.
fn import_local_commits(
    bridge: &GitBridge,
    tips: &[git2::Oid],
    stats: &mut FetchStats,
) -> Result<(), GitSyncError> {
    let local_repo = bridge.open_local()?;
    let local = local_repo.odb()?;

    // Collect local commits, parents before children.
    let mut order: Vec<(git2::Oid, Vec<u8>)> = Vec::new();
    let mut visited: HashSet<git2::Oid> = HashSet::new();
    let mut stack: Vec<(git2::Oid, bool)> = tips.iter().map(|tip| (*tip, false)).collect();
    while let Some((oid, expanded)) = stack.pop() {
        if expanded {
            let data = local.read(oid)?.data().to_vec();
            order.push((oid, data));
            continue;
        }
        if !visited.insert(oid) || !local.exists(oid) {
            continue;
        }
        let object = local.read(oid)?;
        if object.kind() != git2::ObjectType::Commit {
            // An annotated tag or similar; nothing to import.
            continue;
        }
        let commit = GitCommit::parse(object.data())?;
        stack.push((oid, true));
        for parent in &commit.parents {
            stack.push((git_oid(parent)?, false));
        }
    }

    let mut uploader = Uploader::new(bridge.store.clone());
    let mut seen: HashSet<Oid> = HashSet::new();
    let mut sizes: HashMap<Oid, u64> = HashMap::new();
    for (_, data) in &order {
        let commit = GitCommit::parse(data)?;
        import_tree(
            bridge,
            &local,
            commit.tree,
            &mut uploader,
            &mut seen,
            &mut sizes,
            stats,
        )?;
        // jj reaches the terms of a conflict through the `jj:trees` header;
        // git reaches the same trees through the `.jjconflict-*` entries, so
        // they have been imported with the root tree above.
    }
    uploader.flush()?;
    // Commits go last, so a commit in the store always has its contents.
    for (oid, data) in order {
        stats.commits += 1;
        uploader.add(Kind::Commit, store_oid(oid), data.len() as u64, data)?;
    }
    uploader.flush()?;
    Ok(())
}

fn import_tree(
    bridge: &GitBridge,
    local: &git2::Odb<'_>,
    root: Oid,
    uploader: &mut Uploader,
    seen: &mut HashSet<Oid>,
    sizes: &mut HashMap<Oid, u64>,
    stats: &mut FetchStats,
) -> Result<(), GitSyncError> {
    // Trees are written after everything below them.
    let mut stack: Vec<(Oid, Option<Vec<u8>>)> = vec![(root, None)];
    while let Some((oid, expanded)) = stack.pop() {
        if let Some(git) = expanded {
            let mut tree_sizes = Vec::new();
            for entry in gitfmt::parse_git_tree(&git)? {
                if !entry.is_regular_file() {
                    continue;
                }
                let size = match sizes.get(&entry.oid) {
                    Some(size) => *size,
                    None => {
                        // The blob predates this fetch; ask the store.
                        let (_, size) = pollster::block_on(bridge.store.read_header(&entry.oid))?
                            .ok_or_else(|| {
                            other(format!("blob {} is missing", gitfmt::hex(&entry.oid)))
                        })?;
                        sizes.insert(entry.oid, size);
                        size
                    }
                };
                tree_sizes.push(size);
            }
            let stored = StoredTree {
                git,
                sizes: tree_sizes,
            };
            stats.trees += 1;
            let record = TreeRecord::from_git(&stored)?
                .encode_record()
                .map_err(other)?;
            uploader.add(Kind::Tree, oid, stored.git.len() as u64, record.to_vec())?;
            continue;
        }
        if oid == gitfmt::empty_tree_oid() || !seen.insert(oid) {
            continue;
        }
        let git_id = git_oid(&oid)?;
        if !local.exists(git_id) {
            continue;
        }
        let git = local.read(git_id)?.data().to_vec();
        let entries = gitfmt::parse_git_tree(&git)?;
        stack.push((oid, Some(git)));
        for entry in entries {
            if entry.is_tree() {
                stack.push((entry.oid, None));
            } else if entry.mode != gitfmt::MODE_SUBMODULE && seen.insert(entry.oid) {
                let blob_id = git_oid(&entry.oid)?;
                if local.exists(blob_id) {
                    let data = local.read(blob_id)?.data().to_vec();
                    sizes.insert(entry.oid, data.len() as u64);
                    stats.blobs += 1;
                    uploader.add(Kind::Blob, entry.oid, data.len() as u64, data)?;
                }
            }
        }
    }
    Ok(())
}

/// Fetches every branch of the git remote at `url` and records them as the
/// bookmarks of `remote`. New commits are imported into the store.
///
/// Remote bookmarks are tracked, so local bookmarks follow them (as with
/// `jj git clone`). The changes are made in `repo`; the caller commits the
/// transaction.
pub async fn fetch(
    bridge: &GitBridge,
    repo: &mut MutableRepo,
    remote: &RemoteName,
    url: &str,
) -> Result<FetchStats, GitSyncError> {
    sync_tracking_refs(bridge, repo.view(), remote)?;
    let prefix = remote_ref_prefix(remote.as_str());
    let refspec = format!("+refs/heads/*:{prefix}*");

    let mut git_remote = bridge.repo.remote_anonymous(url)?;
    let mut options = git2::FetchOptions::new();
    options.remote_callbacks(base_callbacks());
    options.download_tags(git2::AutotagOption::None);
    git_remote.fetch(&[refspec.as_str()], Some(&mut options), None)?;

    // The remote's advertised branches are the source of truth.
    let mut advertised: BTreeMap<RefNameBuf, git2::Oid> = BTreeMap::new();
    for head in git_remote.list()? {
        if let Some(name) = head.name().strip_prefix("refs/heads/") {
            advertised.insert(RefNameBuf::from(name), head.oid());
        }
    }
    drop(git_remote);

    let mut stats = FetchStats::default();
    let tips: Vec<_> = advertised.values().copied().collect();
    import_local_commits(bridge, &tips, &mut stats)?;

    let mut new_heads = Vec::new();
    for oid in &tips {
        let id = CommitId::from_bytes(oid.as_bytes());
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
        let new_target = RefTarget::normal(CommitId::from_bytes(oid.as_bytes()));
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

    // Everything received is in the store now; the local copies were only
    // staging.
    bridge.clear_local_objects()?;
    sync_tracking_refs(bridge, repo.view(), remote)?;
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
    remote: &RemoteName,
    url: &str,
    selection: &PushSelection,
) -> Result<PushStats, GitSyncError> {
    let targets = resolve_push_targets(repo, remote, selection)?;
    let mut stats = PushStats::default();
    if targets.is_empty() {
        return Ok(stats);
    }
    sync_tracking_refs(bridge, repo.view(), remote)?;

    let mut refspecs = Vec::new();
    let mut temp_refs = Vec::new();
    let mut expected: HashMap<String, Option<CommitId>> = HashMap::new();
    for (i, target) in targets.iter().enumerate() {
        let dst = format!("refs/heads/{}", target.name.as_str());
        expected.insert(dst.clone(), target.expected.clone());
        match &target.new {
            Some(id) => {
                let src = format!("refs/garnet/push/{i}");
                bridge
                    .repo
                    .reference(&src, git_oid(id.as_bytes())?, true, "push")?;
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
                let actual = (!update.src().is_zero())
                    .then(|| CommitId::from_bytes(update.src().as_bytes()));
                if actual != *expected {
                    let describe = |id: &Option<CommitId>| match id {
                        Some(id) => id.hex(),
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
        let mut git_remote = bridge.repo.remote_anonymous(url)?;
        let refspecs: Vec<&str> = refspecs.iter().map(String::as_str).collect();
        git_remote.push(&refspecs, Some(&mut options))
    };
    for name in temp_refs {
        if let Ok(mut reference) = bridge.repo.find_reference(&name) {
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
    sync_tracking_refs(bridge, repo.view(), remote)?;
    Ok(stats)
}
