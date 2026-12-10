//! Writing through a kernel mount: what reaches the working-copy commit, and
//! when.

#[allow(unused_imports)]
use garnet_core::{AliasStore as _, Backend as _};
#[allow(unused_imports)]
use garnet_store::session::Session as _;
#[allow(unused_imports)]
use jj_lib::workspace::WorkspaceLoader as _;
use std::io::Write as _;
use std::os::unix::fs::FileExt as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use futures::AsyncReadExt as _;
use garnet_daemon::DaemonConfig;
use garnet_daemon::RunningDaemon;
use jj_lib::backend::CopyId;
use jj_lib::backend::TreeValue;
use jj_lib::commit::Commit;
use jj_lib::config::ConfigLayer;
use jj_lib::config::ConfigSource;
use jj_lib::config::StackedConfig;
use jj_lib::merged_tree_builder::MergedTreeBuilder;
use jj_lib::ref_name::WorkspaceName;
use jj_lib::repo::Repo as _;
use jj_lib::repo::StoreFactories;
use jj_lib::repo_path::RepoPath;
use jj_lib::settings::UserSettings;
use jj_lib::workspace::WorkingCopyFactories;
use jj_lib::workspace::Workspace;
use pollster::FutureExt as _;

/// Settings with an author and a signing key, as a mount requires. A script
/// stands in for gpg.
fn settings(root: &std::path::Path, extra: &str) -> UserSettings {
    let signer = root.join("sign");
    if !signer.exists() {
        std::fs::write(
            &signer,
            "#!/bin/sh\ncat >/dev/null\necho '-----BEGIN PGP SIGNATURE-----'\necho test\n",
        )
        .unwrap();
        std::fs::set_permissions(&signer, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let mut config = StackedConfig::with_defaults();
    let text = format!(
        r#"
        user.name = "Test User"
        user.email = "test@example.com"
        operation.hostname = "host"
        operation.username = "user"
        signing.backend = "gpg"
        signing.behavior = "force"
        signing.backends.gpg.program = "{}"
        "#,
        signer.display()
    );
    config.add_layer(ConfigLayer::parse(ConfigSource::User, &text).unwrap());
    config.add_layer(ConfigLayer::parse(ConfigSource::CommandArg, extra).unwrap());
    UserSettings::from_config_and_home_dir(config, None).unwrap()
}

/// A daemon serving the workspace `demo` of the store under `root`.
struct TestDaemon {
    root: Arc<tempfile::TempDir>,
    name: &'static str,
    runtime: tokio::runtime::Runtime,
    daemon: Option<RunningDaemon>,
}

fn config(root: &std::path::Path, name: &str) -> DaemonConfig {
    for dir in ["store", name] {
        std::fs::create_dir_all(root.join(dir)).unwrap();
    }
    DaemonConfig {
        store_url: format!("file://{}", root.join("store").display()),
        local_store_url: None,
        workspace_id: Some("demo".to_owned()),
        mount_point: root.join(name),
        state_dir: Some(root.join(format!("{name}-state"))),
        snapshot_idle: Some(Duration::from_millis(100)),
    }
}

impl TestDaemon {
    fn start(root: &Arc<tempfile::TempDir>, name: &'static str, kernel: bool) -> Self {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let config = config(root.path(), name);
        let settings = settings(root.path(), "");
        let daemon = runtime
            .block_on(async {
                if kernel {
                    RunningDaemon::start(config, &settings).await
                } else {
                    RunningDaemon::start_headless(config, &settings).await
                }
            })
            .unwrap();
        Self {
            root: root.clone(),
            name,
            runtime,
            daemon: Some(daemon),
        }
    }

    fn mount(&self) -> PathBuf {
        self.root.path().join(self.name)
    }

    /// Loads the mounted workspace the way the command line does.
    fn workspace(&self) -> Workspace {
        garnet_api::client::Client::connect(&self.mount())
            .unwrap()
            .load(
                &settings(self.root.path(), ""),
                &StoreFactories::empty(),
                &WorkingCopyFactories::new(),
            )
            .unwrap()
    }

    /// The working-copy commit at the workspace's head.
    fn head(&self) -> Commit {
        let repo = self.workspace().load_at_head().block_on().unwrap();
        let id = repo
            .view()
            .get_wc_commit_id(WorkspaceName::DEFAULT)
            .unwrap()
            .clone();
        repo.store().get_commit(&id).unwrap()
    }

    /// A file's contents in the working-copy commit at the head.
    fn recorded(&self, path: &str) -> Option<Vec<u8>> {
        let commit = self.head();
        let path = RepoPath::from_internal_string(path).unwrap();
        let value = commit.tree().path_value(path).block_on().unwrap();
        let Some(TreeValue::File { id, .. }) = value.into_resolved().unwrap() else {
            return None;
        };
        let mut contents = Vec::new();
        commit
            .store()
            .read_file(path, &id)
            .block_on()
            .unwrap()
            .read_to_end(&mut contents)
            .block_on()
            .unwrap();
        Some(contents)
    }

    /// Waits for the idle snapshot to record `path` with `contents`.
    fn wait_for(&self, path: &str, contents: &[u8]) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while self.recorded(path).as_deref() != Some(contents) {
            assert!(Instant::now() < deadline, "{path} was not recorded");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn stop(mut self) {
        let daemon = self.daemon.take().unwrap();
        daemon.shutdown();
        self.runtime.block_on(daemon.wait()).unwrap();
    }
}

impl Drop for TestDaemon {
    fn drop(&mut self) {
        if let Some(daemon) = self.daemon.take() {
            daemon.shutdown();
            let _ = self.runtime.block_on(daemon.wait());
        }
    }
}

/// Adds a file to the working-copy commit the way a `garnet` command
/// would: snapshot, rewrite the commit, check the result out.
fn add_file_with_jj(daemon: &TestDaemon, path: &str, content: &str) {
    let mut workspace = daemon.workspace();
    async {
        let mut locked = workspace.start_working_copy_mutation().await.unwrap();
        let (snapshot, _stats) = locked
            .locked_wc()
            .snapshot(&jj_lib::working_copy::SnapshotOptions {
                base_ignores: jj_lib::gitignore::GitIgnoreFile::empty(),
                progress: None,
                start_tracking_matcher: &jj_lib::matchers::EverythingMatcher,
                force_tracking_matcher: &jj_lib::matchers::NothingMatcher,
                max_new_file_size: u64::MAX,
            })
            .await
            .unwrap();
        // With the working copy locked, the head cannot move under us.
        let repo = daemon.workspace().load_at_head().await.unwrap();
        let snapshot = jj_lib::merged_tree::MergedTree::new(
            repo.store().clone(),
            snapshot.tree_ids().clone(),
            snapshot.labels().clone(),
        );
        let name = WorkspaceName::DEFAULT;
        let wc_id = repo.view().get_wc_commit_id(name).unwrap().clone();
        let wc_commit = repo.store().get_commit_async(&wc_id).await.unwrap();
        let repo_path = RepoPath::from_internal_string(path).unwrap();
        let id = repo
            .store()
            .write_file(repo_path, &mut content.as_bytes())
            .await
            .unwrap();
        let mut builder = MergedTreeBuilder::new(snapshot);
        builder.set_or_remove(
            repo_path.to_owned(),
            Some(TreeValue::File {
                id,
                executable: false,
                copy_id: CopyId::placeholder(),
            }),
        );
        let tree = builder.write_tree().await.unwrap();
        let mut tx = repo.start_transaction();
        let commit = tx
            .repo_mut()
            .rewrite_commit(&wc_commit)
            .set_tree(tree)
            .write()
            .await
            .unwrap();
        tx.repo_mut().rebase_descendants().await.unwrap();
        let repo = tx.commit("add a file").await.unwrap();
        locked.locked_wc().check_out(&commit).await.unwrap();
        locked.finish(repo.op_id().clone()).await.unwrap();
    }
    .block_on();
}

#[test]
#[ignore = "requires /dev/fuse, fusermount3, and kernel FUSE-over-io_uring support"]
fn mount_and_web_edits_share_authorship() {
    use garnet_helpers::{CheckoutAction, CheckoutEdit, FileEdit};
    use garnet_store::native::Revision;
    use jj_lib::object_id::ObjectId as _;
    let root = Arc::new(tempfile::tempdir().unwrap());
    let daemon = TestDaemon::start(&root, "mount", true);
    let session = garnet_api::client::Client::connect(&daemon.mount()).unwrap();
    let workspace = session.current_workspace().unwrap();
    let records = &session;
    let repo = daemon.workspace().load_at_head().block_on().unwrap();
    let base = repo.store().root_commit();
    let mut author = settings(root.path(), "").signature();
    author.name = "Alice".into();
    author.email = "alice@example.org".into();
    author.timestamp.timestamp.0 -= 86_400_000;
    let mut tx = repo.start_transaction();
    let seed = tx
        .repo_mut()
        .new_commit(vec![base.id().clone()], base.tree())
        .set_description("A shared change")
        .set_author(author.clone())
        .write()
        .block_on()
        .unwrap();
    tx.commit("create authored change").block_on().unwrap();
    records
        .edit_checkout(
            &settings(root.path(), ""),
            workspace,
            CheckoutEdit {
                action: CheckoutAction::Switch,
                target: seed.id().hex(),
                expected: daemon.head().id().hex(),
            },
        )
        .block_on()
        .unwrap();
    let mut file = std::fs::File::create(daemon.mount().join("notes")).unwrap();
    file.write_all(b"mount\n").unwrap();
    file.sync_all().unwrap();
    let snapshot = daemon.head();
    records
        .edit_file(
            &settings(root.path(), ""),
            workspace,
            FileEdit {
                path: "notes".into(),
                base: snapshot.id().hex(),
                content: "web\n".into(),
                ..Default::default()
            },
        )
        .block_on()
        .unwrap();
    let saved = daemon.head();
    let meta_id = |c: &Commit| {
        Revision::decode(&c.store_commit().secure_sig.as_ref().unwrap().data)
            .unwrap()
            .metadata_id
    };
    assert_ne!(meta_id(&seed), meta_id(&snapshot));
    assert_eq!(snapshot.author().timestamp, snapshot.committer().timestamp);
    assert_ne!(snapshot.author().timestamp, author.timestamp);
    assert_eq!(saved.author().timestamp, saved.committer().timestamp);
    assert_eq!(saved.author().name, author.name);
    assert_eq!(saved.author().email, author.email);
    assert_eq!(saved.change_id(), seed.change_id());
    let metadata = records
        .repository()
        .read_metadata(&saved.id().into())
        .block_on()
        .unwrap()
        .unwrap();
    assert_eq!(metadata.additional_authors.len(), 1);
    assert_eq!(metadata.additional_authors[0].email, b"test@example.com");
    assert_eq!(metadata.message, b"A shared change");
}

#[test]
#[ignore = "requires /dev/fuse, fusermount3, and kernel FUSE-over-io_uring support"]
fn kernel_mount_records_what_is_written() {
    let root = Arc::new(tempfile::tempdir().unwrap());
    let daemon = TestDaemon::start(&root, "mount", true);
    let mount = daemon.mount();

    // New files, a directory, a symlink and an executable bit are recorded
    // once the mount has been quiet for a moment.
    std::fs::write(mount.join("a.txt"), "hello\n").unwrap();
    std::fs::create_dir(mount.join("dir")).unwrap();
    std::fs::write(mount.join("dir/b.sh"), "#!/bin/sh\n").unwrap();
    std::fs::set_permissions(
        mount.join("dir/b.sh"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    std::os::unix::fs::symlink("a.txt", mount.join("link")).unwrap();
    daemon.wait_for("dir/b.sh", b"#!/bin/sh\n");
    assert_eq!(daemon.recorded("a.txt").unwrap(), b"hello\n");
    let commit = daemon.head();
    assert!(commit.is_signed(), "the snapshot commit is not signed");
    assert_eq!(commit.committer().email, "test@example.com");
    let link = RepoPath::from_internal_string("link").unwrap();
    let value = commit.tree().path_value(link).block_on().unwrap();
    assert!(matches!(
        value.into_resolved().unwrap(),
        Some(TreeValue::Symlink(_))
    ));
    let script = RepoPath::from_internal_string("dir/b.sh").unwrap();
    let value = commit.tree().path_value(script).block_on().unwrap();
    assert!(matches!(
        value.into_resolved().unwrap(),
        Some(TreeValue::File {
            executable: true,
            ..
        })
    ));

    // The files read back the same now that they come from the store.
    assert_eq!(
        std::fs::read_to_string(mount.join("a.txt")).unwrap(),
        "hello\n"
    );
    assert_eq!(
        std::fs::read_to_string(mount.join("link")).unwrap(),
        "hello\n"
    );
    assert_eq!(
        std::fs::read_link(mount.join("link")).unwrap().to_str(),
        Some("a.txt")
    );
    let mode = std::fs::metadata(mount.join("dir/b.sh"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o755);

    // A few bytes changed in the middle of a stored file.
    let mut big: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(mount.join("big"), &big).unwrap();
    daemon.wait_for("big", &big);
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(mount.join("big"))
        .unwrap();
    file.write_all_at(b"0123456789", 200_000).unwrap();
    big[200_000..200_010].copy_from_slice(b"0123456789");
    assert!(std::fs::read(mount.join("big")).unwrap() == big);

    // fsync returns once the file is in the working-copy commit, along
    // with everything else written so far.
    std::fs::rename(mount.join("dir"), mount.join("moved")).unwrap();
    std::fs::remove_file(mount.join("a.txt")).unwrap();
    let mut synced = std::fs::File::create(mount.join("synced.txt")).unwrap();
    synced.write_all(b"durable\n").unwrap();
    synced.sync_all().unwrap();
    assert_eq!(daemon.recorded("synced.txt").unwrap(), b"durable\n");
    assert!(daemon.recorded("big").unwrap() == big);
    assert_eq!(daemon.recorded("moved/b.sh").unwrap(), b"#!/bin/sh\n");
    assert_eq!(daemon.recorded("dir/b.sh"), None);
    assert_eq!(daemon.recorded("a.txt"), None);
    assert!(daemon.head().is_signed());

    // Ignored paths can be used like any other but are not recorded.
    std::fs::write(mount.join(".gitignore"), "target/\n").unwrap();
    std::fs::create_dir(mount.join("target")).unwrap();
    std::fs::write(mount.join("target/out"), "built").unwrap();
    let mut keep = std::fs::File::create(mount.join("keep.txt")).unwrap();
    keep.write_all(b"keep\n").unwrap();
    keep.sync_all().unwrap();
    assert_eq!(daemon.recorded("keep.txt").unwrap(), b"keep\n");
    assert_eq!(daemon.recorded(".gitignore").unwrap(), b"target/\n");
    assert_eq!(daemon.recorded("target/out"), None);
    assert_eq!(
        std::fs::read_to_string(mount.join("target/out")).unwrap(),
        "built"
    );

    // A command snapshots what was written before it changes the commit,
    // and its checkout shows up in the mount.
    std::fs::write(mount.join("local.txt"), "local\n").unwrap();
    add_file_with_jj(&daemon, "from-jj.txt", "jj\n");
    assert_eq!(
        std::fs::read_to_string(mount.join("from-jj.txt")).unwrap(),
        "jj\n"
    );
    assert_eq!(
        std::fs::read_to_string(mount.join("local.txt")).unwrap(),
        "local\n"
    );
    assert_eq!(daemon.recorded("local.txt").unwrap(), b"local\n");
    assert_eq!(
        std::fs::read_to_string(mount.join("target/out")).unwrap(),
        "built"
    );

    // Unmounting records what the idle timer had not got to yet.
    std::fs::write(mount.join("last.txt"), "last\n").unwrap();
    daemon.stop();
    let again = TestDaemon::start(&root, "again", false);
    assert_eq!(again.recorded("last.txt").unwrap(), b"last\n");
    assert_eq!(again.recorded("from-jj.txt").unwrap(), b"jj\n");
    assert!(again.head().is_signed());
}

#[test]
fn a_mount_needs_an_author_and_a_signing_key() {
    let root = tempfile::tempdir().unwrap();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let start = |extra: &str| {
        let settings = settings(root.path(), extra);
        let error = runtime
            .block_on(RunningDaemon::start_headless(
                config(root.path(), "mount"),
                &settings,
            ))
            .err()
            .expect("the daemon started");
        error.to_string()
    };
    assert!(start("user.email = \"\"").contains("author"));
    assert!(start("signing.backend = \"none\"").contains("signs every commit"));
    let broken = start("signing.backends.gpg.program = \"/nonexistent/gpg\"");
    assert!(broken.contains("Cannot sign"), "{broken}");
}
