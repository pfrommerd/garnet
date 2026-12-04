//! jj commit backend stored in an object store.

use std::pin::Pin;
use std::sync::Arc;
use std::time::SystemTime;

use crate::content_archive::TreeRecord;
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
use jj_lib::backend::RelatedCopy;
use jj_lib::backend::SecureSig;
use jj_lib::backend::SigningFn;
use jj_lib::backend::SymlinkId;
use jj_lib::backend::Tree;
use jj_lib::backend::TreeId;
use jj_lib::object_id::ObjectId;
use jj_lib::repo_path::RepoPath;
use jj_lib::repo_path::RepoPathBuf;

use crate::content_archive::CommitRecord;
use crate::gitfmt;
use crate::gitfmt::Oid;
use crate::gitfmt::StoredTree;
use crate::odb::Kind;
use crate::odb::Odb;
use crate::remote::Remote;

/// Commit backend whose objects live in an object store and are addressed by
/// native commit and tree IDs.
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
        Self::from_odb(Arc::new(Odb::new(remote)))
    }

    pub fn from_odb(odb: Arc<Odb>) -> Self {
        Self {
            root_commit_id: CommitId::from_bytes(&[0; 32]),
            root_change_id: ChangeId::from_bytes(&[0; 16]),
            empty_tree_id: TreeId::from_bytes(&TreeRecord::empty().id()),
            odb,
        }
    }

    /// The underlying object database.
    pub fn odb(&self) -> &Arc<Odb> {
        &self.odb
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
                return Ok::<_, std::io::Error>(None);
            }
            let end = reader.batch_end(offset);
            let parts = reader
                .read_range(offset..end)
                .await
                .map_err(std::io::Error::other)?;
            Ok(Some((
                stream::iter(parts.into_iter().map(Ok)),
                (reader, end),
            )))
        });
        Ok(Box::pin(stream.try_flatten().into_async_read()))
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
        if crate::native::NativeCommit::is_native(&data) {
            return crate::native::NativeCommit::decode(&data)
                .and_then(|c| c.to_jj())
                .map_err(|err| read_err(id, err));
        }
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
        if contents
            .secure_sig
            .as_ref()
            .is_some_and(|s| !s.data.starts_with(b"tree "))
            && sign_with.is_some()
        {
            return Err(BackendError::Other("Unexpected pre-signed commit".into()));
        }
        if contents.parents.is_empty() {
            return Err(BackendError::Other(
                "Cannot write a commit with no parents".into(),
            ));
        }
        let mut native =
            crate::native::NativeCommit::from_jj(&contents).map_err(|e| write_err("commit", e))?;
        if let Some(sign) = sign_with {
            let data = native.signing_bytes().map_err(|e| write_err("commit", e))?;
            let sig = sign(&data).map_err(|e| write_err("commit", e))?;
            native.signature = Some(sig.clone());
            contents.secure_sig = Some(SecureSig { data, sig });
        } else if native.signature.is_none() {
            contents.secure_sig = None;
        }
        let oid = self
            .odb
            .write_native(&native)
            .await
            .map_err(|e| write_err("commit", e))?;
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
    async fn write_blob_from_base(
        &self,
        input: &mut (dyn AsyncRead + Send + Unpin),
        base: &garnet_repo::BlobId,
    ) -> std::io::Result<FileId> {
        let (id, size) = self
            .odb
            .write_blob_from_base(input, Some(base))
            .await
            .map_err(std::io::Error::other)?;
        Ok(gitfmt::make_file_id(&id, size))
    }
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
