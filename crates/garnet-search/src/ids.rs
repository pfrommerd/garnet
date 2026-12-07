//! Binary IDs for the native search cache and socket protocol. SQL keys and
//! page URLs are rendered as text only where they cross those boundaries.
use garnet_core::{Id, Result};
use jj_lib::object_id::ObjectId as _;
use serde::{Deserialize, Serialize};

macro_rules! search_id {
    ($name:ident, $jj:ident, $len:expr, $parse:ident, $render:ident, $reverse:literal) => {
        #[derive(
            Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize,
        )]
        #[serde(transparent)]
        pub struct $name([u8; $len]);

        impl Id for $name {
            type Prefix = garnet_core::IdPrefix<Self, $reverse>;
            const LENGTH: usize = $len;
        }
        impl $name {
            pub fn from_bytes(bytes: [u8; $len]) -> Self {
                Self(bytes)
            }
            pub fn into_bytes(self) -> [u8; $len] {
                self.0
            }
            pub fn into_jj(self) -> jj_lib::backend::$jj {
                jj_lib::backend::$jj::from_bytes(&self.0)
            }
            pub fn $render(self) -> String {
                self.into_jj().$render()
            }
        }
        impl TryFrom<&jj_lib::backend::$jj> for $name {
            type Error = garnet_core::Error;
            fn try_from(id: &jj_lib::backend::$jj) -> Result<Self> {
                Ok(Self(id.as_bytes().try_into()?))
            }
        }
        impl std::str::FromStr for $name {
            type Err = garnet_core::Error;
            fn from_str(text: &str) -> Result<Self> {
                let id = jj_lib::backend::$jj::$parse(text)
                    .ok_or(concat!("invalid ", stringify!($jj)))?;
                Self::try_from(&id)
            }
        }
    };
}

search_id!(SearchCommitId, CommitId, 32, try_from_hex, hex, false);
search_id!(
    SearchChangeId,
    ChangeId,
    16,
    try_from_reverse_hex,
    reverse_hex,
    true
);

/// The operation a search resolved its revset at.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct SearchOperationId([u8; 64]);

impl Id for SearchOperationId {
    type Prefix = garnet_core::IdPrefix<Self, false>;
    const LENGTH: usize = 64;
}
impl SearchOperationId {
    pub fn into_jj(self) -> jj_lib::op_store::OperationId {
        jj_lib::op_store::OperationId::from_bytes(&self.0)
    }
    pub fn hex(self) -> String {
        self.into_jj().hex()
    }
}
impl TryFrom<&jj_lib::op_store::OperationId> for SearchOperationId {
    type Error = garnet_core::Error;
    fn try_from(id: &jj_lib::op_store::OperationId) -> Result<Self> {
        Ok(Self(id.as_bytes().try_into()?))
    }
}
impl std::str::FromStr for SearchOperationId {
    type Err = garnet_core::Error;
    fn from_str(text: &str) -> Result<Self> {
        let id = jj_lib::op_store::OperationId::try_from_hex(text).ok_or("invalid OperationId")?;
        Self::try_from(&id)
    }
}
// serde implements arrays only up to 32 elements.
impl Serialize for SearchOperationId {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        let (a, b) = self.0.split_at(32);
        let halves: [[u8; 32]; 2] = [a.try_into().unwrap(), b.try_into().unwrap()];
        halves.serialize(s)
    }
}
impl<'de> Deserialize<'de> for SearchOperationId {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let [a, b] = <[[u8; 32]; 2]>::deserialize(d)?;
        let mut id = [0; 64];
        id[..32].copy_from_slice(&a);
        id[32..].copy_from_slice(&b);
        Ok(Self(id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use garnet_core::Prefix as _;

    #[test]
    fn prefixes_hold_binary_digits_not_the_display_alphabet() {
        let commit: <SearchCommitId as Id>::Prefix = "01F".parse().unwrap();
        let change: <SearchChangeId as Id>::Prefix = "ZYK".parse().unwrap();
        assert_eq!(commit.bytes(), &[0x01, 0xf0]);
        assert_eq!(change.bytes(), commit.bytes());
        assert_eq!(change.digits(), 3);
        assert_eq!(commit.to_string(), "01f");
        assert_eq!(change.to_string(), "zyk");
        assert!(<SearchCommitId as Id>::Prefix::from_bytes(&[0x01, 0xff], 3).is_err());
        assert!("z".parse::<<SearchCommitId as Id>::Prefix>().is_err());
        assert!("f".parse::<<SearchChangeId as Id>::Prefix>().is_err());
    }
}
