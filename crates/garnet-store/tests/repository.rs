mod common;
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt as _;
use garnet_core::{
    CreateMode, HeadEvent, HeadLog as _, Id as _, OperationStore as _, RoutedWorkspaces, ViewDelta,
    ViewDeltas, WorkspaceManager as _,
};
use garnet_store::WorkspaceId;
use garnet_store::ids::{CommitId, OperationId as StoreOperationId, ViewId};
use garnet_store::mmap_store::MmapStore;
use garnet_store::workspace_archive::StoredWorkspaceInfo;
use jj_lib::op_store::{OperationId, RefTarget};
use object_store::ObjectStoreExt as _;

#[tokio::test]
async fn view_deltas_apply_in_order_to_an_immutable_base() {
    let tmp = tempfile::tempdir().unwrap();
    let objects = Arc::new(MmapStore::new(
        Arc::new(object_store::memory::InMemory::new()),
        None,
    ));
    let repo = garnet_store::repository::over(objects, tmp.path(), "").unwrap();
    let root_id = ViewId::root();
    let root = repo.read_view(&root_id).await.unwrap();
    assert_eq!(
        root.head_ids,
        std::collections::HashSet::from([CommitId::root().0])
    );
    let root_operation = repo
        .read_operation(StoreOperationId::root_ref())
        .await
        .unwrap();
    assert_eq!(root_operation.view_id, root_id);
    let target = RefTarget::normal(CommitId::root().0);

    let base = repo
        .write_view_delta(
            root_id.clone(),
            [
                ViewDelta::Bookmark("keep".into(), Some(target.clone())),
                ViewDelta::Bookmark("edit".into(), Some(target.clone())),
            ]
            .into_iter()
            .collect(),
        )
        .await
        .unwrap();
    let mut deltas = ViewDeltas::default();
    deltas.push(ViewDelta::Bookmark("edit".into(), None));
    deltas.push(ViewDelta::Bookmark("edit".into(), Some(target.clone())));
    deltas.push(ViewDelta::Bookmark("edit".into(), None));
    let edited = repo.write_view_delta(base.clone(), deltas).await.unwrap();

    let mut expected = root.clone();
    expected.local_bookmarks.insert("keep".into(), target);
    assert_eq!(repo.read_view(&edited).await.unwrap(), expected);
    assert_eq!(repo.write_view(&expected).await.unwrap(), edited);
    assert_eq!(
        repo.read_view(&base).await.unwrap().local_bookmarks.len(),
        2
    );
    assert_eq!(repo.read_view(&root_id).await.unwrap(), root);
    assert_eq!(
        repo.write_view_delta(root_id.clone(), ViewDeltas::default())
            .await
            .unwrap(),
        root_id,
    );
}

#[test]
fn store_format_is_required_before_reading_existing_objects() {
    let dir = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let url = url::Url::from_directory_path(dir.path()).unwrap();
    let open = || garnet_store::open(url.as_str(), state.path());
    let marker = dir.path().join("schema-version");
    let legacy = dir.path().join("content/blob/00/old");
    std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();
    std::fs::write(&legacy, b"legacy record").unwrap();
    assert!(
        open()
            .unwrap_err()
            .to_string()
            .contains("Unsupported Garnet store format")
    );
    assert!(!marker.exists());
    std::fs::remove_file(legacy).unwrap();
    open().unwrap();
    open().unwrap();
    std::fs::write(marker, b"unknown").unwrap();
    assert!(
        open()
            .unwrap_err()
            .to_string()
            .contains("Unsupported Garnet store format")
    );
}

#[tokio::test]
async fn workspace_ids_are_storage_keys_on_an_injected_store() {
    let tmp = tempfile::tempdir().unwrap();
    let objects = Arc::new(MmapStore::new(
        Arc::new(object_store::memory::InMemory::new()),
        None,
    ));
    let repo = Arc::new(garnet_store::repository::over(objects.clone(), tmp.path(), "").unwrap());
    let info = repo
        .create_workspace(
            "demo",
            &[StoreOperationId::root()],
            CreateMode::OpenOrCreate,
        )
        .await
        .unwrap();
    let id: WorkspaceId = info.id.to_string().parse().unwrap();
    let change = jj_lib::backend::ChangeId::from(id).reverse_hex();
    assert_eq!(id.to_string(), change.to_ascii_uppercase());
    assert!(change.parse::<WorkspaceId>().is_err());
    assert_eq!(
        WorkspaceId::try_from(jj_lib::backend::ChangeId::from(id)).unwrap(),
        id
    );
    let index = "workspaces/by-name/demo".into();
    assert_eq!(
        objects
            .get(&index)
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap()
            .as_ref(),
        id.to_string().as_bytes()
    );
    assert!(
        repo.create_workspace("demo", &[StoreOperationId::root()], CreateMode::New)
            .await
            .is_err()
    );
    let key = format!("workspaces/{id}/info").into();
    let bytes = objects.get(&key).await.unwrap().bytes().await.unwrap();
    assert_eq!(&bytes[..4], b"GNWI");
    let stored = StoredWorkspaceInfo::decode_record(bytes.clone()).unwrap();
    assert_eq!(stored.name, "demo");
    let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_millis();
    assert!((1..=now).contains(&(stored.created_at_millis as u128)));
    assert_eq!(
        repo.create_workspace(
            "demo",
            &[StoreOperationId::root()],
            CreateMode::OpenOrCreate
        )
        .await
        .unwrap(),
        info
    );
    assert_eq!(
        objects.get(&key).await.unwrap().bytes().await.unwrap(),
        bytes
    );
    assert_eq!(listed(&repo).await, [info]);
    assert!(objects.get(&"workspaces/demo/info".into()).await.is_err());
    repo.abandon_workspace(id).await.unwrap();
    assert!(objects.get(&index).await.is_err());
    let recreated = repo
        .create_workspace("demo", &[StoreOperationId::root()], CreateMode::New)
        .await
        .unwrap();
    assert_ne!(recreated.id, id);
    assert!(objects.get(&index).await.is_ok());
}

#[tokio::test]
async fn named_head_logs_are_discovered_and_watches_are_scoped() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = Arc::new(garnet_store::open("memory://head-test/repo", tmp.path()).unwrap());
    let live = repo
        .create_workspace(
            "live",
            &[StoreOperationId::root()],
            CreateMode::OpenOrCreate,
        )
        .await
        .unwrap();
    let fork = repo
        .create_workspace(
            "fork",
            &[StoreOperationId::root()],
            CreateMode::OpenOrCreate,
        )
        .await
        .unwrap();
    assert_eq!(listed(&repo).await, [fork.clone(), live.clone()]);
    let unknown = [0; 16].into();
    assert!(repo.open_workspace(unknown).await.is_err());
    assert!(repo.workspace(unknown).await.unwrap().is_none());
    let live_id = live.id;
    let live = repo.open_workspace(live.id).await.unwrap();
    let fork = repo.open_workspace(fork.id).await.unwrap();
    let mut watch_a = live.subscribe().await.unwrap().unwrap();
    let mut watch_b = repo
        .open_workspace(live_id)
        .await
        .unwrap()
        .subscribe()
        .await
        .unwrap()
        .unwrap();
    let root = StoreOperationId::root();
    let new_head = garnet_store::ids::OperationId(OperationId::new(vec![0x11; 64]));
    fork.update_heads(std::slice::from_ref(&root), &new_head)
        .await
        .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(30), watch_a.next())
            .await
            .is_err()
    );
    live.update_heads(&[root], &new_head).await.unwrap();
    for watcher in [&mut watch_a, &mut watch_b] {
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), watcher.next())
                .await
                .unwrap(),
            Some(HeadEvent::Changed)
        );
    }
    assert_eq!(
        repo.open_workspace(live_id)
            .await
            .unwrap()
            .heads()
            .await
            .unwrap(),
        [new_head]
    );
}

#[tokio::test]
async fn persistent_secondary_contains_only_heads_and_catalog() {
    use garnet_store::workspaces::SecondaryWorkspaceStores;
    let tmp = tempfile::tempdir().unwrap();
    let url = common::memory_url();
    let repo = Arc::new(garnet_store::open(&url, tmp.path()).unwrap());
    let secondary = tempfile::tempdir().unwrap();
    let backing = url::Url::from_directory_path(secondary.path()).unwrap();
    let router = || {
        let stores = SecondaryWorkspaceStores::new(Some(backing.as_str())).unwrap();
        RoutedWorkspaces::new(
            repo.workspaces.clone(),
            stores.for_repository(&url, tmp.path()).unwrap(),
        )
    };
    let first = router();
    let base = StoreOperationId::root();
    let local = first
        .create_workspace("local/demo", std::slice::from_ref(&base), CreateMode::New)
        .await
        .unwrap();
    let shared = first
        .create_workspace("demo", std::slice::from_ref(&base), CreateMode::New)
        .await
        .unwrap();
    assert_ne!(local.id, shared.id);
    assert_eq!(listed(&repo).await, [shared.clone()]);
    drop(first);
    let reopened = router();
    assert_eq!(
        reopened.workspace(local.id).await.unwrap(),
        Some(local.clone())
    );
    let heads = reopened.open_workspace(local.id).await.unwrap();
    assert_eq!(heads.heads().await.unwrap(), [base]);
    let scope = std::fs::read_dir(secondary.path().join("repositories"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    assert!(scope.join("workspaces/by-name/demo").is_file());
    let mut dirs: Vec<_> = std::fs::read_dir(scope)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    dirs.sort();
    assert_eq!(dirs, ["workspaces"]);
    reopened.abandon_workspace(local.id).await.unwrap();
    assert_eq!(listed(&reopened).await, [shared]);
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
