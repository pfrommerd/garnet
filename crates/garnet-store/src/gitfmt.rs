//! Git SHA-256 object format: hashing, tree and commit encoding.
//!
//! Object ids are exactly what `git --object-format=sha256` computes, so a
//! repository can be pushed to and restored from a SHA-256 git remote without
//! an id mapping. jj-specific commit metadata follows the conventions of jj's
//! own git backend (`change-id`, `jj:trees`, `jj:conflict-labels` headers).

use jj_lib::backend::ChangeId;
use jj_lib::backend::Commit;
use jj_lib::backend::CommitId;
use jj_lib::backend::CopyId;
use jj_lib::backend::FileId;
use jj_lib::backend::MillisSinceEpoch;
use jj_lib::backend::SecureSig;
use jj_lib::backend::Signature;
use jj_lib::backend::SymlinkId;
use jj_lib::backend::Timestamp;
use jj_lib::backend::Tree;
use jj_lib::backend::TreeId;
use jj_lib::backend::TreeValue;
use jj_lib::merge::Merge;
use jj_lib::merge::MergeBuilder;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo_path::RepoPathComponentBuf;
use sha2::Digest as _;
use sha2::Sha256;
use thiserror::Error;

/// Length of a git SHA-256 object id in bytes.
pub const OID_LEN: usize = 32;
/// Length of a change id in bytes.
pub const CHANGE_ID_LEN: usize = 16;
/// Length of a file id: object id followed by the big-endian file size.
pub const FILE_ID_LEN: usize = OID_LEN + 8;

pub type Oid = [u8; OID_LEN];

pub const MODE_FILE: u32 = 0o100644;
pub const MODE_EXEC: u32 = 0o100755;
pub const MODE_SYMLINK: u32 = 0o120000;
pub const MODE_TREE: u32 = 0o040000;
pub const MODE_SUBMODULE: u32 = 0o160000;

pub const CHANGE_ID_HEADER: &str = "change-id";
pub const JJ_TREES_HEADER: &str = "jj:trees";
pub const JJ_CONFLICT_LABELS_HEADER: &str = "jj:conflict-labels";
pub const SIGNATURE_HEADER: &str = "gpgsig-sha256";
pub const JJ_CONFLICT_README_FILE_NAME: &str = "JJ-CONFLICT-README";
const EMPTY_STRING_PLACEHOLDER: &str = "JJ_EMPTY_STRING";

pub const JJ_CONFLICT_README: &str = r#"This commit was made by jj, https://jj-vcs.dev/.
The commit contains file conflicts, and therefore looks wrong when used with
plain Git or other tools that are unfamiliar with jj.

The .jjconflict-* directories represent the different inputs to the conflict.
For details, see
https://docs.jj-vcs.dev/latest/git-compatibility/#format-mapping-details

If you see this file in your working copy, it probably means that you used a
regular `git` command to check out a conflicted commit. Use `jj abandon` to
recover.
"#;

#[derive(Debug, Error)]
pub enum FormatError {
    #[error("Malformed git tree: {0}")]
    Tree(String),
    #[error("Malformed git commit: {0}")]
    Commit(String),
    #[error("Malformed stored object: {0}")]
    Stored(String),
    #[error("Invalid object id length {0}")]
    IdLength(usize),
}

/// Incremental git object hasher.
pub struct ObjectHasher(Sha256);

impl ObjectHasher {
    pub fn new(kind: &str, len: u64) -> Self {
        let mut hasher = Sha256::new();
        hasher.update(kind.as_bytes());
        hasher.update(b" ");
        hasher.update(len.to_string().as_bytes());
        hasher.update([0]);
        Self(hasher)
    }

    pub fn update(&mut self, data: &[u8]) {
        self.0.update(data);
    }

    pub fn finish(self) -> Oid {
        self.0.finalize().into()
    }
}

/// Computes the git object id of `data` as an object of type `kind`.
pub fn hash_object(kind: &str, data: &[u8]) -> Oid {
    let mut hasher = ObjectHasher::new(kind, data.len() as u64);
    hasher.update(data);
    hasher.finish()
}

pub fn empty_tree_oid() -> Oid {
    hash_object("tree", b"")
}

pub fn oid_from_slice(bytes: &[u8]) -> Result<Oid, FormatError> {
    bytes
        .try_into()
        .map_err(|_| FormatError::IdLength(bytes.len()))
}

pub fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        write!(out, "{b:02x}").unwrap();
    }
    out
}

pub fn parse_hex_oid(hex: &[u8]) -> Option<Oid> {
    if hex.len() != OID_LEN * 2 {
        return None;
    }
    let mut out = [0; OID_LEN];
    for (i, pair) in hex.chunks(2).enumerate() {
        let s = std::str::from_utf8(pair).ok()?;
        out[i] = u8::from_str_radix(s, 16).ok()?;
    }
    Some(out)
}

/// Builds a file id from the blob's object id and size. Carrying the size in
/// the id lets a filesystem `stat` a file without fetching anything.
pub fn make_file_id(oid: &Oid, size: u64) -> FileId {
    let mut bytes = Vec::with_capacity(FILE_ID_LEN);
    bytes.extend_from_slice(oid);
    bytes.extend_from_slice(&size.to_be_bytes());
    FileId::new(bytes)
}

/// Splits a file id into the blob's object id and size.
pub fn split_file_id(id: &FileId) -> Result<(Oid, u64), FormatError> {
    let bytes = id.as_bytes();
    if bytes.len() != FILE_ID_LEN {
        return Err(FormatError::IdLength(bytes.len()));
    }
    let oid = oid_from_slice(&bytes[..OID_LEN])?;
    let size = u64::from_be_bytes(bytes[OID_LEN..].try_into().unwrap());
    Ok((oid, size))
}

pub fn write_varint(out: &mut Vec<u8>, mut value: u64) {
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

pub fn read_varint(data: &[u8], pos: &mut usize) -> Option<u64> {
    let mut value = 0u64;
    let mut shift = 0;
    loop {
        let byte = *data.get(*pos)?;
        *pos += 1;
        value |= u64::from(byte & 0x7f).checked_shl(shift)?;
        if byte & 0x80 == 0 {
            return Some(value);
        }
        shift += 7;
    }
}

/// One entry of a git tree object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitTreeEntry {
    pub mode: u32,
    pub name: Vec<u8>,
    pub oid: Oid,
}

impl GitTreeEntry {
    pub fn is_tree(&self) -> bool {
        self.mode == MODE_TREE
    }

    /// Regular files are the only entries that carry a size.
    pub fn is_regular_file(&self) -> bool {
        self.mode & 0o170000 == 0o100000
    }
}

fn git_sort_key(entry: &GitTreeEntry) -> Vec<u8> {
    let mut key = entry.name.clone();
    if entry.is_tree() {
        key.push(b'/');
    }
    key
}

/// Serializes entries as a git tree object body, sorting them the way git does.
pub fn encode_git_tree(entries: &mut [GitTreeEntry]) -> Vec<u8> {
    entries.sort_by_cached_key(git_sort_key);
    let mut out = Vec::new();
    for entry in entries.iter() {
        out.extend_from_slice(format!("{:o}", entry.mode).as_bytes());
        out.push(b' ');
        out.extend_from_slice(&entry.name);
        out.push(0);
        out.extend_from_slice(&entry.oid);
    }
    out
}

/// Parses a git tree object body.
pub fn parse_git_tree(data: &[u8]) -> Result<Vec<GitTreeEntry>, FormatError> {
    let err = |msg: &str| FormatError::Tree(msg.to_owned());
    let mut entries = Vec::new();
    let mut pos = 0;
    while pos < data.len() {
        let space = data[pos..]
            .iter()
            .position(|b| *b == b' ')
            .ok_or_else(|| err("missing mode"))?;
        let mode = std::str::from_utf8(&data[pos..pos + space])
            .ok()
            .and_then(|s| u32::from_str_radix(s, 8).ok())
            .ok_or_else(|| err("bad mode"))?;
        pos += space + 1;
        let nul = data[pos..]
            .iter()
            .position(|b| *b == 0)
            .ok_or_else(|| err("missing name terminator"))?;
        let name = data[pos..pos + nul].to_vec();
        pos += nul + 1;
        let oid = data
            .get(pos..pos + OID_LEN)
            .ok_or_else(|| err("truncated object id"))?;
        pos += OID_LEN;
        entries.push(GitTreeEntry {
            mode,
            name,
            oid: oid.try_into().unwrap(),
        });
    }
    Ok(entries)
}

/// A tree as stored: the exact git tree bytes plus the sizes of its regular
/// files, in git entry order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredTree {
    pub git: Vec<u8>,
    pub sizes: Vec<u64>,
}

impl StoredTree {
    pub fn oid(&self) -> Oid {
        hash_object("tree", &self.git)
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.git.len() + self.sizes.len() * 3 + 5);
        write_varint(&mut out, self.git.len() as u64);
        out.extend_from_slice(&self.git);
        for size in &self.sizes {
            write_varint(&mut out, *size);
        }
        out
    }

    pub fn decode(data: &[u8]) -> Result<Self, FormatError> {
        let err = |msg: &str| FormatError::Stored(msg.to_owned());
        let mut pos = 0;
        let git_len =
            read_varint(data, &mut pos).ok_or_else(|| err("missing tree length"))? as usize;
        let git = data
            .get(pos..pos + git_len)
            .ok_or_else(|| err("truncated tree"))?
            .to_vec();
        pos += git_len;
        let mut sizes = Vec::new();
        while pos < data.len() {
            sizes.push(read_varint(data, &mut pos).ok_or_else(|| err("bad size"))?);
        }
        Ok(Self { git, sizes })
    }

    /// Builds a stored tree from git entries, each regular file paired with
    /// its size.
    pub fn from_entries(mut entries: Vec<(GitTreeEntry, Option<u64>)>) -> Self {
        entries.sort_by_cached_key(|(entry, _)| git_sort_key(entry));
        let sizes = entries
            .iter()
            .filter(|(entry, _)| entry.is_regular_file())
            .map(|(_, size)| size.expect("regular file must have a size"))
            .collect();
        let mut git_entries: Vec<_> = entries.into_iter().map(|(entry, _)| entry).collect();
        let git = encode_git_tree(&mut git_entries);
        Self { git, sizes }
    }

    /// Returns the git entries, each regular file paired with its size.
    pub fn entries(&self) -> Result<Vec<(GitTreeEntry, Option<u64>)>, FormatError> {
        let mut sizes = self.sizes.iter();
        parse_git_tree(&self.git)?
            .into_iter()
            .map(|entry| {
                let size = if entry.is_regular_file() {
                    Some(
                        *sizes
                            .next()
                            .ok_or_else(|| FormatError::Stored("missing file size".to_owned()))?,
                    )
                } else {
                    None
                };
                Ok((entry, size))
            })
            .collect()
    }

    /// Converts a jj tree into its stored form.
    pub fn from_jj(tree: &Tree) -> Result<Self, FormatError> {
        let mut entries = Vec::new();
        let mut sizes_by_name = Vec::new();
        for entry in tree.entries() {
            let name = entry.name().as_internal_str().as_bytes().to_vec();
            let (mode, oid) = match entry.value() {
                TreeValue::File { id, executable, .. } => {
                    let (oid, size) = split_file_id(id)?;
                    sizes_by_name.push((name.clone(), size));
                    (if *executable { MODE_EXEC } else { MODE_FILE }, oid)
                }
                TreeValue::Symlink(id) => (MODE_SYMLINK, oid_from_slice(id.as_bytes())?),
                TreeValue::Tree(id) => (MODE_TREE, oid_from_slice(id.as_bytes())?),
                TreeValue::GitSubmodule(id) => (MODE_SUBMODULE, oid_from_slice(id.as_bytes())?),
            };
            entries.push(GitTreeEntry { mode, name, oid });
        }
        let git = encode_git_tree(&mut entries);
        // Sizes follow git entry order, which the sort above established.
        let mut sizes = Vec::with_capacity(sizes_by_name.len());
        for entry in entries.iter().filter(|e| e.is_regular_file()) {
            let (_, size) = sizes_by_name
                .iter()
                .find(|(name, _)| *name == entry.name)
                .expect("size recorded for every regular file");
            sizes.push(*size);
        }
        Ok(Self { git, sizes })
    }

    /// Converts the stored form into a jj tree.
    pub fn to_jj(&self) -> Result<Tree, FormatError> {
        let entries = parse_git_tree(&self.git)?;
        let mut sizes = self.sizes.iter();
        let mut out = Vec::with_capacity(entries.len());
        for entry in entries {
            let name = String::from_utf8(entry.name.clone())
                .ok()
                .and_then(|name| RepoPathComponentBuf::new(name).ok())
                .ok_or_else(|| {
                    FormatError::Tree(format!(
                        "unrepresentable entry name {:?}",
                        String::from_utf8_lossy(&entry.name)
                    ))
                })?;
            let value = if entry.is_tree() {
                TreeValue::Tree(TreeId::from_bytes(&entry.oid))
            } else if entry.mode == MODE_SYMLINK {
                TreeValue::Symlink(SymlinkId::from_bytes(&entry.oid))
            } else if entry.mode == MODE_SUBMODULE {
                TreeValue::GitSubmodule(CommitId::from_bytes(&entry.oid))
            } else if entry.is_regular_file() {
                let size = *sizes
                    .next()
                    .ok_or_else(|| FormatError::Stored("missing file size".to_owned()))?;
                TreeValue::File {
                    id: make_file_id(&entry.oid, size),
                    executable: entry.mode & 0o111 != 0,
                    copy_id: CopyId::placeholder(),
                }
            } else {
                return Err(FormatError::Tree(format!("unknown mode {:o}", entry.mode)));
            };
            out.push((name, value));
        }
        // jj orders entries by plain name; git treats directories as "name/".
        out.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(Tree::from_sorted_entries(out))
    }
}

/// A parsed git commit object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitCommit {
    pub tree: Oid,
    pub parents: Vec<Oid>,
    pub author: Vec<u8>,
    pub committer: Vec<u8>,
    /// Headers other than tree/parent/author/committer, in order.
    pub extra_headers: Vec<(Vec<u8>, Vec<u8>)>,
    pub message: Vec<u8>,
}

impl GitCommit {
    pub fn header(&self, name: &str) -> Option<&[u8]> {
        self.extra_headers
            .iter()
            .find(|(key, _)| key == name.as_bytes())
            .map(|(_, value)| value.as_slice())
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(512 + self.message.len());
        let mut line = |key: &[u8], value: &[u8]| {
            out.extend_from_slice(key);
            out.push(b' ');
            // Continuation lines of a multi-line value start with a space.
            for (i, part) in value.split(|b| *b == b'\n').enumerate() {
                if i > 0 {
                    out.extend_from_slice(b"\n ");
                }
                out.extend_from_slice(part);
            }
            out.push(b'\n');
        };
        line(b"tree", hex(&self.tree).as_bytes());
        for parent in &self.parents {
            line(b"parent", hex(parent).as_bytes());
        }
        line(b"author", &self.author);
        line(b"committer", &self.committer);
        for (key, value) in &self.extra_headers {
            line(key, value);
        }
        out.push(b'\n');
        out.extend_from_slice(&self.message);
        out
    }

    pub fn parse(data: &[u8]) -> Result<Self, FormatError> {
        let err = |msg: &str| FormatError::Commit(msg.to_owned());
        let mut headers: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
        let mut pos = 0;
        let message;
        loop {
            let rest = &data[pos..];
            if rest.is_empty() {
                message = Vec::new();
                break;
            }
            let end = rest.iter().position(|b| *b == b'\n').unwrap_or(rest.len());
            let line = &rest[..end];
            pos += (end + 1).min(rest.len());
            if line.is_empty() {
                message = data[pos.min(data.len())..].to_vec();
                break;
            }
            if line[0] == b' ' {
                let (_, value) = headers
                    .last_mut()
                    .ok_or_else(|| err("continuation without header"))?;
                value.push(b'\n');
                value.extend_from_slice(&line[1..]);
            } else {
                let space = line.iter().position(|b| *b == b' ').unwrap_or(line.len());
                let value = line.get(space + 1..).unwrap_or(&[]);
                headers.push((line[..space].to_vec(), value.to_vec()));
            }
        }
        let mut tree = None;
        let mut parents = Vec::new();
        let mut author = None;
        let mut committer = None;
        let mut extra_headers = Vec::new();
        for (key, value) in headers {
            match key.as_slice() {
                b"tree" if tree.is_none() => {
                    tree = Some(parse_hex_oid(&value).ok_or_else(|| err("bad tree id"))?);
                }
                b"parent" if author.is_none() => {
                    parents.push(parse_hex_oid(&value).ok_or_else(|| err("bad parent id"))?);
                }
                b"author" if author.is_none() => author = Some(value),
                b"committer" if committer.is_none() => committer = Some(value),
                _ => extra_headers.push((key, value)),
            }
        }
        Ok(Self {
            tree: tree.ok_or_else(|| err("missing tree"))?,
            parents,
            author: author.ok_or_else(|| err("missing author"))?,
            committer: committer.ok_or_else(|| err("missing committer"))?,
            extra_headers,
            message,
        })
    }
}

fn sanitize_ident(value: &str) -> String {
    let cleaned: String = value
        .chars()
        .filter(|c| !matches!(c, '<' | '>' | '\n' | '\0'))
        .collect();
    if cleaned.is_empty() {
        EMPTY_STRING_PLACEHOLDER.to_owned()
    } else {
        cleaned
    }
}

/// Formats a jj signature as a git ident line. Git stores whole seconds.
pub fn signature_to_git(signature: &Signature) -> Vec<u8> {
    let seconds = signature.timestamp.timestamp.0.div_euclid(1000);
    let offset = signature.timestamp.tz_offset;
    let sign = if offset < 0 { '-' } else { '+' };
    let abs = offset.unsigned_abs();
    format!(
        "{} <{}> {} {}{:02}{:02}",
        sanitize_ident(&signature.name),
        sanitize_ident(&signature.email),
        seconds,
        sign,
        abs / 60,
        abs % 60
    )
    .into_bytes()
}

/// Parses a git ident line into a jj signature, tolerating odd input.
pub fn signature_from_git(ident: &[u8]) -> Signature {
    let text = String::from_utf8_lossy(ident);
    let (who, when) = match text.rfind('>') {
        Some(pos) => (&text[..pos], text[pos + 1..].trim()),
        None => (text.as_ref(), ""),
    };
    let (name, email) = match who.find('<') {
        Some(pos) => (who[..pos].trim_end(), &who[pos + 1..]),
        None => (who.trim_end(), ""),
    };
    let unplaceholder = |s: &str| {
        if s == EMPTY_STRING_PLACEHOLDER {
            String::new()
        } else {
            s.to_owned()
        }
    };
    let mut parts = when.split_whitespace();
    let seconds: i64 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let tz_offset = parts
        .next()
        .and_then(|tz| {
            let (sign, digits) = match tz.as_bytes().first()? {
                b'-' => (-1, &tz[1..]),
                b'+' => (1, &tz[1..]),
                _ => (1, tz),
            };
            let value: i32 = digits.parse().ok()?;
            Some(sign * (value / 100 * 60 + value % 100))
        })
        .unwrap_or(0);
    Signature {
        name: unplaceholder(name),
        email: unplaceholder(email),
        timestamp: Timestamp {
            timestamp: MillisSinceEpoch(seconds * 1000),
            tz_offset,
        },
    }
}

/// Derives a change id for a commit that has no `change-id` header, the same
/// way jj's git backend does.
pub fn synthetic_change_id(commit_id: &[u8]) -> ChangeId {
    let bytes = commit_id[commit_id.len() - CHANGE_ID_LEN..]
        .iter()
        .rev()
        .map(|b| b.reverse_bits())
        .collect();
    ChangeId::new(bytes)
}

/// Removes the signature header from raw commit bytes, yielding the data that
/// was signed.
fn strip_signature(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut pos = 0;
    let mut skipping = false;
    while pos < data.len() {
        let end = data[pos..]
            .iter()
            .position(|b| *b == b'\n')
            .map_or(data.len(), |i| pos + i + 1);
        let line = &data[pos..end];
        if line == b"\n" {
            out.extend_from_slice(&data[pos..]);
            break;
        }
        if skipping && line.first() == Some(&b' ') {
            pos = end;
            continue;
        }
        skipping = line.starts_with(b"gpgsig-sha256 ") || line.starts_with(b"gpgsig ");
        if !skipping {
            out.extend_from_slice(line);
        }
        pos = end;
    }
    out
}

/// Converts raw git commit bytes into a jj commit.
pub fn commit_to_jj(
    id: &[u8],
    data: &[u8],
    root_commit_id: &CommitId,
) -> Result<Commit, FormatError> {
    let git = GitCommit::parse(data)?;
    let change_id = git
        .header(CHANGE_ID_HEADER)
        .and_then(ChangeId::try_from_reverse_hex)
        .filter(|id| id.as_bytes().len() == CHANGE_ID_LEN)
        .unwrap_or_else(|| synthetic_change_id(id));
    let mut parents: Vec<_> = git
        .parents
        .iter()
        .map(|p| CommitId::from_bytes(p))
        .collect();
    if parents.is_empty() {
        parents.push(root_commit_id.clone());
    }
    let conflict_labels = match git.header(JJ_CONFLICT_LABELS_HEADER) {
        Some(value) => String::from_utf8_lossy(value)
            .split_terminator('\n')
            .map(str::to_owned)
            .collect::<MergeBuilder<_>>()
            .build(),
        None => Merge::resolved(String::new()),
    };
    let root_tree = match git.header(JJ_TREES_HEADER) {
        Some(value) => {
            let ids: Option<Vec<TreeId>> = value
                .split(|b| *b == b' ')
                .map(|hex| parse_hex_oid(hex).map(|oid| TreeId::from_bytes(&oid)))
                .collect();
            let ids = ids.ok_or_else(|| FormatError::Commit("invalid jj:trees".to_owned()))?;
            if ids.len() == 1 || ids.len() % 2 == 0 {
                return Err(FormatError::Commit("invalid jj:trees".to_owned()));
            }
            Merge::from_vec(ids)
        }
        None => Merge::resolved(TreeId::from_bytes(&git.tree)),
    };
    let secure_sig = git
        .header(SIGNATURE_HEADER)
        .or_else(|| git.header("gpgsig"))
        .map(|sig| SecureSig {
            data: strip_signature(data),
            sig: sig.to_vec(),
        });
    Ok(Commit {
        parents,
        predecessors: vec![],
        root_tree,
        conflict_labels,
        change_id,
        description: String::from_utf8_lossy(&git.message).into_owned(),
        author: signature_from_git(&git.author),
        committer: signature_from_git(&git.committer),
        secure_sig,
    })
}

/// Builds the git commit for a jj commit. `git_tree` is the tree git should
/// see: the root tree itself, or the synthetic conflict tree.
pub fn commit_from_jj(
    commit: &Commit,
    git_tree: Oid,
    root_commit_id: &CommitId,
) -> Result<GitCommit, FormatError> {
    let mut parents = Vec::new();
    for parent in commit.parents.iter().filter(|id| *id != root_commit_id) {
        parents.push(oid_from_slice(parent.as_bytes())?);
    }
    let mut extra_headers: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    if !commit.conflict_labels.is_resolved() {
        let mut joined = String::new();
        for label in commit.conflict_labels.iter() {
            joined.push_str(&label.replace('\n', " "));
            joined.push('\n');
        }
        extra_headers.push((JJ_CONFLICT_LABELS_HEADER.into(), joined.into_bytes()));
    }
    if !commit.root_tree.is_resolved() {
        let value = commit
            .root_tree
            .iter()
            .map(|id| id.hex())
            .collect::<Vec<_>>()
            .join(" ");
        extra_headers.push((JJ_TREES_HEADER.into(), value.into_bytes()));
    }
    extra_headers.push((
        CHANGE_ID_HEADER.into(),
        commit.change_id.reverse_hex().into_bytes(),
    ));
    Ok(GitCommit {
        tree: git_tree,
        parents,
        author: signature_to_git(&commit.author),
        committer: signature_to_git(&commit.committer),
        extra_headers,
        message: commit.description.clone().into_bytes(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_match_git_sha256() {
        // `git hash-object -t tree /dev/null` in a SHA-256 repository.
        assert_eq!(
            hex(&empty_tree_oid()),
            "6ef19b41225c5369f1c104d45d8d85efa9b057b53b14b4b9b939dd74decc5321"
        );
        // `printf '' | git hash-object --stdin` in a SHA-256 repository.
        assert_eq!(
            hex(&hash_object("blob", b"")),
            "473a0f4c3be8a93681a267e3b1e9a7dcda1185436fe141f7749120a303721813"
        );
    }

    #[test]
    fn tree_entries_sort_like_git() {
        let entry = |name: &str, mode| GitTreeEntry {
            mode,
            name: name.into(),
            oid: [7; OID_LEN],
        };
        let mut entries = vec![
            entry("a.txt", MODE_FILE),
            entry("a", MODE_TREE),
            entry("a-b", MODE_FILE),
        ];
        let bytes = encode_git_tree(&mut entries);
        let names: Vec<_> = parse_git_tree(&bytes)
            .unwrap()
            .into_iter()
            .map(|e| String::from_utf8(e.name).unwrap())
            .collect();
        // "a/" sorts after "a-b" and "a.txt".
        assert_eq!(names, ["a-b", "a.txt", "a"]);
    }

    #[test]
    fn commit_roundtrips_multiline_headers() {
        let commit = GitCommit {
            tree: [1; OID_LEN],
            parents: vec![[2; OID_LEN], [3; OID_LEN]],
            author: b"A <a@example.com> 10 +0100".to_vec(),
            committer: b"C <c@example.com> 20 -0730".to_vec(),
            extra_headers: vec![
                (
                    b"jj:conflict-labels".to_vec(),
                    b"one\ntwo\nthree\n".to_vec(),
                ),
                (
                    b"change-id".to_vec(),
                    b"zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz".to_vec(),
                ),
            ],
            message: b"subject\n\nbody\n".to_vec(),
        };
        let bytes = commit.encode();
        assert_eq!(GitCommit::parse(&bytes).unwrap(), commit);
    }

    #[test]
    fn signatures_roundtrip() {
        let sig = Signature {
            name: "Some One".to_owned(),
            email: String::new(),
            timestamp: Timestamp {
                timestamp: MillisSinceEpoch(-5000),
                tz_offset: -450,
            },
        };
        assert_eq!(signature_from_git(&signature_to_git(&sig)), sig);
    }

    #[test]
    fn signature_is_stripped_from_signed_data() {
        let data = b"tree x\nauthor a\ngpgsig-sha256 line1\n line2\n \nchange-id z\n\nmsg\n";
        assert_eq!(
            strip_signature(data),
            b"tree x\nauthor a\nchange-id z\n\nmsg\n"
        );
    }
}
