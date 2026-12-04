use super::*;
use std::sync::atomic::Ordering;
mod remap;

/// Compare resolved entries and provenance across the v2 identity change.
#[tokio::test]
#[ignore = "requires FLAT_STORE and PAGED_STORE file URLs for the same import"]
async fn compare_imported_directory_roots() {
    let old = Remote::open(&std::env::var("FLAT_STORE").unwrap()).unwrap();
    let new = Remote::open(&std::env::var("PAGED_STORE").unwrap()).unwrap();
    let db = Odb::new(new.clone());
    let commits = remap::commit_map(&old, &new).await;
    for kind in [Kind::Tree, Kind::History] {
        let prefix = format!("content/{}", kind.name());
        let roots = remap::expectations(&old, kind, &commits).await;
        let mut lookup_reads = vec![];
        for (id, expected, size) in &roots {
            let id = *id;
            assert_eq!(db.read_size(&id, kind).await.unwrap().unwrap(), *size);
            let index = if kind == Kind::Tree {
                DirectoryIndex::Content
            } else {
                DirectoryIndex::History
            };
            let resolved = db
                .directory_rows(
                    index,
                    id,
                    DirectoryQuery::Range {
                        start: 0,
                        limit: u32::MAX,
                    },
                )
                .await
                .unwrap();
            assert_eq!(&resolved, expected);
            let count = db.directory_page(kind, &id).await.unwrap().stats().0;
            if let Some(row) = db
                .directory_rows(
                    index,
                    id,
                    DirectoryQuery::Range {
                        start: count / 2,
                        limit: 1,
                    },
                )
                .await
                .unwrap()
                .pop()
            {
                let cold = Odb::new(new.clone());
                assert_eq!(
                    cold.directory_rows(index, id, DirectoryQuery::Name(row.name.clone()))
                        .await
                        .unwrap(),
                    [row]
                );
                lookup_reads.push(cold.page_cache(kind).reads.load(Ordering::Relaxed));
            }
        }
        let pages = new.list(&prefix).await.unwrap();
        let mut patched = 0;
        let mut branches = 0;
        let mut max_depth = 0;
        for path in &pages {
            let id = gitfmt::parse_hex_oid(path.replace('/', "").as_bytes()).unwrap();
            let p = db.directory_page(kind, &id).await.unwrap();
            let (_, h, d) = p.stats();
            patched += usize::from(d > 0);
            branches += usize::from(h > 0);
            max_depth = max_depth.max(d);
        }
        lookup_reads.sort_unstable();
        println!(
            "{kind:?}: middle-name cold page reads median {} p95 {}",
            lookup_reads[lookup_reads.len().div_ceil(2) - 1],
            lookup_reads[(95 * lookup_reads.len()).div_ceil(100) - 1]
        );
        println!(
            "{kind:?}: verified {} roots, {} pages ({branches} branches, {patched} patched leaves), max patch depth {max_depth}",
            roots.len(),
            pages.len()
        );
    }
}

impl Odb {
    async fn write_directory(&self, kind: Kind, rows: &[Row], base: Option<Oid>) -> OdbResult<Oid> {
        self.write_directory_stream(
            index(kind),
            futures::stream::iter(rows.iter().cloned().map(Ok)),
            base,
        )
        .await
    }
}
fn store() -> Arc<Remote> {
    Remote::with_store(
        "memory://directory-pages",
        Arc::new(object_store::memory::InMemory::new()),
        "repo",
    )
}
fn rows(n: usize) -> Vec<Row> {
    (0..n)
        .map(|i| Row {
            name: format!("f{i:05}").into_bytes(),
            value: vec![(i % 251) as u8; 44],
        })
        .collect()
}

#[tokio::test]
async fn wide_directories_route_reads_and_only_rewrite_the_changed_path() {
    for (kind, index) in [
        (Kind::Tree, DirectoryIndex::Content),
        (Kind::History, DirectoryIndex::History),
    ] {
        let remote = store();
        let db = Odb::new(remote.clone());
        let mut input = rows(65536);
        let base = db.write_directory(kind, &input, None).await.unwrap();
        let heap = db.page_cache(kind).peak_group_heap.load(Ordering::Relaxed);
        println!("{kind:?}: peak retained group heap {heap} bytes (caller rows excluded)");
        assert!(heap < 64 * 1024);
        let prefix = format!("content/{}", kind.name());
        let count = remote.list(&prefix).await.unwrap().len();
        assert!(count > 1024);
        let cold = Odb::new(remote.clone());
        let page = cold.directory_page(kind, &base).await.unwrap();
        let h = page.stats().1;
        assert!(h >= 2);
        let at = 32768;
        assert_eq!(
            cold.directory_rows(index, base, DirectoryQuery::Name(input[at].name.clone()))
                .await
                .unwrap(),
            input[at..at + 1]
        );
        assert_eq!(
            cold.page_cache(kind).reads.load(Ordering::Relaxed),
            usize::from(h) + 1
        );
        assert_eq!(
            cold.directory_rows(
                index,
                base,
                DirectoryQuery::Range {
                    start: at as u64 - 32,
                    limit: 90
                }
            )
            .await
            .unwrap(),
            input[at - 32..at + 58]
        );
        assert!(
            cold.directory_rows(index, base, DirectoryQuery::Name(b"zzz".to_vec()))
                .await
                .unwrap()
                .is_empty()
        );
        input[at].value[0] ^= 0xff;
        let writer = Odb::new(remote.clone());
        let next = writer
            .write_directory(kind, &input, Some(base))
            .await
            .unwrap();
        assert_eq!(
            remote.list(&prefix).await.unwrap().len() - count,
            h as usize + 1
        );
        let edit_reads = writer.page_cache(kind).reads.load(Ordering::Relaxed);
        // A one-pass writer walks the old routing pages to recognize reused
        // children as they are emitted. Only the modified leaf needs reading.
        assert!(edit_reads < count / 8);
        assert_eq!(
            writer.page_cache(kind).leaf_reads.load(Ordering::Relaxed),
            1
        );
        println!(
            "{kind:?}: {count} pages for 65536 entries; cold lookup {} page reads, one changed entry {edit_reads} page reads / {} new pages",
            h + 1,
            h + 1
        );
        let fresh = Odb::new(store());
        assert_eq!(
            fresh.write_directory(kind, &input, None).await.unwrap(),
            next
        );
        let reader = Odb::new(remote.clone());
        let leaf = reader
            .locate(kind, next, &input[at].name, 0)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            reader.directory_page(kind, &leaf).await.unwrap().stats().2,
            1
        );
        let mut listed = vec![];
        while listed.len() < input.len() {
            listed.extend(
                reader
                    .directory_rows(
                        index,
                        next,
                        DirectoryQuery::Range {
                            start: listed.len() as u64,
                            limit: 1003,
                        },
                    )
                    .await
                    .unwrap(),
            );
        }
        assert_eq!(listed, input);
        // Insertion before the first key resynchronizes at filename anchors.
        input.insert(
            0,
            Row {
                name: b"aaa".to_vec(),
                value: vec![0; 44],
            },
        );
        let added = reader
            .write_directory(kind, &input, Some(next))
            .await
            .unwrap();
        assert!(remote.list(&prefix).await.unwrap().len() - count < 50);
        assert_eq!(
            reader
                .directory_rows(index, added, DirectoryQuery::Name(b"aaa".to_vec()))
                .await
                .unwrap(),
            input[..1]
        );
    }
}

#[tokio::test]
async fn publishes_pages_before_end_of_unknown_length_stream() {
    for index in [DirectoryIndex::Content, DirectoryIndex::History] {
        let remote = store();
        let db = Odb::new(remote.clone());
        let data = rows(512);
        let prefix = match index {
            DirectoryIndex::Content => "content/tree",
            DirectoryIndex::History => "content/history",
        };
        let input = futures::stream::unfold(0usize, |i| {
            let remote = &remote;
            let data = &data;
            async move {
                if i == 256 {
                    assert!(!remote.list(prefix).await.unwrap().is_empty());
                }
                data.get(i).cloned().map(|row| (Ok(row), i + 1))
            }
        });
        let id = db.write_directory_stream(index, input, None).await.unwrap();
        assert_eq!(
            db.directory_rows(
                index,
                id,
                DirectoryQuery::Range {
                    start: 0,
                    limit: 512
                }
            )
            .await
            .unwrap(),
            data
        );
    }
}

#[tokio::test]
async fn literal_checkpoint_after_eight_directory_patches() {
    for (kind, index) in [
        (Kind::Tree, DirectoryIndex::Content),
        (Kind::History, DirectoryIndex::History),
    ] {
        let remote = store();
        let db = Odb::new(remote.clone());
        let mut data = rows(12);
        let mut base = db.write_directory(kind, &data, None).await.unwrap();
        for (i, depth) in (1..=8).chain([0, 1]).enumerate() {
            data[6].value.fill(100 + i as u8);
            let id = db.write_directory(kind, &data, Some(base)).await.unwrap();
            let cold = Odb::new(remote.clone());
            let p = cold.directory_page(kind, &id).await.unwrap();
            assert_eq!(p.stats(), (12, 0, depth));
            if depth == 0 {
                remote.delete(&kind.key(&base)).await.unwrap();
            }
            assert_eq!(
                cold.directory_rows(
                    index,
                    id,
                    DirectoryQuery::Range {
                        start: 0,
                        limit: 99
                    }
                )
                .await
                .unwrap(),
                data
            );
            base = id;
        }
    }
}
