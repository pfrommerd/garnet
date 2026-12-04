// Copy into crates/garnet-store/tests in the benchmark checkout.
use futures::TryStreamExt;
use garnet_store::{
    Remote,
    odb::{Kind, Odb},
};
use object_store::{ObjectStore, memory::InMemory};
use std::{process::Command, sync::Arc};

async fn size(store: &InMemory) -> u64 {
    store
        .list(None)
        .try_fold(0, |sum, m| async move { Ok(sum + m.size) })
        .await
        .unwrap()
}

async fn cost(data: &[u8], edit: &[u8], at: usize, remove: usize) -> u64 {
    let mem = Arc::new(InMemory::new());
    let db = Odb::new(Remote::with_store("memory://edits", mem.clone(), "repo"));
    let base = db.write_blob(data).await.unwrap();
    let before = size(&mem).await;
    let mut new = data.to_vec();
    new.splice(at..at + remove, edit.iter().copied());
    let (id, _) = db
        .write_blob_from_base(&mut new.as_slice(), Some(&base))
        .await
        .unwrap();
    assert_eq!(
        &db.read_kind(&id, Kind::Blob).await.unwrap().unwrap()[..],
        &new
    );
    size(&mem).await - before
}

#[tokio::test]
#[ignore = "requires BENCH_REPO pointing at a Git history"]
async fn isolated_edits() {
    let repo = std::env::var("BENCH_REPO").unwrap();
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success());
        out.stdout
    };
    let listing = String::from_utf8(git(&["ls-tree", "-rl", "HEAD"])).unwrap();
    let mut files = listing
        .lines()
        .filter_map(|s| {
            let mut f = s.split_once('\t')?.0.split_whitespace();
            let mode = f.next()?;
            let kind = f.next()?;
            let id = f.next()?;
            let len: usize = f.next()?.parse().ok()?;
            (mode.starts_with("100") && kind == "blob" && (500..65536).contains(&len))
                .then_some((len, id))
        })
        .collect::<Vec<_>>();
    files.sort_unstable();
    files.dedup();
    let edit: Vec<_> = (0..500)
        .scan(157u32, |s, _| {
            *s ^= *s << 13;
            *s ^= *s >> 17;
            *s ^= *s << 5;
            Some(*s as u8)
        })
        .collect();
    let mut costs = vec![];
    let mut scattered = vec![];
    for i in 0..32 {
        let (_, id) = files[i * (files.len() - 1) / 31];
        let data = git(&["cat-file", "blob", id]);
        // The same 500 replacement bytes, split over five sites in one save.
        let mut spaced = data.clone();
        for (j, replacement) in edit.chunks_exact(100).enumerate() {
            let start = 100 * j + (data.len() - 500) * (j + 1) / 6;
            spaced[start..start + 100].copy_from_slice(replacement);
        }
        scattered.push(cost(&data, &spaced, 0, data.len()).await);
        for remove in [0, 500] {
            for at in [0, (data.len() - remove) / 2, data.len() - remove] {
                costs.push(cost(&data, &edit, at, remove).await);
            }
        }
    }
    // Separate from the 192 natural-file trials: force a tier crossing using
    // deterministic incompressible bytes to expose the worst-case loss of reuse.
    for key in ["BENCH_RAW", "BENCH_TIER"] {
        let Ok(value) = std::env::var(key) else {
            continue;
        };
        let threshold: usize = value.parse().unwrap();
        let data: Vec<_> = (0..threshold)
            .scan(38071u32, |s, _| {
                *s ^= *s << 13;
                *s ^= *s >> 17;
                *s ^= *s << 5;
                Some(*s as u8)
            })
            .collect();
        println!(
            "crossing {key}={threshold}: {} bytes",
            cost(&data, &edit, threshold / 2, 0).await
        );
    }
    scattered.sort_unstable();
    println!(
        "scattered={} within_budget={} median={} p95={} max={}",
        scattered.len(),
        scattered.iter().filter(|&&n| n <= 1000).count(),
        scattered[15],
        scattered[30],
        scattered[31]
    );
    costs.sort_unstable();
    println!(
        "edits={} within_budget={} median={} p95={} max={}",
        costs.len(),
        costs.iter().filter(|&&n| n <= 1000).count(),
        costs[95],
        costs[182],
        costs.last().unwrap()
    );

    // Keep ten revisions of each sampled file to include chain-depth resets.
    let mut repeated = vec![];
    for i in 0..16 {
        let (_, id) = files[i * (files.len() - 1) / 15];
        let mut data = git(&["cat-file", "blob", id]);
        let at = (data.len() - 500) / 2;
        let mem = Arc::new(InMemory::new());
        let remote = Remote::with_store("memory://repeat", mem.clone(), "repo");
        let db = Odb::new(remote.clone());
        let mut base = db.write_blob(&data).await.unwrap();
        for revision in 0..10u8 {
            for (dst, &b) in data[at..at + 500].iter_mut().zip(&edit) {
                *dst = b.wrapping_add(revision);
            }
            let before = size(&mem).await;
            base = db
                .write_blob_from_base(&mut data.as_slice(), Some(&base))
                .await
                .unwrap()
                .0;
            repeated.push(size(&mem).await - before);
            assert_eq!(
                &Odb::new(remote.clone())
                    .read_kind(&base, Kind::Blob)
                    .await
                    .unwrap()
                    .unwrap()[..],
                data
            );
        }
    }
    repeated.sort_unstable();
    println!(
        "repeated={} within_budget={} median={} p95={} max={}",
        repeated.len(),
        repeated.iter().filter(|&&n| n <= 1000).count(),
        repeated[79],
        repeated[151],
        repeated[159]
    );
}
