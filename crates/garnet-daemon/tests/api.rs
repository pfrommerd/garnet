//! A daemon served in-process, driven through the `garnet-api` client the
//! way the command line drives it.

use std::sync::Arc;
use std::time::Duration;

use garnet_api::ApiError;
use garnet_api::client::Connection;
use garnet_api::wire::Id;
use garnet_api::wire::WireCommit;
use garnet_daemon::DaemonConfig;
use garnet_daemon::RunningDaemon;
use jj_lib::backend::CopyId;
use jj_lib::backend::TreeValue;
use jj_lib::config::ConfigLayer;
use jj_lib::config::ConfigSource;
use jj_lib::config::StackedConfig;
use jj_lib::merged_tree_builder::MergedTreeBuilder;
use jj_lib::ref_name::WorkspaceName;
use jj_lib::repo::ReadonlyRepo;
use jj_lib::repo::Repo as _;
use jj_lib::repo::StoreFactories;
use jj_lib::repo_path::RepoPath;
use jj_lib::settings::UserSettings;
use jj_lib::workspace::WorkingCopyFactories;
use jj_lib::workspace::Workspace;
use pollster::FutureExt as _;
use serde_bytes::ByteBuf;

fn settings() -> UserSettings {
    let mut config = StackedConfig::with_defaults();
    let layer = ConfigLayer::parse(
        ConfigSource::User,
        r#"
        user.name = "Test User"
        user.email = "test@example.com"
        operation.hostname = "host"
        operation.username = "user"
        "#,
    )
    .unwrap();
    config.add_layer(layer);
    UserSettings::from_config_and_home_dir(config, None).unwrap()
}

/// A daemon serving a fresh store from a temporary directory.
struct TestDaemon {
    root: tempfile::TempDir,
    runtime: tokio::runtime::Runtime,
    daemon: Option<RunningDaemon>,
}

impl TestDaemon {
    fn start() -> Self {
        Self::start_with_mount(false)
    }

    fn start_with_mount(mount: bool) -> Self {
        let root = tempfile::tempdir().unwrap();
        for dir in ["store", "mount"] {
            std::fs::create_dir(root.path().join(dir)).unwrap();
        }
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let config = DaemonConfig {
            store_url: format!("file://{}", root.path().join("store").display()),
            workspace_id: Some("demo".to_owned()),
            mount_point: root.path().join("mount"),
            state_dir: Some(root.path().join("state")),
        };
        let daemon = runtime
            .block_on(async {
                if mount {
                    RunningDaemon::start(config, &settings()).await
                } else {
                    RunningDaemon::start_headless(config, &settings()).await
                }
            })
            .unwrap();
        Self {
            root,
            runtime,
            daemon: Some(daemon),
        }
    }

    fn mount(&self) -> std::path::PathBuf {
        self.root.path().join("mount")
    }

    fn connect(&self) -> Arc<Connection> {
        Connection::connect(&garnet_api::socket_path(&self.mount())).unwrap()
    }

    /// Loads the mounted workspace the way the command line does.
    fn workspace(&self) -> Workspace {
        garnet_api::client::workspace_loader_factory()
            .create(&self.mount())
            .unwrap()
            .load(
                &settings(),
                &StoreFactories::empty(),
                &WorkingCopyFactories::new(),
            )
            .unwrap()
    }
}

impl Drop for TestDaemon {
    fn drop(&mut self) {
        if let Some(daemon) = self.daemon.take() {
            daemon.shutdown();
            assert!(self.runtime.block_on(daemon.wait()).is_ok());
        }
    }
}

/// Amends the working-copy commit so that it contains `path`, and checks
/// the result out. Returns the repo after the operation.
async fn write_file_in_wc(
    workspace: &mut Workspace,
    path: &str,
    content: &str,
) -> Arc<ReadonlyRepo> {
    let repo = workspace.load_at_head().await.unwrap();
    let name = WorkspaceName::DEFAULT;
    let wc_id = repo.view().get_wc_commit_id(name).unwrap().clone();
    let wc_commit = repo.store().get_commit_async(&wc_id).await.unwrap();

    let repo_path = RepoPath::from_internal_string(path).unwrap();
    let file_id = repo
        .store()
        .write_file(repo_path, &mut content.as_bytes())
        .await
        .unwrap();
    let mut builder = MergedTreeBuilder::new(wc_commit.tree());
    builder.set_or_remove(
        repo_path.to_owned(),
        Some(TreeValue::File {
            id: file_id,
            executable: false,
            copy_id: CopyId::placeholder(),
        }),
    );
    let tree = builder.write_tree().await.unwrap();

    let mut tx = repo.start_transaction();
    let new_commit = tx
        .repo_mut()
        .rewrite_commit(&wc_commit)
        .set_tree(tree)
        .write()
        .await
        .unwrap();
    tx.repo_mut().rebase_descendants().await.unwrap();
    let repo = tx.commit("write a file").await.unwrap();

    let stats = workspace
        .check_out(repo.op_id().clone(), Some(&wc_commit.tree()), &new_commit)
        .await
        .unwrap();
    assert_eq!(stats.added_files + stats.updated_files, 1);
    repo
}

#[test]
fn workspace_loads_and_commits_through_the_daemon() {
    let daemon = TestDaemon::start();
    let mut workspace = daemon.workspace();
    assert_eq!(workspace.working_copy().name(), garnet_api::STORE_NAME);
    let repo = write_file_in_wc(&mut workspace, "dir/file.txt", "hello\n").block_on();
    assert_eq!(workspace.working_copy().operation_id(), repo.op_id());

    // A second client sees the commit, the operation and the mount's state.
    let other = daemon.workspace();
    let other_repo = other.load_at_head().block_on().unwrap();
    assert_eq!(other_repo.op_id(), repo.op_id());
    assert_eq!(other.working_copy().operation_id(), repo.op_id());
    let wc_id = other_repo
        .view()
        .get_wc_commit_id(WorkspaceName::DEFAULT)
        .unwrap()
        .clone();
    let wc_commit = other_repo.store().get_commit(&wc_id).unwrap();
    assert_eq!(
        other.working_copy().tree().unwrap().tree_ids(),
        wc_commit.tree().tree_ids()
    );
    let path = RepoPath::from_internal_string("dir/file.txt").unwrap();
    let value = wc_commit.tree().path_value(path).block_on().unwrap();
    let Some(Some(TreeValue::File { id, .. })) = value.into_resolved().ok() else {
        panic!("dir/file.txt is not a file");
    };
    let mut content = String::new();
    use futures::AsyncReadExt as _;
    other_repo
        .store()
        .read_file(path, &id)
        .block_on()
        .unwrap()
        .read_to_string(&mut content)
        .block_on()
        .unwrap();
    assert_eq!(content, "hello\n");
}

#[test]
#[ignore = "requires /dev/fuse, fusermount3, and kernel FUSE-over-io_uring support"]
fn kernel_mount_shows_checkout_and_serves_the_socket() {
    use std::io::{Read as _, Seek as _, SeekFrom};
    use std::os::unix::fs::{FileTypeExt as _, PermissionsExt as _};

    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_test_writer()
        .try_init();
    let daemon = TestDaemon::start_with_mount(true);
    let mount = daemon.mount();
    let socket = std::fs::symlink_metadata(garnet_api::socket_path(&mount)).unwrap();
    assert!(socket.file_type().is_socket());
    assert_eq!(socket.permissions().mode() & 0o777, 0o600);
    assert_eq!(std::fs::read_dir(&mount).unwrap().count(), 1);

    let mut workspace = daemon.workspace();
    let path = mount.join("dir/file.txt");
    assert!(!path.exists());
    write_file_in_wc(&mut workspace, "dir/file.txt", "hello from FUSE\n").block_on();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "hello from FUSE\n");
    assert_eq!(std::fs::metadata(&path).unwrap().len(), 16);
    assert!(std::fs::write(&path, "no").is_err());
    assert_eq!(
        std::fs::read_dir(mount.join("dir"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .file_name(),
        "file.txt",
    );
    assert_eq!(daemon.connect().info().workspace_id, "demo");

    let mut old_file = std::fs::File::open(&path).unwrap();
    write_file_in_wc(&mut workspace, "dir/file.txt", "new checkout\n").block_on();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "new checkout\n");
    let mut old_content = String::new();
    old_file.read_to_string(&mut old_content).unwrap();
    assert_eq!(old_content, "hello from FUSE\n");

    let content = "abcdefgh".repeat(40_000);
    write_file_in_wc(&mut workspace, "large.txt", &content).block_on();
    let mut held_open = std::fs::File::open(mount.join("large.txt")).unwrap();
    held_open.seek(SeekFrom::Start(256 * 1024 + 3)).unwrap();
    let mut buf = [0; 8];
    held_open.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"defghabc");

    let conn = daemon.connect();
    let checked_out = conn
        .call_blocking(|client, ctx| async move { client.wc_lock(ctx).await })
        .unwrap();
    let root = conn.info().root_commit_id.clone();
    conn.call_blocking(|client, ctx| async move { client.wc_reset(ctx, root).await })
        .unwrap();
    let base = conn
        .call_blocking(|client, ctx| async move { client.wc_state(ctx).await })
        .unwrap();
    assert_ne!(base.tree, checked_out.tree);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "new checkout\n");
    let snapshot = conn
        .call_blocking(|client, ctx| async move { client.wc_snapshot(ctx).await })
        .unwrap();
    assert_eq!(snapshot, checked_out.tree);
    conn.call_blocking(|client, ctx| async move { client.wc_unlock(ctx).await })
        .unwrap();

    // Shut down via RPC while a checkout file and the RPC connection remain
    // open. The mount should detach and leave the original directory empty.
    let mut daemon = daemon;
    conn.call_blocking(|client, ctx| async move { client.shutdown(ctx).await })
        .unwrap();
    let running = daemon.daemon.take().unwrap();
    daemon.runtime.block_on(running.wait()).unwrap();
    assert_eq!(std::fs::read_dir(mount).unwrap().count(), 0);
    drop(held_open);
}

#[test]
fn snapshot_returns_the_checked_out_tree() {
    let daemon = TestDaemon::start();
    let mut workspace = daemon.workspace();
    let repo = write_file_in_wc(&mut workspace, "a.txt", "a\n").block_on();
    let mut locked = workspace.start_working_copy_mutation().block_on().unwrap();
    let (tree, _stats) = locked
        .locked_wc()
        .snapshot(&jj_lib::working_copy::SnapshotOptions {
            base_ignores: jj_lib::gitignore::GitIgnoreFile::empty(),
            progress: None,
            start_tracking_matcher: &jj_lib::matchers::EverythingMatcher,
            force_tracking_matcher: &jj_lib::matchers::NothingMatcher,
            max_new_file_size: u64::MAX,
        })
        .block_on()
        .unwrap();
    let old_tree_ids = locked.locked_wc().old_tree().tree_ids().clone();
    assert_eq!(tree.tree_ids(), &old_tree_ids);
    locked.finish(repo.op_id().clone()).block_on().unwrap();
}

#[test]
fn working_copy_lock_is_exclusive_and_dies_with_the_connection() {
    let daemon = TestDaemon::start();
    let first = daemon.connect();
    let second = daemon.connect();

    // Mutations need the lock.
    let root = first.info().root_commit_id.clone();
    let result = first.call_blocking({
        let root = root.clone();
        |client, ctx| async move { client.wc_check_out(ctx, root).await }
    });
    assert_eq!(result.unwrap_err(), ApiError::LockNotHeld);

    first
        .call_blocking(|client, ctx| async move { client.wc_lock(ctx).await })
        .unwrap();
    let waiter = std::thread::spawn(move || {
        second
            .call_blocking(|client, ctx| async move { client.wc_lock(ctx).await })
            .unwrap();
        second
    });
    std::thread::sleep(Duration::from_millis(200));
    assert!(!waiter.is_finished(), "second client got a held lock");

    // Closing the first connection releases its lock.
    drop(first);
    let second = waiter.join().unwrap();
    second
        .call_blocking(|client, ctx| async move { client.wc_check_out(ctx, root).await })
        .unwrap();
}

#[test]
fn commits_are_signed_by_the_client() {
    let daemon = TestDaemon::start();
    let conn = daemon.connect();
    let workspace = daemon.workspace();
    let repo = workspace.load_at_head().block_on().unwrap();
    let wc_id = repo
        .view()
        .get_wc_commit_id(WorkspaceName::DEFAULT)
        .unwrap();
    let mut commit = WireCommit::from(&**repo.store().get_commit(wc_id).unwrap().store_commit());
    commit.description = "signed\n".to_owned();

    let to_sign = commit.clone();
    let data = conn
        .call_blocking(|client, ctx| async move { client.commit_signing_data(ctx, to_sign).await })
        .unwrap();
    assert!(!data.is_empty());
    let signature = ByteBuf::from(b"test signature".to_vec());
    let (id, stored) = conn
        .call_blocking({
            let signature = signature.clone();
            |client, ctx| async move { client.write_commit(ctx, commit, Some(signature)).await }
        })
        .unwrap();
    assert_eq!(stored.secure_sig, Some((data, signature.clone())));

    let read = conn
        .call_blocking(|client, ctx| async move { client.read_commit(ctx, id).await })
        .unwrap();
    assert_eq!(read.description, "signed\n");
    assert_eq!(read.secure_sig.map(|(_data, sig)| sig), Some(signature));
}

#[test]
fn other_protocol_versions_are_refused() {
    let daemon = TestDaemon::start();
    let conn = daemon.connect();
    let result = conn.call_blocking(|client, ctx| async move {
        client.hello(ctx, garnet_api::PROTOCOL_VERSION + 1).await
    });
    assert!(matches!(result, Err(ApiError::ProtocolMismatch { .. })));
}

#[test]
fn missing_objects_are_reported_as_not_found() {
    let daemon = TestDaemon::start();
    let conn = daemon.connect();
    let id = Id(vec![0xab; 32]);
    let result = conn.call_blocking(|client, ctx| async move { client.read_commit(ctx, id).await });
    assert!(matches!(result, Err(ApiError::NotFound { .. })));
}

#[test]
fn a_directory_without_a_daemon_is_not_a_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let result = garnet_api::client::workspace_loader_factory().create(dir.path());
    assert!(matches!(
        result,
        Err(jj_lib::workspace::WorkspaceLoadError::NoWorkspaceHere(_))
    ));
}
