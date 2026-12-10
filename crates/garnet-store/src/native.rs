//! Garnet's signed revision, its metadata record and the ids of both.
use bincode::Options as _;
pub use garnet_core::objects::{Identity, Metadata, Person};
use jj_lib::{
    backend::{ChangeId, Commit, CommitId, SecureSig, TreeId},
    merge::Merge,
    object_id::ObjectId as _,
};
use serde::{Deserialize, Serialize};
use std::{fmt, io};

use crate::ids::RecordId;

type Oid = [u8; 32];
const VERSION: u8 = 4;

pub const GIT_COMMITTER: &[u8] = b"git-committer";

macro_rules! typed_id {
    ($name:ident, $prefix:literal, $root:expr) => {
        #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(pub [u8; 32]);
        impl garnet_core::Id for $name {
            type Prefix = crate::ids::IdPrefix<Self>;
            const LENGTH: usize = 32;
            fn root_ref() -> &'static Self {
                static ROOT: std::sync::LazyLock<$name> = std::sync::LazyLock::new(|| $name($root));
                &ROOT
            }
        }
        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                fmt::Display::fmt(self, f)
            }
        }
        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(concat!($prefix, "_"))?;
                for b in self.0 {
                    write!(f, "{b:02x}")?;
                }
                Ok(())
            }
        }
        impl std::str::FromStr for $name {
            type Err = io::Error;
            fn from_str(s: &str) -> io::Result<Self> {
                let hex = s
                    .strip_prefix(concat!($prefix, "_"))
                    .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
                    .ok_or_else(|| io::Error::other("invalid typed digest"))?;
                let mut id = [0; 32];
                for (i, b) in id.iter_mut().enumerate() {
                    *b =
                        u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).map_err(io::Error::other)?;
                }
                Ok(Self(id))
            }
        }
    };
}
// Metadata has no root object; the all-zero ID is reserved.
typed_id!(MetaId, "meta", [0; 32]);
typed_id!(RevisionId, "commit", [0; 32]);
typed_id!(
    ContentTreeId,
    "tree",
    crate::content_archive::TreeRecord::empty().id()
);

pub fn hash(domain: &[u8], bytes: &[u8]) -> Oid {
    let mut h = blake3::Hasher::new();
    h.update(domain);
    h.update(bytes);
    h.finalize().into()
}
pub fn decode<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> io::Result<T> {
    bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .with_limit(bytes.len() as u64)
        .reject_trailing_bytes()
        .deserialize(bytes)
        .map_err(io::Error::other)
}
pub fn encode_metadata(metadata: &Metadata) -> io::Result<Vec<u8>> {
    bincode::serialize(metadata).map_err(io::Error::other)
}
pub fn metadata_id(bytes: &[u8]) -> MetaId {
    MetaId(hash(b"garnet:meta\0\x01", bytes))
}
pub fn decode_metadata(id: MetaId, bytes: &[u8]) -> io::Result<Metadata> {
    if metadata_id(bytes) != id {
        return Err(io::Error::other("metadata hash mismatch"));
    }
    decode(bytes)
}

/// Logical identity of a directory or sub-page. Length framing and the final
/// row count are independent of physical page boundaries and of input batches.
#[derive(Clone)]
pub struct DirectoryHasher {
    hash: blake3::Hasher,
    count: u64,
}
impl DirectoryHasher {
    pub fn new(index: DirectoryIndex) -> Self {
        let mut hash = blake3::Hasher::new();
        hash.update(match index {
            DirectoryIndex::Content => b"Garnet:directory:content:2\0" as &[u8],
            DirectoryIndex::History => b"Garnet:directory:history:2\0",
        });
        Self { hash, count: 0 }
    }
    pub fn update(&mut self, name: &[u8], value: &[u8]) {
        for field in [name, value] {
            self.hash.update(&(field.len() as u64).to_le_bytes());
            self.hash.update(field);
        }
        self.count += 1;
    }
    pub fn count(&self) -> u64 {
        self.count
    }
    pub fn finish(mut self) -> RecordId {
        self.hash.update(&self.count.to_le_bytes());
        self.hash.finalize().into()
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Extension {
    pub namespace: String,
    pub key: Vec<u8>,
    pub value: Vec<u8>,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Revision {
    pub parents: Vec<RevisionId>,
    pub trees: Vec<ContentTreeId>,
    pub labels: Vec<String>,
    pub change_id: [u8; 16],
    pub metadata_id: MetaId,
    pub committer: Identity,
    pub headers: Vec<Extension>,
    pub signature: Option<Vec<u8>>,
}
impl Revision {
    pub fn encode(&self) -> io::Result<Vec<u8>> {
        let mut bytes = vec![VERSION];
        bincode::serialize_into(&mut bytes, self).map_err(io::Error::other)?;
        Ok(bytes)
    }
    pub fn signing_bytes(&self) -> io::Result<Vec<u8>> {
        let mut r = self.clone();
        r.signature = None;
        r.encode()
    }
    pub fn id(bytes: &[u8]) -> Oid {
        hash(b"garnet:commit\0", bytes)
    }
    pub fn is_native(bytes: &[u8]) -> bool {
        bytes.first() == Some(&VERSION)
    }
    pub fn decode(bytes: &[u8]) -> io::Result<Self> {
        let body = bytes
            .strip_prefix(&[VERSION])
            .ok_or_else(|| io::Error::other("unknown native revision format"))?;
        let r: Self = decode(body)?;
        if r.parents.is_empty()
            || r.trees.len() % 2 != 1
            || !(r.labels.len() == r.trees.len() || r.labels == [""])
        {
            return Err(io::Error::other("invalid revision roots"));
        }
        Ok(r)
    }
    pub fn from_jj(c: &Commit, metadata_id: MetaId) -> io::Result<Self> {
        let oid = |b: &[u8]| b.try_into().map_err(io::Error::other);
        Ok(Self {
            parents: c
                .parents
                .iter()
                .map(|p| oid(p.as_bytes()).map(RevisionId))
                .collect::<io::Result<_>>()?,
            trees: c
                .root_tree
                .iter()
                .map(|t| oid(t.as_bytes()).map(ContentTreeId))
                .collect::<io::Result<_>>()?,
            labels: c.conflict_labels.iter().cloned().collect(),
            change_id: c
                .change_id
                .as_bytes()
                .try_into()
                .map_err(io::Error::other)?,
            committer: (&c.committer).into(),
            metadata_id,
            headers: vec![],
            signature: None,
        })
    }
    pub fn to_jj(&self, meta: &Metadata) -> io::Result<Commit> {
        Ok(Commit {
            parents: self
                .parents
                .iter()
                .map(|id| CommitId::from_bytes(&id.0))
                .collect(),
            predecessors: vec![],
            root_tree: Merge::from_vec(
                self.trees
                    .iter()
                    .map(|id| TreeId::from_bytes(&id.0))
                    .collect::<Vec<_>>(),
            ),
            conflict_labels: Merge::from_vec(self.labels.clone()),
            change_id: ChangeId::from_bytes(&self.change_id),
            description: String::from_utf8_lossy(&meta.message).into_owned(),
            author: meta.author.to_jj(),
            committer: self.committer.to_jj(),
            secure_sig: self
                .signature
                .as_ref()
                .map(|sig| {
                    Ok::<_, io::Error>(SecureSig {
                        data: self.signing_bytes()?,
                        sig: sig.clone(),
                    })
                })
                .transpose()?,
        })
    }
}

/// A backend that uses the commit IDs found in Garnet revisions.
pub trait NativeBackend: garnet_core::JjBackend<CommitId = crate::ids::CommitId> {}
impl<B: garnet_core::JjBackend<CommitId = crate::ids::CommitId>> NativeBackend for B {}

/// Sorted byte-name and canonical value in a single logical directory.
#[derive(
    Debug,
    Clone,
    Eq,
    PartialEq,
    serde::Serialize,
    serde::Deserialize,
    rkyv::Archive,
    rkyv::Serialize,
    rkyv::Deserialize,
)]
pub struct DirectoryRow {
    pub name: Vec<u8>,
    pub value: Vec<u8>,
}
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
pub enum DirectoryIndex {
    Content,
    History,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub enum DirectoryQuery {
    /// Return zero or one matching entry (bytewise filename order).
    Name(Vec<u8>),
    /// At most `limit` entries, starting at zero-based ordinal `start`.
    Range { start: u64, limit: u32 },
}
