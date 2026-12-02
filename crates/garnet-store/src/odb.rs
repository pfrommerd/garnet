//! Object database: git objects addressed by their SHA-256 id.
//!
//! Objects are stored individually ("loose") under `loose/<aa>/<rest>`. Each
//! stored object has a two-byte header (kind, encoding) followed by the
//! payload, which is zstd-compressed when that helps.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::Mutex;

use bytes::Bytes;
use thiserror::Error;

use crate::gitfmt;
use crate::gitfmt::FormatError;
use crate::gitfmt::Oid;
use crate::gitfmt::StoredTree;
use crate::remote::Remote;
use crate::remote::RemoteError;

#[derive(Debug, Error)]
pub enum OdbError {
    #[error(transparent)]
    Remote(#[from] RemoteError),
    #[error(transparent)]
    Format(#[from] FormatError),
    #[error("Corrupt stored object {id}: {reason}")]
    Corrupt { id: String, reason: String },
    #[error("Object {id} is a {actual:?}, expected a {expected:?}")]
    WrongKind {
        id: String,
        expected: Kind,
        actual: Kind,
    },
}

pub type OdbResult<T> = Result<T, OdbError>;

/// Git object type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    Commit = 1,
    Tree = 2,
    Blob = 3,
}

impl Kind {
    pub fn git_name(self) -> &'static str {
        match self {
            Self::Commit => "commit",
            Self::Tree => "tree",
            Self::Blob => "blob",
        }
    }

    fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            1 => Some(Self::Commit),
            2 => Some(Self::Tree),
            3 => Some(Self::Blob),
            _ => None,
        }
    }
}

const ENCODING_RAW: u8 = 0;
const ENCODING_ZSTD: u8 = 1;
const COMPRESS_MIN_LEN: usize = 256;
/// Stored header: kind, encoding, then the git object size as u64 LE.
const HEADER_LEN: usize = 10;

/// Encodes an object for storage. `git_size` is the size of the object as
/// git sees it, which differs from the payload length for trees.
pub fn encode_stored(kind: Kind, git_size: u64, payload: &[u8]) -> Vec<u8> {
    let compressed = (payload.len() >= COMPRESS_MIN_LEN)
        .then(|| zstd::bulk::compress(payload, 3).ok())
        .flatten()
        .filter(|compressed| compressed.len() + 8 < payload.len());
    let (encoding, body) = match &compressed {
        Some(compressed) => (ENCODING_ZSTD, compressed.as_slice()),
        None => (ENCODING_RAW, payload),
    };
    let mut out = Vec::with_capacity(body.len() + HEADER_LEN);
    out.push(kind as u8);
    out.push(encoding);
    out.extend_from_slice(&git_size.to_le_bytes());
    out.extend_from_slice(body);
    out
}

/// Decodes the header of a stored object into its kind and git object size.
pub fn decode_header(id: &Oid, data: &[u8]) -> OdbResult<(Kind, u64)> {
    let corrupt = |reason: &str| OdbError::Corrupt {
        id: gitfmt::hex(id),
        reason: reason.to_owned(),
    };
    if data.len() < HEADER_LEN {
        return Err(corrupt("truncated header"));
    }
    let kind = Kind::from_byte(data[0]).ok_or_else(|| corrupt("unknown kind"))?;
    let size = u64::from_le_bytes(data[2..HEADER_LEN].try_into().unwrap());
    Ok((kind, size))
}

/// Decodes a stored object into its kind and payload.
pub fn decode_stored(id: &Oid, data: Bytes) -> OdbResult<(Kind, Bytes)> {
    let corrupt = |reason: &str| OdbError::Corrupt {
        id: gitfmt::hex(id),
        reason: reason.to_owned(),
    };
    let (kind, _git_size) = decode_header(id, &data)?;
    match data[1] {
        ENCODING_RAW => Ok((kind, data.slice(HEADER_LEN..))),
        ENCODING_ZSTD => {
            let payload = zstd::stream::decode_all(&data[HEADER_LEN..])
                .map_err(|err| corrupt(&format!("zstd: {err}")))?;
            Ok((kind, Bytes::from(payload)))
        }
        _ => Err(corrupt("unknown encoding")),
    }
}

/// Content-addressed store of git objects.
#[derive(Debug)]
pub struct Odb {
    remote: Arc<Remote>,
    /// Objects this process knows are present, to skip redundant uploads.
    known: Mutex<HashSet<Oid>>,
}

impl Odb {
    pub fn new(remote: Arc<Remote>) -> Self {
        Self {
            remote,
            known: Mutex::default(),
        }
    }

    pub fn remote(&self) -> &Arc<Remote> {
        &self.remote
    }

    fn loose_key(id: &Oid) -> String {
        let hex = gitfmt::hex(id);
        format!("loose/{}/{}", &hex[..2], &hex[2..])
    }

    /// Reads an object's kind and stored payload.
    ///
    /// The payload of a commit or blob is the git object body. The payload of
    /// a tree is an encoded [`StoredTree`].
    pub async fn read(&self, id: &Oid) -> OdbResult<Option<(Kind, Bytes)>> {
        let Some(data) = self.remote.get(&Self::loose_key(id)).await? else {
            return Ok(None);
        };
        self.known.lock().unwrap().insert(*id);
        decode_stored(id, data).map(Some)
    }

    /// Reads an object's kind and git object size without fetching its
    /// content.
    pub async fn read_header(&self, id: &Oid) -> OdbResult<Option<(Kind, u64)>> {
        if *id == gitfmt::empty_tree_oid() {
            return Ok(Some((Kind::Tree, 0)));
        }
        let key = Self::loose_key(id);
        match self.remote.get_range(&key, 0..HEADER_LEN as u64).await {
            Ok(data) => {
                self.known.lock().unwrap().insert(*id);
                decode_header(id, &data).map(Some)
            }
            Err(err) if err.is_not_found() => Ok(None),
            Err(err) => Err(err.into()),
        }
    }

    /// Returns whether the object is known to this process or present in the
    /// store.
    pub async fn contains(&self, id: &Oid) -> OdbResult<bool> {
        if self.known.lock().unwrap().contains(id) {
            return Ok(true);
        }
        Ok(self.read_header(id).await?.is_some())
    }

    /// Reads an object and checks that it has the expected kind.
    pub async fn read_kind(&self, id: &Oid, expected: Kind) -> OdbResult<Option<Bytes>> {
        match self.read(id).await? {
            None => Ok(None),
            Some((kind, payload)) if kind == expected => Ok(Some(payload)),
            Some((actual, _)) => Err(OdbError::WrongKind {
                id: gitfmt::hex(id),
                expected,
                actual,
            }),
        }
    }

    /// Reads an object as git would see it: kind and exact git object body.
    pub async fn read_git(&self, id: &Oid) -> OdbResult<Option<(Kind, Bytes)>> {
        if *id == gitfmt::empty_tree_oid() {
            return Ok(Some((Kind::Tree, Bytes::new())));
        }
        match self.read(id).await? {
            Some((Kind::Tree, payload)) => {
                let tree = StoredTree::decode(&payload)?;
                Ok(Some((Kind::Tree, Bytes::from(tree.git))))
            }
            other => Ok(other),
        }
    }

    /// Stores an object under `id`. Writing an object that already exists is
    /// harmless: objects are immutable and content-addressed.
    pub async fn write(
        &self,
        kind: Kind,
        id: &Oid,
        git_size: u64,
        payload: &[u8],
    ) -> OdbResult<()> {
        if self.known.lock().unwrap().contains(id) {
            return Ok(());
        }
        let data = Bytes::from(encode_stored(kind, git_size, payload));
        self.remote.put(&Self::loose_key(id), data).await?;
        self.known.lock().unwrap().insert(*id);
        Ok(())
    }

    pub async fn write_blob(&self, content: &[u8]) -> OdbResult<Oid> {
        let id = gitfmt::hash_object("blob", content);
        self.write(Kind::Blob, &id, content.len() as u64, content)
            .await?;
        Ok(id)
    }

    pub async fn write_tree(&self, tree: &StoredTree) -> OdbResult<Oid> {
        let id = tree.oid();
        if id != gitfmt::empty_tree_oid() {
            self.write(Kind::Tree, &id, tree.git.len() as u64, &tree.encode())
                .await?;
        }
        Ok(id)
    }

    pub async fn read_tree(&self, id: &Oid) -> OdbResult<Option<StoredTree>> {
        if *id == gitfmt::empty_tree_oid() {
            return Ok(Some(StoredTree {
                git: vec![],
                sizes: vec![],
            }));
        }
        match self.read_kind(id, Kind::Tree).await? {
            Some(payload) => Ok(Some(StoredTree::decode(&payload)?)),
            None => Ok(None),
        }
    }

    pub async fn write_commit(&self, data: &[u8]) -> OdbResult<Oid> {
        let id = gitfmt::hash_object("commit", data);
        self.write(Kind::Commit, &id, data.len() as u64, data)
            .await?;
        Ok(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_encoding_roundtrips() {
        let id = [0; 32];
        for payload in [vec![], vec![1, 2, 3], vec![b'x'; 10_000]] {
            let stored = encode_stored(Kind::Blob, payload.len() as u64, &payload);
            assert_eq!(
                decode_header(&id, &stored).unwrap(),
                (Kind::Blob, payload.len() as u64)
            );
            let (kind, decoded) = decode_stored(&id, Bytes::from(stored)).unwrap();
            assert_eq!(kind, Kind::Blob);
            assert_eq!(decoded.as_ref(), payload.as_slice());
        }
    }
}
