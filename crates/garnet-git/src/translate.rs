//! Translation between native records and Git objects. Only the adapter knows
//! the external hash width. Traversal is parent-first and never retains commit
//! bodies for the entire history.
use crate::{
    GitBridge,
    scratch::format_name,
    sync::{FetchStats, GitSyncError, Uploader, other},
};
use garnet_store::{
    content_archive::TreeRecord,
    gitfmt::{self, GitTreeEntry, Oid, StoredTree},
    native::{Extension, NativeCommit},
    odb::Kind,
};
use git2::{ObjectFormat, ObjectType, Oid as GitId, Repository};
use jj_lib::object_id::ObjectId as _;
use pollster::block_on;
use std::collections::HashMap;

type Result<T> = std::result::Result<T, GitSyncError>;
const EMBED: &[u8] = b"garnet-native-v1";
fn decode_hex(data: &[u8]) -> Option<Vec<u8>> {
    if data.len() % 2 != 0 {
        return None;
    }
    data.chunks_exact(2)
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok())
        .collect()
}
/// With unstable-sha256, git2 0.21's Hash hashes the full backing array,
/// including unused SHA-1 padding. Normalize before using OIDs as hash keys.
pub(crate) fn key_oid(id: GitId) -> GitId {
    GitId::from_bytes(id.as_bytes()).expect("libgit2 returned a valid object ID")
}
fn gitlink(id: GitId) -> Oid {
    let mut out = [0; 32];
    out[..id.as_bytes().len()].copy_from_slice(id.as_bytes());
    out
}

struct Import<'a> {
    bridge: &'a GitBridge,
    repo: &'a Repository,
    objects: git2::Odb<'a>,
    uploader: Uploader,
    contents: HashMap<GitId, (Oid, u64)>,
    commits: HashMap<GitId, Oid>,
    stats: FetchStats,
}
impl Import<'_> {
    fn tree(&mut self, id: GitId, depth: usize, base: Option<(GitId, Oid)>) -> Result<Oid> {
        if let Some((git, native)) = base
            && git == id
        {
            return Ok(native);
        }
        if let Some((id, _)) = self.contents.get(&id) {
            return Ok(*id);
        }
        if depth > 1024 {
            return Err(other("tree nesting too deep"));
        }
        let tree = self.repo.find_tree(id)?;
        let mut previous = HashMap::new();
        if let Some((old_git, old_native)) = base {
            let old_tree = self.repo.find_tree(old_git)?;
            let stored = block_on(self.bridge.store.read_tree(&old_native))?
                .ok_or_else(|| other("missing base tree"))?;
            for ((entry, size), g) in stored.entries()?.into_iter().zip(old_tree.iter()) {
                if entry.name == g.name_bytes() {
                    previous.insert(entry.name, (g.id(), entry.oid, entry.mode, size));
                }
            }
        }
        let mut entries = Vec::with_capacity(tree.len());
        for entry in tree.iter() {
            let mode = match entry.filemode_raw() as u32 {
                gitfmt::MODE_SUBMODULE if entry.id().as_bytes().len() == 20 => {
                    gitfmt::MODE_SHA1_SUBMODULE
                }
                mode => mode,
            };
            let key = key_oid(entry.id());
            let old = previous.get(entry.name_bytes()).copied();
            let (oid, size) = if let Some((g, n, m, s)) = old
                && g == key
                && m == mode
            {
                (n, s)
            } else {
                match mode {
                    gitfmt::MODE_TREE => (
                        self.tree(
                            key,
                            depth + 1,
                            old.filter(|v| v.2 == mode).map(|v| (v.0, v.1)),
                        )?,
                        None,
                    ),
                    gitfmt::MODE_SUBMODULE | gitfmt::MODE_SHA1_SUBMODULE => (gitlink(key), None),
                    _ => {
                        let (b, len) = match self.contents.get(&key) {
                            Some(pair) => *pair,
                            None => {
                                let object = self.objects.read(key)?;
                                let data = object.data();
                                let len = data.len() as u64;
                                let oid = gitfmt::hash_object("blob", data);
                                self.uploader.add(Kind::Blob, oid, len, data.into())?;
                                self.contents.insert(key, (oid, len));
                                self.stats.blobs += 1;
                                (oid, len)
                            }
                        };
                        (b, Some(len))
                    }
                }
            };
            entries.push(garnet_store::content_archive::TreeEntry {
                oid,
                mode,
                name: entry.name_bytes().into(),
                size: (mode & 0o170000 == 0o100000).then_some(size).flatten(),
            });
        }
        let record = TreeRecord::from_entries(entries);
        let oid = record.id();
        if !record.entries.is_empty() {
            let bytes = record.encode_record()?;
            self.uploader
                .add(Kind::Tree, oid, bytes.len() as u64, bytes.to_vec())?;
        }
        self.contents.insert(id, (oid, 0));
        self.stats.trees += 1;
        Ok(oid)
    }
}
/// Preserve the non-reference headers, including their byte spelling and
/// ordering. Normal ident lines are derived from the typed native fields.
fn plain_commit(data: &[u8], source: GitId, parents: Vec<Oid>, tree: Oid) -> Result<NativeCommit> {
    let end = data
        .windows(2)
        .position(|w| w == b"\n\n")
        .ok_or_else(|| other("missing Git header terminator"))?;
    let mut lines = data[..end].split(|b| *b == b'\n').peekable();
    if !lines.next().is_some_and(|l| l.starts_with(b"tree ")) {
        return Err(other("missing Git tree"));
    }
    while lines.peek().is_some_and(|l| l.starts_with(b"parent ")) {
        lines.next();
    }
    let mut headers = vec![];
    let mut author = None;
    let mut committer = None;
    for line in lines {
        if line.starts_with(b" ") {
            let h: &mut Extension = headers
                .last_mut()
                .ok_or_else(|| other("invalid Git continuation"))?;
            h.value.push(b'\n');
            h.value.extend(line);
            continue;
        }
        let pos = line
            .iter()
            .position(|b| *b == b' ')
            .ok_or_else(|| other("invalid Git header"))?;
        let (key, v) = (&line[..pos], &line[pos + 1..]);
        match key {
            b"author" if author.is_none() => author = Some(gitfmt::signature_from_git(v)),
            b"committer" if committer.is_none() => committer = Some(gitfmt::signature_from_git(v)),
            _ => {}
        }
        headers.push(Extension {
            namespace: "git".into(),
            key: key.into(),
            value: v.into(),
        });
    }
    let author = author.ok_or_else(|| other("missing Git author"))?;
    let committer = committer.ok_or_else(|| other("missing Git committer"))?;
    for (key, identity) in [
        (b"author".as_slice(), &author),
        (b"committer".as_slice(), &committer),
    ] {
        if let Some(h) = headers.iter_mut().find(|h| h.key == key)
            && h.value == gitfmt::signature_to_git(identity)
        {
            h.namespace = "git-ident".into();
            h.value.clear();
        }
    }
    Ok(NativeCommit {
        parents,
        trees: vec![tree],
        labels: vec![String::new()],
        change_id: gitfmt::synthetic_change_id(source.as_bytes())
            .as_bytes()
            .try_into()
            .unwrap(),
        author: (&author).into(),
        committer: (&committer).into(),
        headers,
        message: data[end + 2..].into(),
        signature: None,
    })
}
fn render(c: &NativeCommit, tree: GitId, parents: &[GitId]) -> Result<Vec<u8>> {
    let mut out = vec![];
    let mut line = |k: &[u8], v: &[u8]| {
        out.extend(k);
        out.push(b' ');
        out.extend(v);
        out.push(b'\n');
    };
    line(b"tree", tree.to_string().as_bytes());
    for p in parents {
        line(b"parent", p.to_string().as_bytes())
    }
    if !c.headers.is_empty()
        && c.headers
            .iter()
            .all(|h| matches!(h.namespace.as_str(), "git" | "git-ident"))
        && c.trees.len() == 1
    {
        let mut plain = out.clone();
        for h in &c.headers {
            plain.extend(&h.key);
            plain.push(b' ');
            match (h.namespace.as_str(), h.key.as_slice()) {
                ("git-ident", b"author") => {
                    plain.extend(gitfmt::signature_to_git(&c.author.to_jj()))
                }
                ("git-ident", b"committer") => {
                    plain.extend(gitfmt::signature_to_git(&c.committer.to_jj()))
                }
                _ => plain.extend(&h.value),
            }
            plain.push(b'\n')
        }
        plain.push(b'\n');
        plain.extend(&c.message);
        let fmt = if tree.as_bytes().len() == 20 {
            ObjectFormat::Sha1
        } else {
            ObjectFormat::Sha256
        };
        let git = GitId::hash_object_ext(ObjectType::Commit, &plain, fmt)?;
        if plain_commit(&plain, git, c.parents.clone(), c.trees[0])
            .is_ok_and(|decoded| decoded == *c)
        {
            return Ok(plain);
        }
    }
    let mut line = |k: &[u8], v: &[u8]| {
        out.extend(k);
        out.push(b' ');
        out.extend(v);
        out.push(b'\n');
    };
    line(b"author", &gitfmt::signature_to_git(&c.author.to_jj()));
    line(
        b"committer",
        &gitfmt::signature_to_git(&c.committer.to_jj()),
    );
    line(
        b"change-id",
        jj_lib::backend::ChangeId::from_bytes(&c.change_id)
            .reverse_hex()
            .as_bytes(),
    );
    line(EMBED, gitfmt::hex(&c.encode()?).as_bytes());
    out.push(b'\n');
    out.extend(&c.message);
    Ok(out)
}
pub(crate) fn import(
    bridge: &GitBridge,
    repo: &Repository,
    tips: &[GitId],
) -> Result<(HashMap<GitId, Oid>, FetchStats)> {
    let fmt = format_name(repo.object_format());
    let mut imp = Import {
        bridge,
        repo,
        objects: repo.odb()?,
        uploader: Uploader::new(bridge.store.clone()),
        contents: HashMap::new(),
        commits: HashMap::new(),
        stats: FetchStats::default(),
    };
    let mut boundary = HashMap::new();
    let mut pending = Vec::new();
    let publish = |imp: &mut Import, pending: &mut Vec<(GitId, Oid)>| -> Result<()> {
        imp.uploader.flush()?;
        for (git, native) in pending.drain(..) {
            block_on(
                bridge
                    .aliases
                    .register("git", fmt, &git.to_string(), &native),
            )?;
        }
        Ok(())
    };
    let mut stack: Vec<_> = tips.iter().map(|id| (*id, false)).collect();
    while let Some((id, expanded)) = stack.pop() {
        if imp.commits.contains_key(&id) {
            continue;
        }
        if !expanded {
            if let Some(mapped) = block_on(bridge.aliases.resolve("git", fmt, &id.to_string()))? {
                boundary.insert(id, mapped);
                imp.commits.insert(id, mapped);
                continue;
            }
        }
        let commit = repo.find_commit(id)?;
        let git_parents: Vec<_> = commit.parent_ids().map(key_oid).collect();
        if !expanded {
            stack.push((id, true));
            stack.extend(
                git_parents
                    .iter()
                    .filter(|p| !imp.commits.contains_key(p))
                    .map(|p| (*p, false)),
            );
            continue;
        }
        let mut parents: Vec<_> = git_parents.iter().map(|p| imp.commits[p]).collect();
        if parents.is_empty() {
            parents.push([0; 32]);
        }
        let base = if let Some((g, n)) = git_parents.first().and_then(|p| boundary.get_key_value(p))
        {
            let data = block_on(bridge.store.map_commit(n))?
                .ok_or_else(|| other("missing aliased commit"))?;
            let c = NativeCommit::decode(&data)?;
            (c.trees.len() == 1)
                .then(|| repo.find_commit(*g).map(|p| (p.tree_id(), c.trees[0])))
                .transpose()?
        } else {
            None
        };
        let tree = imp.tree(key_oid(commit.tree_id()), 0, base)?;
        let obj = imp.objects.read(id)?;
        let mut c = plain_commit(obj.data(), id, parents.clone(), tree)?;
        if let Some(bytes) = c
            .headers
            .iter()
            .find(|h| h.key == EMBED)
            .and_then(|h| decode_hex(&h.value))
            && let Ok(native) = NativeCommit::decode(&bytes)
        {
            // Only recognize our extension when the whole Git projection agrees.
            let jj = native.to_jj()?;
            let expected_tree = if native.trees.len() == 1 {
                native.trees[0]
            } else {
                imp.uploader.flush()?;
                block_on(conflict_tree(&bridge.store, &jj.root_tree)).map_err(other)?
            };
            if native.parents == parents
                && expected_tree == tree
                && render(&native, commit.tree_id(), &git_parents)? == obj.data()
            {
                c = native;
            }
        }
        drop(obj);
        let data = c.encode()?;
        let mapped = NativeCommit::id(&data);
        imp.uploader
            .add(Kind::Commit, mapped, data.len() as u64, data)?;
        pending.push((id, mapped));
        if pending.len() >= 1024 {
            publish(&mut imp, &mut pending)?;
        }
        imp.commits.insert(id, mapped);
        imp.stats.commits += 1;
    }
    publish(&mut imp, &mut pending)?;
    Ok((imp.commits, imp.stats))
}

pub(crate) struct Export<'a> {
    bridge: &'a GitBridge,
    odb: git2::Odb<'a>,
    fmt: ObjectFormat,
    trees: HashMap<Oid, GitId>,
    blobs: HashMap<Oid, GitId>,
    commits: HashMap<Oid, GitId>,
}
impl<'a> Export<'a> {
    pub fn new(bridge: &'a GitBridge, repo: &'a Repository) -> Result<Self> {
        Ok(Self {
            bridge,
            odb: repo.odb()?,
            fmt: repo.object_format(),
            trees: HashMap::new(),
            blobs: HashMap::new(),
            commits: HashMap::new(),
        })
    }
    fn tree(&mut self, id: Oid) -> Result<GitId> {
        if let Some(g) = self.trees.get(&id) {
            return Ok(*g);
        }
        let mut body = vec![];
        let stored = block_on(self.bridge.store.read_tree(&id))?
            .ok_or_else(|| other("missing Garnet tree"))?;
        for (entry, _) in stored.entries()? {
            let g = match entry.mode {
                gitfmt::MODE_TREE => self.tree(entry.oid)?,
                gitfmt::MODE_SUBMODULE | gitfmt::MODE_SHA1_SUBMODULE => {
                    if (entry.mode == gitfmt::MODE_SHA1_SUBMODULE)
                        != (self.fmt == ObjectFormat::Sha1)
                    {
                        return Err(other(
                            "cannot translate an external submodule ID between Git object formats",
                        ));
                    }
                    let len = if self.fmt == ObjectFormat::Sha1 {
                        20
                    } else {
                        32
                    };
                    git2::Oid::from_bytes(&entry.oid[..len])?
                }
                _ => {
                    if let Some(id) = self.blobs.get(&entry.oid) {
                        *id
                    } else {
                        let bytes = block_on(self.bridge.store.read_kind(&entry.oid, Kind::Blob))?
                            .ok_or_else(|| other("missing Garnet blob"))?;
                        let g = self.odb.write(ObjectType::Blob, &bytes)?;
                        self.blobs.insert(entry.oid, g);
                        g
                    }
                }
            };
            let mode = if entry.mode == gitfmt::MODE_SHA1_SUBMODULE {
                gitfmt::MODE_SUBMODULE
            } else {
                entry.mode
            };
            body.extend(format!("{mode:o} ").bytes());
            body.extend(entry.name);
            body.push(0);
            body.extend(g.as_bytes());
        }
        let git = self.odb.write(ObjectType::Tree, &body)?;
        self.trees.insert(id, git);
        Ok(git)
    }
    pub fn commit(&mut self, id: Oid) -> Result<GitId> {
        let fmt = format_name(self.fmt);
        let mut stack = vec![(id, false)];
        while let Some((n, expanded)) = stack.pop() {
            if self.commits.contains_key(&n) {
                continue;
            }
            if !expanded && let Some(key) = block_on(self.bridge.aliases.reverse("git", fmt, &n))? {
                let g = GitId::from_str_ext(&key, self.fmt)?;
                if self.odb.exists(g) {
                    self.commits.insert(n, g);
                    continue;
                }
            }
            let data = block_on(self.bridge.store.map_commit(&n))?
                .ok_or_else(|| other("missing Garnet commit"))?;
            let c = NativeCommit::decode(&data)?;
            if !expanded {
                stack.push((n, true));
                stack.extend(
                    c.parents
                        .iter()
                        .filter(|p| **p != [0; 32])
                        .map(|p| (*p, false)),
                );
                continue;
            }
            let root = if c.trees.len() == 1 {
                c.trees[0]
            } else {
                block_on(conflict_tree(&self.bridge.store, &c.to_jj()?.root_tree)).map_err(other)?
            };
            let tree = self.tree(root)?;
            let parents = c
                .parents
                .iter()
                .filter(|p| **p != [0; 32])
                .map(|p| self.commits[p])
                .collect::<Vec<_>>();
            let g = self
                .odb
                .write(ObjectType::Commit, &render(&c, tree, &parents)?)?;
            block_on(
                self.bridge
                    .aliases
                    .cache_reverse("git", fmt, &g.to_string(), &n),
            )?;
            self.commits.insert(n, g);
        }
        Ok(self.commits[&id])
    }
}

/// Writes the tree git should show for a conflicted commit: the first
/// side's files plus `.jjconflict-*` subtrees that keep every term
/// reachable.
async fn conflict_tree(
    store: &garnet_store::odb::Odb,
    conflict: &jj_lib::merge::Merge<jj_lib::backend::TreeId>,
) -> Result<Oid> {
    let mut entries: Vec<(GitTreeEntry, Option<u64>)> = Vec::new();
    let named = conflict
        .removes()
        .enumerate()
        .map(|(i, id)| (format!(".jjconflict-base-{i}"), id))
        .chain(
            conflict
                .adds()
                .enumerate()
                .map(|(i, id)| (format!(".jjconflict-side-{i}"), id)),
        );
    for (name, id) in named {
        let entry = GitTreeEntry {
            mode: gitfmt::MODE_TREE,
            name: name.into_bytes(),
            oid: gitfmt::oid_from_slice(id.as_bytes())?,
        };
        entries.push((entry, None));
    }
    let readme = gitfmt::JJ_CONFLICT_README.as_bytes();
    let readme_id = store.write_blob(readme).await?;
    entries.push((
        GitTreeEntry {
            mode: gitfmt::MODE_FILE,
            name: gitfmt::JJ_CONFLICT_README_FILE_NAME.into(),
            oid: readme_id,
        },
        Some(readme.len() as u64),
    ));
    let first_id = conflict.first();
    let first = store
        .read_tree(&gitfmt::oid_from_slice(first_id.as_bytes())?)
        .await?
        .ok_or_else(|| other("missing conflict term"))?;
    for (entry, size) in first.entries()? {
        if !entry.name.starts_with(b".jjconflict")
            && entry.name != gitfmt::JJ_CONFLICT_README_FILE_NAME.as_bytes()
        {
            entries.push((entry, size));
        }
    }
    store
        .write_tree(&StoredTree::from_entries(entries))
        .await
        .map_err(Into::into)
}
