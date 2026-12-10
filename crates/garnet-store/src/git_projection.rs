//! Git projection for exact import comparisons and object export.
use crate::{
    gitfmt::{self, Oid},
    native::Revision,
};
use futures::AsyncReadExt as _;
use garnet_core::Result;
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
    fn read_commit(&self, id: Id) -> Result<Vec<u8>>;
}

/// The Git commit object for `c`, which is stored as `id`.
pub fn render(
    objects: &impl garnet_core::JjBackend,
    id: &CommitId,
    c: &Commit,
    tree: Id,
    parents: &[Id],
    fmt: Format,
    original: Option<Id>,
) -> Result<Vec<u8>> {
    let native = c
        .secure_sig
        .as_ref()
        .map(|sig| Revision::decode(&sig.data))
        .transpose()?;
    use crate::git_metadata::{COMMITTER, EXTRA, Extra, SIGNATURE, get};
    let extra = native
        .as_ref()
        .and_then(|r| get(r, EXTRA))
        .map(Extra::decode)
        .transpose()?
        .unwrap_or_default();
    if let Some(committer) = native.as_ref().and_then(|r| get(r, COMMITTER))
        && extra.sha256 == (fmt == Format::Sha256)
    {
        let mut raw = format!("tree {tree}\n").into_bytes();
        for parent in parents {
            raw.extend(format!("parent {parent}\n").bytes());
        }
        raw.extend(b"author ");
        raw.extend(
            extra
                .author_spelling
                .unwrap_or_else(|| gitfmt::signature_to_git(&c.author)),
        );
        raw.extend(b"\ncommitter ");
        raw.extend(committer);
        raw.push(b'\n');
        raw.extend(extra.before_signature);
        if let Some(sig) = native.as_ref().and_then(|r| get(r, SIGNATURE)) {
            raw.extend(sig);
        }
        raw.extend(extra.after_signature);
        raw.push(b'\n');
        raw.extend(c.description.as_bytes());
        let actual = gix_object::compute_hash(fmt, Kind::Commit, &raw)?;
        if original.is_some_and(|expected| actual != expected) {
            return Err("cannot reconstruct original Git commit".into());
        }
        return Ok(raw);
    }
    let mut raw = format!("tree {tree}\n").into_bytes();
    for parent in parents {
        raw.extend(format!("parent {parent}\n").bytes());
    }
    raw.extend(b"author ");
    raw.extend(gitfmt::signature_to_git(&c.author));
    raw.extend(b"\ncommitter ");
    raw.extend(gitfmt::signature_to_git(&c.committer));
    raw.extend(format!("\nchange-id {}\n\n", c.change_id.reverse_hex()).bytes());
    raw.extend(c.description.as_bytes());
    if native.is_some()
        && let Some(metadata) =
            block_on(objects.read_metadata(&garnet_core::JjId::from_jj(id.clone())))?
    {
        append_credits(&mut raw, &c.description, &metadata.additional_authors);
    }
    Ok(raw)
}

/// Append only missing trailers, keeping any existing trailer paragraph contiguous.
fn append_credits(raw: &mut Vec<u8>, description: &str, authors: &[crate::native::Person]) {
    if authors.is_empty() {
        return;
    }
    let trailers = jj_lib::trailer::parse_description_trailers(description);
    let mut first = true;
    for p in authors {
        let value = format!(
            "{} <{}>",
            gitfmt::sanitize_ident(&String::from_utf8_lossy(&p.name)),
            gitfmt::sanitize_ident(&String::from_utf8_lossy(&p.email))
        );
        if trailers
            .iter()
            .any(|t| t.key.eq_ignore_ascii_case("Co-authored-by") && t.value == value)
        {
            continue;
        }
        if first && !description.is_empty() {
            let end = raw.len() - description.len() + description.trim_end_matches('\n').len();
            raw.truncate(end);
            raw.push(b'\n');
            if trailers.is_empty() {
                raw.push(b'\n')
            }
        }
        first = false;
        raw.extend(format!("Co-authored-by: {value}\n").bytes());
    }
}
/// Remove complete header fields (including continuation lines), never message text.
fn without_headers(raw: &[u8], names: &[&[u8]]) -> Result<Vec<u8>> {
    let end = raw
        .windows(2)
        .position(|w| w == b"\n\n")
        .ok_or("missing Git header terminator")?
        + 1;
    let mut out = Vec::with_capacity(raw.len());
    let mut omit = false;
    for line in raw[..end].split_inclusive(|&b| b == b'\n') {
        if !line.starts_with(b" ") {
            omit = names.contains(&line.split(|&b| b == b' ').next().unwrap_or_default());
        }
        if !omit {
            out.extend(line);
        }
    }
    out.extend(&raw[end..]);
    Ok(out)
}

fn with_native_signature(raw: &[u8], sig: &[u8]) -> Result<Vec<u8>> {
    let end = raw
        .windows(2)
        .position(|w| w == b"\n\n")
        .ok_or("missing Git header terminator")?
        + 1;
    let mut out = raw[..end].to_vec();
    out.extend(format!("garnet-signature-v1 {}\n", gitfmt::hex(sig)).bytes());
    out.extend(&raw[end..]);
    Ok(out)
}

pub struct Projector<'a, A> {
    backend: &'a dyn Backend,
    aliases: &'a A,
    fmt: Format,
    sink: Option<&'a dyn Sink>,
    blobs: HashMap<FileId, Id>,
    trees: HashMap<TreeId, Id>,
    commits: HashMap<Oid, Id>,
}
impl<'a, A: garnet_core::JjBackend + garnet_core::AliasStore<RecordId = crate::RecordId>>
    Projector<'a, A>
{
    pub fn new(
        backend: &'a dyn Backend,
        aliases: &'a A,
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
            self.write(Kind::Blob, &gitfmt::conflict_readme(&c.conflict_labels))?,
            0o100644,
        )?);
        self.write_tree(entries)
    }
    fn remember_export(&self, fmt: &str, g: Id, n: &Oid) -> Result<()> {
        // The same unsigned Git object can represent distinct native attestations.
        // Keep the first import mapping; reusing that object must not replace it.
        let key = g.to_string();
        if let Err(e) = block_on(self.aliases.register(ALIASES, fmt, &key, n))
            && block_on(self.aliases.resolve(ALIASES, fmt, &key))?.is_none()
        {
            return Err(e.into());
        }
        Ok(())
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
                let mut selected = g;
                if let Some(sink) = self.sink {
                    let raw = sink.read_commit(g)?;
                    let plain = without_headers(&raw, &[b"garnet-signature-v1"])?;
                    let bare = gix_object::compute_hash(self.fmt, Kind::Commit, &plain)?;
                    if bare != g && sink.contains(bare) {
                        selected = bare;
                        self.remember_export(fmt, bare, &n)?;
                    }
                }
                self.commits.insert(n, selected);
                continue;
            }
            let c = block_on(self.backend.read_commit(&CommitId::from_bytes(&n)))?;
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
            let native_sig = c.secure_sig.as_ref();
            let bytes = render(
                self.aliases,
                &CommitId::from_bytes(&n),
                &c,
                tree,
                &parents,
                self.fmt,
                if native_sig.is_some() { None } else { original },
            )?;
            let g = if let (Some(sink), Some(sig)) = (self.sink, native_sig) {
                // Original Git signatures may only be reused on their exact
                // source object (handled above). Neither new headers nor new
                // parent IDs are covered by them.
                let plain = without_headers(
                    &bytes,
                    &[
                        b"garnet-signature-v1",
                        b"garnet-native-v1",
                        b"gpgsig",
                        b"gpgsig-sha256",
                    ],
                )?;
                let bare = gix_object::compute_hash(self.fmt, Kind::Commit, &plain)?;
                if sink.contains(bare) {
                    bare
                } else {
                    self.write(Kind::Commit, &with_native_signature(&plain, &sig.sig)?)?
                }
            } else {
                let bare = gix_object::compute_hash(self.fmt, Kind::Commit, &bytes)?;
                if self.sink.is_some_and(|s| !s.contains(bare)) {
                    return Err("new Git commits require a native signature; sign the Garnet commit before pushing".into());
                }
                bare
            };
            // The preferred representation depends on the destination. Only the
            // import path records the unique reverse mapping to the source.
            self.remember_export(fmt, g, &n)?;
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
