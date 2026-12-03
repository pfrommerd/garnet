//! Version 1 commit identity. Wire fields are in declaration order, bincode 1
//! fixed-width little endian, length-prefixed vectors. No maps or host sizes.
use crate::gitfmt::Oid;
use bincode::Options as _;
use jj_lib::backend::{
    ChangeId, Commit, CommitId, MillisSinceEpoch, SecureSig, Signature, Timestamp, TreeId,
};
use jj_lib::merge::Merge;
use jj_lib::object_id::ObjectId as _;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::io;

const PREFIX: &[u8] = b"garnet:commit\0\x01";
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
pub struct Extension {
    pub namespace: String,
    pub key: Vec<u8>,
    pub value: Vec<u8>,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeCommit {
    pub parents: Vec<Oid>,
    pub trees: Vec<Oid>,
    pub labels: Vec<String>,
    pub change_id: [u8; 16],
    pub author: Identity,
    pub committer: Identity,
    pub message: Vec<u8>,
    pub headers: Vec<Extension>,
    pub signature: Option<Vec<u8>>,
}
impl NativeCommit {
    pub fn from_jj(c: &Commit) -> io::Result<Self> {
        let oid = |b: &[u8]| b.try_into().map_err(io::Error::other);
        let mut record = Self {
            parents: c
                .parents
                .iter()
                .map(|p| oid(p.as_bytes()))
                .collect::<io::Result<_>>()?,
            trees: c
                .root_tree
                .iter()
                .map(|p| oid(p.as_bytes()))
                .collect::<io::Result<_>>()?,
            labels: c.conflict_labels.iter().cloned().collect(),
            change_id: c
                .change_id
                .as_bytes()
                .try_into()
                .map_err(io::Error::other)?,
            author: (&c.author).into(),
            committer: (&c.committer).into(),
            message: c.description.as_bytes().into(),
            headers: vec![],
            signature: c.secure_sig.as_ref().map(|s| s.sig.clone()),
        };
        // jj has no extension slot. A bridge write carries Git data here only
        // on input; backend reads and write results expose only native signatures.
        if let Some(s) = &c.secure_sig
            && s.data.starts_with(b"tree ")
        {
            let recipe = crate::git_signing::Projection::from_bytes(&s.data, &record)?;
            record.headers.push(recipe.extension());
            record.headers.push(Extension {
                namespace: "git-signature".into(),
                key: b"signature".to_vec(),
                value: s.sig.clone(),
            });
            record.signature = None;
        } else if let Some(s) = &c.secure_sig {
            let signed = Self::decode(&s.data)?;
            record.headers = signed.headers;
            if record.signing_bytes()? != s.data {
                return Err(io::Error::other(
                    "native signature payload differs from commit",
                ));
            }
        }
        Ok(record)
    }
    pub fn encode(&self) -> io::Result<Vec<u8>> {
        let mut bytes = PREFIX.to_vec();
        bincode::serialize_into(&mut bytes, self).map_err(io::Error::other)?;
        Ok(bytes)
    }
    pub fn id(bytes: &[u8]) -> Oid {
        Sha256::digest(bytes).into()
    }
    pub fn is_native(bytes: &[u8]) -> bool {
        bytes.starts_with(PREFIX)
    }
    pub fn decode(bytes: &[u8]) -> io::Result<Self> {
        let bytes = bytes
            .strip_prefix(PREFIX)
            .ok_or_else(|| io::Error::other("unknown native commit version"))?;
        let c: Self = bincode::DefaultOptions::new()
            .with_fixint_encoding()
            .with_limit(bytes.len() as u64)
            .reject_trailing_bytes()
            .deserialize(bytes)
            .map_err(io::Error::other)?;
        if c.parents.is_empty()
            || c.trees.len() % 2 != 1
            || !(c.labels.len() == c.trees.len() || c.labels == [""])
        {
            return Err(io::Error::other("invalid native commit terms"));
        }
        Ok(c)
    }
    pub fn to_jj(&self) -> io::Result<Commit> {
        let secure_sig = if let Some(sig) = &self.signature
            && !self.has_legacy_git_signature()
        {
            Some(SecureSig {
                data: self.signing_bytes()?,
                sig: sig.clone(),
            })
        } else {
            None
        };
        Ok(Commit {
            parents: self
                .parents
                .iter()
                .map(|p| CommitId::from_bytes(p))
                .collect(),
            predecessors: vec![],
            root_tree: Merge::from_vec(
                self.trees
                    .iter()
                    .map(|p| TreeId::from_bytes(p))
                    .collect::<Vec<_>>(),
            ),
            conflict_labels: Merge::from_vec(self.labels.clone()),
            change_id: ChangeId::from_bytes(&self.change_id),
            description: String::from_utf8_lossy(&self.message).into_owned(),
            author: self.author.to_jj(),
            committer: self.committer.to_jj(),
            secure_sig,
        })
    }
}
