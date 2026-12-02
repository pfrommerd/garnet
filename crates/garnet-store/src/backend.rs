//! jj commit backend stored in an object store.

use std::pin::Pin;
use std::sync::Arc;
use std::time::SystemTime;

use async_trait::async_trait;
use futures::AsyncRead;
use futures::TryStreamExt as _;
use futures::stream;
use futures::stream::BoxStream;
use jj_lib::backend::Backend;
use jj_lib::backend::BackendError;
use jj_lib::backend::BackendResult;
use jj_lib::backend::ChangeId;
use jj_lib::backend::Commit;
use jj_lib::backend::CommitId;
use jj_lib::backend::CopyHistory;
use jj_lib::backend::CopyId;
use jj_lib::backend::CopyRecord;
use jj_lib::backend::FileId;
use jj_lib::backend::MillisSinceEpoch;
use jj_lib::backend::RelatedCopy;
use jj_lib::backend::SecureSig;
use jj_lib::backend::SigningFn;
use jj_lib::backend::SymlinkId;
use jj_lib::backend::Tree;
use jj_lib::backend::TreeId;
use jj_lib::merge::Merge;
use jj_lib::object_id::ObjectId;
use jj_lib::repo_path::RepoPath;
use jj_lib::repo_path::RepoPathBuf;

use crate::content_archive::CommitRecord;
use crate::gitfmt;
use crate::gitfmt::GitTreeEntry;
use crate::gitfmt::Oid;
use crate::gitfmt::StoredTree;
use crate::odb::Kind;
use crate::odb::Odb;
use crate::remote::Remote;

/// Commit backend whose objects live in an object store and are addressed by
/// git SHA-256 ids.
#[derive(Debug, Clone)]
pub struct S3Backend {
    odb: Arc<Odb>,
    root_commit_id: CommitId,
    root_change_id: ChangeId,
    empty_tree_id: TreeId,
}

fn not_found(id: &impl ObjectId) -> BackendError {
    BackendError::ObjectNotFound {
        object_type: id.object_type(),
        hash: id.hex(),
        source: None,
    }
}

fn read_err(
    id: &impl ObjectId,
    err: impl Into<Box<dyn std::error::Error + Send + Sync>>,
) -> BackendError {
    BackendError::ReadObject {
        object_type: id.object_type(),
        hash: id.hex(),
        source: err.into(),
    }
}

fn write_err(
    object_type: &'static str,
    err: impl Into<Box<dyn std::error::Error + Send + Sync>>,
) -> BackendError {
    BackendError::WriteObject {
        object_type,
        source: err.into(),
    }
}

fn oid_of(id: &impl ObjectId) -> BackendResult<Oid> {
    let bytes = id.as_bytes();
    bytes
        .try_into()
        .map_err(|_| BackendError::InvalidHashLength {
            expected: gitfmt::OID_LEN,
            actual: bytes.len(),
            object_type: id.object_type(),
            hash: id.hex(),
        })
}

impl S3Backend {
    pub const NAME: &str = "garnet";

    pub fn new(remote: Arc<Remote>) -> Self {
        Self {
            odb: Arc::new(Odb::new(remote)),
            root_commit_id: CommitId::from_bytes(&[0; gitfmt::OID_LEN]),
            root_change_id: ChangeId::from_bytes(&[0; gitfmt::CHANGE_ID_LEN]),
            empty_tree_id: TreeId::from_bytes(&gitfmt::empty_tree_oid()),
        }
    }

    /// The underlying object database.
    pub fn odb(&self) -> &Arc<Odb> {
        &self.odb
    }

    /// Writes the tree git should show for a conflicted commit: the first
    /// side's files plus `.jjconflict-*` subtrees that keep every term
    /// reachable.
    async fn write_conflict_tree(&self, conflict: &Merge<TreeId>) -> BackendResult<Oid> {
        let mut entries: Vec<(GitTreeEntry, Option<u64>)> = Vec::new();
        let named = conflict
            .removes()
            .enumerate()
            .map(|(i, id)| (format!(".jjconflict-base-{i}"), id))
            .chain(
                conflict
                    .adds()
                    .enumerate()
                    .map(|(i, id)| (format!(".jjconflict-side-{i}"), id)),
            );
        for (name, id) in named {
            let entry = GitTreeEntry {
                mode: gitfmt::MODE_TREE,
                name: name.into_bytes(),
                oid: oid_of(id)?,
            };
            entries.push((entry, None));
        }
        let readme = gitfmt::JJ_CONFLICT_README.as_bytes();
        let readme_id = self
            .odb
            .write_blob(readme)
            .await
            .map_err(|err| write_err("file", err))?;
        entries.push((
            GitTreeEntry {
                mode: gitfmt::MODE_FILE,
                name: gitfmt::JJ_CONFLICT_README_FILE_NAME.into(),
                oid: readme_id,
            },
            Some(readme.len() as u64),
        ));
        let first_id = conflict.first();
        let first = self
            .odb
            .read_tree(&oid_of(first_id)?)
            .await
            .map_err(|err| read_err(first_id, err))?
            .ok_or_else(|| not_found(first_id))?;
        for (entry, size) in first.entries().map_err(|err| read_err(first_id, err))? {
            if !entry.name.starts_with(b".jjconflict")
                && entry.name != gitfmt::JJ_CONFLICT_README_FILE_NAME.as_bytes()
            {
                entries.push((entry, size));
            }
        }
        self.odb
            .write_tree(&StoredTree::from_entries(entries))
            .await
            .map_err(|err| write_err("tree", err))
    }
}

#[async_trait]
impl Backend for S3Backend {
    fn name(&self) -> &str {
        Self::NAME
    }

    fn commit_id_length(&self) -> usize {
        gitfmt::OID_LEN
    }

    fn change_id_length(&self) -> usize {
        gitfmt::CHANGE_ID_LEN
    }

    fn root_commit_id(&self) -> &CommitId {
        &self.root_commit_id
    }

    fn root_change_id(&self) -> &ChangeId {
        &self.root_change_id
    }

    fn empty_tree_id(&self) -> &TreeId {
        &self.empty_tree_id
    }

    fn concurrency(&self) -> usize {
        64
    }

    async fn read_file(
        &self,
        path: &RepoPath,
        id: &FileId,
    ) -> BackendResult<Pin<Box<dyn AsyncRead + Send>>> {
        let file_err = |source: Box<dyn std::error::Error + Send + Sync>| BackendError::ReadFile {
            path: path.to_owned(),
            id: id.clone(),
            source,
        };
        let (oid, _size) = gitfmt::split_file_id(id).map_err(|err| file_err(err.into()))?;
        let reader = self
            .odb
            .open_blob(&oid)
            .await
            .map_err(|err| file_err(err.into()))?
            .ok_or_else(|| not_found(id))?;
        let stream = stream::try_unfold((reader, 0u64), |(reader, offset)| async move {
            if offset == reader.size() {
                return Ok(None);
            }
            let end = (offset + reader.read_unit()).min(reader.size());
            let mut parts = reader
                .read_range(offset..end)
                .await
                .map_err(std::io::Error::other)?;
            Ok(Some((
                parts.pop().expect("one nonempty read unit"),
                (reader, end),
            )))
        });
        Ok(Box::pin(stream.into_async_read()))
    }

    async fn write_file(
        &self,
        _path: &RepoPath,
        contents: &mut (dyn AsyncRead + Send + Unpin),
    ) -> BackendResult<FileId> {
        let (oid, size) = self
            .odb
            .write_blob_stream(contents)
            .await
            .map_err(|err| write_err("file", err))?;
        Ok(gitfmt::make_file_id(&oid, size))
    }

    async fn read_symlink(&self, _path: &RepoPath, id: &SymlinkId) -> BackendResult<String> {
        let content = self
            .odb
            .read_kind(&oid_of(id)?, Kind::Blob)
            .await
            .map_err(|err| read_err(id, err))?
            .ok_or_else(|| not_found(id))?;
        String::from_utf8(content.to_vec()).map_err(|err| BackendError::InvalidUtf8 {
            object_type: id.object_type(),
            hash: id.hex(),
            source: err.utf8_error(),
        })
    }

    async fn write_symlink(&self, _path: &RepoPath, target: &str) -> BackendResult<SymlinkId> {
        let oid = self
            .odb
            .write_blob(target.as_bytes())
            .await
            .map_err(|err| write_err("symlink", err))?;
        Ok(SymlinkId::from_bytes(&oid))
    }

    async fn read_copy(&self, _id: &CopyId) -> BackendResult<CopyHistory> {
        Err(BackendError::Unsupported(
            "The Garnet backend doesn't support copy tracking".to_owned(),
        ))
    }

    async fn write_copy(&self, _copy: &CopyHistory) -> BackendResult<CopyId> {
        Err(BackendError::Unsupported(
            "The Garnet backend doesn't support copy tracking".to_owned(),
        ))
    }

    async fn get_related_copies(&self, _copy_id: &CopyId) -> BackendResult<Vec<RelatedCopy>> {
        Err(BackendError::Unsupported(
            "The Garnet backend doesn't support copy tracking".to_owned(),
        ))
    }

    async fn read_tree(&self, _path: &RepoPath, id: &TreeId) -> BackendResult<Tree> {
        if *id == self.empty_tree_id {
            return Ok(Tree::default());
        }
        let stored = self
            .odb
            .tree_archive(&oid_of(id)?)
            .await
            .map_err(|err| read_err(id, err))?
            .ok_or_else(|| not_found(id))?;
        stored.archive().to_jj().map_err(|err| read_err(id, err))
    }

    async fn write_tree(&self, _path: &RepoPath, contents: &Tree) -> BackendResult<TreeId> {
        let stored = StoredTree::from_jj(contents).map_err(|err| write_err("tree", err))?;
        let oid = self
            .odb
            .write_tree(&stored)
            .await
            .map_err(|err| write_err("tree", err))?;
        Ok(TreeId::from_bytes(&oid))
    }

    async fn read_commit(&self, id: &CommitId) -> BackendResult<Commit> {
        if *id == self.root_commit_id {
            return Ok(jj_lib::backend::make_root_commit(
                self.root_change_id.clone(),
                self.empty_tree_id.clone(),
            ));
        }
        let data = self
            .odb
            .map_commit(&oid_of(id)?)
            .await
            .map_err(|err| read_err(id, err))?
            .ok_or_else(|| not_found(id))?;
        CommitRecord::access_record(&data)
            .map_err(|err| read_err(id, err))?
            .to_jj(id.as_bytes(), &self.root_commit_id)
            .map_err(|err| read_err(id, err))
    }

    async fn write_commit(
        &self,
        mut contents: Commit,
        sign_with: Option<&mut SigningFn>,
    ) -> BackendResult<(CommitId, Commit)> {
        assert!(contents.secure_sig.is_none(), "commit.secure_sig was set");
        if contents.parents.is_empty() {
            return Err(BackendError::Other(
                "Cannot write a commit with no parents".into(),
            ));
        }
        let git_tree = match contents.root_tree.as_resolved() {
            Some(tree_id) => oid_of(tree_id)?,
            None => self.write_conflict_tree(&contents.root_tree).await?,
        };
        let mut git = gitfmt::commit_from_jj(&contents, git_tree, &self.root_commit_id)
            .map_err(|err| write_err("commit", err))?;
        if let Some(sign) = sign_with {
            let data = git.encode();
            let sig = sign(&data).map_err(|err| write_err("commit", err))?;
            git.extra_headers
                .push((gitfmt::SIGNATURE_HEADER.into(), sig.clone()));
            contents.secure_sig = Some(SecureSig { data, sig });
        }
        let oid = self
            .odb
            .write_commit(&git.encode())
            .await
            .map_err(|err| write_err("commit", err))?;

        // Report what was actually stored: git keeps whole seconds, and the
        // virtual root commit is never a parent of a merge.
        for signature in [&mut contents.author, &mut contents.committer] {
            let millis = signature.timestamp.timestamp.0;
            signature.timestamp.timestamp = MillisSinceEpoch(millis.div_euclid(1000) * 1000);
        }
        if contents.parents.len() > 1 {
            contents.parents.retain(|id| *id != self.root_commit_id);
        }
        Ok((CommitId::from_bytes(&oid), contents))
    }

    fn get_copy_records(
        &self,
        _paths: Option<&[RepoPathBuf]>,
        _root: &CommitId,
        _head: &CommitId,
    ) -> BackendResult<BoxStream<'_, BackendResult<CopyRecord>>> {
        Ok(Box::pin(stream::empty()))
    }

    async fn gc(&self, _heads: &[CommitId], _keep_newer: SystemTime) -> BackendResult<()> {
        // Garbage collection of remote objects is not implemented yet.
        Ok(())
    }
}

#[async_trait]
impl garnet_repo::RawBackend for S3Backend {
    async fn open_blob(
        &self,
        id: &garnet_repo::BlobId,
    ) -> std::io::Result<Arc<dyn garnet_repo::RawBlob>> {
        let reader = self
            .odb
            .open_blob(id)
            .await
            .map_err(std::io::Error::other)?
            .ok_or(std::io::ErrorKind::NotFound)?;
        Ok(Arc::new(reader))
    }
}
#[async_trait]
impl garnet_repo::RawBlob for crate::odb::BlobReader {
    fn size(&self) -> u64 {
        self.size()
    }
    async fn map_range(&self, range: std::ops::Range<u64>) -> std::io::Result<Vec<bytes::Bytes>> {
        self.read_range(range).await.map_err(std::io::Error::other)
    }
}
