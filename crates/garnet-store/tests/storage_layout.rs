use std::sync::Arc;

use bytes::Bytes;
use garnet_core::Id as _;
use garnet_store::gitfmt;
use garnet_store::ids::{ChangeId, CommitId, FileId, OperationId, SymlinkId, TreeId, ViewId};
use garnet_store::mmap_store::{MappableObjectStore, MappingCache, MmapStore};
use garnet_store::odb::{Kind, Odb};
use garnet_store::{Remote, S3OpHeadsStore};
use jj_lib::object_id::ObjectId as _;
use object_store::ObjectStoreExt as _;
use object_store::memory::InMemory;
use object_store::path::Path;

#[test]
fn typed_root_ids_preserve_storage_encodings() {
    use garnet_store::content_archive::TreeRecord;
    use garnet_store::native::{ContentTreeId, MetaId, RevisionId};

    assert_eq!(CommitId::root().as_bytes(), &[0; 32]);
    assert_eq!(ChangeId::root().as_bytes(), &[0; 16]);
    assert_eq!(OperationId::root().as_bytes(), &[0; 64]);
    assert_eq!(ViewId::root().as_bytes(), &[0; 64]);
    assert_eq!(FileId::root().as_bytes(), &[0; 40]);
    assert_eq!(SymlinkId::root().as_bytes(), &[0; 32]);
    assert_eq!(RevisionId::root().0.as_slice(), CommitId::root().as_bytes());
    assert_eq!(MetaId::root().0, [0; 32]);
    let empty = TreeRecord::empty().id();
    assert_eq!(TreeId::root().as_bytes(), &empty);
    assert_eq!(ContentTreeId::root().0, empty);
}

#[test]
fn native_id_vectors() {
    use garnet_store::native::DirectoryHasher;
    use garnet_store::native::DirectoryIndex;
    use garnet_store::native::Revision;
    for (id, expected) in [
        (
            Odb::blob_id(b""),
            "cbb7f5820930f46c50e286d34670d4f859953c4dba949b69193d2a08f895fe4b",
        ),
        (
            DirectoryHasher::new(DirectoryIndex::Content).finish(),
            "1bb8a3d93fceffaeebb37a59a017b53e2ca93cce50484efbf8169bbaba99ddf2",
        ),
        (
            DirectoryHasher::new(DirectoryIndex::History).finish(),
            "9b568a0db11ae83498ed55249d1a043beb0a86668fca262ee0d8d14ebddff676",
        ),
        (
            garnet_store::native::metadata_id(b"abc").0,
            "81157e06aa732a53965c44a92057aec2ea3fdf718ddf370e695c50908c207908",
        ),
        (
            Revision::id(b"abc"),
            "682213fbbd205b947516e741ee464d08e9e26b238bdf14270699e2ad3ec15fb2",
        ),
    ] {
        assert_eq!(gitfmt::hex(&id), expected);
    }
}

#[tokio::test]
async fn provider_aliases_are_shared_immutable_and_namespaced() {
    use garnet_core::AliasStore as _;
    use garnet_store::S3Aliases;
    let remote = Remote::with_store("memory://aliases", Arc::new(InMemory::new()), "repo");
    let a = S3Aliases::new(remote.clone());
    let b = S3Aliases::new(remote);
    let id = [1; 32];
    let other = [2; 32];
    a.register("xyz", "v1", "abc", &id).await.unwrap();
    assert_eq!(b.resolve("xyz", "v1", "abc").await.unwrap(), Some(id));
    assert_eq!(b.reverse("xyz", "v1", &id).await.unwrap(), None);
    assert!(b.register("xyz", "v1", "abc", &other).await.is_err());
    b.cache_reverse("xyz", "v1", "abc", &id).await.unwrap();
    assert!(a.cache_reverse("xyz", "v1", "def", &id).await.is_err());
    assert_eq!(
        a.reverse("xyz", "v1", &id).await.unwrap().as_deref(),
        Some("abc")
    );
    assert_eq!(a.resolve("xyz", "v1", "def").await.unwrap(), None);
    assert_eq!(b.resolve("git", "v1", "abc").await.unwrap(), None);
    assert!(b.register("xyz", "of", "abc", &id).await.is_err());
    assert!(b.register("xyz", "v1", "../abc", &id).await.is_err());
}

#[tokio::test]
async fn cold_reader_discovers_packs_and_packs_respect_target() {
    let inner = Arc::new(InMemory::new());
    let cache = tempfile::tempdir().unwrap();
    let mapped = Arc::new(MmapStore::new(
        inner.clone(),
        Some(MappingCache {
            directory: cache.path().join("cache"),
            max_bytes: 32 * 1024 * 1024,
            max_files: 32,
        }),
    ));
    let remote = Remote::with_mappable_store("memory://packs", mapped, "repo");
    let db = Odb::new(remote.clone());
    let make = |i| {
        let data = vec![i; 400_000];
        (
            Kind::Meta,
            garnet_store::native::metadata_id(&data).0,
            data.len() as u64,
            data,
        )
    };
    let batch = (0..12).map(make).collect();
    db.write_batch(batch).await.unwrap();
    assert!(remote.list("content").await.unwrap().is_empty());
    let packs = remote.list("packs/data").await.unwrap();
    assert_eq!(packs.len(), 2);
    for pack in &packs {
        let meta = inner
            .head(&Path::from(format!("repo/packs/data/{pack}")))
            .await
            .unwrap();
        assert!(meta.size <= 4 << 20);
    }
    let reader = Odb::new(remote);
    for i in [0, 2, 10] {
        let (_, id, size, body) = make(i);
        assert_eq!(reader.read_size(&id, Kind::Meta).await.unwrap(), Some(size));
        assert_eq!(
            reader.read_kind(&id, Kind::Meta).await.unwrap().unwrap(),
            body
        );
    }
}

#[tokio::test]
async fn bounded_reads_skip_unrelated_shards_and_edits_reuse_them() {
    let remote = Remote::with_store("memory://shards", Arc::new(InMemory::new()), "repo");
    let db = Odb::new(remote.clone());
    let boundary = 4 << 20;
    let mut data = vec![1; boundary * 2 + 10];
    data[boundary..2 * boundary].fill(2);
    data[2 * boundary..].fill(3);
    let size = data.len() as u64;
    let id = Odb::blob_id(&data);
    db.write(Kind::Blob, &id, size, &data).await.unwrap();
    data[boundary + 5] = 9;
    let edited = Odb::blob_id(&data);
    db.write(Kind::Blob, &edited, size, &data).await.unwrap();
    assert!(remote.list("chunks").await.unwrap().is_empty());
    let after = remote.list("content/blob").await.unwrap();
    for name in &after {
        if name.replace('/', "") == gitfmt::hex(&Odb::blob_id(&data[2 * boundary..])) {
            remote
                .delete(&format!("content/blob/{name}"))
                .await
                .unwrap();
        }
    }
    let reader = Odb::new(remote).open_blob(&edited).await.unwrap().unwrap();
    let parts = reader
        .read_range((boundary - 2) as u64..(boundary + 8) as u64)
        .await
        .unwrap();
    assert_eq!(parts.len(), 2);
    assert_eq!(parts.concat(), data[boundary - 2..boundary + 8]);
    assert!(
        reader
            .read_range((2 * boundary) as u64..size)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn native_blob_reuses_shifted_suffix_and_seeks_without_fetching_it() {
    let remote = Remote::with_store("memory://cdc", Arc::new(InMemory::new()), "repo");
    let db = Odb::new(remote.clone());
    let mut x = 0x12345678u32;
    let mut data: Vec<u8> = (0..2_000_000)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x as u8
        })
        .collect();
    let base = db.write_blob(&data).await.unwrap();
    assert_eq!(
        base,
        *blake3::hash(&[&b"Garnet:resolved-blob:1\0"[..], &data].concat()).as_bytes()
    );
    assert_ne!(base, gitfmt::hash_object("blob", &data));
    assert!(remote.list("chunks").await.unwrap().is_empty());
    assert!(remote.list("blob-index").await.unwrap().is_empty());
    let original = remote.list("content/blob").await.unwrap();
    assert!(original.len() > 30);
    // Remove a suffix chunk as a probe: a HEAD-and-upload fallback would
    // repair it. A base-manifest hit should not touch the remote chunk at all.
    let last = fastcdc::v2020::FastCDC::new(&data, 16384, 32768, 65536)
        .last()
        .unwrap();
    let hex = gitfmt::hex(&Odb::blob_id(&data[last.offset..]));
    let key = format!("content/blob/{}/{}", &hex[..2], &hex[2..]);
    let bytes = remote.get(&key).await.unwrap().unwrap();
    remote.delete(&key).await.unwrap();
    data.splice(500..500, b"inserted line\n".iter().copied());
    let (edited, size) = db
        .write_blob_from_base(&mut data.as_slice(), Some(&base))
        .await
        .unwrap();
    assert_ne!(base, edited);
    assert!(remote.get(&key).await.unwrap().is_none());
    assert!(remote.list("content/blob").await.unwrap().len() < original.len() + 8);
    let reader = Odb::new(remote.clone())
        .open_blob(&edited)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        reader.read_range(8191..128001).await.unwrap().concat(),
        data[8191..128001]
    );
    assert!(reader.read_range(size - 1..size).await.is_err());
    remote.put(&key, bytes).await.unwrap();
    assert_eq!(db.write_blob(&data).await.unwrap(), edited);
    assert_eq!(
        db.read_kind(&edited, Kind::Blob).await.unwrap().unwrap(),
        data
    );
}

#[tokio::test]
async fn local_mapping_and_download_cache_keep_slices_alive() {
    let dir = tempfile::tempdir().unwrap();
    let uri = format!("file://{}", dir.path().display());
    let local = Remote::open(&uri).unwrap();
    local
        .put_if_absent("object", Bytes::from_static(b"abcdef"))
        .await
        .unwrap();
    let mapping = local
        .object_store()
        .map_immutable(&Path::from("object"))
        .await
        .unwrap()
        .unwrap();
    let slice = mapping.slice(1..4);
    drop(mapping);
    local.delete("object").await.unwrap();
    assert_eq!(&slice[..], b"bcd");

    let remote = Arc::new(InMemory::new());
    let store = MmapStore::new(
        remote.clone(),
        Some(MappingCache {
            directory: dir.path().join("download"),
            max_bytes: 1024,
            max_files: 2,
        }),
    );
    let key = Path::from("repo/immutable");
    remote
        .put(&key, Bytes::from_static(b"cached").into())
        .await
        .unwrap();
    let bytes = store.map_immutable(&key).await.unwrap().unwrap();
    remote.delete(&key).await.unwrap();
    assert!(store.get(&key).await.is_err());
    assert_eq!(store.map_immutable(&key).await.unwrap().unwrap(), bytes);
}

#[tokio::test]
async fn head_body_is_archived_but_listing_uses_only_keys() {
    let remote = Remote::with_store("memory://heads", Arc::new(InMemory::new()), "repo");
    let heads = S3OpHeadsStore::new(remote.clone(), "workspaces/test");
    let id = OperationId::root();
    heads.add_head(&id).await.unwrap();
    let data = remote
        .get(&format!("workspaces/test/op_heads/{}", id.hex()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&data[..4], b"GNHD");
    assert_eq!(heads.stored_heads().await.unwrap(), vec![id]);
}
