//! jj commit backend stored in an object store.

use garnet_repo::{
    native::{HistoryId, MetaId, Metadata},
    records::NativeObjects,
};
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

    async fn prepare_metadata(
        &self,
        c: &Commit,
        signed: Option<MetaId>,
    ) -> BackendResult<crate::odb::PreparedMetadata> {
        use crate::{native::Identity, odb::PreparedMetadata};
        let author = Identity::from(&c.author);
        let editor = Identity::from(&c.committer).person();
        let mut inherited = Vec::new();
        let mut direct = false;
        for id in &c.predecessors {
            if id == self.root_commit_id() {
                continue;
            }
            let r = self
                .odb
                .revision(&oid_of(id)?)
                .await
                .map_err(|e| read_err(id, e))?;
            if r.change_id != c.change_id.as_bytes() {
                continue;
            }
            direct |= r
                .parents
                .iter()
                .map(|id| id.0.as_slice())
                .eq(c.parents.iter().map(|id| id.as_bytes()));
            let meta = self
                .odb
                .metadata(r.metadata_id)
                .await
                .map_err(|e| read_err(id, e))?;
            // The common snapshot path neither copies nor re-encodes the description.
            if c.predecessors.len() == 1
                && meta.author == author
                && meta.message == c.description.as_bytes()
                && (!direct
                    || editor == author.person()
                    || meta.additional_authors.contains(&editor))
            {
                return Ok(PreparedMetadata::reuse(r.metadata_id));
            }
            inherited.push(meta);
        }
        let mut meta = Metadata::from(c);
        for previous in inherited {
            for p in &previous.additional_authors {
                meta.credit(p.clone())
            }
        }
        if direct {
            meta.credit(editor)
        }
        let prepared = PreparedMetadata::new(meta).map_err(|e| write_err("meta", e))?;
        if let Some(expected) = signed
            && expected != prepared.id
        {
            // A previously signed revision can be submitted without jj predecessors.
            // Co-authors live in its signed metadata, not in jj's Commit struct.
            let stored = self
                .odb
                .metadata(expected)
                .await
                .map_err(|e| write_err("meta", e))?;
            if stored.message != c.description.as_bytes() || stored.author != author {
                return Err(write_err(
                    "commit",
                    "signed metadata differs from supplied contents",
                ));
            }
            return Ok(PreparedMetadata::reuse(expected));
        }
        Ok(prepared)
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
        let rev = self.odb.revision(&oid_of(id)?).await.map_err(|e| match e {
            crate::odb::OdbError::MissingRevision => not_found(id),
            other => read_err(id, other),
        })?;
        let meta = self
            .odb
            .metadata(rev.metadata_id)
            .await
            .map_err(|e| read_err(id, e))?;
        rev.to_jj(&meta).map_err(|e| read_err(id, e))
    }
    async fn write_commit(
        &self,
        mut contents: Commit,
        sign_with: Option<&mut SigningFn>,
    ) -> BackendResult<(CommitId, Commit)> {
        if contents.secure_sig.is_some() && sign_with.is_some() {
            return Err(BackendError::Other("Unexpected pre-signed commit".into()));
        }
        if contents.parents.is_empty() {
            return Err(BackendError::Other(
                "Cannot write a commit with no parents".into(),
            ));
        }
        use crate::native::Revision;
        if sign_with.is_none()
            && contents
                .secure_sig
                .as_ref()
                .is_none_or(|s| s.sig.is_empty())
        {
            return Err(write_err(
                "commit",
                "Garnet commits require a native signature",
            ));
        }
        let signed = contents
            .secure_sig
            .as_ref()
            .map(|s| Revision::decode(&s.data))
            .transpose()
            .map_err(|e| write_err("commit", e))?;
        let prepared = self
            .prepare_metadata(&contents, signed.as_ref().map(|s| s.metadata_id))
            .await?;
        let roots = garnet_repo::history::prepare(self, self, &contents).await?;
        let mut native =
            Revision::from_jj(&contents, roots, prepared.id).map_err(|e| write_err("commit", e))?;
        if let (Some(sig), Some(signed)) = (&contents.secure_sig, signed) {
            native.headers = signed.headers;
            if native.signing_bytes().map_err(|e| write_err("commit", e))? != sig.data {
                return Err(write_err(
                    "commit",
                    "signed revision differs from supplied contents",
                ));
            }
            native.signature = Some(sig.sig.clone());
        }
        if let Some(sign) = sign_with {
            let data = native.signing_bytes().map_err(|e| write_err("commit", e))?;
            let sig = sign(&data).map_err(|e| write_err("commit", e))?;
            if sig.is_empty() {
                return Err(write_err("commit", "empty native signature"));
            }
            native.signature = Some(sig.clone());
            contents.secure_sig = Some(SecureSig { data, sig });
        }
        self.odb
            .publish_metadata(prepared)
            .await
            .map_err(|e| write_err("meta", e))?;
        let oid = self
            .odb
            .write_native(&native)
            .await
            .map_err(|e| write_err("commit", e))?;
        contents.predecessors.clear();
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
#[async_trait]
impl NativeObjects for S3Backend {
    async fn read_history(&self, id: HistoryId) -> std::io::Result<Vec<u8>> {
        let bytes = self
            .odb
            .read_kind(&id.0, Kind::History)
            .await
            .map_err(std::io::Error::other)?
            .ok_or(std::io::ErrorKind::NotFound)?;
        if history_id(&bytes) != id {
            return Err(std::io::Error::other("history hash mismatch"));
        }
        Ok(bytes.into())
    }
    async fn write_history(&self, bytes: Vec<u8>) -> std::io::Result<HistoryId> {
        let id = history_id(&bytes);
        self.odb
            .write(Kind::History, &id.0, bytes.len() as u64, &bytes)
            .await
            .map_err(std::io::Error::other)?;
        Ok(id)
    }
    async fn read_meta(&self, id: MetaId) -> std::io::Result<Metadata> {
        self.odb
            .metadata(id)
            .await
            .map(|m| m.as_ref().clone())
            .map_err(std::io::Error::other)
    }
}
fn history_id(bytes: &[u8]) -> HistoryId {
    HistoryId(crate::native::hash(b"garnet:history\0\x01", bytes))
}
