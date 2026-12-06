//! Making the mount show another tree while keeping changes that are not
//! in a snapshot yet.

use garnet_core::JjBackend;
use std::collections::BTreeSet;

use futures::StreamExt as _;
use jj_lib::backend::{BackendResult, MergedTreeValue, MergedTreeValueExt as _};
use jj_lib::matchers::EverythingMatcher;
use jj_lib::merge::Merge;
use jj_lib::merged_tree::MergedTree;
use jj_lib::repo_path::RepoPathBuf;

use crate::node::{Entry, Kind, State, now, root_value};
use crate::{CheckoutCounts, Filesystem, Ino, ROOT_INO, load_entries};

/// What to do with one entry of a directory being updated.
enum Action {
    Set(Option<MergedTreeValue>),
    /// Unlink the node and put the new value, if any, in its place.
    Replace(Ino, Option<MergedTreeValue>),
    /// Update a subdirectory in place.
    Descend(Ino, MergedTreeValue),
}

impl<B: JjBackend> State<B> {
    fn is_below(&self, ino: Ino, dir: Ino) -> bool {
        self.chain(ino).is_some_and(|chain| chain.contains(&dir))
    }

    /// Whether anything in or below a directory is waiting for a snapshot.
    fn holds_changes(&self, dir: Ino) -> bool {
        self.dirty.iter().any(|ino| self.is_below(*ino, dir))
    }

    /// Whether anything below a directory is ignored. Like a change, it
    /// must survive a checkout that removes the directory.
    fn holds_ignored(&self, dir: Ino) -> bool {
        self.inodes
            .iter()
            .any(|(ino, node)| node.local && self.is_below(*ino, dir))
    }
}

/// Counts the paths that differ between two trees.
async fn count_changes(old: MergedTree, new: MergedTree) -> BackendResult<CheckoutCounts> {
    let mut counts = CheckoutCounts::default();
    let mut diff = old.diff(&new, &EverythingMatcher);
    while let Some(entry) = diff.next().await {
        let values = entry.values?;
        match (values.before.is_present(), values.after.is_present()) {
            (true, true) => counts.updated_files += 1,
            (false, true) => counts.added_files += 1,
            (true, false) => counts.removed_files += 1,
            (false, false) => {}
        }
    }
    Ok(counts)
}

impl<B: JjBackend> Filesystem<B> {
    /// Makes the filesystem show `new_tree` and reports what changed. Paths
    /// with changes that are not in a snapshot keep them and are counted as
    /// skipped, as jj does for a working copy on disk.
    pub async fn check_out(&self, new_tree: MergedTree) -> BackendResult<CheckoutCounts> {
        self.check_out_with_history(new_tree, None).await
    }

    pub async fn check_out_commit(
        &self,
        commit: jj_lib::commit::Commit,
    ) -> BackendResult<CheckoutCounts> {
        self.check_out_with_history(commit.tree(), Some(commit))
            .await
    }

    async fn check_out_with_history(
        &self,
        new_tree: MergedTree,
        history: Option<jj_lib::commit::Commit>,
    ) -> BackendResult<CheckoutCounts> {
        let _serial = self.serial.lock().await;
        let old_tree = self.state.lock().unwrap().visible.clone();
        let mut counts = count_changes(old_tree, new_tree.clone()).await?;
        counts.skipped_files = self.update_dir(ROOT_INO, root_value(&new_tree)).await?;
        let mut state = self.state.lock().unwrap();
        state.base = new_tree.clone();
        state.visible = new_tree;
        state.select_history(history);
        Ok(counts)
    }

    /// Brings a directory and everything loaded below it from the trees
    /// they were loaded from to `new`. Entries changed through the mount are
    /// left alone; returns how many of those the new tree would have
    /// changed.
    async fn update_dir(&self, ino: Ino, new: MergedTreeValue) -> BackendResult<u32> {
        let mut skipped = 0;
        let mut pending = vec![(ino, new)];
        while let Some((ino, new)) = pending.pop() {
            let (kept, below) = self.update_one(ino, new).await?;
            skipped += kept;
            pending.extend(below);
        }
        Ok(skipped)
    }

    /// Updates one directory's entries. Returns the count of entries kept
    /// against the new tree and the subdirectories still to update.
    async fn update_one(
        &self,
        ino: Ino,
        new: MergedTreeValue,
    ) -> BackendResult<(u32, Vec<(Ino, MergedTreeValue)>)> {
        {
            let (skipped, descend) = loop {
                let (store, path, old, version) = {
                    let mut state = self.state.lock().unwrap();
                    let path = state.path(ino).unwrap_or_else(RepoPathBuf::root);
                    let store = state.store().clone();
                    let Some(node) = state.inodes.get_mut(&ino) else {
                        return Ok((0, Vec::new()));
                    };
                    let Kind::Dir(dir) = &mut node.kind else {
                        return Ok((0, Vec::new()));
                    };
                    if dir.tree == new {
                        return Ok((0, Vec::new()));
                    }
                    if dir.entries.is_none() {
                        dir.tree = new;
                        node.mtime = now();
                        return Ok((0, Vec::new()));
                    }
                    (store, path, dir.tree.clone(), node.version)
                };
                let before = load_entries(&store, &path, &old).await?;
                let after = load_entries(&store, &path, &new).await?;

                let mut state = self.state.lock().unwrap();
                let current = state.inodes.get(&ino).is_some_and(|node| {
                    node.version == version
                        && matches!(&node.kind, Kind::Dir(dir) if dir.tree == old && dir.entries.is_some())
                });
                if !current {
                    continue;
                }
                let names: BTreeSet<String> = state
                    .entries(ino)
                    .expect("loaded directory")
                    .keys()
                    .chain(after.keys())
                    .cloned()
                    .collect();
                let mut actions = Vec::new();
                let mut skipped = 0;
                // Whether the directory still differs from its tree.
                let mut kept = false;
                for name in names {
                    let was = before.get(&name);
                    let will = after.get(&name);
                    let mut keep = |tracked: bool| {
                        kept |= tracked;
                        skipped += u32::from(tracked && will != was);
                    };
                    match state.entries(ino).expect("loaded directory").get(&name) {
                        None if was.is_some() => keep(true),
                        None => actions.push((name, Action::Set(will.cloned()))),
                        Some(Entry::Clean { value, .. }) if Some(value) != was => keep(true),
                        Some(Entry::Clean { .. }) if will != was => {
                            actions.push((name, Action::Set(will.cloned())));
                        }
                        Some(Entry::Clean { .. }) => {}
                        Some(Entry::Node(child)) => {
                            let child = *child;
                            let Some(node) = state.inodes.get(&child) else {
                                actions.push((name, Action::Set(will.cloned())));
                                continue;
                            };
                            let untouched = Some(&node.value()) == was;
                            let directory = matches!(node.kind, Kind::Dir(_));
                            if node.local {
                                keep(false);
                            } else if !untouched || (!directory && state.dirty.contains(&child)) {
                                keep(true);
                            } else if directory {
                                match will {
                                    Some(tree) if tree.is_tree() => {
                                        actions.push((name, Action::Descend(child, tree.clone())));
                                    }
                                    _ if state.holds_changes(child) => {
                                        keep(true);
                                        actions
                                            .push((name, Action::Descend(child, Merge::absent())));
                                    }
                                    _ if state.holds_ignored(child) => {
                                        keep(false);
                                        actions
                                            .push((name, Action::Descend(child, Merge::absent())));
                                    }
                                    _ => {
                                        actions.push((name, Action::Replace(child, will.cloned())))
                                    }
                                }
                            } else if will != was {
                                actions.push((name, Action::Replace(child, will.cloned())));
                            }
                        }
                    }
                }
                let mtime = now();
                let mut descend = Vec::new();
                for (name, action) in actions {
                    let value = match action {
                        Action::Descend(child, tree) => {
                            descend.push((child, tree));
                            continue;
                        }
                        Action::Replace(child, value) => {
                            state.detach(child);
                            value
                        }
                        Action::Set(value) => value,
                    };
                    let entries = state.entries_mut(ino).expect("loaded directory");
                    match value {
                        Some(value) => entries.insert(name, Entry::Clean { value, mtime }),
                        None => entries.remove(&name),
                    };
                }
                if let Some(node) = state.inodes.get_mut(&ino) {
                    node.version += 1;
                    node.mtime = mtime;
                    if let Kind::Dir(dir) = &mut node.kind {
                        dir.tree = new.clone();
                    }
                }
                if kept {
                    state.dirty.insert(ino);
                }
                break (skipped, descend);
            };
            Ok((skipped, descend))
        }
    }
}
