//! Revision-scoped repository profiles, not authenticated identities.

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::io::Cursor;

use futures::AsyncReadExt as _;
use garnet_acl::Key;
use garnet_core::Result;
use garnet_store::file_edit::FileEdit;
use jj_lib::backend::TreeValue;
use jj_lib::commit::Commit;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo_path::{RepoPath, RepoPathBuf};
use jj_lib::tree::TreeMergeExt as _;
use kdl::{KdlDocument, KdlNode};

mod attribution;
pub use attribution::{Attribution, Person, Roster};

const ROOT: &str = ".agents";
const MAX_INFO_BYTES: usize = 16 * 1024;
const MAX_ICON_BYTES: usize = 256 * 1024;
const MAX_ICON_DIMENSION: u32 = 512;
pub const PLACEHOLDER_ICON: &[u8] = include_bytes!("placeholder.png");

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Agent {
    pub username: String,
    pub name: String,
    pub email: String,
    pub kind: Option<Kind>,
    pub signing_keys: BTreeSet<Key>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    Human,
    Machine,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Human => "human",
            Self::Machine => "machine",
        }
    }
}

fn valid_username(username: &str) -> bool {
    !username.is_empty()
        && !matches!(username, "." | "..")
        && !username.contains('/')
        && !username.chars().any(char::is_control)
}

/// Prepare a new profile without overwriting metadata already in the revision.
pub fn prepare_create(
    commit: &Commit,
    reference: &str,
    username: &str,
    name: &str,
    email: &str,
    kind: &str,
) -> Result<FileEdit> {
    if !valid_username(username) || username.contains('\\') {
        return Err("Enter a username that is a single directory name".into());
    }
    let mut doc = KdlDocument::new();
    for (key, value) in [
        ("name", name.trim()),
        ("email", email.trim()),
        ("kind", kind),
    ] {
        if key == "kind" && value.is_empty() {
            continue;
        }
        let mut node = KdlNode::new(key);
        node.push(value);
        doc.nodes_mut().push(node);
    }
    doc.autoformat();
    let content = doc.to_string();
    if content.len() > MAX_INFO_BYTES || parse(username, content.as_bytes()).is_none() {
        return Err("Enter a name and email, and choose a valid agent kind".into());
    }
    Ok(FileEdit {
        path: format!("{ROOT}/{username}/info.kdl"),
        create: true,
        base: commit.id().hex(),
        content,
        reference: reference.to_owned(),
        ..FileEdit::default()
    })
}

fn parse(username: &str, bytes: &[u8]) -> Option<Agent> {
    let doc = std::str::from_utf8(bytes)
        .ok()?
        .parse::<KdlDocument>()
        .ok()?;
    let (mut name, mut email, mut kind) = (None, None, None);
    let mut signing_keys = BTreeSet::new();
    for node in doc.nodes() {
        if node.name().value() == "signing-key" {
            if let Some(line) = single_string(node)
                && let Ok(key) = Key::parse(line)
            {
                signing_keys.insert(key);
            }
            continue;
        }
        let field = match node.name().value() {
            "name" => &mut name,
            "email" => &mut email,
            "kind" => &mut kind,
            _ => continue,
        };
        if field.is_some() {
            return None;
        }
        let value = single_string(node)?;
        if value.trim().is_empty() || value.chars().any(char::is_control) {
            return None;
        }
        *field = Some(value);
    }
    Some(Agent {
        username: username.to_owned(),
        name: name?.to_owned(),
        email: email?.to_owned(),
        signing_keys,
        kind: match kind {
            Some("human") => Some(Kind::Human),
            Some("machine") => Some(Kind::Machine),
            Some(_) => return None,
            None => None,
        },
    })
}

fn single_string(node: &KdlNode) -> Option<&str> {
    let [entry] = node.entries() else { return None };
    if entry.name().is_some() || node.children().is_some() {
        return None;
    }
    entry.value().as_string()
}

async fn read_file(
    commit: &Commit,
    username: &str,
    name: &str,
    limit: usize,
) -> Result<Option<Vec<u8>>> {
    let path = RepoPathBuf::from_internal_string(format!("{ROOT}/{username}/{name}"))?;
    let value = commit.tree().path_value(&path).await?;
    let Some(Some(TreeValue::File { id, .. })) = value.as_resolved() else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    commit
        .store()
        .read_file(&path, id)
        .await?
        .take((limit + 1) as u64)
        .read_to_end(&mut bytes)
        .await?;
    Ok((bytes.len() <= limit).then_some(bytes))
}

/// Resolve an exact username. Missing, malformed, and conflicted profiles are absent.
pub async fn resolve(commit: &Commit, username: &str) -> Result<Option<Agent>> {
    if !valid_username(username) {
        return Ok(None);
    }
    Ok(read_file(commit, username, "info.kdl", MAX_INFO_BYTES)
        .await?
        .and_then(|bytes| parse(username, &bytes)))
}

/// List profiles in username order, skipping entries that do not resolve.
pub async fn list(commit: &Commit) -> Result<Vec<Agent>> {
    let path = RepoPath::from_internal_string(ROOT)?;
    let Some(dir) = commit
        .tree()
        .trees()
        .await?
        .sub_tree_recursive(path)
        .await?
    else {
        return Ok(Vec::new());
    };
    let names: BTreeSet<_> = dir
        .iter()
        .flat_map(|tree| {
            tree.entries_non_recursive()
                .map(|entry| entry.name().to_owned())
        })
        .collect();
    let mut agents = Vec::new();
    for name in names {
        if let Some(agent) = resolve(commit, name.as_internal_str()).await? {
            agents.push(agent);
        }
    }
    Ok(agents)
}

fn valid_png(bytes: &[u8]) -> bool {
    let mut decoder = png::Decoder::new(Cursor::new(bytes));
    decoder.set_limits(png::Limits {
        bytes: 4 * 1024 * 1024,
    });
    decoder.set_ignore_text_chunk(true);
    decoder.set_ignore_iccp_chunk(true);
    let Ok(mut reader) = decoder.read_info() else {
        return false;
    };
    let info = reader.info();
    if info.width > MAX_ICON_DIMENSION
        || info.height > MAX_ICON_DIMENSION
        || info.animation_control.is_some()
    {
        return false;
    }
    let Some(size) = reader.output_buffer_size() else {
        return false;
    };
    reader.next_frame(&mut vec![0; size]).is_ok() && reader.finish().is_ok()
}

/// Read a profile's PNG, returning the built-in placeholder if no usable icon exists.
/// An unknown username returns `None` rather than a placeholder.
pub async fn icon(commit: &Commit, username: &str) -> Result<Option<Cow<'static, [u8]>>> {
    if resolve(commit, username).await?.is_none() {
        return Ok(None);
    }
    let custom = read_file(commit, username, "icon.png", MAX_ICON_BYTES).await?;
    Ok(Some(match custom {
        Some(bytes) if valid_png(&bytes) => Cow::Owned(bytes),
        _ => Cow::Borrowed(PLACEHOLDER_ICON),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_profiles_and_rejects_incomplete_or_ambiguous_metadata() {
        let info = b"name \"Release Bot\"\nemail \"bot@example.org\"\nkind \"machine\"";
        let agent = parse("release-bot", info).unwrap();
        assert_eq!(agent.username, "release-bot");
        assert_eq!(agent.kind, Some(Kind::Machine));
        for invalid in [
            "name \"Bot\"",
            "name \"Bot\"\nname \"Other\"\nemail \"bot@example.org\"",
            "name \"Bot\"\nemail \"bot@example.org\"\nkind \"unknown\"",
            "name \"\"\nemail \"bot@example.org\"",
        ] {
            assert!(
                parse("release-bot", invalid.as_bytes()).is_none(),
                "{invalid}"
            );
        }
    }

    #[test]
    fn validates_complete_pngs() {
        assert!(valid_png(PLACEHOLDER_ICON));
        assert!(!valid_png(&PLACEHOLDER_ICON[..PLACEHOLDER_ICON.len() / 2]));
        assert!(!valid_png(b"not an image"));
    }
}
