//! Directory permissions from `.owner` files.
//!
//! A directory may hold a `.owner` file saying how access there differs
//! from its parent directory's, in terms of signing keys:
//!
//! ```kdl
//! restrict * write create own
//! grant "ssh-ed25519 AAAAC3Nz..." write create own name=daniel
//! ```
//!
//! For each key and permission, the nearest `.owner` file up the tree that
//! mentions it decides, an entry naming the key taking precedence over one
//! for everyone ([`Access::apply`]). A directory without a file has its
//! parent's access, an empty file changes nothing, and a tree with no files
//! is unrestricted.
//!
//! This crate does no I/O and enforces nothing. [`Policy`] is given the
//! `.owner` files of a tree and answers questions about it; [`signer`]
//! identifies the key behind a commit signature. Enforcement belongs to
//! store implementations that wrap the low-level stores.

mod key;
mod owner;
mod policy;

pub use key::Key;
pub use key::KeyError;
pub use key::SignatureError;
pub use key::signer;
pub use owner::OwnerFile;
pub use owner::OwnerFileError;
pub use owner::Rule;
pub use policy::Access;
pub use policy::Change;
pub use policy::ChangeKind;
pub use policy::Denied;
pub use policy::Holders;
pub use policy::Policy;

/// Name of the permissions file in a directory.
pub const OWNER_FILE: &str = ".owner";

/// The namespace jj and git sign commits under with SSH keys.
pub const SIGNATURE_NAMESPACE: &str = "git";

/// Something a key may do in a directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Permission {
    /// See the directory's entries and their contents.
    Read,
    /// Modify or remove existing entries.
    Write,
    /// Add entries.
    Create,
    /// Add, change or remove the directory's `.owner` file.
    Own,
}

impl Permission {
    pub const ALL: [Self; 4] = [Self::Read, Self::Write, Self::Create, Self::Own];

    pub fn name(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Write => "write",
            Self::Create => "create",
            Self::Own => "own",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.name() == name)
    }
}

impl std::fmt::Display for Permission {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

/// A set of [`Permission`]s.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct PermissionSet(u8);

impl PermissionSet {
    pub const EMPTY: Self = Self(0);
    pub const ALL: Self = Self(0b1111);

    pub fn contains(self, permission: Permission) -> bool {
        self.0 & (1 << permission as u8) != 0
    }

    pub fn insert(&mut self, permission: Permission) {
        self.0 |= 1 << permission as u8;
    }

    pub fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// The permissions in `self` that are not in `other`.
    pub fn difference(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }

    pub fn intersection(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }

    pub fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub fn iter(self) -> impl Iterator<Item = Permission> {
        Permission::ALL
            .into_iter()
            .filter(move |p| self.contains(*p))
    }
}

impl FromIterator<Permission> for PermissionSet {
    fn from_iter<I: IntoIterator<Item = Permission>>(iter: I) -> Self {
        let mut set = Self::EMPTY;
        for permission in iter {
            set.insert(permission);
        }
        set
    }
}

impl std::fmt::Debug for PermissionSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_set().entries(self.iter()).finish()
    }
}
