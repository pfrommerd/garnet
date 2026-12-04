use super::*;
use composite::{Composite, CopySpan, Node};

fn remote() -> Arc<Remote> {
    Remote::with_store(
        "memory://composite",
        Arc::new(object_store::memory::InMemory::new()),
        "repo",
    )
}
fn noise(len: usize) -> Vec<u8> {
    (0..len)
        .scan(7381u32, |v, _| {
            *v ^= *v << 13;
            *v ^= *v >> 17;
            *v ^= *v << 5;
            Some(*v as u8)
        })
        .collect()
}

#[tokio::test]
async fn sized_and_fragmented_unknown_streams_use_the_same_large_leaves() {
    use futures::TryStreamExt as _;
    let bytes = noise(8 << 20);
    let expected = fastcdc::v2020::FastCDC::new(&bytes, 1 << 19, 1 << 20, 2 << 20)
        .map(|c| {
            (
                Odb::blob_id(&bytes[c.offset..c.offset + c.length]),
                c.length as u64,
            )
        })
        .collect::<Vec<_>>();
    for known in [true, false] {
        let db = Odb::new(remote());
        let mut input = futures::stream::iter(bytes.chunks(733).map(Ok)).into_async_read();
        let (id, size) = if known {
            db.write_sized_blob(&mut input, bytes.len() as u64, None)
                .await
        } else {
            db.write_blob_stream(&mut input).await
        }
        .unwrap();
        assert_eq!((id, size), (Odb::blob_id(&bytes), bytes.len() as u64));
        let root = db.open_blob(&id).await.unwrap().unwrap();
        assert_eq!(
            root.node
                .refs
                .iter()
                .map(|r| (r.source.id, r.len))
                .collect::<Vec<_>>(),
            expected
        );
        if known {
            assert!(
                db.write_sized_blob(&mut bytes.as_slice(), size + 1, None)
                    .await
                    .is_err()
            );
            // Appending within this tier reuses every complete prefix chunk.
            let mut edited = bytes.clone();
            edited.push(0xfe);
            let (next, _) = db
                .write_sized_blob(&mut edited.as_slice(), size + 1, Some(&id))
                .await
                .unwrap();
            let next = db.open_blob(&next).await.unwrap().unwrap();
            for (old, new) in root
                .node
                .refs
                .iter()
                .take(expected.len() - 1)
                .zip(&next.node.refs)
            {
                assert_eq!(old.source, new.source);
            }
            assert_eq!(
                next.read_range(size - 499..size + 1)
                    .await
                    .unwrap()
                    .concat(),
                edited[edited.len() - 500..]
            );
        }
    }
}

#[tokio::test]
async fn top_tier_stores_maximum_chunks_as_single_literals() {
    use futures::AsyncReadExt as _;
    let r = remote();
    let size = 256 << 20;
    let db = Odb::new(r.clone());
    let mut input = futures::io::repeat(19).take(size);
    let (id, n) = db.write_sized_blob(&mut input, size, None).await.unwrap();
    assert_eq!(n, size);
    let cold = Odb::new(r.clone());
    let reader = cold.open_blob(&id).await.unwrap().unwrap();
    let chunk_len = 8 << 20;
    let mut node = reader.node.clone();
    while node.link.len > chunk_len {
        node = Node::fetch(&cold.remote, &cold.chunks, node.refs[0].source)
            .await
            .unwrap();
    }
    assert_eq!(node.link.len, chunk_len);
    assert_eq!(node.link.height, 0);
    assert!(node.refs.is_empty());
    let stored = r
        .get(&Kind::Blob.key(&node.link.id))
        .await
        .unwrap()
        .unwrap();
    assert!(stored.len() as u64 > chunk_len); // Payload plus archive headers.
    assert_eq!(
        reader
            .read_range(chunk_len - 250..chunk_len + 250)
            .await
            .unwrap()
            .concat(),
        vec![19; 500]
    );
}

#[tokio::test]
async fn patch_depth_resets_and_range_read_skips_base() {
    let r = remote();
    let db = Odb::new(r.clone());
    let mut data = noise(1900);
    let mut last = db.write_blob(&data).await.unwrap();
    for (step, depth) in (1..=8).chain([0, 1]).enumerate() {
        data[850..950].fill(step as u8);
        let (id, _) = db
            .write_blob_from_base(&mut data.as_slice(), Some(&last))
            .await
            .unwrap();
        let cold = Odb::new(r.clone());
        let reader = cold.open_blob(&id).await.unwrap().unwrap();
        assert_eq!(reader.node.link.depth, depth);
        assert_eq!(id, Odb::blob_id(&data));
        assert_eq!(reader.read_range(0..1900).await.unwrap().concat(), data);
        assert_eq!(db.write_blob(&data).await.unwrap(), id);
        if step == 9 {
            let k = Kind::Blob.key(&last);
            let saved = r.get(&k).await.unwrap().unwrap();
            r.delete(&k).await.unwrap();
            let reader = Odb::new(r.clone()).open_blob(&id).await.unwrap().unwrap();
            assert_eq!(
                reader.read_range(851..949).await.unwrap().concat(),
                data[851..949]
            );
            assert!(reader.read_range(0..10).await.is_err());
            r.put(&k, saved).await.unwrap();
        }
        last = id;
    }
    data.fill(51);
    let (id, _) = db
        .write_blob_from_base(&mut data.as_slice(), Some(&last))
        .await
        .unwrap();
    assert_eq!(db.open_blob(&id).await.unwrap().unwrap().node.link.depth, 0);
}

#[tokio::test]
async fn moved_blocks_and_separated_edits_share_one_parent_leaf() {
    let r = remote();
    let db = Odb::new(r.clone());
    let original = noise(1920);
    let base = db.write_blob(&original).await.unwrap();
    // Below the CDC minimum: a single leaf, with five exact runs in an
    // order a common-prefix/suffix encoder cannot express.
    let mut edited = vec![];
    for (i, block) in [3, 0, 4, 1, 2].into_iter().enumerate() {
        edited.extend_from_slice(&original[block * 384..(block + 1) * 384]);
        edited.extend_from_slice(&[i as u8; 7]);
    }
    let (id, _) = db
        .write_blob_from_base(&mut edited.as_slice(), Some(&base))
        .await
        .unwrap();
    let reader = Odb::new(r).open_blob(&id).await.unwrap().unwrap();
    assert_eq!(id, Odb::blob_id(&edited));
    assert_eq!(reader.node.link.depth, 1);
    assert!(reader.node.refs.len() >= 5);
    assert!(reader.node.refs.iter().all(|s| s.source.id == base));
    assert!(reader.node.refs.iter().map(|s| s.len).sum::<u64>() >= 1910);
    assert_eq!(
        reader.read_range(0..reader.size()).await.unwrap().concat(),
        edited
    );
    assert_eq!(
        reader.read_range(376..408).await.unwrap().concat(),
        edited[376..408]
    );
}

#[tokio::test]
async fn boundary_edit_preserves_identity_and_large_rewrite_is_literal() {
    let r = remote();
    let db = Odb::new(r.clone());
    let boundary = 64 << 10;
    let mut bytes = vec![5; boundary * 4];
    let id = db.write_blob(&bytes).await.unwrap();
    assert_eq!(id, Odb::blob_id(&bytes));
    assert_eq!(Odb::new(remote()).write_blob(&bytes).await.unwrap(), id);
    bytes[boundary - 40..boundary + 40].fill(19);
    let (new, _) = db
        .write_blob_from_base(&mut bytes.as_slice(), Some(&id))
        .await
        .unwrap();
    let reader = Odb::new(r).open_blob(&new).await.unwrap().unwrap();
    assert_eq!(new, Odb::blob_id(&bytes));
    assert_eq!(
        reader
            .read_range(0..bytes.len() as u64)
            .await
            .unwrap()
            .concat(),
        bytes
    );
    let mut a = noise(1600);
    let base = db.write_blob(&a).await.unwrap();
    a[500..1200].fill(13);
    let (id, _) = db
        .write_blob_from_base(&mut a.as_slice(), Some(&base))
        .await
        .unwrap();
    assert_eq!(db.open_blob(&id).await.unwrap().unwrap().node.link.depth, 0);
}

#[tokio::test]
async fn multilevel_tree_hashes_resolved_bytes_after_boundary_edits() {
    let r = remote();
    let db = Odb::new(r.clone());
    let mut bytes = noise(5 * 1024 * 1024);
    let base = db.write_blob(&bytes).await.unwrap();
    assert_eq!(base, Odb::blob_id(&bytes));
    let old = db.open_blob(&base).await.unwrap().unwrap();
    assert!(old.node.link.height >= 2);
    let cut = fastcdc::v2020::FastCDC::new(&bytes, 16384, 32768, 65536)
        .next()
        .unwrap()
        .length;
    bytes.splice(cut - 250..cut + 250, noise(760));
    let (id, _) = db
        .write_blob_from_base(&mut bytes.as_slice(), Some(&base))
        .await
        .unwrap();
    assert_eq!(id, Odb::blob_id(&bytes));
    let reader = Odb::new(r).open_blob(&id).await.unwrap().unwrap();
    assert_eq!(
        reader.read_range(0..reader.size()).await.unwrap().concat(),
        bytes
    );
    assert!(
        reader
            .node
            .refs
            .iter()
            .any(|s| old.node.refs.iter().any(|t| t.source.id == s.source.id))
    );
}

#[tokio::test]
async fn checks_child_summaries_slice_bounds_and_retired_encodings() {
    let r = remote();
    let db = Odb::new(r.clone());
    let id = db.write_blob(b"abcdef").await.unwrap();
    let mut l = db.open_blob(&id).await.unwrap().unwrap().node.link;
    let key = Odb::blob_id(b"bc!");
    let encode = |source, start| {
        Composite {
            refs: vec![CopySpan {
                source,
                start,
                len: 2,
                before: 0,
            }],
            literals: vec![b'!'],
        }
        .encode_record()
        .unwrap()
    };
    assert!(Node::decode(&key, encode(l, 5)).is_err());
    l.depth = 2;
    let n = Node::decode(&key, encode(l, 1)).unwrap();
    assert!(n.range(&r, &db.chunks, 0..3).await.is_err());
    for tag in 0..6 {
        let key = [tag; 32];
        r.put(&Kind::Blob.key(&key), record(tag, 1, b"x").into())
            .await
            .unwrap();
        assert!(db.open_blob(&key).await.is_err());
    }
}
