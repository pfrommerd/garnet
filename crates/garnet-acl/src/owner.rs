//! The `.owner` file format.

use std::collections::BTreeMap;

use kdl::KdlDocument;
use kdl::KdlNode;

use crate::Key;
use crate::KeyError;
use crate::Permission;
use crate::PermissionSet;

/// The subject that stands for every key.
const EVERYONE: &str = "*";

#[derive(Debug, thiserror::Error)]
pub enum OwnerFileError {
    #[error("Not a KDL document: {0}")]
    Syntax(String),
    #[error("Unknown entry '{0}'; expected 'grant' or 'restrict'")]
    UnknownNode(String),
    #[error("A '{0}' entry must start with a quoted SSH public key, or * for everyone")]
    MissingSubject(&'static str),
    #[error(transparent)]
    Key(#[from] KeyError),
    #[error("A '{0}' entry must name at least one of read, write, create and own")]
    NoPermissions(&'static str),
    #[error("Unknown permission '{0}'; expected read, write, create or own")]
    UnknownPermission(String),
    #[error("Unknown property '{0}'")]
    UnknownProperty(String),
    #[error("An entry takes only strings and has no children")]
    Malformed,
    #[error("{subject} is both granted and restricted {permission}")]
    Conflict {
        subject: String,
        permission: Permission,
    },
}

/// What one `.owner` file says about a key, or about everyone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Rule {
    pub granted: PermissionSet,
    pub restricted: PermissionSet,
}

impl Rule {
    /// The permissions held after this rule, given those held before it.
    pub fn apply(self, held: PermissionSet) -> PermissionSet {
        held.union(self.granted).difference(self.restricted)
    }
}

/// The parsed contents of one directory's `.owner` file: how access there
/// differs from the parent directory's.
///
/// The file is a KDL document of `grant` and `restrict` entries. Each takes
/// a subject (an OpenSSH public key, or `*` for every key), then one or
/// more permissions, and optionally a `name` property for the reader's
/// benefit:
///
/// ```kdl
/// restrict * write create own
/// grant "ssh-ed25519 AAAAC3Nz..." write create own name=daniel
/// ```
///
/// A permission the file does not mention is left as the parent has it, so
/// an empty file changes nothing. The order of entries does not matter: an
/// entry naming a key decides for that key, whatever the `*` entries say.
///
/// Anything unrecognised is an error, so that a typo cannot silently grant
/// or deny access.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct OwnerFile {
    everyone: Rule,
    keys: BTreeMap<Key, Rule>,
}

impl OwnerFile {
    pub fn parse(text: &str) -> Result<Self, OwnerFileError> {
        let document: KdlDocument = text
            .parse()
            .map_err(|err: kdl::KdlError| OwnerFileError::Syntax(err.to_string()))?;
        let mut file = Self::default();
        for node in document.nodes() {
            let (grant, subject, permissions) = entry(node)?;
            let rule = match &subject {
                Some(key) => file.keys.entry(key.clone()).or_default(),
                None => &mut file.everyone,
            };
            let (same, opposite) = if grant {
                (&mut rule.granted, rule.restricted)
            } else {
                (&mut rule.restricted, rule.granted)
            };
            if let Some(permission) = permissions.intersection(opposite).iter().next() {
                return Err(OwnerFileError::Conflict {
                    subject: subject
                        .map_or_else(|| "Everyone".to_owned(), |key| format!("Key {key}")),
                    permission,
                });
            }
            *same = same.union(permissions);
        }
        Ok(file)
    }

    /// Adds a `grant` entry for `key`, or for everyone if `None`.
    pub fn grant(&mut self, key: Option<&Key>, permissions: PermissionSet) {
        let rule = self.rule_mut(key);
        rule.granted = rule.granted.union(permissions);
        rule.restricted = rule.restricted.difference(permissions);
    }

    /// Adds a `restrict` entry for `key`, or for everyone if `None`.
    pub fn restrict(&mut self, key: Option<&Key>, permissions: PermissionSet) {
        let rule = self.rule_mut(key);
        rule.restricted = rule.restricted.union(permissions);
        rule.granted = rule.granted.difference(permissions);
    }

    fn rule_mut(&mut self, key: Option<&Key>) -> &mut Rule {
        match key {
            Some(key) => self.keys.entry(key.clone()).or_default(),
            None => &mut self.everyone,
        }
    }

    /// What the file says about every key it does not name.
    pub fn everyone(&self) -> Rule {
        self.everyone
    }

    /// The keys the file names, and what it says about each.
    pub fn keys(&self) -> impl Iterator<Item = (&Key, Rule)> {
        self.keys.iter().map(|(key, rule)| (key, *rule))
    }
}

/// Reads one entry: whether it grants, whom it is about (`None` for
/// everyone), and which permissions.
fn entry(node: &KdlNode) -> Result<(bool, Option<Key>, PermissionSet), OwnerFileError> {
    let (grant, kind) = match node.name().value() {
        "grant" => (true, "grant"),
        "restrict" => (false, "restrict"),
        other => return Err(OwnerFileError::UnknownNode(other.to_owned())),
    };
    if node.children().is_some() {
        return Err(OwnerFileError::Malformed);
    }
    let mut subject = None;
    let mut permissions = PermissionSet::EMPTY;
    for entry in node.entries() {
        let value = entry.value().as_string().ok_or(OwnerFileError::Malformed)?;
        match entry.name().map(|name| name.value()) {
            Some("name") => {}
            Some(other) => return Err(OwnerFileError::UnknownProperty(other.to_owned())),
            None if subject.is_none() => {
                subject = Some(match value {
                    EVERYONE => None,
                    key => Some(Key::parse(key)?),
                });
            }
            None => permissions.insert(
                Permission::from_name(value)
                    .ok_or_else(|| OwnerFileError::UnknownPermission(value.to_owned()))?,
            ),
        }
    }
    let subject = subject.ok_or(OwnerFileError::MissingSubject(kind))?;
    if permissions.is_empty() {
        return Err(OwnerFileError::NoPermissions(kind));
    }
    Ok((grant, subject, permissions))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Permission::*;
    use crate::key::tests::key;

    fn set(permissions: &[Permission]) -> PermissionSet {
        permissions.iter().copied().collect()
    }

    #[test]
    fn parses_grants_and_restrictions() {
        let text = format!(
            "// who may do what here\n\
             restrict * write create own\n\
             grant \"{}\" write create own name=daniel\n\
             grant \"{} ci@example.com\" \"write\" name=\"build bot\"\n\
             restrict \"{}\" read\n",
            key(1),
            key(2),
            key(3),
        );
        let file = OwnerFile::parse(&text).unwrap();
        assert_eq!(
            file.everyone(),
            Rule {
                granted: PermissionSet::EMPTY,
                restricted: set(&[Write, Create, Own]),
            }
        );
        let keys: Vec<_> = file.keys().collect();
        assert_eq!(keys.len(), 3);
        let rule = |seed| file.keys().find(|(k, _)| **k == key(seed)).unwrap().1;
        assert_eq!(rule(1).granted, set(&[Write, Create, Own]));
        assert_eq!(rule(2).granted, set(&[Write]));
        assert_eq!(rule(3).restricted, set(&[Read]));
    }

    #[test]
    fn entries_for_one_subject_add_up() {
        let k = key(1);
        let file = OwnerFile::parse(&format!(
            "grant \"{k}\" read\nrestrict \"{k}\" own\ngrant \"{k}\" write"
        ))
        .unwrap();
        let (_, rule) = file.keys().next().unwrap();
        assert_eq!(rule.granted, set(&[Read, Write]));
        assert_eq!(rule.restricted, set(&[Own]));
    }

    #[test]
    fn empty_file_says_nothing() {
        assert_eq!(OwnerFile::parse("").unwrap(), OwnerFile::default());
        assert_eq!(
            OwnerFile::parse("// nothing yet\n").unwrap(),
            OwnerFile::default()
        );
    }

    #[test]
    fn rejects_what_it_does_not_understand() {
        let k = key(1);
        let parse = |text: String| OwnerFile::parse(&text).unwrap_err();
        assert!(matches!(
            parse(format!("grant \"{k}\" read\nrestrict \"{k}\" read")),
            OwnerFileError::Conflict {
                permission: Read,
                ..
            }
        ));
        assert!(matches!(
            parse("restrict * own\ngrant * own".to_owned()),
            OwnerFileError::Conflict {
                permission: Own,
                ..
            }
        ));
        assert!(matches!(
            parse(format!("grant \"{k}\" admin")),
            OwnerFileError::UnknownPermission(_)
        ));
        assert!(matches!(
            parse(format!("grant \"{k}\" read expires=never")),
            OwnerFileError::UnknownProperty(_)
        ));
        assert!(matches!(
            parse(format!("key \"{k}\" read")),
            OwnerFileError::UnknownNode(_)
        ));
        assert!(matches!(
            parse(format!("grant \"{k}\" read {{ nested }}")),
            OwnerFileError::Malformed
        ));
        assert!(matches!(
            parse(format!("grant \"{k}\"")),
            OwnerFileError::NoPermissions("grant")
        ));
        assert!(matches!(
            parse("restrict name=daniel".to_owned()),
            OwnerFileError::MissingSubject("restrict")
        ));
        assert!(matches!(
            parse("grant read write".to_owned()),
            OwnerFileError::Key(_)
        ));
        assert!(matches!(
            parse("grant \"unterminated".to_owned()),
            OwnerFileError::Syntax(_)
        ));
    }
}
