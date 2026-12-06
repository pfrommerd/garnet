//! How objects, records and workspaces are named.
use std::fmt::Debug;
use std::hash::Hash;

/// An id of one kind of object in one store. Every id of a type is as long
/// as every other.
pub trait Id: Clone + Eq + Ord + Hash + Debug + Send + Sync + 'static {
    /// The length of the id in bytes.
    const LENGTH: usize;
    /// The prefix type accepted for lookups of this ID.
    type Prefix: Prefix;
}

/// A binary ID prefix. A half byte is stored in the high nibble of the last byte.
pub trait Prefix:
    Clone + Debug + Eq + Send + Sync + 'static + serde::Serialize + serde::de::DeserializeOwned
{
    /// Construct from packed bytes and a count of significant nibbles.
    fn from_bytes(bytes: &[u8], digits: usize) -> crate::Result<Self>;
    fn bytes(&self) -> &[u8];
    fn digits(&self) -> usize;
}

/// A prefix of a specific ID. The alphabet only affects parsing and display.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IdPrefix<I, const REVERSE: bool = false> {
    bytes: Vec<u8>,
    digits: usize,
    id: std::marker::PhantomData<fn() -> I>,
}

impl<I: Id, const REVERSE: bool> Prefix for IdPrefix<I, REVERSE> {
    fn from_bytes(bytes: &[u8], digits: usize) -> crate::Result<Self> {
        if digits == 0
            || digits > I::LENGTH * 2
            || bytes.len() != digits.div_ceil(2)
            || (digits % 2 != 0 && bytes.last().is_some_and(|b| b & 15 != 0))
        {
            return Err("invalid binary ID prefix".into());
        }
        Ok(Self {
            bytes: bytes.to_vec(),
            digits,
            id: std::marker::PhantomData,
        })
    }
    fn bytes(&self) -> &[u8] {
        &self.bytes
    }
    fn digits(&self) -> usize {
        self.digits
    }
}

impl<I: Id, const REVERSE: bool> std::str::FromStr for IdPrefix<I, REVERSE> {
    type Err = crate::Error;

    fn from_str(text: &str) -> crate::Result<Self> {
        if text.len() > I::LENGTH * 2 {
            return Err("ID prefix is too long".into());
        }
        let prefix = if REVERSE {
            jj_lib::object_id::HexPrefix::try_from_reverse_hex(text.to_ascii_lowercase())
        } else {
            jj_lib::object_id::HexPrefix::try_from_hex(text)
        }
        .ok_or("invalid ID prefix")?;
        Self::from_bytes(prefix.min_prefix_bytes(), text.len())
    }
}

impl<I, const REVERSE: bool> std::fmt::Display for IdPrefix<I, REVERSE> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let prefix = jj_lib::object_id::HexPrefix::from_bytes(&self.bytes);
        let text = if REVERSE {
            prefix.reverse_hex()
        } else {
            prefix.hex()
        };
        f.write_str(&text[..self.digits])
    }
}

impl<I, const REVERSE: bool> serde::Serialize for IdPrefix<I, REVERSE> {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        (&self.bytes, self.digits).serialize(serializer)
    }
}

impl<'de, I: Id, const REVERSE: bool> serde::Deserialize<'de> for IdPrefix<I, REVERSE> {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        let (bytes, digits) = <(Vec<u8>, usize) as serde::Deserialize>::deserialize(deserializer)?;
        Self::from_bytes(&bytes, digits).map_err(serde::de::Error::custom)
    }
}

/// Names a record of the store that jj does not address, such as a content
/// directory or the target of an alias.
pub type RecordId = [u8; 32];

/// A 16-byte workspace identity displayed in uppercase jj reverse hex.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(try_from = "String", into = "String")]
pub struct WorkspaceId([u8; 16]);

impl WorkspaceId {
    pub fn working_copy_commit(
        self,
        view: &jj_lib::op_store::View,
    ) -> Option<&jj_lib::backend::CommitId> {
        view.wc_commit_ids
            .get(jj_lib::ref_name::WorkspaceName::DEFAULT)
    }

    pub fn default_commit(
        self,
        view: &jj_lib::op_store::View,
    ) -> crate::Result<&jj_lib::backend::CommitId> {
        self.working_copy_commit(view)
            .ok_or_else(|| "Workspace has no working-copy commit (@)".into())
    }
}

impl From<[u8; 16]> for WorkspaceId {
    fn from(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }
}

impl From<WorkspaceId> for jj_lib::backend::ChangeId {
    fn from(id: WorkspaceId) -> Self {
        Self::new(id.0.to_vec())
    }
}

impl TryFrom<jj_lib::backend::ChangeId> for WorkspaceId {
    type Error = InvalidWorkspaceId;
    fn try_from(id: jj_lib::backend::ChangeId) -> std::result::Result<Self, Self::Error> {
        use jj_lib::object_id::ObjectId as _;
        id.as_bytes()
            .try_into()
            .map(Self)
            .map_err(|_| InvalidWorkspaceId)
    }
}

#[derive(Debug, thiserror::Error)]
#[error("Expected a full workspace ID (32 uppercase reverse-hex digits, K–Z)")]
pub struct InvalidWorkspaceId;

impl std::fmt::Display for WorkspaceId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            &jj_lib::backend::ChangeId::from(*self)
                .reverse_hex()
                .to_ascii_uppercase(),
        )
    }
}

impl std::str::FromStr for WorkspaceId {
    type Err = InvalidWorkspaceId;
    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        if value.len() != 32 || !value.bytes().all(|b| (b'K'..=b'Z').contains(&b)) {
            return Err(InvalidWorkspaceId);
        }
        jj_lib::backend::ChangeId::try_from_reverse_hex(&value.to_ascii_lowercase())
            .ok_or(InvalidWorkspaceId)?
            .try_into()
    }
}

impl TryFrom<String> for WorkspaceId {
    type Error = InvalidWorkspaceId;
    fn try_from(value: String) -> std::result::Result<Self, Self::Error> {
        value.parse()
    }
}

impl From<WorkspaceId> for String {
    fn from(id: WorkspaceId) -> Self {
        id.to_string()
    }
}
