//! Git object conversion through jj's Store. Only external IDs are cached as aliases.
use crate::{
    GitBridge,
    scratch::format_name,
    sync::{FetchStats, GitSyncError, other},
};
use garnet_store::git_projection::{ALIASES, Projector, render};
use garnet_store::{
    gitfmt::{self, Oid},
    native::NativeCommit,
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
fn ident(s: gix::actor::SignatureRef<'_>) -> Result<backend::Signature> {
    let time = s.time()?;
    Ok(backend::Signature {
        name: s.name.to_str().map_err(other)?.into(),
        email: s.email.to_str().map_err(other)?.into(),
        timestamp: backend::Timestamp {
            timestamp: backend::MillisSinceEpoch(
                time.seconds
                    .checked_mul(1000)
                    .ok_or_else(|| other("timestamp out of range"))?,
            ),
            tz_offset: time.offset / 60,
        },
    })
}
struct Import<'a> {
    bridge: &'a GitBridge,
    git: &'a Repository,
    trees: HashMap<GitId, TreeId>,
    stats: FetchStats,
}
impl Import<'_> {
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
                                id: block_on(self.bridge.store.write_file(
                                    &child,
                                    &mut futures::io::Cursor::new(blob.data.as_slice()),
                                ))
                                .map_err(other)?,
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
        let result = block_on(
            self.bridge
                .store
                .write_tree(path, backend::Tree::from_sorted_entries(entries)),
        )
        .map_err(other)?
        .id()
        .clone();
        self.trees.insert(id, result.clone());
        self.stats.trees += 1;
        Ok(result)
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
        let external_sig = git.signature()?.map(|(sig, data)| backend::SecureSig {
            sig: sig.as_bytes().to_vec(),
            data: data.to_bstring().to_vec(),
        });
        let unsigned = external_sig
            .as_ref()
            .map_or(raw.as_slice(), |s| s.data.as_slice());
        let end = unsigned
            .windows(2)
            .position(|w| w == b"\n\n")
            .ok_or_else(|| other("missing commit header terminator"))?;
        let message = std::str::from_utf8(&unsigned[end + 2..])
            .map_err(|_| other("non-UTF-8 commit message"))?;
        let c = if let Some(hex) = unsigned[..end]
            .split(|b| *b == b'\n')
            .find_map(|l| l.strip_prefix(b"garnet-native-v1 "))
        {
            if hex.len() % 2 != 0 {
                return Err(other("invalid embedded jj metadata"));
            }
            let bytes = hex
                .chunks_exact(2)
                .map(|p| {
                    u8::from_str_radix(std::str::from_utf8(p).map_err(other)?, 16).map_err(other)
                })
                .collect::<Result<Vec<_>>>()?;
            let mut c = NativeCommit::decode(&bytes)?.to_jj()?;
            if let Some(external) = external_sig {
                if c.secure_sig.is_some() {
                    return Err(other("multiple commit signatures"));
                }
                c.secure_sig = Some(external);
            }
            if c.parents != parents {
                return Err(other("embedded parents differ"));
            }
            if let Some(t) = c.root_tree.as_resolved() {
                if t != &tree {
                    return Err(other("embedded tree differs"));
                }
            } else {
                if Projector::new(
                    self.bridge.store.backend(),
                    self.bridge.aliases.as_ref(),
                    self.git.object_hash(),
                    None,
                )
                .root_tree(&c)?
                    != git.tree_id()?.detach()
                {
                    return Err(other("embedded conflict tree differs"));
                }
            }
            c
        } else {
            let mut change_id = gitfmt::synthetic_change_id(id.as_bytes());
            for line in unsigned[..end].split(|b| *b == b'\n') {
                if let Some(value) = line.strip_prefix(b"change-id ") {
                    change_id = std::str::from_utf8(value)
                        .ok()
                        .and_then(backend::ChangeId::try_from_reverse_hex)
                        .filter(|id| id.as_bytes().len() == self.bridge.store.change_id_length())
                        .ok_or_else(|| other("invalid change-id"))?;
                    continue;
                }
                let key = line.split(|b| *b == b' ').next().unwrap_or_default();
                if !matches!(key, b"tree" | b"parent" | b"author" | b"committer") {
                    return Err(other(format!(
                        "Git header {:?} cannot be reproduced from the jj commit",
                        String::from_utf8_lossy(key)
                    )));
                }
            }
            backend::Commit {
                parents,
                predecessors: vec![],
                root_tree: Merge::resolved(tree),
                conflict_labels: Merge::resolved(String::new()),
                change_id,
                author: ident(git.author()?)?,
                committer: ident(git.committer()?)?,
                description: message.into(),
                secure_sig: external_sig,
            }
        };
        if render(
            &c,
            git.tree_id()?.detach(),
            gp,
            self.git.object_hash(),
            Some(id),
        )?
        .as_slice()
            != raw.as_slice()
        {
            return Err(other(
                "commit headers or identities cannot be represented exactly by jj",
            ));
        }
        let written = block_on(self.bridge.store.write_commit(c, None)).map_err(other)?;
        let mut stored = written.store_commit().as_ref().clone();
        if let Some((data, sig)) =
            block_on(self.bridge.aliases.git_signature(&id32(written.id())?))?
        {
            stored.secure_sig = Some(backend::SecureSig { data, sig });
        }
        if render(
            &stored,
            git.tree_id()?.detach(),
            gp,
            self.git.object_hash(),
            Some(id),
        )?
        .as_slice()
            != raw.as_slice()
        {
            return Err(other("stored jj commit differs from source"));
        }
        id32(written.id())
    }
}
pub(crate) fn import(
    bridge: &GitBridge,
    repo: &Repository,
    tips: &[GitId],
) -> Result<(HashMap<GitId, Oid>, FetchStats)> {
    let fmt = format_name(repo.object_hash());
    let mut imp = Import {
        bridge,
        git: repo,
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
            && let Some(n) = block_on(bridge.aliases.resolve(ALIASES, fmt, &id.to_string()))?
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
                .aliases
                .cache_reverse(ALIASES, fmt, &id.to_string(), &n),
        )?;
        mapped.insert(id, n);
        imp.stats.commits += 1;
    }
    Ok((mapped, imp.stats))
}
pub(crate) struct GitTarget<'a>(pub &'a Repository);
impl garnet_store::git_projection::Sink for GitTarget<'_> {
    fn write(&self, kind: ObjectType, data: &[u8]) -> garnet_repo::Result<GitId> {
        Ok(self.0.objects.write_buf(kind, data)?)
    }
    fn contains(&self, id: GitId) -> bool {
        self.0.has_object(id)
    }
}
