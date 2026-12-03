mod common;
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt as _;
use garnet_repo::{CreateMode, HeadEvent, WorkspaceId, WorkspaceProvider as _, WorkspaceRouter};
use garnet_store::S3OpStore;
use garnet_store::mmap_store::MmapStore;
use garnet_store::repository::ObjectStoreRepository;
use garnet_store::workspace_archive::StoredWorkspaceInfo;
use jj_lib::op_store::OperationId;
use object_store::ObjectStoreExt as _;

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
    assert_eq!(
        jj_lib::backend::ChangeId::from(id).reverse_hex(),
        id.to_string()
    );
    assert_eq!(
        WorkspaceId::try_from(jj_lib::backend::ChangeId::from(id)).unwrap(),
        id
    );
    let index = "workspaces/by-name/demo".into();
    let old_index = "workspace_names/demo".into();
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
    assert!(objects.get(&old_index).await.is_err());
    // Simulate a store from before the name-index layout change.
    objects.rename(&index, &old_index).await.unwrap();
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
        repo.list_workspaces().await.unwrap(),
        [garnet_repo::WorkspaceInfo::trunk(), info]
    );
    assert!(objects.get(&"workspaces/demo/info".into()).await.is_err());
    repo.abandon_workspace(id).await.unwrap();
    assert!(objects.get(&old_index).await.is_err());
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
        repo.list_workspaces().await.unwrap(),
        [
            garnet_repo::WorkspaceInfo::trunk(),
            fork.clone(),
            live.clone()
        ]
    );
    let trunk = garnet_repo::WorkspaceId::TRUNK;
    assert_eq!(repo.open_workspace(&trunk).await.unwrap().id(), &trunk);
    assert_eq!(
        repo.workspace_info(trunk).await.unwrap(),
        Some(garnet_repo::WorkspaceInfo::trunk())
    );
    assert!(repo.abandon_workspace(trunk).await.is_err());
    let live = repo.clone().open_workspace(&live.id).await.unwrap();
    let fork = repo.clone().open_workspace(&fork.id).await.unwrap();
    let mut watch_a = live.subscribe().await.unwrap().unwrap();
    let mut watch_b = repo
        .clone()
        .open_workspace(live.id())
        .await
        .unwrap()
        .subscribe()
        .await
        .unwrap()
        .unwrap();
    let root = S3OpStore::root_operation_id_value();
    let new_head = OperationId::new(vec![0x11; 64]);
    fork.update_op_heads(std::slice::from_ref(&root), &new_head)
        .await
        .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(30), watch_a.next())
            .await
            .is_err()
    );
    live.update_op_heads(&[root], &new_head).await.unwrap();
    for watcher in [&mut watch_a, &mut watch_b] {
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), watcher.next())
                .await
                .unwrap(),
            Some(HeadEvent::Changed)
        );
    }
    assert_eq!(
        repo.open_workspace(live.id())
            .await
            .unwrap()
            .get_op_heads()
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
        WorkspaceRouter::new(
            repo.clone(),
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
        repo.list_workspaces().await.unwrap(),
        [garnet_repo::WorkspaceInfo::trunk(), shared.clone()]
    );
    drop(first);
    let reopened = router();
    assert_eq!(reopened.require_workspace(local.id).await.unwrap(), local);
    let heads = reopened.open_workspace(&local.id).await.unwrap();
    assert_eq!(heads.get_op_heads().await.unwrap(), [base]);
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
        reopened.list_workspaces().await.unwrap(),
        [shared, garnet_repo::WorkspaceInfo::trunk()]
    );
}
