//! Git object conversion through jj's Store. Only external IDs are cached as aliases.
use crate::{
    GitBridge,
    scratch::format_name,
    sync::{FetchStats, GitSyncError, other},
};
use garnet_store::git_projection::{ALIASES, render};
use garnet_store::{
    gitfmt::{self, Oid},
    native::{Metadata, Revision},
};
use gix::{
    ObjectId as GitId, Repository,
    bstr::ByteSlice as _,
    objs::{Kind as ObjectType, Write as _},
};
use jj_lib::{
    backend::{self, CommitId, CopyId, TreeId, TreeValue},
    merge::Merge,
    object_id::ObjectId as _,
    repo_path::{RepoPath, RepoPathComponentBuf},
};
use pollster::block_on;
use std::collections::HashMap;

type Result<T> = std::result::Result<T, GitSyncError>;
fn id32(id: &CommitId) -> Result<Oid> {
    Ok(gitfmt::oid_from_slice(id.as_bytes())?)
}
fn timestamp(s: gix::actor::SignatureRef<'_>) -> Result<backend::Timestamp> {
    let time = s.time()?;
    Ok(backend::Timestamp {
        timestamp: backend::MillisSinceEpoch(
            time.seconds
                .checked_mul(1000)
                .ok_or_else(|| other("timestamp out of range"))?,
        ),
        tz_offset: time.offset / 60,
    })
}
fn ident(s: gix::actor::SignatureRef<'_>) -> Result<backend::Signature> {
    Ok(backend::Signature {
        name: s.name.to_str().map_err(other)?.into(),
        email: s.email.to_str().map_err(other)?.into(),
        timestamp: timestamp(s)?,
    })
}
struct Import<'a, R> {
    bridge: &'a GitBridge<R>,
    settings: &'a jj_lib::settings::UserSettings,
    git: &'a Repository,
    trees: HashMap<GitId, TreeId>,
    stats: FetchStats,
}
impl<
    R: garnet_store::native::NativeBackend
        + garnet_core::AliasStore<RecordId = garnet_store::RecordId>,
> Import<'_, R>
{
    fn tree(
        &mut self,
        id: GitId,
        path: &RepoPath,
        depth: usize,
        base: Option<(GitId, TreeId)>,
    ) -> Result<TreeId> {
        if let Some((g, n)) = &base
            && *g == id
        {
            return Ok(n.clone());
        }
        if let Some(n) = self.trees.get(&id) {
            return Ok(n.clone());
        }
        if depth > 1024 {
            return Err(other("tree nesting too deep"));
        }
        let tree = self.git.find_tree(id)?;
        let mut entries = Vec::new();
        let mut canonical = Vec::new();
        let base_id = base.as_ref().map(|(_, n)| n.clone());
        let previous = base
            .map(|(g, n)| -> Result<_> {
                Ok((
                    self.git.find_tree(g)?,
                    block_on(self.bridge.store.get_tree(path.to_owned(), &n)).map_err(other)?,
                ))
            })
            .transpose()?;
        for e in tree.iter() {
            let e = e?;
            let name = RepoPathComponentBuf::new(
                std::str::from_utf8(e.filename().as_bytes()).map_err(other)?,
            )
            .map_err(other)?;
            let child = path.join(&name);
            let mode = u32::from(e.mode().value());
            let oid = e.object_id();
            gix::validate::path::component(e.filename(), None, Default::default())
                .map_err(other)?;
            let old = previous.as_ref().and_then(|(g, n)| {
                Some((
                    g.find_entry(name.as_internal_str())?,
                    n.data().value(&name)?,
                ))
            });
            let value = if let Some((ref prev, v)) = old
                && prev.object_id() == oid
                && u32::from(prev.mode().value()) == mode
            {
                v.clone()
            } else {
                match mode {
                    0o040000 => TreeValue::Tree(self.tree(
                        oid,
                        &child,
                        depth + 1,
                        old.and_then(|(g, v)| match v {
                            TreeValue::Tree(t) => Some((g.object_id(), t.clone())),
                            _ => None,
                        }),
                    )?),
                    0o160000 => TreeValue::GitSubmodule(CommitId::from_bytes(oid.as_bytes())),
                    0o100644 | 0o100755 | 0o120000 => {
                        let blob = self.git.find_blob(oid)?;
                        self.stats.blobs += 1;
                        if mode == 0o120000 {
                            let target = std::str::from_utf8(blob.data.as_slice())
                                .map_err(|_| other("non-UTF-8 symlink target"))?;
                            TreeValue::Symlink(
                                block_on(self.bridge.store.write_symlink(&child, target))
                                    .map_err(other)?,
                            )
                        } else {
                            TreeValue::File {
                                id: {
                                    use futures::AsyncWriteExt as _;
                                    use garnet_core::{FileWriter as _, JjId};
                                    let like = old.and_then(|(_, v)| match v {
                                        TreeValue::File { id, .. } => {
                                            Some(JjId::from_jj(id.clone()))
                                        }
                                        _ => None,
                                    });
                                    let size = Some(blob.data.len() as u64);
                                    block_on(async {
                                        let objects = &self.bridge.objects;
                                        let mut file =
                                            objects.write_file(&child, like.as_ref(), size).await?;
                                        file.write_all(&blob.data).await?;
                                        Ok::<_, garnet_core::Error>(file.finish().await?.into_jj())
                                    })
                                    .map_err(other)?
                                },
                                executable: mode == 0o100755,
                                copy_id: CopyId::placeholder(),
                            }
                        }
                    }
                    _ => return Err(other(format!("unrepresentable Git file mode {mode:o}"))),
                }
            };
            let mut key = e.filename().as_bytes().to_vec();
            if mode == 0o040000 {
                key.push(b'/');
            }
            let mut bytes = format!("{mode:o} ").into_bytes();
            bytes.extend(e.filename().as_bytes());
            bytes.push(0);
            bytes.extend(oid.as_bytes());
            canonical.push((key, bytes));
            entries.push((name, value));
        }
        canonical.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        let raw = canonical
            .into_iter()
            .flat_map(|(_, bytes)| bytes)
            .collect::<Vec<_>>();
        if gix::objs::compute_hash(self.git.object_hash(), ObjectType::Tree, &raw)? != id {
            return Err(other(format!("tree {id} cannot be reproduced exactly")));
        }
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        if entries.windows(2).any(|e| e[0].0 == e[1].0) {
            return Err(other("duplicate tree entry"));
        }
        let tree = backend::Tree::from_sorted_entries(entries);
        let result = if let Some(base) = base_id {
            block_on(self.bridge.objects.write_tree(
                path,
                garnet_core::Tree::<R>::from_jj(&tree),
                Some(&garnet_core::JjId::from_jj(base)),
            ))
            .map(garnet_core::JjId::into_jj)
            .map_err(other)?
        } else {
            block_on(self.bridge.store.write_tree(path, tree))
                .map_err(other)?
                .id()
                .clone()
        };
        self.trees.insert(id, result.clone());
        self.stats.trees += 1;
        Ok(result)
    }
    fn restore_conflict(&self, id: GitId, c: &mut backend::Commit) -> Result<()> {
        let git_tree = self.git.find_tree(id)?;
        let Some(readme) = git_tree.find_entry(gitfmt::JJ_CONFLICT_README_FILE_NAME) else {
            return Ok(());
        };
        if u32::from(readme.mode().value()) != 0o100644 {
            return Ok(());
        }
        let Some(labels) = gitfmt::conflict_labels(&self.git.find_blob(readme.object_id())?.data)
        else {
            return Ok(());
        };
        let t = block_on(
            self.bridge
                .store
                .get_tree(RepoPath::root().to_owned(), c.root_tree.first()),
        )
        .map_err(other)?;
        let mut terms = Vec::new();
        for i in 0..t.data().entries().count() {
            let name = if i % 2 == 0 {
                format!(".jjconflict-side-{}", i / 2)
            } else {
                format!(".jjconflict-base-{}", i / 2)
            };
            let name = RepoPathComponentBuf::new(name).map_err(other)?;
            let Some(TreeValue::Tree(tree)) = t.data().value(&name) else {
                break;
            };
            terms.push(tree.clone());
        }
        if terms.len() < 3
            || terms.len() % 2 != 1
            || !(labels.len() == terms.len() || labels == [""])
        {
            return Ok(());
        }
        let mut conflict = c.clone();
        conflict.root_tree = Merge::from_vec(terms);
        conflict.conflict_labels = Merge::from_vec(labels);
        let mut projector = garnet_store::git_projection::Projector::new(
            self.bridge.store.backend(),
            self.bridge.objects.as_ref(),
            self.git.object_hash(),
            None,
        );
        if projector.root_tree(&conflict)? == id {
            *c = conflict;
        }
        Ok(())
    }
    fn commit(
        &mut self,
        id: GitId,
        parents: Vec<CommitId>,
        gp: &[GitId],
        base: Option<(GitId, TreeId)>,
    ) -> Result<Oid> {
        let git = self.git.find_commit(id)?;
        let tree = self.tree(git.tree_id()?.detach(), RepoPath::root(), 0, base)?;
        let raw = &git.data;
        let end = raw
            .windows(2)
            .position(|w| w == b"\n\n")
            .ok_or_else(|| other("missing commit header terminator"))?;
        let message =
            std::str::from_utf8(&raw[end + 2..]).map_err(|_| other("non-UTF-8 commit message"))?;
        let mut committer = self.settings.signature();
        committer.timestamp = timestamp(git.committer()?)?;
        let mut c = backend::Commit {
            parents,
            predecessors: vec![],
            root_tree: Merge::resolved(tree),
            conflict_labels: Merge::resolved(String::new()),
            change_id: gitfmt::synthetic_change_id(id.as_bytes()),
            author: ident(git.author()?)?,
            committer,
            description: message.into(),
            secure_sig: None,
        };
        self.restore_conflict(git.tree_id()?.detach(), &mut c)?;
        let metadata = Metadata::from(&c);
        let mut native = Revision::from_jj(
            &c,
            garnet_store::native::metadata_id(&garnet_store::native::encode_metadata(&metadata)?),
        )?;
        crate::import_metadata::attach(
            &mut native,
            &c.author,
            &raw[..end],
            self.git.object_hash(),
        )?;
        let signer = self.bridge.store.signer();
        if !signer.can_sign() {
            return Err(other(
                "Git import requires a native signer; configure signing.backend and signing.key",
            ));
        }
        let sig = signer.sign(&native.signing_bytes()?, None).map_err(other)?;
        if sig.is_empty() {
            return Err(other("native signer returned an empty signature"));
        }
        native.signature = Some(sig);
        let written = block_on(
            self.bridge
                .store
                .write_commit(native.to_jj(&metadata)?, None),
        )
        .map_err(other)?;
        if render(
            self.bridge.objects.as_ref(),
            written.id(),
            written.store_commit(),
            git.tree_id()?.detach(),
            gp,
            self.git.object_hash(),
            Some(id),
        )?
        .as_slice()
            != raw.as_slice()
        {
            return Err(other("stored commit differs from Git source"));
        }
        id32(written.id())
    }
}
pub(crate) fn import<
    R: garnet_store::native::NativeBackend
        + garnet_core::AliasStore<RecordId = garnet_store::RecordId>,
>(
    bridge: &GitBridge<R>,
    repo: &Repository,
    settings: &jj_lib::settings::UserSettings,
    tips: &[GitId],
) -> Result<(HashMap<GitId, Oid>, FetchStats)> {
    let fmt = format_name(repo.object_hash());
    let mut imp = Import {
        bridge,
        git: repo,
        settings,
        trees: HashMap::new(),
        stats: FetchStats::default(),
    };
    let mut mapped = HashMap::new();
    let mut stack: Vec<_> = tips.iter().map(|id| (*id, false)).collect();
    while let Some((id, expanded)) = stack.pop() {
        if mapped.contains_key(&id) {
            continue;
        }
        if !expanded
            && let Some(n) = block_on(bridge.objects.resolve(ALIASES, fmt, &id.to_string()))?
        {
            match block_on(bridge.store.get_commit_async(&CommitId::from_bytes(&n))) {
                Ok(_) => {
                    mapped.insert(id, n);
                    continue;
                }
                Err(backend::BackendError::ObjectNotFound { .. }) => {}
                Err(e) => return Err(other(e)),
            }
        }
        let c = repo.find_commit(id)?;
        let gp: Vec<_> = c.parent_ids().map(|id| id.detach()).collect();
        if !expanded {
            stack.push((id, true));
            stack.extend(gp.into_iter().map(|p| (p, false)));
            continue;
        }
        let mut ps: Vec<_> = gp
            .iter()
            .map(|p| CommitId::from_bytes(&mapped[p]))
            .collect();
        let base = if let Some(g) = gp.first() {
            let prev = block_on(bridge.store.get_commit_async(&ps[0])).map_err(other)?;
            prev.tree_ids()
                .as_resolved()
                .cloned()
                .map(|n| {
                    repo.find_commit(*g)
                        .and_then(|c| Ok((c.tree_id()?.detach(), n)))
                })
                .transpose()?
        } else {
            ps.push(bridge.store.root_commit_id().clone());
            None
        };
        let n = imp
            .commit(id, ps, &gp, base)
            .map_err(|e| other(format!("Cannot import Git commit {id} losslessly: {e}")))?;
        block_on(
            bridge
                .objects
                .cache_reverse(ALIASES, fmt, &id.to_string(), &n),
        )?;
        mapped.insert(id, n);
        imp.stats.commits += 1;
    }
    Ok((mapped, imp.stats))
}
pub(crate) struct GitTarget<'a>(
    pub &'a Repository,
    pub Option<&'a std::collections::HashSet<GitId>>,
);
impl garnet_store::git_projection::Sink for GitTarget<'_> {
    fn write(&self, kind: ObjectType, data: &[u8]) -> garnet_core::Result<GitId> {
        Ok(self.0.objects.write_buf(kind, data)?)
    }
    fn read_commit(&self, id: GitId) -> garnet_core::Result<Vec<u8>> {
        Ok(self.0.find_commit(id)?.data.clone())
    }
    fn contains(&self, id: GitId) -> bool {
        self.1
            .map_or_else(|| self.0.has_object(id), |commits| commits.contains(&id))
    }
}
