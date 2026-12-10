//! The ids of a Garnet store. Each wraps the id jj names the same object by.
use std::fmt;
use std::ops::Deref;

use garnet_core::{Id, JjId, Prefix};
use jj_lib::{backend, op_store};

use crate::gitfmt::{CHANGE_ID_LEN, FILE_ID_LEN, OID_LEN};
use crate::op_archive::{OPERATION_ID_LENGTH, VIEW_ID_LENGTH};

/// A prefix of one of these IDs. The alphabet only affects parsing and display.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IdPrefix<I, const REVERSE: bool = false> {
    bytes: Vec<u8>,
    digits: usize,
    id: std::marker::PhantomData<fn() -> I>,
}

impl<I: Id, const REVERSE: bool> Prefix for IdPrefix<I, REVERSE> {
    fn from_bytes(bytes: &[u8], digits: usize) -> garnet_core::Result<Self> {
        if digits > I::LENGTH * 2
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
    type Err = garnet_core::Error;

    fn from_str(text: &str) -> garnet_core::Result<Self> {
        if text.is_empty() {
            return Err("empty ID prefix".into());
        }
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
    ) -> garnet_core::Result<&jj_lib::backend::CommitId> {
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

macro_rules! id {
    ($(#[$doc:meta])* $name:ident, $jj:ty, $length:expr, $reverse:literal) => {
        id!($(#[$doc])* $name, $jj, $length, $reverse, [0; $length]);
    };
    ($(#[$doc:meta])* $name:ident, $jj:ty, $length:expr, $reverse:literal, $root:expr) => {
        $(#[$doc])*
        #[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(pub $jj);
        impl $name {
            pub fn from_bytes(bytes: &[u8]) -> Self {
                Self(<$jj>::from_bytes(bytes))
            }
        }
        impl Id for $name {
            type Prefix = IdPrefix<Self, $reverse>;
            const LENGTH: usize = $length;

            fn root_ref() -> &'static Self {
                static ROOT: std::sync::LazyLock<$name> =
                    std::sync::LazyLock::new(|| $name::from_bytes(&$root));
                &ROOT
            }
        }
        impl jj_lib::object_id::ObjectId for $name {
            fn object_type(&self) -> String {
                self.0.object_type()
            }
            fn as_bytes(&self) -> &[u8] {
                self.0.as_bytes()
            }
            fn to_bytes(&self) -> Vec<u8> {
                self.0.to_bytes()
            }
            fn hex(&self) -> String {
                self.0.hex()
            }
        }
        impl JjId<$jj> for $name {
            fn as_jj(&self) -> &$jj {
                &self.0
            }
            fn into_jj(self) -> $jj {
                self.0
            }
            fn from_jj(id: $jj) -> Self {
                Self(id)
            }
        }
        impl Deref for $name {
            type Target = $jj;
            fn deref(&self) -> &$jj {
                &self.0
            }
        }
        impl PartialEq<$jj> for $name {
            fn eq(&self, other: &$jj) -> bool {
                self.0 == *other
            }
        }
        impl PartialEq<$name> for $jj {
            fn eq(&self, other: &$name) -> bool {
                *self == other.0
            }
        }
        impl From<$jj> for $name {
            fn from(id: $jj) -> Self {
                Self(id)
            }
        }
        impl From<&$jj> for $name {
            fn from(id: &$jj) -> Self {
                Self(id.clone())
            }
        }
        impl From<$name> for $jj {
            fn from(id: $name) -> Self {
                id.0
            }
        }
        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                fmt::Debug::fmt(&self.0, f)
            }
        }
    };
}

id!(CommitId, backend::CommitId, OID_LEN, false);
id!(ChangeId, backend::ChangeId, CHANGE_ID_LEN, true);
id!(
    TreeId,
    backend::TreeId,
    OID_LEN,
    false,
    crate::content_archive::TreeRecord::empty().id()
);
id!(
    /// A blob's id followed by its size. The all-zero root is reserved.
    FileId,
    backend::FileId,
    FILE_ID_LEN, false
);
id!(
    /// A symlink target's ID. The all-zero root is reserved.
    SymlinkId, backend::SymlinkId, OID_LEN, false
);
id!(
    OperationId,
    op_store::OperationId,
    OPERATION_ID_LENGTH,
    false
);
id!(
    /// The root names the synthetic view containing only the root commit as its head.
    ViewId, op_store::ViewId, VIEW_ID_LENGTH, false
);

/// A commit, a directory and an operation in these ids.
pub type Commit = garnet_core::objects::CommitData<CommitId, ChangeId, TreeId>;
pub type Tree = garnet_core::objects::TreeData<FileId, SymlinkId, TreeId, CommitId>;
pub type Operation = garnet_core::objects::OperationData<OperationId, ViewId>;

/// A commit id is stored as its 32 bytes, with no length in front.
impl serde::Serialize for CommitId {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use jj_lib::object_id::ObjectId as _;
        <[u8; OID_LEN]>::try_from(self.0.as_bytes())
            .map_err(serde::ser::Error::custom)?
            .serialize(serializer)
    }
}
impl<'de> serde::Deserialize<'de> for CommitId {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        <[u8; OID_LEN]>::deserialize(deserializer).map(|id| Self::from_bytes(&id))
    }
}
