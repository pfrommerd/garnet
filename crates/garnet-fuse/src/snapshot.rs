//! Turning the changes made through the mount into a tree.

use futures::io::BufReader;
use garnet_core::{FileWriter as _, JjBackend, JjId};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use futures::{StreamExt as _, TryStreamExt as _};
use jj_lib::backend::{
    BackendError, BackendResult, CopyId, FileId, MergedTreeValue, MergedTreeValueExt as _,
    SymlinkId, TreeValue,
};
use jj_lib::merge::Merge;
use jj_lib::merged_tree::MergedTree;
use jj_lib::merged_tree_builder::MergedTreeBuilder;
use jj_lib::repo_path::{RepoPathBuf, RepoPathComponent};
use jj_lib::store::Store;

use crate::data::DirtyFile;
use crate::node::{Entry, Kind, State, root_value};
use crate::{Filesystem, Ino, ROOT_INO, load_entries};

fn failed(message: impl Into<String>) -> BackendError {
    BackendError::Other(message.into().into())
}

/// What a snapshot found at one entry of a changed directory.
enum Plan<B> {
    /// A value that needs nothing written.
    Value(MergedTreeValue),
    /// An ignored path. The tree keeps whatever it has there.
    Skip,
    File {
        ino: Ino,
        version: u64,
        id: Option<FileId>,
        executable: bool,
        copy_id: CopyId,
        data: Option<Arc<DirtyFile<B>>>,
    },
    Link {
        ino: Ino,
        version: u64,
        target: String,
    },
    Dir(DirPlan<B>),
}

struct DirPlan<B> {
    ino: Ino,
    version: u64,
    tree: MergedTreeValue,
    children: Vec<(String, Plan<B>)>,
}

/// A file or symlink a snapshot wrote.
struct Written {
    ino: Ino,
    version: u64,
    value: TreeValue,
    /// The change count of the scratch file that was uploaded.
    writes: Option<u64>,
}

impl<B: JjBackend> State<B> {
    /// Describes a directory that has changes in or below it. `changed` is
    /// the dirty nodes and their ancestors.
    fn plan(&self, ino: Ino, changed: &HashSet<Ino>) -> Option<DirPlan<B>> {
        let node = self.inodes.get(&ino)?;
        let Kind::Dir(dir) = &node.kind else {
            return None;
        };
        let children = dir
            .entries
            .as_ref()?
            .iter()
            .map(|(name, entry)| (name.clone(), self.plan_entry(entry, changed)))
            .collect();
        Some(DirPlan {
            ino,
            version: node.version,
            tree: dir.tree.clone(),
            children,
        })
    }

    fn plan_entry(&self, entry: &Entry, changed: &HashSet<Ino>) -> Plan<B> {
        let ino = match entry {
            Entry::Clean { value, .. } => return Plan::Value(value.clone()),
            Entry::Node(ino) => *ino,
        };
        let Some(node) = self.inodes.get(&ino) else {
            return Plan::Skip;
        };
        if node.local {
            return Plan::Skip;
        }
        match &node.kind {
            Kind::Dir(_) if changed.contains(&ino) => match self.plan(ino, changed) {
                Some(plan) => Plan::Dir(plan),
                None => Plan::Value(node.value()),
            },
            Kind::File(file) if file.data.is_some() || file.id.is_none() => Plan::File {
                ino,
                version: node.version,
                id: file.id.clone(),
                executable: file.executable,
                copy_id: file.copy_id.clone(),
                data: file.data.clone(),
            },
            Kind::Link(link) if link.id.is_none() => Plan::Link {
                ino,
                version: node.version,
                target: link.target.clone().unwrap_or_default(),
            },
            _ => Plan::Value(node.value()),
        }
    }
}

/// Lists the files and symlinks a plan needs written, with their paths.
fn pending<'a, B>(
    plan: &'a DirPlan<B>,
    path: &RepoPathBuf,
    out: &mut Vec<(RepoPathBuf, &'a Plan<B>)>,
) {
    for (name, child) in &plan.children {
        let Ok(name) = RepoPathComponent::new(name) else {
            continue;
        };
        match child {
            Plan::File { .. } | Plan::Link { .. } => out.push((path.join(name), child)),
            Plan::Dir(dir) => pending(dir, &path.join(name), out),
            Plan::Value(_) | Plan::Skip => {}
        }
    }
}

async fn write<B: JjBackend>(
    store: &Arc<Store>,
    raw: &B,
    path: RepoPathBuf,
    plan: &Plan<B>,
) -> BackendResult<Written> {
    match plan {
        Plan::File {
            ino,
            version,
            id,
            executable,
            copy_id,
            data,
        } => {
            let (id, writes) = match (data, id) {
                (Some(data), _) => {
                    let mut contents = data
                        .freeze()
                        .await
                        .map_err(|err| failed(format!("cannot read written contents: {err}")))?;
                    let like = id.as_ref().map(|id| JjId::from_jj(id.clone()));
                    let size = contents.size;
                    let stored = async {
                        let mut file = raw.write_file(&path, like.as_ref(), Some(size)).await?;
                        let contents = BufReader::with_capacity(1 << 18, &mut contents);
                        futures::io::copy_buf(contents, &mut file).await?;
                        Ok::<_, garnet_core::Error>(file.finish().await?)
                    };
                    let id = (stored.await)
                        .map_err(|err| failed(format!("cannot write file: {err}")))?;
                    (id.into_jj(), Some(contents.writes))
                }
                (None, Some(id)) => (id.clone(), None),
                (None, None) => (store.write_file(&path, &mut &[][..]).await?, None),
            };
            Ok(Written {
                ino: *ino,
                version: *version,
                value: TreeValue::File {
                    id,
                    executable: *executable,
                    copy_id: copy_id.clone(),
                },
                writes,
            })
        }
        Plan::Link {
            ino,
            version,
            target,
        } => Ok(Written {
            ino: *ino,
            version: *version,
            value: TreeValue::Symlink(store.write_symlink(&path, target).await?),
            writes: None,
        }),
        Plan::Value(_) | Plan::Skip | Plan::Dir(_) => unreachable!("nothing to write"),
    }
}

/// Collects the tree entries that differ from what the directories were
/// loaded from.
struct Emit<'a> {
    store: &'a Arc<Store>,
    written: &'a HashMap<Ino, Written>,
    overrides: Vec<(RepoPathBuf, MergedTreeValue)>,
    /// Every directory visited: inode, version and path.
    dirs: Vec<(Ino, u64, RepoPathBuf)>,
}

impl Emit<'_> {
    /// Visits `plan`, the root directory, and the changed directories below
    /// it. `origin` is what the tree being built on has at the root.
    async fn dirs<B>(&mut self, plan: &DirPlan<B>, origin: MergedTreeValue) -> BackendResult<()> {
        let mut pending = vec![(plan, RepoPathBuf::root(), origin)];
        while let Some((plan, path, origin)) = pending.pop() {
            if plan.tree != origin {
                // A directory that was moved here, or a new one: start from
                // what it was loaded from rather than what the path held.
                let base = if plan.tree.is_tree() {
                    plan.tree.clone()
                } else {
                    Merge::absent()
                };
                self.overrides.push((path.clone(), base));
            }
            self.dirs.push((plan.ino, plan.version, path.clone()));
            let mut before = load_entries(self.store, &path, &plan.tree).await?;
            for (name, child) in &plan.children {
                let was = before.remove(name).unwrap_or_else(Merge::absent);
                let Ok(component) = RepoPathComponent::new(name) else {
                    continue;
                };
                let child_path = path.join(component);
                let now = match child {
                    Plan::Skip => continue,
                    Plan::Value(value) => value.clone(),
                    Plan::File { ino, .. } | Plan::Link { ino, .. } => {
                        Merge::resolved(Some(self.written[ino].value.clone()))
                    }
                    Plan::Dir(dir) => {
                        pending.push((dir, child_path, was));
                        continue;
                    }
                };
                if now != was {
                    self.overrides.push((child_path, now));
                }
            }
            for name in before.keys() {
                if let Ok(component) = RepoPathComponent::new(name) {
                    self.overrides.push((path.join(component), Merge::absent()));
                }
            }
        }
        Ok(())
    }
}

impl<B: garnet_core::RepositoryExt> Filesystem<B> {
    /// Marks nodes that are waiting for their first snapshot as local if
    /// the ignore rules now cover them. The rules may have been written
    /// after the files, and jj, too, decides when it snapshots.
    async fn skip_ignored(&self) {
        let untracked: Vec<_> = {
            let state = self.state.lock().unwrap();
            let new = |ino: &Ino| {
                let node = state.inodes.get(ino)?;
                let directory = match &node.kind {
                    Kind::Dir(dir) if !dir.tree.is_tree() => true,
                    Kind::File(file) if file.id.is_none() => false,
                    Kind::Link(link) if link.id.is_none() => false,
                    _ => return None,
                };
                (!node.local).then_some((*ino, node.parent?, node.name.clone(), directory))
            };
            state.dirty.iter().filter_map(new).collect()
        };
        for (ino, parent, name, directory) in untracked {
            if !self
                .ignored(parent, &name, directory)
                .await
                .unwrap_or(false)
            {
                continue;
            }
            let mut state = self.state.lock().unwrap();
            if let Some(node) = state.inodes.get_mut(&ino)
                && node.parent == Some(parent)
                && node.name == name
            {
                node.local = true;
                state.dirty.remove(&ino);
            }
        }
    }

    /// Writes the changes made through the mount to the store and returns
    /// the resulting tree, which becomes the base. Nothing is written when
    /// nothing changed.
    pub async fn snapshot(&self) -> BackendResult<MergedTree> {
        let _serial = self.serial.lock().await;
        self.skip_ignored().await;
        let (plan, planned, visible, generation, raw) = {
            let mut state = self.state.lock().unwrap();
            let mut changed = HashSet::new();
            let mut planned = Vec::new();
            for ino in state.dirty.iter().copied().collect::<Vec<_>>() {
                match state.chain(ino) {
                    Some(chain) if !state.is_local(ino) => {
                        planned.push((ino, state.inodes[&ino].version));
                        changed.extend(chain);
                    }
                    _ => {
                        state.dirty.remove(&ino);
                    }
                }
            }
            let plan = if changed.is_empty() {
                None
            } else {
                state.plan(ROOT_INO, &changed)
            };
            let Some(plan) = plan else {
                state.base = state.visible.clone();
                return Ok(state.base.clone());
            };
            (
                plan,
                planned,
                state.visible.clone(),
                state.generation,
                state.raw.clone(),
            )
        };
        let store = visible.store().clone();

        let mut files = Vec::new();
        pending(&plan, &RepoPathBuf::root(), &mut files);
        let written: HashMap<Ino, Written> = futures::stream::iter(files)
            .map(|(path, plan)| write(&store, raw.as_ref(), path, plan))
            .buffer_unordered(store.concurrency().max(1))
            .map_ok(|written| (written.ino, written))
            .try_collect()
            .await?;

        let mut emit = Emit {
            store: &store,
            written: &written,
            overrides: Vec::new(),
            dirs: Vec::new(),
        };
        emit.dirs(&plan, root_value(&visible)).await?;
        let Emit {
            overrides, dirs, ..
        } = emit;
        let mut builder = MergedTreeBuilder::new(visible);
        for (path, value) in overrides {
            if value.is_tree() && !value.is_resolved() {
                return Err(failed(format!(
                    "cannot record the conflicted directory at {path:?} under a new path"
                )));
            }
            builder
                .set_or_remove_merge(path, value)
                .map_err(|err| failed(err.to_string()))?;
        }
        let tree = builder.write_tree().await?;

        // What each visited directory is in the new tree.
        let mut trees = Vec::with_capacity(dirs.len());
        for (ino, version, path) in dirs {
            let value = if path.is_root() {
                root_value(&tree)
            } else {
                tree.path_value(&path).await?
            };
            let value = if value.is_tree() {
                value
            } else {
                Merge::absent()
            };
            trees.push((ino, version, value));
        }

        let mut state = self.state.lock().unwrap();
        if state.generation != generation {
            // The mount was pointed elsewhere; the tree is still what was
            // written.
            return Ok(tree);
        }
        for written in written.into_values() {
            let Some(node) = state.inodes.get_mut(&written.ino) else {
                continue;
            };
            if node.version != written.version {
                continue;
            }
            match (&mut node.kind, written.value) {
                (Kind::File(file), TreeValue::File { id, .. }) => {
                    let current = match (&file.data, written.writes) {
                        (Some(data), Some(writes)) => data.unchanged_since(writes),
                        (Some(_), None) => false,
                        (None, _) => true,
                    };
                    if !current {
                        continue;
                    }
                    file.id = Some(id);
                    file.blob = None;
                    file.data = None;
                }
                (Kind::Link(link), TreeValue::Symlink(id)) => link.id = Some(id as SymlinkId),
                _ => continue,
            }
        }
        for (ino, version, value) in trees {
            let Some(node) = state.inodes.get_mut(&ino) else {
                continue;
            };
            if node.version != version {
                continue;
            }
            if let Kind::Dir(dir) = &mut node.kind {
                dir.tree = value;
            }
        }
        // A node is clean again unless it changed while the snapshot ran.
        let mut cleaned = Vec::new();
        for (ino, version) in planned {
            let current = state.inodes.get(&ino).is_none_or(|node| {
                node.version == version
                    && match &node.kind {
                        Kind::File(file) => file.data.is_none() && file.id.is_some(),
                        Kind::Link(link) => link.id.is_some(),
                        Kind::Dir(_) | Kind::Other(_) => true,
                    }
            });
            if current {
                state.dirty.remove(&ino);
                cleaned.push(ino);
            }
        }
        state.visible = tree.clone();
        state.base = tree.clone();
        for ino in cleaned {
            state.release(ino);
        }
        Ok(tree)
    }
}
