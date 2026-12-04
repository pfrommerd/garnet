use std::sync::Arc;

use bytes::Bytes;
use garnet_store::gitfmt;
use garnet_store::mmap_store::{MappableObjectStore, MappingCache, MmapStore};
use garnet_store::odb::{Kind, Odb};
use garnet_store::{Remote, S3OpHeadsStore, S3OpStore};
use jj_lib::object_id::ObjectId as _;
use object_store::ObjectStoreExt as _;
use object_store::memory::InMemory;
use object_store::path::Path;

const CAP: usize = 4 * 1024 * 1024;

#[tokio::test]
async fn provider_aliases_are_shared_immutable_and_namespaced() {
    use garnet_store::{S3Backend, aliases::CommitAliases};
    let remote = Remote::with_store("memory://aliases", Arc::new(InMemory::new()), "repo");
    let a = S3Backend::new(remote.clone());
    let b = S3Backend::new(remote);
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
async fn cold_reader_discovers_packs_and_packs_respect_cap() {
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
            Kind::Blob,
            gitfmt::hash_object("blob", &data),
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
        assert!(meta.size <= CAP as u64);
    }
    let reader = Odb::new(remote);
    for i in [0, 2, 10] {
        let (_, id, size, body) = make(i);
        assert_eq!(
            reader.read_header(&id).await.unwrap(),
            Some((Kind::Blob, size))
        );
        assert_eq!(
            reader.read_kind(&id, Kind::Blob).await.unwrap().unwrap(),
            body
        );
    }
}

#[tokio::test]
async fn bounded_reads_skip_unrelated_shards_and_edits_reuse_them() {
    let remote = Remote::with_store("memory://shards", Arc::new(InMemory::new()), "repo");
    let db = Odb::new(remote.clone());
    let mut data = vec![1; CAP * 2 + 10];
    data[CAP..2 * CAP].fill(2);
    data[2 * CAP..].fill(3);
    // Previously written fixed-shard records retain their Git IDs and layout.
    let size = data.len() as u64;
    let id = gitfmt::hash_object("blob", &data);
    db.write(Kind::Blob, &id, size, &data).await.unwrap();
    assert_eq!(remote.list("chunks").await.unwrap().len(), 3);
    data[CAP + 5] = 9;
    let edited = gitfmt::hash_object("blob", &data);
    db.write(Kind::Blob, &edited, size, &data).await.unwrap();
    let after = remote.list("chunks").await.unwrap();
    assert_eq!(after.len(), 4);
    for name in &after {
        let bytes = remote
            .get(&format!("chunks/{name}"))
            .await
            .unwrap()
            .unwrap();
        assert!(bytes.len() <= CAP);
        if bytes.len() == 10 {
            remote.delete(&format!("chunks/{name}")).await.unwrap();
        }
    }
    let reader = db.open_blob(&edited).await.unwrap().unwrap();
    let parts = reader
        .read_range((CAP - 2) as u64..(CAP + 8) as u64)
        .await
        .unwrap();
    assert_eq!(parts.len(), 2);
    assert_eq!(parts.concat(), data[CAP - 2..CAP + 8]);
    assert!(reader.read_range((2 * CAP) as u64..size).await.is_err());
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
    assert_ne!(base, gitfmt::hash_object("blob", &data));
    let original = remote.list("chunks").await.unwrap();
    assert!(original.len() > 30);
    // Remove a suffix chunk as a probe: a HEAD-and-upload fallback would
    // repair it. A base-manifest hit should not touch the remote chunk at all.
    let mut tail = None;
    for name in &original {
        let key = format!("chunks/{name}");
        let bytes = remote.get(&key).await.unwrap().unwrap();
        if data.ends_with(&bytes) {
            tail = Some((key, bytes));
            break;
        }
    }
    let (key, bytes) = tail.unwrap();
    remote.delete(&key).await.unwrap();
    data.splice(500..500, b"inserted line\n".iter().copied());
    let (edited, size) = db
        .write_blob_from_base(&mut data.as_slice(), Some(&base))
        .await
        .unwrap();
    assert_ne!(base, edited);
    assert!(remote.get(&key).await.unwrap().is_none());
    assert!(remote.list("chunks").await.unwrap().len() < original.len() + 4);
    let reader = db.open_blob(&edited).await.unwrap().unwrap();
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
    let id = S3OpStore::root_operation_id_value();
    heads.add_head(&id).await.unwrap();
    let data = remote
        .get(&format!("workspaces/test/op_heads/{}", id.hex()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&data[..4], b"GNHD");
    assert_eq!(heads.stored_heads().await.unwrap(), vec![id]);
}
