//! jj commit backend stored in an object store.

use crate::files::{Reader, Writer};
use crate::native::{MetaId, Metadata};
use crate::odb::BlobReader;
use std::sync::Arc;
use std::time::SystemTime;

use garnet_core::Id as _;
use jj_lib::backend::BackendError;
use jj_lib::backend::BackendResult;
use jj_lib::backend::Commit;
use jj_lib::backend::SecureSig;
use jj_lib::backend::SigningFn;
use jj_lib::object_id::ObjectId;
use jj_lib::repo_path::{RepoPath, RepoPathBuf};

use crate::gitfmt;
use crate::gitfmt::Oid;
use crate::ids;
use crate::odb::Kind;
use crate::odb::Odb;
use crate::remote::Remote;

/// Commit backend whose objects live in an object store and are addressed by
/// native commit and tree IDs.
#[derive(Debug, Clone)]
pub struct S3Backend {
    odb: Arc<Odb>,
    // jj's write_tree supplies a path and complete entries but no parent ID.
    // A recent version is only a compression hint, never part of tree identity.
    tree_bases: Arc<std::sync::Mutex<std::collections::VecDeque<(RepoPathBuf, Oid)>>>,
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
    fn remember_tree(&self, path: &RepoPath, id: Oid) {
        let mut hints = self.tree_bases.lock().unwrap();
        hints.retain(|(p, _)| p.as_ref() != path);
        if hints.len() == 128 {
            hints.pop_front();
        }
        hints.push_back((path.to_owned(), id));
    }
    pub const NAME: &str = "garnet";

    pub fn new(remote: Arc<Remote>) -> Self {
        Self::from_odb(Arc::new(Odb::new(remote)))
    }

    pub fn from_odb(odb: Arc<Odb>) -> Self {
        Self {
            tree_bases: Default::default(),
            odb,
        }
    }

    async fn prepare_metadata(
        &self,
        c: &mut Commit,
        signed: Option<MetaId>,
    ) -> BackendResult<crate::odb::PreparedMetadata> {
        use crate::{native::Identity, odb::PreparedMetadata};
        let author = Identity::from(&c.author);
        let editor = Identity::from(&c.committer).person();
        let mut inherited = Vec::new();
        let mut direct = false;
        let mut refresh_author_date = false;
        for id in &c.predecessors {
            if id == &ids::CommitId::root_ref().0 {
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
            let same_parents = r
                .parents
                .iter()
                .map(|id| id.0.as_slice())
                .eq(c.parents.iter().map(|id| id.as_bytes()));
            direct |= same_parents;
            let meta = self
                .odb
                .metadata(r.metadata_id)
                .await
                .map_err(|e| read_err(id, e))?;
            let same_message = meta.message == c.description.as_bytes();
            let new_credit = same_parents
                && editor != author.person()
                && !meta.additional_authors.contains(&editor);
            // Use the supplied committer time so signing and writing independently
            // produce the same metadata. Leave explicit dates and signed imports alone.
            refresh_author_date |= signed.is_none()
                && same_parents
                && c.author.timestamp != c.committer.timestamp
                && (author.millis, author.tz_minutes)
                    == (meta.author.millis, meta.author.tz_minutes)
                && (new_credit
                    || meta.author != author
                    || !same_message
                    || !r
                        .trees
                        .iter()
                        .map(|id| id.0.as_slice())
                        .eq(c.root_tree.iter().map(|id| id.as_bytes())));
            if c.predecessors.len() == 1
                && !refresh_author_date
                && meta.author == author
                && same_message
                && !new_credit
            {
                return Ok(PreparedMetadata::reuse(r.metadata_id));
            }
            inherited.push(meta);
        }
        if refresh_author_date {
            c.author.timestamp = c.committer.timestamp;
        }
        let mut meta = Metadata::from(&*c);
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

impl garnet_core::Backend for S3Backend {
    type CommitId = ids::CommitId;
    type ChangeId = ids::ChangeId;
    type TreeId = ids::TreeId;
    type FileId = ids::FileId;
    type SymlinkId = ids::SymlinkId;
    type Reader = Reader;
    type Mapped = BlobReader;
    type Writer = Writer;
    const NAME: &'static str = S3Backend::NAME;

    fn concurrency(&self) -> usize {
        64
    }

    fn file_size(&self, id: &ids::FileId) -> Option<u64> {
        Some(gitfmt::split_file_id(id).ok()?.1)
    }

    async fn read_file(&self, path: &RepoPath, id: &ids::FileId) -> BackendResult<Reader> {
        Ok(Reader::new(self.map_file(path, id).await?))
    }

    async fn map_file(&self, path: &RepoPath, id: &ids::FileId) -> BackendResult<BlobReader> {
        let file_err = |source: Box<dyn std::error::Error + Send + Sync>| BackendError::ReadFile {
            path: path.to_owned(),
            id: id.0.clone(),
            source,
        };
        let (oid, size) = gitfmt::split_file_id(id).map_err(|err| file_err(err.into()))?;
        let blob = (self.odb.open_blob(&oid).await)
            .map_err(|err| file_err(err.into()))?
            .ok_or_else(|| not_found(id))?;
        if blob.size() != size {
            return Err(file_err("file size does not match its ID".into()));
        }
        Ok(blob)
    }

    async fn write_file(
        &self,
        _path: &RepoPath,
        like: Option<&ids::FileId>,
        size: Option<u64>,
    ) -> BackendResult<Writer> {
        // An earlier version only helps storage; one that cannot be named is no help.
        let like = like.and_then(|id| Some(gitfmt::split_file_id(id).ok()?.0));
        Ok(Writer::new(self.odb.clone(), like, size))
    }

    async fn read_symlink(&self, _path: &RepoPath, id: &ids::SymlinkId) -> BackendResult<String> {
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

    async fn write_symlink(&self, _path: &RepoPath, target: &str) -> BackendResult<ids::SymlinkId> {
        let oid = self
            .odb
            .write_blob(target.as_bytes())
            .await
            .map_err(|err| write_err("symlink", err))?;
        Ok(ids::SymlinkId::from_bytes(&oid))
    }

    async fn read_tree(&self, path: &RepoPath, id: &ids::TreeId) -> BackendResult<ids::Tree> {
        if id == ids::TreeId::root_ref() {
            return Ok(ids::Tree::default());
        }
        let stored = self
            .odb
            .tree_record(&oid_of(id)?)
            .await
            .map_err(|err| read_err(id, err))?
            .ok_or_else(|| not_found(id))?;
        let entries = stored.into_jj_entries().map_err(|err| read_err(id, err))?;
        let tree = ids::Tree::from_jj_entries(entries);
        self.remember_tree(path, oid_of(id)?);
        Ok(tree)
    }

    async fn write_tree(
        &self,
        path: &RepoPath,
        contents: ids::Tree,
        like: Option<&ids::TreeId>,
    ) -> BackendResult<ids::TreeId> {
        // jj names no earlier version, so fall back on the last one seen at this path.
        let remembered = || {
            let bases = self.tree_bases.lock().unwrap();
            (bases.iter().rev())
                .find(|(p, _)| p.as_ref() == path)
                .map(|(_, id)| *id)
        };
        let base = match like {
            Some(like) => Some(oid_of(like)?),
            None => remembered(),
        };
        let oid = self
            .odb
            .write_jj_tree(&contents.into_jj(), base)
            .await
            .map_err(|err| write_err("tree", err))?;
        self.remember_tree(path, oid);
        Ok(ids::TreeId::from_bytes(&oid))
    }

    async fn read_commit(&self, id: &ids::CommitId) -> BackendResult<ids::Commit> {
        if id == ids::CommitId::root_ref() {
            return Ok(ids::Commit::from_jj(jj_lib::backend::make_root_commit(
                ids::ChangeId::root().0,
                ids::TreeId::root().0,
            )));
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
        (rev.to_jj(&meta).map(ids::Commit::from_jj)).map_err(|e| read_err(id, e))
    }
    async fn write_commit(
        &self,
        contents: ids::Commit,
        sign_with: Option<&mut SigningFn<'_>>,
    ) -> BackendResult<(ids::CommitId, ids::Commit)> {
        let mut contents = contents.into_jj();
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
            .prepare_metadata(&mut contents, signed.as_ref().map(|s| s.metadata_id))
            .await?;
        let mut native =
            Revision::from_jj(&contents, prepared.id).map_err(|e| write_err("commit", e))?;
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
        Ok((
            ids::CommitId::from_bytes(&oid),
            ids::Commit::from_jj(contents),
        ))
    }

    async fn gc_objects(
        &self,
        _heads: &[ids::CommitId],
        _keep_newer: SystemTime,
    ) -> BackendResult<()> {
        // Garbage collection of remote objects is not implemented yet.
        Ok(())
    }

    async fn read_metadata(&self, id: &ids::CommitId) -> BackendResult<Option<Metadata>> {
        if id == ids::CommitId::root_ref() {
            return Ok(None);
        }
        let rev = self.odb.revision(&oid_of(id)?).await.map_err(|e| match e {
            crate::odb::OdbError::MissingRevision => not_found(id),
            other => read_err(id, other),
        })?;
        let meta = self.odb.metadata(rev.metadata_id).await;
        Ok(Some(meta.map_err(|e| read_err(id, e))?.as_ref().clone()))
    }
}
