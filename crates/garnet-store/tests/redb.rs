use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use bytes::Bytes;
use futures::{StreamExt as _, TryStreamExt as _};
use garnet_core::{CreateMode, HeadEvent, HeadLog as _, Id as _, WorkspaceManager as _};
use garnet_store::Remote;
use garnet_store::ids::OperationId as StoreOperationId;
use jj_lib::op_store::OperationId;
use object_store::{Attribute, Error, ObjectStore as _, ObjectStoreExt as _, PutMode, PutOptions};

fn store_url(root: &Path) -> url::Url {
    url::Url::from_file_path(root.join("test store.gndb")).unwrap()
}

#[tokio::test]
async fn object_store_operations() {
    let root = tempfile::tempdir().unwrap();
    let url = store_url(root.path());
    let store = garnet_store::remote::open_object_store(url.as_str()).unwrap();
    assert!(url.to_file_path().unwrap().is_file());
    let path = "a/item".into();
    let other = "b/item".into();
    let attrs = [(Attribute::ContentType, "text/plain")]
        .into_iter()
        .collect();
    let put = store
        .put_opts(
            &path,
            "abcdef".into(),
            PutOptions {
                mode: PutMode::Create,
                attributes: attrs,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        store
            .put_opts(&path, "x".into(), PutMode::Create.into())
            .await,
        Err(Error::AlreadyExists { .. })
    ));
    assert_eq!(store.head(&path).await.unwrap().size, 6);
    assert_eq!(store.get_range(&path, 2..5).await.unwrap(), "cde");
    assert_eq!(
        store.get_ranges(&path, &[0..2, 4..9]).await.unwrap(),
        [Bytes::from_static(b"ab"), Bytes::from_static(b"ef")]
    );
    assert!(store.get_range(&path, 8..9).await.is_err());
    let get = store.get(&path).await.unwrap();
    assert_eq!(
        get.attributes
            .get(&Attribute::ContentType)
            .unwrap()
            .as_ref(),
        "text/plain"
    );
    assert_eq!(get.meta.e_tag, put.e_tag);
    store.copy_if_not_exists(&path, &other).await.unwrap();
    assert!(matches!(
        store.copy_if_not_exists(&path, &other).await,
        Err(Error::AlreadyExists { .. })
    ));
    let mode = PutMode::Update(object_store::UpdateVersion {
        e_tag: put.e_tag,
        version: None,
    });
    store
        .put_opts(&path, "updated".into(), mode.clone().into())
        .await
        .unwrap();
    assert!(matches!(
        store.put_opts(&path, "stale".into(), mode.into()).await,
        Err(Error::Precondition { .. })
    ));
    let nested = "a/nested/item".into();
    store.rename(&other, &nested).await.unwrap();
    assert!(matches!(
        store.head(&other).await,
        Err(Error::NotFound { .. })
    ));
    assert_eq!(
        store.get(&nested).await.unwrap().bytes().await.unwrap(),
        "abcdef"
    );
    store
        .put(&"ab/item".into(), "outside prefix".into())
        .await
        .unwrap();
    let listing = store.list_with_delimiter(Some(&"a".into())).await.unwrap();
    assert_eq!(
        listing.common_prefixes,
        [object_store::path::Path::from("a/nested")]
    );
    assert_eq!(listing.objects[0].location, path);
    let mut upload = store.put_multipart(&other).await.unwrap();
    upload.put_part("one".into()).await.unwrap();
    upload.put_part("two".into()).await.unwrap();
    upload.complete().await.unwrap();
    assert_eq!(
        store.get(&other).await.unwrap().bytes().await.unwrap(),
        "onetwo"
    );
    store.delete(&other).await.unwrap();
    store.delete(&other).await.unwrap();
    drop(upload);
    drop(store);

    let reopened = garnet_store::remote::open_object_store(url.as_str()).unwrap();
    assert_eq!(
        reopened.get(&path).await.unwrap().bytes().await.unwrap(),
        "updated"
    );
    let keys: Vec<_> = reopened
        .list_with_offset(Some(&"a".into()), &path)
        .map_ok(|meta| meta.location)
        .try_collect()
        .await
        .unwrap();
    assert_eq!(keys, [nested]);
}

#[test]
fn gndb_directory_is_not_opened_as_a_store() {
    let root = tempfile::tempdir().unwrap();
    let url = store_url(root.path());
    let path = url.to_file_path().unwrap();
    std::fs::create_dir(&path).unwrap();
    assert!(Remote::open(url.as_str()).is_err());
    assert!(path.is_dir());
}

#[tokio::test]
async fn multiprocess_writes_and_head_notifications() {
    let root = tempfile::tempdir().unwrap();
    let url = store_url(root.path());
    let repo = garnet_store::open(url.as_str(), &root.path().join("state")).unwrap();
    let base = StoreOperationId::root();
    let info = repo
        .create_workspace("shared", &[base], CreateMode::New)
        .await
        .unwrap();
    let heads = repo.open_workspace(info.id).await.unwrap();
    let mut changes = heads.subscribe().await.unwrap().unwrap();

    let mut workers: Vec<_> = (0..2)
        .map(|i| {
            Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "redb_worker"])
                .env("GARNET_REDB_TEST_ROOT", root.path())
                .env("GARNET_REDB_TEST_WORKER", i.to_string())
                .env("GARNET_REDB_TEST_WORKSPACE", info.id.to_string())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    let ready = tokio::time::timeout(Duration::from_secs(10), async {
        while !(0..2).all(|i| root.path().join(format!("ready-{i}")).exists()) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    if ready.is_err() {
        for worker in &mut workers {
            let _ = worker.kill();
        }
    }
    std::fs::write(root.path().join("go"), []).unwrap();
    for worker in workers {
        let result = worker.wait_with_output().unwrap();
        assert!(
            result.status.success(),
            "worker failed:\n{}\n{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
    }
    ready.unwrap();
    assert_eq!(
        (0..2)
            .filter(|i| root.path().join(format!("won-{i}")).exists())
            .count(),
        1
    );
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), changes.next())
            .await
            .unwrap(),
        Some(HeadEvent::Changed)
    );
    assert_eq!(heads.heads().await.unwrap(), [next_head()]);
    assert_eq!(listed(&repo).await, [info]);
    let remote = Remote::open(url.as_str()).unwrap();
    assert!(remote.get("workers/0").await.unwrap().is_some());
    assert!(remote.get("workers/1").await.unwrap().is_some());
}

fn next_head() -> OperationId {
    OperationId::new(vec![0x23; 64])
}

#[tokio::test]
async fn redb_worker() {
    let Some(root) = std::env::var_os("GARNET_REDB_TEST_ROOT") else {
        return;
    };
    let root = std::path::PathBuf::from(root);
    let i = std::env::var("GARNET_REDB_TEST_WORKER").unwrap();
    let url = store_url(&root);
    let remote = Remote::open(url.as_str()).unwrap();
    let repo = garnet_store::open(url.as_str(), &root.join(format!("state-{i}"))).unwrap();
    let workspace = std::env::var("GARNET_REDB_TEST_WORKSPACE")
        .unwrap()
        .parse()
        .unwrap();
    let heads = repo.open_workspace(workspace).await.unwrap();
    std::fs::write(root.join(format!("ready-{i}")), []).unwrap();
    tokio::time::timeout(Duration::from_secs(15), async {
        while !root.join("go").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let data = Bytes::copy_from_slice(i.as_bytes());
    if remote.put_if_absent("race", data.clone()).await.unwrap() {
        std::fs::write(root.join(format!("won-{i}")), []).unwrap();
    }
    remote.put(&format!("workers/{i}"), data).await.unwrap();
    if i == "0" {
        heads
            .update_heads(&[StoreOperationId::root()], &next_head().into())
            .await
            .unwrap();
    }
}

/// The whole catalog in presentation order.
async fn listed<M: garnet_core::WorkspaceManager>(
    catalog: &M,
) -> Vec<garnet_core::WorkspaceInfo<M::WorkspaceId>> {
    use futures::TryStreamExt as _;
    let all = garnet_core::WorkspaceFilter::All;
    all.apply(
        catalog
            .list_workspaces(all.clone())
            .try_collect()
            .await
            .unwrap(),
    )
}
