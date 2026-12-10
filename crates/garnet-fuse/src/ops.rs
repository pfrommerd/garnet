//! The operations a mount performs on the inode tree.

use garnet_core::graph_index::GraphIndex as _;
use garnet_core::{JjBackend, JjId};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use futures::{AsyncReadExt as _, StreamExt as _, TryStreamExt as _};
use jj_lib::backend::{
    BackendError, BackendResult, CommitId, CopyId, MergedTreeValueExt as _, TreeValue,
};
use jj_lib::commit::Commit;
use jj_lib::gitignore::GitIgnoreFile;
use jj_lib::merge::Merge;
use jj_lib::repo_path::{RepoPathBuf, RepoPathComponent};
use jj_lib::store::Store;

use crate::data::{Blob, Writer};
use crate::node::{Dir, Entry, File, IgnoreCache, IgnoreSource, Kind, Link, now, value_kind};
use crate::{Attr, Filesystem, FsResult, Ino, NodeKind, SetAttr, load_entries};

/// `renameat2` flags.
pub const RENAME_NOREPLACE: u32 = 1;
pub const RENAME_EXCHANGE: u32 = 2;

/// The most of a `.gitignore` that is read.
const MAX_IGNORE_FILE: usize = 1 << 20;

/// Load each distinct commit once.
async fn load_commits(
    store: &Arc<Store>,
    ids: impl IntoIterator<Item = CommitId>,
) -> BackendResult<HashMap<CommitId, Commit>> {
    let unique: BTreeSet<_> = ids.into_iter().collect();
    futures::stream::iter(unique)
        .map(|id| async move {
            let commit = store.get_commit_async(&id).await?;
            Ok::<_, BackendError>((id, commit))
        })
        .buffer_unordered(store.concurrency().max(1))
        .try_collect()
        .await
}

pub(crate) fn errno(err: io::Error) -> i32 {
    err.raw_os_error().unwrap_or_else(|| {
        tracing::warn!(%err, "mount I/O failed");
        libc::EIO
    })
}

pub(crate) fn eio(err: impl std::fmt::Display) -> i32 {
    tracing::warn!(%err, "mount request to the store failed");
    libc::EIO
}

fn component(name: &str) -> FsResult<&RepoPathComponent> {
    if name.len() > 255 {
        return Err(libc::ENAMETOOLONG);
    }
    RepoPathComponent::new(name).map_err(|_| libc::EINVAL)
}

impl<B> Filesystem<B>
where
    B: garnet_core::RepositoryExt,
{
    fn commit_time(&self, commit: &Commit) -> Duration {
        let changed = (self.change_time)(commit);
        Duration::from_millis(changed.timestamp.0.max(0) as u64)
    }

    /// Reads a directory's entries from its tree if that has not happened
    /// yet.
    pub(crate) async fn ensure_loaded(&self, ino: Ino) -> FsResult<()> {
        loop {
            let (store, path, value, mtime, generation) = {
                let state = self.state.lock().unwrap();
                let dir = state.dir(ino)?;
                if dir.entries.is_some() {
                    return Ok(());
                }
                (
                    state.store().clone(),
                    state.path(ino).unwrap_or_else(RepoPathBuf::root),
                    dir.tree.clone(),
                    state.node(ino)?.mtime,
                    state.generation,
                )
            };
            let entries = load_entries(&store, &path, &value).await.map_err(eio)?;
            let mut state = self.state.lock().unwrap();
            if state.generation != generation {
                return Err(libc::ESTALE);
            }
            let dir = state.dir_mut(ino)?;
            if dir.entries.is_none() && dir.tree == value {
                dir.entries = Some(
                    entries
                        .into_iter()
                        .map(|(name, value)| (name, Entry::Clean { value, mtime }))
                        .collect(),
                );
                return Ok(());
            }
        }
    }

    pub async fn lookup(&self, parent: Ino, name: &str) -> FsResult<Attr> {
        self.ensure_loaded(parent).await?;
        let ino = {
            let mut state = self.state.lock().unwrap();
            let ino = state.child(parent, name)?.ok_or(libc::ENOENT)?;
            state.node_mut(ino)?.lookups += 1;
            ino
        };
        let attr = self.getattr(ino).await;
        if attr.is_err() {
            self.forget(ino, 1);
        }
        attr
    }

    /// Drops references the kernel took with `lookup` and the calls that
    /// create nodes.
    pub fn forget(&self, ino: Ino, count: u64) {
        let mut state = self.state.lock().unwrap();
        if let Ok(node) = state.node_mut(ino) {
            node.lookups = node.lookups.saturating_sub(count);
            state.release(ino);
        }
    }

    pub async fn getattr(&self, ino: Ino) -> FsResult<Attr> {
        self.link_target(ino).await?;
        loop {
            let (commit, parent, raw) = {
                let state = self.state.lock().unwrap();
                let mut attr = state.attr(ino)?;
                let Some(commit) = &state.history else {
                    return Ok(attr);
                };
                let Some(path) = state.path(ino) else {
                    return Ok(attr);
                };
                if state.is_local(ino) || state.dirty.contains(&ino) {
                    return Ok(attr);
                }
                if let Some(time) = state.explicit_times.get(&path) {
                    attr.mtime = *time;
                    return Ok(attr);
                }
                let Some(path) = state.history_path(path) else {
                    return Ok(attr);
                };
                let parent = path.parent();
                if parent.is_none()
                    && let Some(time) = state.root_time
                {
                    attr.mtime = time;
                    return Ok(attr);
                }
                if let Some(times) = parent.and_then(|p| state.directory_times.get(p)) {
                    if let Some(time) = path
                        .split()
                        .and_then(|(_, name)| times.get(name.as_internal_str()))
                    {
                        attr.mtime = *time;
                    }
                    return Ok(attr);
                }
                (
                    commit.clone(),
                    parent.map(ToOwned::to_owned),
                    state.raw.clone(),
                )
            };
            let runtime = tokio::runtime::Handle::current();
            let index = tokio::task::spawn_blocking(move || runtime.block_on(raw.root_index()))
                .await
                .map_err(eio)?
                .map_err(eio)?;
            let at = B::CommitId::from_jj(commit.id().clone());
            let Some(parent) = parent else {
                let changed = index
                    .last_change(
                        &at,
                        jj_lib::repo_path::RepoPath::root(),
                        garnet_core::graph_index::Origin::Content,
                    )
                    .await
                    .map_err(eio)?
                    .map_or_else(|| commit.id().clone(), JjId::into_jj);
                let changed = commit
                    .store()
                    .get_commit_async(&changed)
                    .await
                    .map_err(eio)?;
                let time = self.commit_time(&changed);
                let mut state = self.state.lock().unwrap();
                if state
                    .history
                    .as_ref()
                    .is_some_and(|c| c.id() == commit.id())
                {
                    state.root_time = Some(time);
                }
                continue;
            };
            let changes = index
                .last_changes_in(
                    &at,
                    &parent,
                    garnet_core::graph_index::Origin::Content,
                    None,
                )
                .map_ok(|(name, id)| (name, id.into_jj()))
                .try_collect::<Vec<_>>()
                .await
                .map_err(eio)?;
            let commits = load_commits(commit.store(), changes.iter().map(|(_, id)| id.clone()))
                .await
                .map_err(eio)?;
            let times = changes
                .into_iter()
                .map(|(name, id)| {
                    (
                        name.as_internal_str().to_owned(),
                        self.commit_time(&commits[&id]),
                    )
                })
                .collect();
            let mut state = self.state.lock().unwrap();
            if state
                .history
                .as_ref()
                .is_some_and(|c| c.id() == commit.id())
            {
                if state.directory_times.len() >= 256 {
                    state.directory_times.clear();
                }
                state.directory_times.insert(parent, times);
            }
        }
    }

    /// Loads a symlink's target, which also gives its size. Returns `None`
    /// for other nodes.
    async fn link_target(&self, ino: Ino) -> FsResult<Option<String>> {
        let (store, path, id) = {
            let state = self.state.lock().unwrap();
            match &state.node(ino)?.kind {
                Kind::Link(Link {
                    target: Some(target),
                    ..
                }) => return Ok(Some(target.clone())),
                Kind::Link(Link {
                    target: None,
                    id: Some(id),
                }) => (
                    state.store().clone(),
                    state.path(ino).unwrap_or_else(RepoPathBuf::root),
                    id.clone(),
                ),
                _ => return Ok(None),
            }
        };
        let target = store.read_symlink(&path, &id).await.map_err(eio)?;
        let mut state = self.state.lock().unwrap();
        if let Kind::Link(link) = &mut state.node_mut(ino)?.kind {
            link.target.get_or_insert_with(|| target.clone());
        }
        Ok(Some(target))
    }

    pub async fn readlink(&self, ino: Ino) -> FsResult<String> {
        self.link_target(ino).await?.ok_or(libc::EINVAL)
    }

    pub async fn readdir(&self, ino: Ino) -> FsResult<Vec<(String, NodeKind)>> {
        self.ensure_loaded(ino).await?;
        let state = self.state.lock().unwrap();
        Ok(state
            .entries(ino)?
            .iter()
            .map(|(name, entry)| {
                let kind = match entry {
                    Entry::Clean { value, .. } => value_kind(value),
                    Entry::Node(child) => state
                        .node(*child)
                        .map_or(NodeKind::File, |node| node.node_kind()),
                };
                (name.clone(), kind)
            })
            .collect())
    }

    /// Opens a file with open(2) `flags`. Pair with [`Self::release`].
    pub async fn open(&self, ino: Ino, flags: i32) -> FsResult<()> {
        let writes = flags & libc::O_ACCMODE != libc::O_RDONLY;
        {
            let mut state = self.state.lock().unwrap();
            state.file(ino)?;
            if writes && state.read_only {
                return Err(libc::EROFS);
            }
            state.node_mut(ino)?.opens += 1;
        }
        if writes && flags & libc::O_TRUNC != 0 {
            let size = Some(0);
            if let Err(err) = self
                .setattr(
                    ino,
                    SetAttr {
                        size,
                        ..SetAttr::default()
                    },
                )
                .await
            {
                self.release(ino);
                return Err(err);
            }
        }
        Ok(())
    }

    pub fn release(&self, ino: Ino) {
        let mut state = self.state.lock().unwrap();
        if let Ok(node) = state.node_mut(ino) {
            node.opens = node.opens.saturating_sub(1);
            state.release(ino);
        }
    }

    pub async fn read(&self, ino: Ino, offset: u64, len: usize) -> FsResult<Vec<u8>> {
        let blob = {
            let mut state = self.state.lock().unwrap();
            let store = state.raw.clone();
            let path = state.path(ino).unwrap_or_else(|| RepoPathBuf::root());
            let file = state.file_mut(ino)?;
            match (&file.data, &file.blob, &file.id) {
                (Some(data), _, _) => Err(data.clone()),
                (None, Some(blob), _) => Ok(Some(blob.clone())),
                (None, None, Some(id)) => {
                    let blob = Blob::new(store, path, id).map_err(errno)?;
                    file.blob = Some(blob.clone());
                    Ok(Some(blob))
                }
                (None, None, None) => Ok(None),
            }
        };
        match blob {
            Err(data) => data.read(offset, len).await.map_err(errno),
            Ok(None) => Ok(Vec::new()),
            Ok(Some(blob)) => {
                let end = offset.saturating_add(len as u64).min(blob.size());
                let mut out = Vec::with_capacity(end.saturating_sub(offset) as usize);
                blob.read(offset..end, &mut out).await.map_err(errno)?;
                Ok(out)
            }
        }
    }

    /// The scratch file for a file's contents, created over what is stored.
    /// The node counts as changed from here on.
    fn writer(&self, ino: Ino) -> FsResult<Writer<B>> {
        let mut state = self.state.lock().unwrap();
        if state.read_only {
            return Err(libc::EROFS);
        }
        let store = state.raw.clone();
        let path = state.path(ino).unwrap_or_else(|| RepoPathBuf::root());
        let file = state.file_mut(ino)?;
        let data = match &file.data {
            Some(data) => data.clone(),
            None => {
                let base = match (&file.blob, &file.id) {
                    (Some(blob), _) => Some(blob.clone()),
                    (None, Some(id)) => Some(Blob::new(store, path, id).map_err(errno)?),
                    (None, None) => None,
                };
                let data = self.scratch.over(base).map_err(errno)?;
                file.data = Some(data.clone());
                data
            }
        };
        let writer = Writer::new(data);
        state.touch(ino);
        Ok(writer)
    }

    pub async fn write(&self, ino: Ino, offset: u64, data: &[u8]) -> FsResult<usize> {
        let writer = self.writer(ino)?;
        writer.write(offset, data).await.map_err(errno)?;
        drop(writer);
        self.changed();
        Ok(data.len())
    }

    pub async fn setattr(&self, ino: Ino, set: SetAttr) -> FsResult<Attr> {
        let previous_time = if set.mode.is_some() && set.size.is_none() {
            Some(self.getattr(ino).await?.mtime)
        } else {
            None
        };
        if let Some(size) = set.size {
            let writer = self.writer(ino)?;
            writer.truncate(size).await.map_err(errno)?;
        }
        {
            let mut state = self.state.lock().unwrap();
            if let Some(mode) = set.mode {
                if state.read_only {
                    return Err(libc::EROFS);
                }
                let executable = mode & 0o100 != 0;
                if let Kind::File(file) = &mut state.node_mut(ino)?.kind
                    && file.executable != executable
                {
                    file.executable = executable;
                    state.touch(ino);
                    if let Some(time) = previous_time {
                        state.node_mut(ino)?.mtime = time;
                    }
                }
            }
            if let Some(mtime) = set.mtime {
                state.node_mut(ino)?.mtime = mtime;
                if state.history.is_some()
                    && let Some(path) = state.path(ino)
                {
                    state.explicit_times.insert(path, mtime);
                }
            }
        }
        self.changed();
        self.getattr(ino).await
    }

    /// Waits until the node's contents are in a snapshot.
    pub async fn fsync(&self, ino: Ino) -> FsResult<()> {
        {
            let state = self.state.lock().unwrap();
            state.node(ino)?;
            if state.dirty.is_empty() || state.is_local(ino) {
                return Ok(());
            }
        }
        let (request, answer) = tokio::sync::oneshot::channel();
        let asked = match &*self.sync.lock().unwrap() {
            Some(sync) => sync.send(request).is_ok(),
            None => false,
        };
        if !asked {
            return Ok(());
        }
        match answer.await {
            Ok(result) => result.map_err(eio),
            Err(_) => Err(eio("the mount is shutting down")),
        }
    }

    /// The `.gitignore` rules that apply inside a directory.
    async fn ignores(&self, dir: Ino) -> FsResult<Arc<GitIgnoreFile>> {
        let chain = {
            let state = self.state.lock().unwrap();
            state.chain(dir).ok_or(libc::ENOENT)?
        };
        let mut rules = self.root_rules.clone();
        for &ino in chain.iter().rev() {
            self.ensure_loaded(ino).await?;
            let parent = Arc::as_ptr(&rules) as usize;
            let (source, path, store) = {
                let state = self.state.lock().unwrap();
                let source = match state.entries(ino)?.get(".gitignore") {
                    Some(Entry::Clean { value, .. }) => match value.as_resolved() {
                        Some(Some(TreeValue::File { id, .. })) => IgnoreSource::Stored(id.clone()),
                        _ => IgnoreSource::None,
                    },
                    Some(Entry::Node(child)) => match state.node(*child) {
                        Ok(node) if matches!(node.kind, Kind::File(_)) && !node.local => {
                            IgnoreSource::Node(*child, node.version)
                        }
                        _ => IgnoreSource::None,
                    },
                    None => IgnoreSource::None,
                };
                if let Some(cache) = &state.dir(ino)?.ignores
                    && cache.parent == parent
                    && cache.source == source
                {
                    rules = cache.rules.clone();
                    continue;
                }
                (
                    source,
                    state.path(ino).unwrap_or_else(RepoPathBuf::root),
                    state.store().clone(),
                )
            };
            let contents = match &source {
                IgnoreSource::None => None,
                IgnoreSource::Stored(id) => {
                    let mut contents = Vec::new();
                    let file = path.join(component(".gitignore")?);
                    let reader = store.read_file(&file, id).await.map_err(eio)?;
                    reader
                        .take(MAX_IGNORE_FILE as u64)
                        .read_to_end(&mut contents)
                        .await
                        .map_err(eio)?;
                    Some(contents)
                }
                IgnoreSource::Node(child, _) => self.read(*child, 0, MAX_IGNORE_FILE).await.ok(),
            };
            let next = match contents {
                None => rules.clone(),
                Some(contents) => rules
                    .chain(&path, Path::new(".gitignore"), &contents)
                    .unwrap_or_else(|err| {
                        tracing::warn!(%err, "ignoring an unreadable .gitignore");
                        rules.clone()
                    }),
            };
            if let Ok(dir) = self.state.lock().unwrap().dir_mut(ino) {
                dir.ignores = Some(IgnoreCache {
                    parent,
                    source,
                    rules: next.clone(),
                });
            }
            rules = next;
        }
        Ok(rules)
    }

    /// Whether an entry `name` of `parent` that is in no snapshot is ignored
    /// and so stays local: the rules match it or a directory above it. A
    /// path that is in the checked-out tree is tracked whatever the rules
    /// say, and inside a directory already marked nothing needs marking.
    pub(crate) async fn ignored(&self, parent: Ino, name: &str, directory: bool) -> FsResult<bool> {
        let (path, visible) = {
            let state = self.state.lock().unwrap();
            if state.is_local(parent) {
                return Ok(false);
            }
            let path = state.path(parent).ok_or(libc::ENOENT)?;
            (path.join(component(name)?), state.visible.clone())
        };
        let rules = self.ignores(parent).await?;
        let above = path.parent().into_iter().flat_map(|dir| dir.ancestors());
        let matched = if directory {
            rules.matches_dir(&path)
        } else {
            rules.matches_file(&path)
        } || above
            .filter(|dir| !dir.is_root())
            .any(|dir| rules.matches_dir(dir));
        if !matched {
            return Ok(false);
        }
        Ok(visible.path_value(&path).await.map_err(eio)?.is_absent())
    }

    /// Adds a node to a directory. `make` builds it once the name is known
    /// to be free.
    async fn add(
        &self,
        parent: Ino,
        name: &str,
        directory: bool,
        open: bool,
        make: impl FnOnce() -> FsResult<Kind<B>>,
    ) -> FsResult<Result<Ino, Ino>> {
        component(name)?;
        self.ensure_loaded(parent).await?;
        let local = self.ignored(parent, name, directory).await?;
        let ino = {
            let mut state = self.state.lock().unwrap();
            if state.read_only {
                return Err(libc::EROFS);
            }
            state.chain(parent).ok_or(libc::ENOENT)?;
            if let Some(existing) = state.child(parent, name)? {
                return Ok(Err(existing));
            }
            let ino = state.insert(parent, name, make()?, now());
            let node = state.node_mut(ino)?;
            node.local = local;
            node.lookups = 1;
            node.opens = u64::from(open);
            state
                .entries_mut(parent)?
                .insert(name.to_owned(), Entry::Node(ino));
            state.touch(ino);
            state.touch(parent);
            ino
        };
        self.changed();
        Ok(Ok(ino))
    }

    /// Creates a file, or opens the one already there unless `flags` has
    /// `O_EXCL`. With `open`, the file is left open as by [`Self::open`].
    pub async fn create(
        &self,
        parent: Ino,
        name: &str,
        mode: u32,
        flags: i32,
        open: bool,
    ) -> FsResult<Attr> {
        let make = || {
            Ok(Kind::File(File {
                id: None,
                executable: mode & 0o100 != 0,
                copy_id: CopyId::placeholder(),
                blob: None,
                data: Some(self.scratch.empty().map_err(errno)?),
            }))
        };
        match self.add(parent, name, false, open, make).await? {
            Ok(ino) => self.getattr(ino).await,
            Err(_) if flags & libc::O_EXCL != 0 => Err(libc::EEXIST),
            Err(existing) => {
                if open {
                    self.open(existing, flags).await?;
                }
                self.state.lock().unwrap().node_mut(existing)?.lookups += 1;
                self.getattr(existing).await
            }
        }
    }

    pub async fn mkdir(&self, parent: Ino, name: &str) -> FsResult<Attr> {
        let make = || {
            Ok(Kind::Dir(Dir {
                tree: Merge::absent(),
                entries: Some(BTreeMap::new()),
                ignores: None,
            }))
        };
        match self.add(parent, name, true, false, make).await? {
            Ok(ino) => self.getattr(ino).await,
            Err(_) => Err(libc::EEXIST),
        }
    }

    pub async fn symlink(&self, parent: Ino, name: &str, target: &str) -> FsResult<Attr> {
        let make = || {
            Ok(Kind::Link(Link {
                id: None,
                target: Some(target.to_owned()),
            }))
        };
        match self.add(parent, name, false, false, make).await? {
            Ok(ino) => self.getattr(ino).await,
            Err(_) => Err(libc::EEXIST),
        }
    }

    /// Removes a file or symlink (`directory` false) or an empty directory.
    pub async fn remove(&self, parent: Ino, name: &str, directory: bool) -> FsResult<()> {
        self.ensure_loaded(parent).await?;
        {
            let mut state = self.state.lock().unwrap();
            if state.read_only {
                return Err(libc::EROFS);
            }
            let entry = state.entries(parent)?.get(name).ok_or(libc::ENOENT)?;
            let (is_dir, empty) = state.shape(entry);
            match (directory, is_dir) {
                (false, true) => return Err(libc::EISDIR),
                (true, false) => return Err(libc::ENOTDIR),
                (true, true) if !empty => return Err(libc::ENOTEMPTY),
                _ => {}
            }
            if let Some(Entry::Node(ino)) = state.entries_mut(parent)?.remove(name) {
                state.detach(ino);
            }
            state.touch(parent);
        }
        self.changed();
        Ok(())
    }

    pub async fn rename(
        &self,
        parent: Ino,
        name: &str,
        new_parent: Ino,
        new_name: &str,
        flags: u32,
    ) -> FsResult<()> {
        component(new_name)?;
        if flags & !(RENAME_NOREPLACE | RENAME_EXCHANGE) != 0 {
            return Err(libc::EINVAL);
        }
        let exchange = flags & RENAME_EXCHANGE != 0;
        self.ensure_loaded(parent).await?;
        self.ensure_loaded(new_parent).await?;
        let directory = {
            let state = self.state.lock().unwrap();
            let entry = state.entries(parent)?.get(name).ok_or(libc::ENOENT)?;
            state.shape(entry).0
        };
        let ignored = self.ignored(new_parent, new_name, directory).await?;
        {
            let mut state = self.state.lock().unwrap();
            if state.read_only {
                return Err(libc::EROFS);
            }
            state.chain(new_parent).ok_or(libc::ENOENT)?;
            let source = state.entries(parent)?.get(name).ok_or(libc::ENOENT)?;
            let (is_dir, _) = state.shape(source);
            if !state.movable(source) {
                return Err(libc::EOPNOTSUPP);
            }
            let source_local = state.is_local(parent)
                || matches!(source, Entry::Node(ino) if state.is_local(*ino));
            let target = state.entries(new_parent)?.get(new_name);
            let target_tracked = match target {
                None => false,
                Some(Entry::Clean { .. }) => !state.is_local(new_parent),
                Some(Entry::Node(ino)) => !state.is_local(*ino),
            };
            if parent == new_parent && name == new_name {
                return Ok(());
            }
            if exchange {
                let target = target.ok_or(libc::ENOENT)?;
                // Swapping between tracked and ignored paths is not worth
                // the bookkeeping.
                if !state.movable(target) || source_local || !target_tracked || ignored {
                    return Err(libc::EINVAL);
                }
                let first = state.entries_mut(parent)?.remove(name).unwrap();
                let second = state
                    .entries_mut(new_parent)?
                    .insert(new_name.to_owned(), first)
                    .unwrap();
                state.entries_mut(parent)?.insert(name.to_owned(), second);
                state.relink(parent, name);
                state.relink(new_parent, new_name);
            } else {
                if let Some(target) = target {
                    if flags & RENAME_NOREPLACE != 0 {
                        return Err(libc::EEXIST);
                    }
                    let (target_dir, target_empty) = state.shape(target);
                    match (is_dir, target_dir) {
                        (false, true) => return Err(libc::EISDIR),
                        (true, false) => return Err(libc::ENOTDIR),
                        (true, true) if !target_empty => return Err(libc::ENOTEMPTY),
                        _ => {}
                    }
                }
                let moved = state.entries_mut(parent)?.remove(name).unwrap();
                let replaced = state
                    .entries_mut(new_parent)?
                    .insert(new_name.to_owned(), moved);
                if let Some(Entry::Node(old)) = replaced {
                    state.detach(old);
                }
                state.relink(new_parent, new_name);
                // A name that replaces a tracked file stays tracked, as it
                // would for jj.
                let local = ignored && !target_tracked;
                if local || source_local {
                    let ino = state.child(new_parent, new_name)?.expect("just inserted");
                    state.node_mut(ino)?.local = local;
                    if !local && !state.is_local(new_parent) {
                        state.mark_subtree(ino);
                    }
                }
            }
            state.touch(parent);
            state.touch(new_parent);
            if state.history.is_some()
                && let (Some(a), Some(b)) = (state.path(parent), state.path(new_parent))
            {
                let from = a.join(component(name)?);
                let to = b.join(component(new_name)?);
                let old = std::mem::take(&mut state.explicit_times);
                for (p, time) in old {
                    if let Some(tail) = p.strip_prefix(&from) {
                        state
                            .explicit_times
                            .insert(tail.components().fold(to.clone(), |p, n| p.join(n)), time);
                    } else if let Some(tail) = p.strip_prefix(&to) {
                        if exchange {
                            state.explicit_times.insert(
                                tail.components().fold(from.clone(), |p, n| p.join(n)),
                                time,
                            );
                        }
                    } else {
                        state.explicit_times.insert(p, time);
                    }
                }
                state.time_renames.push((from, to, exchange));
            }
        }
        self.changed();
        Ok(())
    }
}

impl<B: JjBackend> crate::node::State<B> {
    /// Whether an entry is a directory, and if so whether it is empty.
    fn shape(&self, entry: &Entry) -> (bool, bool) {
        match entry {
            Entry::Clean { value, .. } => (value.is_tree(), false),
            Entry::Node(ino) => match self.node(*ino).map(|node| &node.kind) {
                Ok(Kind::Dir(dir)) => (
                    true,
                    match &dir.entries {
                        Some(entries) => entries.is_empty(),
                        None => !dir.tree.is_tree(),
                    },
                ),
                _ => (false, false),
            },
        }
    }

    /// Whether an entry can be recorded at another path. Conflicts cannot
    /// until the mount can present them.
    fn movable(&self, entry: &Entry) -> bool {
        match entry {
            Entry::Clean { value, .. } => value.is_resolved(),
            Entry::Node(ino) => self.node(*ino).is_ok_and(|node| node.value().is_resolved()),
        }
    }

    /// Makes the node at an entry, if there is one, agree with where the
    /// entry is.
    fn relink(&mut self, parent: Ino, name: &str) {
        let Ok(Some(&Entry::Node(ino))) = self.entries(parent).map(|entries| entries.get(name))
        else {
            return;
        };
        if let Some(node) = self.inodes.get_mut(&ino) {
            node.parent = Some(parent);
            node.name = name.to_owned();
        }
    }
}
