//! Wire format of the flat import metadata. The namespace slot remains empty
//! for compatibility with the v1 native record encoding.
use crate::native::{Extension, NativeCommit};
use bincode::Options as _;
use serde::{Deserialize, Serialize};
use std::io;

pub const COMMITTER: &[u8] = b"git-committer";
pub const SIGNATURE: &[u8] = b"git-signature";
pub const EXTRA: &[u8] = b"git-extra-metadata";

pub fn field(key: &[u8], value: Vec<u8>) -> Extension {
    Extension {
        namespace: String::new(),
        key: key.to_vec(),
        value,
    }
}
pub fn get<'a>(c: &'a NativeCommit, key: &[u8]) -> Option<&'a [u8]> {
    c.headers
        .iter()
        .find(|h| h.namespace.is_empty() && h.key == key)
        .map(|h| h.value.as_slice())
}

/// Only bytes not derivable from the native fields. The two tails preserve
/// the position of a folded Git signature among other optional Git headers.
#[derive(Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Extra {
    pub sha256: bool,
    pub author_spelling: Option<Vec<u8>>,
    pub before_signature: Vec<u8>,
    pub after_signature: Vec<u8>,
}
impl Extra {
    pub fn encode(&self) -> io::Result<Vec<u8>> {
        bincode::serialize(self).map_err(io::Error::other)
    }
    pub fn decode(bytes: &[u8]) -> io::Result<Self> {
        bincode::DefaultOptions::new()
            .with_fixint_encoding()
            .with_limit(bytes.len() as u64)
            .reject_trailing_bytes()
            .deserialize(bytes)
            .map_err(io::Error::other)
    }
}
