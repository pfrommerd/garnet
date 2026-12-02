//! Evaluating the `.owner` files of a tree.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use crate::Key;
use crate::OWNER_FILE;
use crate::OwnerFile;
use crate::Permission;
use crate::PermissionSet;

/// What every key may do in one directory, with its parents taken into
/// account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Access {
    /// What a key not listed in `keys` may do.
    everyone: PermissionSet,
    /// The keys whose permissions differ from `everyone`.
    keys: BTreeMap<Key, PermissionSet>,
}

/// The keys holding one permission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Holders {
    Only(BTreeSet<Key>),
    EveryoneExcept(BTreeSet<Key>),
}

impl Access {
    /// The access where no `.owner` file applies: every key may do
    /// everything.
    pub fn unrestricted() -> Self {
        Self {
            everyone: PermissionSet::ALL,
            keys: BTreeMap::new(),
        }
    }

    /// The access in a directory holding `file`, given its parent's.
    ///
    /// For each key and permission, an entry of the file naming the key
    /// decides; failing that an entry for everyone; failing that the
    /// parent.
    pub fn apply(&self, file: &OwnerFile) -> Self {
        let everyone = file.everyone().apply(self.everyone);
        let mut keys = BTreeMap::new();
        for key in self.keys.keys() {
            keys.insert(key.clone(), file.everyone().apply(self.permissions(key)));
        }
        for (key, rule) in file.keys() {
            let held = file.everyone().apply(self.permissions(key));
            keys.insert(key.clone(), rule.apply(held));
        }
        keys.retain(|_, held| *held != everyone);
        Self { everyone, keys }
    }

    pub fn permissions(&self, key: &Key) -> PermissionSet {
        self.keys.get(key).copied().unwrap_or(self.everyone)
    }

    pub fn allows(&self, key: &Key, permission: Permission) -> bool {
        self.permissions(key).contains(permission)
    }

    /// What a key that no `.owner` file names may do.
    pub fn everyone(&self) -> PermissionSet {
        self.everyone
    }

    /// The keys whose permissions differ from [`Access::everyone`].
    pub fn keys(&self) -> impl Iterator<Item = (&Key, PermissionSet)> {
        self.keys.iter().map(|(key, held)| (key, *held))
    }

    pub fn holders(&self, permission: Permission) -> Holders {
        let general = self.everyone.contains(permission);
        let exceptions = self
            .keys
            .iter()
            .filter(|(_, held)| held.contains(permission) != general)
            .map(|(key, _)| key.clone())
            .collect();
        if general {
            Holders::EveryoneExcept(exceptions)
        } else {
            Holders::Only(exceptions)
        }
    }
}

/// What happened to one path between two trees.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    Added,
    Modified,
    Removed,
}

/// A changed file or symlink.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    /// Path from the root of the tree, `/`-separated.
    pub path: String,
    pub kind: ChangeKind,
}

impl Change {
    pub fn new(path: impl Into<String>, kind: ChangeKind) -> Self {
        Self {
            path: path.into(),
            kind,
        }
    }

    /// The directory the change happens in, and the permission the one
    /// making it needs there.
    pub fn requires(&self) -> (&str, Permission) {
        let (directory, name) = self.path.rsplit_once('/').unwrap_or(("", &self.path));
        let needed = match self.kind {
            _ if name == OWNER_FILE => Permission::Own,
            ChangeKind::Added => Permission::Create,
            ChangeKind::Modified | ChangeKind::Removed => Permission::Write,
        };
        (directory, needed)
    }
}

/// Why a key may not make a change.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("Key {key} may not change '{path}': it needs {needed} in '/{directory}'")]
pub struct Denied {
    pub key: Key,
    pub path: String,
    pub directory: String,
    pub needed: Permission,
}

/// The `.owner` files of one tree, by directory.
///
/// It need not hold every file of the tree: [`Policy::access`] for a
/// directory is right as long as the files of that directory and of all its
/// parents have been added.
#[derive(Debug, Clone, Default)]
pub struct Policy {
    /// Keyed by directory path, `/`-separated; the root is the empty string.
    files: BTreeMap<String, OwnerFile>,
}

impl Policy {
    pub fn new() -> Self {
        Self::default()
    }

    /// Records the `.owner` file of `directory` (the empty string for the
    /// root).
    pub fn insert(&mut self, directory: &str, file: OwnerFile) {
        self.files
            .insert(directory.trim_matches('/').to_owned(), file);
    }

    /// The access in `directory`, which need not exist in the tree: a
    /// directory without an `.owner` file has its parent's access.
    pub fn access(&self, directory: &str) -> Access {
        let directory = directory.trim_matches('/');
        let mut access = Access::unrestricted();
        if let Some(file) = self.files.get("") {
            access = access.apply(file);
        }
        let ends = directory
            .match_indices('/')
            .map(|(index, _)| index)
            .chain((!directory.is_empty()).then_some(directory.len()));
        for end in ends {
            if let Some(file) = self.files.get(&directory[..end]) {
                access = access.apply(file);
            }
        }
        access
    }

    /// Checks that `key` may make `change` to the tree this policy
    /// describes.
    ///
    /// To judge a commit, build the policy from its parent's tree, not its
    /// own: otherwise a commit could grant itself whatever it needs.
    pub fn check(&self, key: &Key, change: &Change) -> Result<(), Denied> {
        let (directory, needed) = change.requires();
        if !self.access(directory).allows(key, needed) {
            return Err(Denied {
                key: key.clone(),
                path: change.path.clone(),
                directory: directory.to_owned(),
                needed,
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Permission::*;
    use crate::key::tests::key;

    fn set(permissions: &[Permission]) -> PermissionSet {
        permissions.iter().copied().collect()
    }

    fn parse(text: &str) -> OwnerFile {
        let mut text = text.to_owned();
        for seed in 1..=9 {
            text = text.replace(&format!("K{seed}"), &format!("\"{}\"", key(seed)));
        }
        OwnerFile::parse(&text).unwrap()
    }

    /// Root: only key 1 owns; key 3 cannot write. `src`: nobody but key 2
    /// writes or creates, and key 4 cannot read. `src/vault`: closed to
    /// everyone but key 1. `src/vault/shared`: key 3 may read again.
    fn policy() -> Policy {
        let mut policy = Policy::new();
        policy.insert(
            "",
            parse("restrict * own\ngrant K1 own\nrestrict K3 write create"),
        );
        policy.insert(
            "src",
            parse("restrict * write create\ngrant K2 write create\nrestrict K4 read"),
        );
        policy.insert(
            "src/vault",
            parse("restrict * read write create own\ngrant K1 read write create own"),
        );
        policy.insert("src/vault/shared", parse("grant K3 read"));
        policy
    }

    #[test]
    fn no_files_means_unrestricted() {
        let policy = Policy::new();
        assert_eq!(policy.access("any/where"), Access::unrestricted());
        assert_eq!(policy.access("").permissions(&key(9)), PermissionSet::ALL);
        assert_eq!(
            policy.access("").holders(Read),
            Holders::EveryoneExcept(BTreeSet::new())
        );
    }

    #[test]
    fn an_empty_file_changes_nothing() {
        let mut policy = policy();
        let before = policy.access("src/deep");
        policy.insert("src/deep", OwnerFile::default());
        assert_eq!(policy.access("src/deep"), before);
        assert_eq!(policy.access("src/deep"), policy.access("src"));
    }

    #[test]
    fn files_grant_and_restrict_relative_to_the_parent() {
        let policy = policy();
        let root = policy.access("");
        assert_eq!(root.everyone(), set(&[Read, Write, Create]));
        assert_eq!(root.permissions(&key(1)), PermissionSet::ALL);
        assert_eq!(root.permissions(&key(3)), set(&[Read]));
        assert_eq!(root.holders(Own), Holders::Only([key(1)].into()));
        assert_eq!(
            root.holders(Write),
            Holders::EveryoneExcept([key(3)].into())
        );

        let src = policy.access("src");
        assert_eq!(src.everyone(), set(&[Read]));
        // The restriction for everyone applies to key 1 as well, which
        // keeps what the root gave it beyond that.
        assert_eq!(src.permissions(&key(1)), set(&[Read, Own]));
        // An entry naming a key beats the entry for everyone.
        assert_eq!(src.permissions(&key(2)), set(&[Read, Write, Create]));
        assert_eq!(src.permissions(&key(4)), PermissionSet::EMPTY);
        assert_eq!(src.holders(Read), Holders::EveryoneExcept([key(4)].into()));
        assert_eq!(src.holders(Write), Holders::Only([key(2)].into()));
    }

    #[test]
    fn a_subdirectory_can_grant_what_its_parent_withholds() {
        let policy = policy();
        let vault = policy.access("src/vault");
        assert_eq!(vault.everyone(), PermissionSet::EMPTY);
        assert_eq!(vault.holders(Read), Holders::Only([key(1)].into()));
        // Key 2's grant in `src` does not survive the restriction for
        // everyone below it.
        assert_eq!(vault.permissions(&key(2)), PermissionSet::EMPTY);

        let shared = policy.access("src/vault/shared");
        assert_eq!(shared.permissions(&key(3)), set(&[Read]));
        assert_eq!(shared.permissions(&key(1)), PermissionSet::ALL);
        assert_eq!(shared.permissions(&key(9)), PermissionSet::EMPTY);
    }

    #[test]
    fn directories_without_a_file_inherit() {
        let policy = policy();
        assert_eq!(policy.access("docs/api"), policy.access(""));
        assert_eq!(policy.access("src/deep"), policy.access("src"));
        assert_eq!(policy.access("/src/deep/"), policy.access("src"));
        // A name that merely starts like a restricted directory.
        assert_eq!(policy.access("srcs"), policy.access(""));
        assert_eq!(
            policy.access("src/vault/shared/deeper"),
            policy.access("src/vault/shared")
        );
    }

    #[test]
    fn keys_equal_to_everyone_are_not_listed() {
        let mut policy = Policy::new();
        policy.insert("", parse("restrict K1 write"));
        policy.insert("back", parse("grant K1 write"));
        assert_eq!(policy.access("").keys().count(), 1);
        assert_eq!(policy.access("back"), Access::unrestricted());
    }

    #[test]
    fn changes_need_the_matching_permission() {
        let policy = policy();
        let check = |seed, path: &str, kind| policy.check(&key(seed), &Change::new(path, kind));

        assert!(check(9, "README", ChangeKind::Modified).is_ok());
        assert!(check(9, "NEW", ChangeKind::Added).is_ok());
        // Key 3 only reads at the root.
        assert!(check(3, "README", ChangeKind::Removed).is_err());
        let denied = check(3, "NEW", ChangeKind::Added).unwrap_err();
        assert_eq!(denied.directory, "");
        assert_eq!(denied.needed, Create);
        // Only key 2 changes `src`.
        assert!(check(2, "src/lib.rs", ChangeKind::Modified).is_ok());
        assert!(check(2, "src/new.rs", ChangeKind::Added).is_ok());
        let denied = check(1, "src/lib.rs", ChangeKind::Modified).unwrap_err();
        assert_eq!(
            denied.to_string(),
            format!(
                "Key {} may not change 'src/lib.rs': it needs write in '/src'",
                key(1)
            )
        );
        // A new directory has its parent's access.
        assert!(check(2, "src/new/mod.rs", ChangeKind::Added).is_ok());
        assert!(check(9, "src/new/mod.rs", ChangeKind::Added).is_err());
    }

    #[test]
    fn owner_files_need_own() {
        let policy = policy();
        let check = |seed, path: &str, kind| policy.check(&key(seed), &Change::new(path, kind));

        for kind in [ChangeKind::Added, ChangeKind::Modified, ChangeKind::Removed] {
            assert!(check(1, ".owner", kind).is_ok());
            // Write and create are not enough.
            assert!(check(9, ".owner", kind).is_err());
            assert!(check(2, "src/.owner", kind).is_err());
            assert!(check(1, "src/.owner", kind).is_ok());
        }
        // The first file of a directory needs own from the parent.
        assert!(check(1, "docs/.owner", ChangeKind::Added).is_ok());
        assert!(check(9, "docs/.owner", ChangeKind::Added).is_err());
        // In an unrestricted tree anyone may add the first file.
        let open = Policy::new();
        assert!(
            open.check(&key(9), &Change::new(".owner", ChangeKind::Added))
                .is_ok()
        );
    }
}
