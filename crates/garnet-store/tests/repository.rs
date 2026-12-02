mod common;
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt as _;
use garnet_repo::{HeadEvent, Repository as _, WorkspaceId};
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
    let info = repo.ensure_workspace(Some("demo")).await.unwrap();
    let id: WorkspaceId = info.id.to_string().parse().unwrap();
    assert_eq!(
        jj_lib::backend::ChangeId::from(id).reverse_hex(),
        id.to_string()
    );
    assert_eq!(
        WorkspaceId::try_from(jj_lib::backend::ChangeId::from(id)).unwrap(),
        id
    );
    let key = format!("workspaces/{id}/info").into();
    let bytes = objects.get(&key).await.unwrap().bytes().await.unwrap();
    assert_eq!(&bytes[..4], b"GNWI");
    let stored = StoredWorkspaceInfo::decode_record(bytes.clone()).unwrap();
    assert_eq!(stored.name, "demo");
    let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_millis();
    assert!((1..=now).contains(&(stored.created_at_millis as u128)));
    assert_eq!(repo.ensure_workspace(Some("demo")).await.unwrap(), info);
    assert_eq!(
        objects.get(&key).await.unwrap().bytes().await.unwrap(),
        bytes
    );
    assert_eq!(repo.list_workspaces().await.unwrap(), [info]);
    assert!(objects.get(&"workspaces/demo/info".into()).await.is_err());
}

#[tokio::test]
async fn named_head_logs_are_discovered_and_watches_are_scoped() {
    let tmp = tempfile::tempdir().unwrap();
    let repo =
        Arc::new(ObjectStoreRepository::from_url("memory://head-test/repo", tmp.path()).unwrap());
    let live = repo.ensure_workspace(Some("live")).await.unwrap();
    let fork = repo.ensure_workspace(Some("fork")).await.unwrap();
    assert_eq!(
        repo.list_workspaces().await.unwrap(),
        [fork.clone(), live.clone()]
    );
    assert!(repo.clone().open_workspace(&[0; 16].into()).await.is_err());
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
async fn fork_only_blobs_are_visible_through_the_original_repository_handle() {
    use garnet_repo::{RawBackend, RepositoryHandle};
    use jj_lib::repo_path::RepoPath;

    let tmp = tempfile::tempdir().unwrap();
    let url = common::memory_url();
    let live = Arc::new(ObjectStoreRepository::from_url(&url, tmp.path()).unwrap());
    let info = live.ensure_workspace(Some("live")).await.unwrap();
    let active = common::attach(
        &url,
        garnet_store::local::WorkspaceChoice::Existing(info.id.to_string()),
    )
    .await;
    let repository: RepositoryHandle = live;
    let raw: Arc<dyn RawBackend> = repository.clone();
    let fork = garnet_store::offline::prepare_local_fork(
        &common::settings(),
        &url,
        info.id,
        active.repo.op_id(),
        &tmp.path().join("offline"),
        "local",
    )
    .await
    .unwrap();
    let workspace = repository.open_workspace(&fork.id).await.unwrap();
    let id = workspace
        .local_stores()
        .unwrap()
        .backend
        .write_file(RepoPath::root(), &mut &b"only local"[..])
        .await
        .unwrap();
    let (blob_id, _) = garnet_repo::blob_reference(&id).unwrap();
    let blob = raw.open_blob(&blob_id).await.unwrap();
    assert_eq!(blob.map_range(5..10).await.unwrap().concat(), b"local");
}
