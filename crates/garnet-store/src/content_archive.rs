//! Garnet-native metadata records. Git bytes are reconstructed at the bridge.

use bytes::Bytes;
use rkyv::{Archive, Deserialize, Serialize};

use crate::archive::record;
use crate::gitfmt::{FormatError, GitTreeEntry, Oid, StoredTree};

#[derive(Archive, Serialize, Deserialize)]
pub struct TreeEntry {
    pub mode: u32,
    pub name: Vec<u8>,
    pub oid: Oid,
    pub size: Option<u64>,
}

impl TreeEntry {
    fn value_bytes(&self) -> Vec<u8> {
        let mut value = Vec::with_capacity(44);
        value.extend(self.mode.to_le_bytes());
        value.extend(self.oid);
        if let Some(n) = self.size {
            value.extend(n.to_le_bytes());
        }
        value
    }
    pub(crate) fn into_row(self) -> crate::native::DirectoryRow {
        let value = self.value_bytes();
        crate::native::DirectoryRow {
            name: self.name,
            value,
        }
    }
    pub(crate) fn from_row(row: crate::native::DirectoryRow) -> Result<Self, FormatError> {
        if !matches!(row.value.len(), 36 | 44) {
            return Err(FormatError::Stored("invalid directory value".into()));
        }
        Ok(Self {
            name: row.name,
            mode: u32::from_le_bytes(row.value[..4].try_into().unwrap()),
            oid: row.value[4..36].try_into().unwrap(),
            size: row.value[36..].try_into().ok().map(u64::from_le_bytes),
        })
    }
}

#[derive(Archive, Serialize, Deserialize)]
pub struct TreeRecord {
    pub entries: Vec<TreeEntry>,
    original: Option<Vec<u8>>,
}
record!(TreeRecord, ArchivedTreeRecord, b"GNTR");

/// Owns an immutable, aligned archive validated once at construction.
#[derive(Clone, Debug)]
pub struct MappedTree(Bytes);

impl MappedTree {
    pub(crate) fn new(bytes: Bytes) -> std::io::Result<Self> {
        TreeRecord::checked(&bytes)?;
        Ok(Self(bytes))
    }

    pub(crate) fn len(&self) -> usize {
        self.0.len()
    }

    pub fn archive(&self) -> &ArchivedTreeRecord {
        let payload = crate::archive::payload(&self.0, *b"GNTR").expect("validated tree envelope");
        // SAFETY: checked once by the constructor; no mutable bytes are exposed.
        unsafe { rkyv::access_unchecked(payload) }
    }
}

impl TreeRecord {
    /// Hash the logical entries, independently of archive offsets or Git's tree format.
    pub fn id(&self) -> Oid {
        use crate::native::DirectoryHasher;
        use crate::native::DirectoryIndex;
        let mut hash = DirectoryHasher::new(DirectoryIndex::Content);
        for entry in &self.entries {
            hash.update(&entry.name, &entry.value_bytes());
        }
        hash.finish()
    }
    pub fn from_entries(mut entries: Vec<TreeEntry>) -> Self {
        entries.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        Self {
            entries,
            original: None,
        }
    }
    pub(crate) fn into_rows(
        self,
    ) -> Result<impl Iterator<Item = crate::native::DirectoryRow>, FormatError> {
        if self.original.is_some() {
            return Err(FormatError::Tree("noncanonical tree bytes".into()));
        }
        Ok(self.entries.into_iter().map(TreeEntry::into_row))
    }

    pub(crate) fn into_jj_entries(
        self,
    ) -> Result<
        Vec<(
            jj_lib::repo_path::RepoPathComponentBuf,
            jj_lib::backend::TreeValue,
        )>,
        FormatError,
    > {
        use jj_lib::repo_path::RepoPathComponentBuf;
        self.entries
            .into_iter()
            .map(|e| {
                let name = String::from_utf8(e.name)
                    .ok()
                    .and_then(|n| RepoPathComponentBuf::new(n).ok())
                    .ok_or_else(|| FormatError::Tree("unrepresentable tree entry name".into()))?;
                Ok((name, entry_value(e.mode, e.oid, e.size)?))
            })
            .collect()
    }
    pub fn empty() -> Self {
        Self {
            entries: Vec::new(),
            original: None,
        }
    }

    pub fn checked(data: &[u8]) -> std::io::Result<&ArchivedTreeRecord> {
        let archive = Self::access_record(data)?;
        if archive
            .entries
            .as_slice()
            .windows(2)
            .any(|pair| pair[0].name.as_slice() >= pair[1].name.as_slice())
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "unordered or duplicate tree entries",
            ));
        }
        Ok(archive)
    }
    pub fn from_git(tree: &StoredTree) -> Result<Self, FormatError> {
        let entries = tree.entries()?;
        let canonical = StoredTree::from_entries(entries.clone());
        let mut entries: Vec<_> = entries
            .into_iter()
            .map(|(entry, size)| TreeEntry {
                mode: entry.mode,
                name: entry.name,
                oid: entry.oid,
                size,
            })
            .collect();
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(Self {
            entries,
            original: (tree.git != canonical.git).then(|| tree.git.clone()),
        })
    }
}

impl ArchivedTreeRecord {
    pub fn lookup(&self, name: &[u8]) -> Option<&ArchivedTreeEntry> {
        self.entries
            .binary_search_by(|entry| entry.name.as_slice().cmp(name))
            .ok()
            .map(|i| &self.entries[i])
    }

    pub fn to_git(&self) -> Result<StoredTree, FormatError> {
        let entries: Vec<_> = self
            .entries
            .iter()
            .map(|entry| {
                let git = GitTreeEntry {
                    mode: entry.mode.to_native(),
                    name: entry.name.to_vec(),
                    oid: entry.oid,
                };
                let size = entry.size.as_ref().map(|size| size.to_native());
                if git.is_regular_file() != size.is_some() {
                    return Err(FormatError::Stored("invalid tree entry size".into()));
                }
                Ok((git, size))
            })
            .collect::<Result<_, _>>()?;
        if let Some(original) = self.original.as_ref() {
            let sizes = crate::gitfmt::parse_git_tree(original)?
                .into_iter()
                .filter(|e| e.is_regular_file())
                .map(|e| {
                    self.lookup(&e.name)
                        .and_then(|e| e.size.as_ref())
                        .map(|size| size.to_native())
                        .ok_or_else(|| FormatError::Stored("missing original file size".into()))
                })
                .collect::<Result<_, _>>()?;
            Ok(StoredTree {
                git: original.to_vec(),
                sizes,
            })
        } else {
            Ok(StoredTree::from_entries(entries))
        }
    }

    pub fn to_jj(&self) -> Result<jj_lib::backend::Tree, FormatError> {
        let entries = self
            .entries
            .iter()
            .map(ArchivedTreeEntry::to_jj)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(jj_lib::backend::Tree::from_sorted_entries(entries))
    }
}

impl ArchivedTreeEntry {
    pub fn to_jj(
        &self,
    ) -> Result<
        (
            jj_lib::repo_path::RepoPathComponentBuf,
            jj_lib::backend::TreeValue,
        ),
        FormatError,
    > {
        use jj_lib::repo_path::RepoPathComponentBuf;

        let name = std::str::from_utf8(&self.name)
            .ok()
            .and_then(|name| RepoPathComponentBuf::new(name.to_owned()).ok())
            .ok_or_else(|| FormatError::Tree("unrepresentable tree entry name".into()))?;
        Ok((
            name,
            entry_value(
                self.mode.to_native(),
                self.oid,
                self.size.as_ref().map(|n| n.to_native()),
            )?,
        ))
    }
}

fn entry_value(
    mode: u32,
    oid: Oid,
    size: Option<u64>,
) -> Result<jj_lib::backend::TreeValue, FormatError> {
    use crate::gitfmt::{MODE_SUBMODULE, MODE_SYMLINK, make_file_id};
    use jj_lib::backend::{CommitId, CopyId, SymlinkId, TreeId, TreeValue};
    let entry = GitTreeEntry {
        mode,
        name: Vec::new(),
        oid,
    };
    let value = if entry.is_tree() {
        TreeValue::Tree(TreeId::from_bytes(&entry.oid))
    } else if entry.mode == MODE_SYMLINK {
        TreeValue::Symlink(SymlinkId::from_bytes(&entry.oid))
    } else if entry.mode == crate::gitfmt::MODE_SHA1_SUBMODULE {
        TreeValue::GitSubmodule(CommitId::from_bytes(&entry.oid[..20]))
    } else if entry.mode == MODE_SUBMODULE {
        TreeValue::GitSubmodule(CommitId::from_bytes(&entry.oid))
    } else if entry.is_regular_file() {
        TreeValue::File {
            id: make_file_id(
                &entry.oid,
                size.ok_or_else(|| FormatError::Stored("missing file size".into()))?,
            ),
            executable: entry.mode & 0o111 != 0,
            copy_id: CopyId::placeholder(),
        }
    } else {
        return Err(FormatError::Tree(format!("unknown mode {:o}", entry.mode)));
    };
    Ok(value)
}

#[derive(Archive, Serialize, Deserialize)]
pub struct PackedRecord {
    pub oid: Oid,
    pub pack: Oid,
    pub offset: u32,
    pub length: u32,
    pub kind: u8,
    pub git_size: u64,
}

#[derive(Archive, Serialize, Deserialize)]
pub struct PackIndex {
    pub records: Vec<PackedRecord>,
}
record!(PackIndex, ArchivedPackIndex, b"GNPI");
