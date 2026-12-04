//! Version 1: FastCDC 2020, default normalization and seed. These constants and
//! the raw cutoff are part of blob identity, independent of the physical cap.
use super::*;
use fastcdc::v2020::AsyncStreamCDC;
use futures::{AsyncRead, AsyncReadExt as _};

pub(super) const DIRECT: u8 = 2;
pub(super) const INDIRECT: u8 = 3;
const MAX: usize = 65536;
const RAW_LIMIT: usize = 65520;
const _: () = assert!(MIN_CAP >= MAX && RAW_LIMIT + HEADER <= MIN_CAP);
const MAGIC: &[u8] = b"Garnet:FastCDC:1\0";
const ENTRY: usize = 8 + 32;

impl Odb {
    pub(super) async fn native_manifest(
        &self,
        id: &Oid,
        encoding: u8,
        data: Bytes,
    ) -> OdbResult<Payload> {
        let data = if encoding == INDIRECT {
            sharded(id, data)?
                .full(&self.remote, &self.chunks, id)
                .await?
        } else {
            data
        };
        let body = data
            .strip_prefix(MAGIC)
            .ok_or_else(|| corrupt(id, "invalid CDC manifest"))?;
        if body.is_empty() || body.len() % ENTRY != 0 || digest(&data) != *id {
            return Err(corrupt(id, "invalid CDC manifest identity or length"));
        }
        let mut length = 0;
        let mut entries = Vec::with_capacity(body.len() / ENTRY);
        for entry in body.chunks_exact(ENTRY) {
            let end = u64::from_le_bytes(entry[..8].try_into().unwrap());
            if end <= length || end - length > MAX as u64 {
                return Err(corrupt(id, "invalid CDC chunk boundary"));
            }
            entries.push((end, entry[8..].try_into().unwrap()));
            length = end;
        }
        Ok(Payload::Sharded { entries, length })
    }

    pub async fn write_blob(&self, mut content: &[u8]) -> OdbResult<Oid> {
        Ok(self.write_blob_stream(&mut content).await?.0)
    }

    pub async fn write_blob_stream(
        &self,
        input: &mut (dyn AsyncRead + Send + Unpin),
    ) -> OdbResult<(Oid, u64)> {
        self.write_blob_from_base(input, None).await
    }

    pub async fn write_blob_from_base(
        &self,
        input: &mut (dyn AsyncRead + Send + Unpin),
        base: Option<&Oid>,
    ) -> OdbResult<(Oid, u64)> {
        let mut first = Vec::new();
        (&mut *input)
            .take((RAW_LIMIT + 1) as u64)
            .read_to_end(&mut first)
            .await?;
        if first.len() <= RAW_LIMIT {
            let id = gitfmt::hash_object("blob", &first);
            let size = first.len() as u64;
            self.write(Kind::Blob, &id, size, &first).await?;
            return Ok((id, size));
        }
        let mut known = HashSet::new();
        let mut editor = rope::Editor::default();
        if let Some(base) = base
            && let Some(reader) = self.open_blob(base).await?
        {
            match reader.data {
                Payload::Sharded { entries, .. } => {
                    known.extend(entries.into_iter().map(|(_, id)| id))
                }
                Payload::Tree(tree) => {
                    editor.inspect(&tree, &self.remote).await?;
                    known.extend(editor.old.iter().map(|c| c.1));
                }
                Payload::Raw(_) => (),
            }
        }
        // Fill the lookahead independently of input read boundaries. A short
        // underlying read must never become an artificial final CDC chunk.
        let mut cdc = AsyncStreamCDC::new(first.as_slice().chain(input), 16384, 32768, MAX as u32);
        let chunks = cdc
            .as_stream()
            .map_ok(|chunk| Bytes::from(chunk.data))
            .map_err(|err| OdbError::Archive(std::io::Error::other(err)))
            .boxed();
        let uploads = chunks
            .map_ok(|chunk| {
                let id = digest(&chunk);
                // Repeated chunks in this stream also need only one upload.
                // All queued uploads finish before the manifest is published.
                let new = known.insert(id);
                async move {
                    let len = chunk.len() as u64;
                    if new {
                        self.ensure_chunk(&id, chunk).await?;
                    }
                    Ok::<_, OdbError>((len, id))
                }
            })
            .try_buffered(8);
        futures::pin_mut!(uploads);
        // Keep v1 canonical identities regardless of the chosen rope shape.
        let mut hash = Sha256::new();
        hash.update(MAGIC);
        let mut sequence = Vec::new();
        let mut size = 0u64;
        while let Some((len, id)) = uploads.try_next().await? {
            size = size
                .checked_add(len)
                .ok_or_else(|| std::io::Error::other("blob too large"))?;
            hash.update(size.to_le_bytes());
            hash.update(id);
            sequence.push((len, id));
        }
        let id = hash.finalize().into();
        if !self.known.lock().unwrap().contains(&(Kind::Blob, id)) {
            editor.publish(self, id, &sequence).await?;
        }
        Ok((id, size))
    }

    // Fixture writer for the previous flat CDC encoding.
    #[cfg(test)]
    async fn store_manifest(&self, size: u64, manifest: Vec<u8>) -> OdbResult<Oid> {
        let id = digest(&manifest);
        let (encoding, payload) = if manifest.len() <= self.cap - HEADER {
            (DIRECT, Bytes::from(manifest))
        } else {
            let data = Bytes::from(manifest);
            let parts = (0..data.len())
                .step_by(self.cap)
                .map(|i| self.upload_chunk(data.slice(i..(i + self.cap).min(data.len()))));
            let index = BlobManifest {
                length: data.len() as u64,
                shard_size: self.cap as u32,
                chunks: futures::stream::iter(parts)
                    .buffered(8)
                    .try_collect()
                    .await?,
            };
            (INDIRECT, index.encode_record()?)
        };
        self.put(
            &Kind::Blob.key(&id),
            record(encoding, size, &payload).into(),
        )
        .await?;
        self.known.lock().unwrap().insert((Kind::Blob, id));
        Ok(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn oversized_index_is_sharded_without_changing_blob_identity() {
        let remote = Remote::with_store(
            "memory://index",
            Arc::new(object_store::memory::InMemory::new()),
            "repo",
        );
        let mut db = Odb::new(remote);
        db.cap = MIN_CAP;
        // Represent a large repetitive file without allocating its contents.
        let chunk = db.upload_chunk(vec![42; MAX].into()).await.unwrap();
        let mut manifest = MAGIC.to_vec();
        let mut size = 0u64;
        while manifest.len() <= db.cap {
            size += MAX as u64;
            manifest.extend_from_slice(&size.to_le_bytes());
            manifest.extend_from_slice(&chunk);
        }
        let expected = digest(&manifest);
        let id = db.store_manifest(size, manifest).await.unwrap();
        assert_eq!(id, expected);
        let reader = db.open_blob(&id).await.unwrap().unwrap();
        assert_eq!(reader.size(), size);
        assert_eq!(
            reader.read_range(size - 3..size).await.unwrap().concat(),
            [42; 3]
        );
    }
}
