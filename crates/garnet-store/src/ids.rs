//! The ids of a Garnet store. Each wraps the id jj names the same object by.
use std::fmt;
use std::ops::Deref;

use garnet_core::{Id, JjId};
use jj_lib::{backend, op_store};

use crate::gitfmt::{CHANGE_ID_LEN, FILE_ID_LEN, OID_LEN};
use crate::op_archive::{OPERATION_ID_LENGTH, VIEW_ID_LENGTH};

macro_rules! id {
    ($(#[$doc:meta])* $name:ident, $jj:ty, $length:expr, $reverse:literal) => {
        $(#[$doc])*
        #[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(pub $jj);
        impl $name {
            pub fn from_bytes(bytes: &[u8]) -> Self {
                Self(<$jj>::from_bytes(bytes))
            }
        }
        impl Id for $name {
            type Prefix = garnet_core::IdPrefix<Self, $reverse>;
            const LENGTH: usize = $length;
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
id!(TreeId, backend::TreeId, OID_LEN, false);
id!(
    /// A blob's id followed by its size.
    FileId,
    backend::FileId,
    FILE_ID_LEN, false
);
id!(SymlinkId, backend::SymlinkId, OID_LEN, false);
id!(
    OperationId,
    op_store::OperationId,
    OPERATION_ID_LENGTH,
    false
);
id!(ViewId, op_store::ViewId, VIEW_ID_LENGTH, false);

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
