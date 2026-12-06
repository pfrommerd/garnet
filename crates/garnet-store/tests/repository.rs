mod common;
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt as _;
use garnet_core::{
    CreateMode, HeadEvent, HeadLog as _, RoutedWorkspaces, WorkspaceCreator as _, WorkspaceFilter,
    WorkspaceId, WorkspaceManager as _, WorkspaceManagerExt as _,
};
use garnet_store::S3OpStore;
use garnet_store::mmap_store::MmapStore;
use garnet_store::repository::ObjectStoreRepository;
use garnet_store::workspace_archive::StoredWorkspaceInfo;
use jj_lib::op_store::OperationId;
use object_store::ObjectStoreExt as _;

#[test]
fn store_format_is_required_before_reading_existing_objects() {
    let dir = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let url = url::Url::from_directory_path(dir.path()).unwrap();
    let open = || ObjectStoreRepository::from_url(url.as_str(), state.path());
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
    let repo = Arc::new(ObjectStoreRepository::new(objects.clone(), tmp.path()).unwrap());
    let info = repo
        .create_workspace(
            "demo",
            &[S3OpStore::root_operation_id_value()],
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
        repo.create_workspace(
            "demo",
            &[S3OpStore::root_operation_id_value()],
            CreateMode::New
        )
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
            &[S3OpStore::root_operation_id_value()],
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
    assert_eq!(
        repo.repo.workspaces(WorkspaceFilter::All).await.unwrap(),
        [info]
    );
    assert!(objects.get(&"workspaces/demo/info".into()).await.is_err());
    repo.repo.abandon_workspace(id).await.unwrap();
    assert!(objects.get(&index).await.is_err());
    let recreated = repo
        .create_workspace(
            "demo",
            &[S3OpStore::root_operation_id_value()],
            CreateMode::New,
        )
        .await
        .unwrap();
    assert_ne!(recreated.id, id);
    assert!(objects.get(&index).await.is_ok());
}

#[tokio::test]
async fn named_head_logs_are_discovered_and_watches_are_scoped() {
    let tmp = tempfile::tempdir().unwrap();
    let repo =
        Arc::new(ObjectStoreRepository::from_url("memory://head-test/repo", tmp.path()).unwrap());
    let live = repo
        .create_workspace(
            "live",
            &[S3OpStore::root_operation_id_value()],
            CreateMode::OpenOrCreate,
        )
        .await
        .unwrap();
    let fork = repo
        .create_workspace(
            "fork",
            &[S3OpStore::root_operation_id_value()],
            CreateMode::OpenOrCreate,
        )
        .await
        .unwrap();
    assert_eq!(
        repo.repo.workspaces(WorkspaceFilter::All).await.unwrap(),
        [fork.clone(), live.clone()]
    );
    let unknown = [0; 16].into();
    assert!(repo.repo.open_workspace(unknown).await.is_err());
    assert!(repo.repo.workspace_info(unknown).await.unwrap().is_none());
    let live_id = live.id;
    let live = repo.repo.open_workspace(live.id).await.unwrap();
    let fork = repo.repo.open_workspace(fork.id).await.unwrap();
    let mut watch_a = live.subscribe().await.unwrap().unwrap();
    let mut watch_b = repo
        .repo
        .open_workspace(live_id)
        .await
        .unwrap()
        .subscribe()
        .await
        .unwrap()
        .unwrap();
    let root = S3OpStore::root_operation_id_value();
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
        repo.repo
            .open_workspace(live_id)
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
    let repo = Arc::new(ObjectStoreRepository::from_url(&url, tmp.path()).unwrap());
    let secondary = tempfile::tempdir().unwrap();
    let backing = url::Url::from_directory_path(secondary.path()).unwrap();
    let router = || {
        let stores = SecondaryWorkspaceStores::new(Some(backing.as_str())).unwrap();
        RoutedWorkspaces::new(
            repo.repo.workspaces.clone(),
            stores.for_repository(&url, tmp.path()).unwrap(),
        )
    };
    let first = router();
    let base = S3OpStore::root_operation_id_value();
    let local = first
        .create_workspace("local/demo", std::slice::from_ref(&base), CreateMode::New)
        .await
        .unwrap();
    let shared = first
        .create_workspace("demo", std::slice::from_ref(&base), CreateMode::New)
        .await
        .unwrap();
    assert_ne!(local.id, shared.id);
    assert_eq!(
        repo.repo.workspaces(WorkspaceFilter::All).await.unwrap(),
        [shared.clone()]
    );
    drop(first);
    let reopened = router();
    assert_eq!(reopened.require_workspace(local.id).await.unwrap(), local);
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
    assert_eq!(
        reopened.workspaces(WorkspaceFilter::All).await.unwrap(),
        [shared]
    );
}
