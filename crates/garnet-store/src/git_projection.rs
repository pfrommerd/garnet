//! Git projection for exact import comparisons and object export.
use crate::{
    git_signing::{EMBED, Form, Projection},
    gitfmt::{self, Oid},
    native::NativeCommit,
};
use futures::AsyncReadExt as _;
use garnet_repo::{Result, records::CommitAliases};
use gix_hash::{Kind as Format, ObjectId as Id};
use gix_object::{Kind, WriteTo as _};
use jj_lib::{
    backend::{Backend, Commit, CommitId, FileId, TreeId, TreeValue},
    object_id::ObjectId as _,
    repo_path::RepoPath,
};
use pollster::block_on;
use std::collections::HashMap;

pub const ALIASES: &str = "git-jj-v1";
pub trait Sink {
    fn write(&self, kind: Kind, data: &[u8]) -> Result<Id>;
    fn contains(&self, id: Id) -> bool;
}

pub fn render(
    c: &Commit,
    tree: Id,
    parents: &[Id],
    fmt: Format,
    original: Option<Id>,
) -> Result<Vec<u8>> {
    let native = NativeCommit::from_jj(c)?;
    let mut proj = Projection {
        tree,
        parents: parents.to_vec(),
        form: Form::Plain,
    };
    let plain = proj.bytes(&native)?;
    if let Some(sig) = c
        .secure_sig
        .as_ref()
        .filter(|s| s.data.starts_with(b"tree "))
    {
        let plain_end = plain.len() - c.description.len() - 1;
        let recipe = Projection::from_bytes(&sig.data, &native)?;
        if recipe.tree != tree || recipe.parents != parents {
            return Err("the Git signature covers different tree/parent IDs; cannot reuse it in this object format".into());
        }
        let mut field = gix_object::commit::signature_field_name(fmt)
            .as_bytes()
            .to_vec();
        field.push(b' ');
        for (i, line) in sig.sig.split_inclusive(|b| *b == b'\n').enumerate() {
            if i > 0 {
                field.push(b' ');
            }
            field.extend(line);
        }
        if !sig.sig.ends_with(b"\n") {
            field.push(b'\n');
        }
        for pos in [sig.data.len() - c.description.len() - 1, plain_end] {
            let mut raw = sig.data.clone();
            raw.splice(pos..pos, field.iter().copied());
            let id = gix_object::compute_hash(fmt, Kind::Commit, &raw)?;
            if original.is_none_or(|wanted| wanted == id)
                && (recipe.form != Form::Plain
                    || gitfmt::synthetic_change_id(id.as_slice()) == c.change_id)
            {
                return Ok(raw);
            }
        }
        return Err("cannot reproduce the signed Git commit ID".into());
    }
    let plain_id = gix_object::compute_hash(fmt, Kind::Commit, &plain)?;
    if c.root_tree.is_resolved()
        && c.secure_sig.is_none()
        && gitfmt::synthetic_change_id(plain_id.as_slice()) == c.change_id
        && original.is_none_or(|id| id == plain_id)
    {
        return Ok(plain);
    }
    proj.form = Form::ChangeId;
    let explicit = proj.bytes(&native)?;
    if c.root_tree.is_resolved()
        && c.secure_sig.is_none()
        && Some(gix_object::compute_hash(fmt, Kind::Commit, &explicit)?) == original
    {
        return Ok(explicit);
    }
    if c.secure_sig.is_some() {
        // A Garnet signature travels inside its native record, never in gpgsig.
        let mut raw = explicit;
        raw.truncate(raw.len() - native.message.len() - 1);
        raw.extend(EMBED.bytes());
        raw.push(b' ');
        raw.extend(gitfmt::hex(&native.encode()?).bytes());
        raw.extend(b"\n\n");
        raw.extend(&native.message);
        return Ok(raw);
    }
    proj.form = Form::Embedded;
    Ok(proj.bytes(&native)?)
}

pub struct Projector<'a> {
    backend: &'a dyn Backend,
    aliases: &'a dyn CommitAliases,
    fmt: Format,
    sink: Option<&'a dyn Sink>,
    blobs: HashMap<FileId, Id>,
    trees: HashMap<TreeId, Id>,
    commits: HashMap<Oid, Id>,
}
impl<'a> Projector<'a> {
    pub fn new(
        backend: &'a dyn Backend,
        aliases: &'a dyn CommitAliases,
        fmt: Format,
        sink: Option<&'a dyn Sink>,
    ) -> Self {
        Self {
            backend,
            aliases,
            fmt,
            sink,
            blobs: Default::default(),
            trees: Default::default(),
            commits: Default::default(),
        }
    }
    fn write(&self, kind: Kind, data: &[u8]) -> Result<Id> {
        match self.sink {
            Some(s) => s.write(kind, data),
            None => Ok(gix_object::compute_hash(self.fmt, kind, data)?),
        }
    }
    fn entries(&mut self, path: &RepoPath, id: &TreeId) -> Result<Vec<gix_object::tree::Entry>> {
        let tree = block_on(self.backend.read_tree(path, id))?;
        let mut entries = Vec::new();
        for e in tree.entries() {
            let child = path.join(e.name());
            let (obj, mode) = match e.value() {
                TreeValue::Tree(t) => (self.tree(&child, t)?, 0o040000),
                TreeValue::GitSubmodule(c) => {
                    if c.as_bytes().len() != self.fmt.len_in_bytes() {
                        return Err(
                            "cannot translate an external submodule ID between Git object formats"
                                .into(),
                        );
                    }
                    (Id::from_bytes_or_panic(c.as_bytes()), 0o160000)
                }
                TreeValue::Symlink(s) => (
                    self.write(
                        Kind::Blob,
                        block_on(self.backend.read_symlink(&child, s))?.as_bytes(),
                    )?,
                    0o120000,
                ),
                TreeValue::File { id, executable, .. } => {
                    let oid = if let Some(oid) = self.blobs.get(id) {
                        *oid
                    } else if self.sink.is_some() {
                        let mut reader = block_on(self.backend.read_file(&child, id))?;
                        let mut buf = Vec::new();
                        block_on(reader.read_to_end(&mut buf))?;
                        self.write(Kind::Blob, &buf)?
                    } else {
                        let (_, size) = gitfmt::split_file_id(id)?;
                        let mut reader = block_on(self.backend.read_file(&child, id))?;
                        let mut hash = gix_hash::hasher(self.fmt);
                        hash.update(format!("blob {size}\0").as_bytes());
                        let mut buf = [0u8; 65536];
                        loop {
                            let n = block_on(reader.read(&mut buf))?;
                            if n == 0 {
                                break;
                            }
                            hash.update(&buf[..n]);
                        }
                        hash.try_finalize()?
                    };
                    self.blobs.insert(id.clone(), oid);
                    (oid, if *executable { 0o100755 } else { 0o100644 })
                }
            };
            entries.push(entry(e.name().as_internal_str(), obj, mode)?);
        }
        Ok(entries)
    }
    fn write_tree(&self, mut entries: Vec<gix_object::tree::Entry>) -> Result<Id> {
        entries.sort();
        let mut raw = Vec::new();
        gix_object::Tree { entries }.write_to(&mut raw)?;
        self.write(Kind::Tree, &raw)
    }
    fn tree(&mut self, path: &RepoPath, id: &TreeId) -> Result<Id> {
        if let Some(g) = self.trees.get(id) {
            return Ok(*g);
        }
        let entries = self.entries(path, id)?;
        let g = self.write_tree(entries)?;
        self.trees.insert(id.clone(), g);
        Ok(g)
    }
    pub fn root_tree(&mut self, c: &Commit) -> Result<Id> {
        if let Some(t) = c.root_tree.as_resolved() {
            return self.tree(RepoPath::root(), t);
        }
        let mut entries = self.entries(RepoPath::root(), c.root_tree.first())?;
        entries.retain(|e| {
            !e.filename.starts_with(b".jjconflict")
                && e.filename != gitfmt::JJ_CONFLICT_README_FILE_NAME
        });
        for (name, t) in c
            .root_tree
            .removes()
            .enumerate()
            .map(|(i, t)| (format!(".jjconflict-base-{i}"), t))
            .chain(
                c.root_tree
                    .adds()
                    .enumerate()
                    .map(|(i, t)| (format!(".jjconflict-side-{i}"), t)),
            )
        {
            entries.push(entry(&name, self.tree(RepoPath::root(), t)?, 0o040000)?);
        }
        entries.push(entry(
            gitfmt::JJ_CONFLICT_README_FILE_NAME,
            self.write(Kind::Blob, gitfmt::JJ_CONFLICT_README.as_bytes())?,
            0o100644,
        )?);
        self.write_tree(entries)
    }
    pub fn commit(&mut self, id: Oid) -> Result<Id> {
        let fmt = if self.fmt == Format::Sha1 {
            "sha1"
        } else {
            "sha256"
        };
        let mut stack = vec![(id, false)];
        while let Some((n, expanded)) = stack.pop() {
            if self.commits.contains_key(&n) {
                continue;
            }
            let original = block_on(self.aliases.reverse(ALIASES, fmt, &n))?
                .map(|s| Id::from_hex(s.as_bytes()))
                .transpose()?;
            if !expanded
                && let Some(g) = original
                && self.sink.is_none_or(|s| s.contains(g))
            {
                self.commits.insert(n, g);
                continue;
            }
            let mut c = block_on(self.backend.read_commit(&CommitId::from_bytes(&n)))?;
            if let Some((data, sig)) = block_on(self.aliases.git_signature(&n))? {
                if original.is_none() {
                    return Err(
                        "missing original Git ID for signed commit in this object format".into(),
                    );
                }
                c.secure_sig = Some(jj_lib::backend::SecureSig { data, sig });
            }
            let parents = c
                .parents
                .iter()
                .filter(|p| *p != self.backend.root_commit_id())
                .map(|p| gitfmt::oid_from_slice(p.as_bytes()))
                .collect::<std::result::Result<Vec<_>, _>>()?;
            if !expanded {
                stack.push((n, true));
                stack.extend(parents.into_iter().map(|p| (p, false)));
                continue;
            }
            let tree = self.root_tree(&c)?;
            let parents = parents.iter().map(|p| self.commits[p]).collect::<Vec<_>>();
            let bytes = render(&c, tree, &parents, self.fmt, original)?;
            let g = self.write(Kind::Commit, &bytes)?;
            block_on(self.aliases.cache_reverse(ALIASES, fmt, &g.to_string(), &n))?;
            self.commits.insert(n, g);
        }
        Ok(self.commits[&id])
    }
}
fn entry(name: &str, oid: Id, mode: u32) -> Result<gix_object::tree::Entry> {
    Ok(gix_object::tree::Entry {
        mode: mode.try_into().map_err(|_| "invalid Git mode")?,
        filename: name.into(),
        oid,
    })
}
