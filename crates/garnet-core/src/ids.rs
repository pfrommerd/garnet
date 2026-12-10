//! How objects are named.
use std::fmt::Debug;
use std::hash::Hash;

/// An id of one kind of object in one store. Every id of a type is as long
/// as every other.
pub trait Id: Clone + Eq + Ord + Hash + Debug + Send + Sync + 'static {
    /// The length of the id in bytes.
    const LENGTH: usize;
    /// The prefix type accepted for lookups of this ID.
    type Prefix: Prefix;

    /// The root ID for this type. Some types reserve this value without a readable object.
    fn root() -> Self {
        Self::root_ref().clone()
    }

    /// Borrow the root ID, for APIs that return ID references.
    fn root_ref() -> &'static Self;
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
