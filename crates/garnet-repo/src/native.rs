//! Garnet's signed revision and independently addressed change metadata.
use crate::history::Roots;
use bincode::Options as _;
use jj_lib::{
    backend::{
        ChangeId, Commit, CommitId, MillisSinceEpoch, SecureSig, Signature, Timestamp, TreeId,
    },
    merge::Merge,
    object_id::ObjectId as _,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::{fmt, io};

type Oid = [u8; 32];
const VERSION: u8 = 3;
pub const GIT_COMMITTER: &[u8] = b"git-committer";

macro_rules! typed_id {
    ($name:ident, $prefix:literal) => {
        #[derive(Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(pub [u8; 32]);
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
typed_id!(MetaId, "meta");
typed_id!(HistoryId, "history");
typed_id!(RevisionId, "commit");
typed_id!(ContentTreeId, "tree");
typed_id!(ContentBlobId, "blob");

pub fn hash(domain: &[u8], bytes: &[u8]) -> Oid {
    let mut h = Sha256::new();
    h.update(domain);
    h.update(bytes);
    h.finalize().into()
}
fn decode<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> io::Result<T> {
    bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .with_limit(bytes.len() as u64)
        .reject_trailing_bytes()
        .deserialize(bytes)
        .map_err(io::Error::other)
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Person {
    pub name: Vec<u8>,
    pub email: Vec<u8>,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    pub name: Vec<u8>,
    pub email: Vec<u8>,
    pub millis: i64,
    pub tz_minutes: i32,
}
impl From<&Signature> for Identity {
    fn from(s: &Signature) -> Self {
        Self {
            name: s.name.as_bytes().into(),
            email: s.email.as_bytes().into(),
            millis: s.timestamp.timestamp.0,
            tz_minutes: s.timestamp.tz_offset,
        }
    }
}
impl Identity {
    pub fn person(&self) -> Person {
        Person {
            name: self.name.clone(),
            email: self.email.clone(),
        }
    }
    pub fn to_jj(&self) -> Signature {
        Signature {
            name: String::from_utf8_lossy(&self.name).into_owned(),
            email: String::from_utf8_lossy(&self.email).into_owned(),
            timestamp: Timestamp {
                timestamp: MillisSinceEpoch(self.millis),
                tz_offset: self.tz_minutes,
            },
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Metadata {
    pub author: Identity,
    pub additional_authors: Vec<Person>,
    pub message: Vec<u8>,
}
impl Metadata {
    pub fn encode(&self) -> io::Result<Vec<u8>> {
        bincode::serialize(self).map_err(io::Error::other)
    }
    pub fn id(bytes: &[u8]) -> MetaId {
        MetaId(hash(b"garnet:meta\0\x01", bytes))
    }
    pub fn decode(id: MetaId, bytes: &[u8]) -> io::Result<Self> {
        if Self::id(bytes) != id {
            return Err(io::Error::other("metadata hash mismatch"));
        }
        decode(bytes)
    }
    pub fn credit(&mut self, person: Person) {
        if person != self.author.person() && !self.additional_authors.contains(&person) {
            self.additional_authors.push(person)
        }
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
    pub history: Roots,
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
            || r.history.terms.len() != r.trees.len()
            || r.history.merged.is_some() != (r.trees.len() > 1)
        {
            return Err(io::Error::other("invalid revision roots"));
        }
        Ok(r)
    }
    pub fn from_jj(c: &Commit, history: Roots, metadata_id: MetaId) -> io::Result<Self> {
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
            history,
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
impl From<&Commit> for Metadata {
    fn from(c: &Commit) -> Self {
        Self {
            message: c.description.as_bytes().into(),
            author: (&c.author).into(),
            additional_authors: vec![],
        }
    }
}
