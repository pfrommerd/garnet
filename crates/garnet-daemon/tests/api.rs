//! A daemon served in-process, driven through the `garnet-api` client the
//! way the command line drives it.

use garnet_core::graph_index::{GraphIndex as _, GraphIndexStore as _};
#[allow(unused_imports)]
use garnet_core::{AliasStore as _, Backend as _, JjId};
use garnet_core::{MappedFile as _, data_index::DataIndexStore as _};
#[allow(unused_imports)]
use garnet_store::session::Session as _;
#[allow(unused_imports)]
use jj_lib::workspace::WorkspaceLoader as _;
use std::sync::Arc;
use std::time::Duration;

use futures::AsyncReadExt as _;
use garnet_api::ApiError;
use garnet_api::client::DaemonBackend;
use garnet_api::client::{CheckoutConnection, RepoConnection};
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
    use std::os::unix::fs::PermissionsExt as _;
    // Commits must be signed. This stands in for gpg.
    static SIGNER: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
    let signer = SIGNER
        .get_or_init(|| {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("sign");
            std::fs::write(
                &path,
                "#!/bin/sh\ncat >/dev/null\necho '-----BEGIN PGP SIGNATURE-----'\necho test\n",
            )
            .unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            dir
        })
        .path()
        .join("sign");
    let mut config = StackedConfig::with_defaults();
    let layer = ConfigLayer::parse(
        ConfigSource::User,
        &format!(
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
        ),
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
            local_store_url: None,
            workspace_id: Some("demo".to_owned()),
            mount_point: root.path().join("mount"),
            state_dir: Some(root.path().join("state")),
            snapshot_idle: Some(Duration::from_millis(100)),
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

    /// A connection to the repository's socket.
    fn connect(&self) -> Arc<RepoConnection> {
        RepoConnection::connect(&garnet_api::repository_socket_path(&self.mount())).unwrap()
    }

    /// A connection to the checkout's socket.
    fn checkout(&self) -> Arc<CheckoutConnection> {
        CheckoutConnection::connect(&garnet_api::checkout_socket_path(&self.mount())).unwrap()
    }

    /// What the mount shows now.
    fn state(&self) -> garnet_api::wire::WorkingCopyState {
        self.checkout()
            .call_blocking(|rpc, ctx| async move { rpc.state(ctx).await })
            .unwrap()
    }

    /// Loads the mounted workspace the way the command line does.
    fn workspace(&self) -> Workspace {
        garnet_api::client::Client::connect(&self.mount())
            .unwrap()
            .load(
                &settings(),
                &StoreFactories::empty(),
                &WorkingCopyFactories::new(),
            )
            .unwrap()
    }
}

#[test]
fn direct_and_mounted_command_repositories_share_the_same_contract() {
    use garnet_core::WorkspaceManager as _;
    use garnet_store::session::Session;
    async fn exercise<S: Session>(repo: &S)
    where
        <S::Repository as garnet_core::graph_index::GraphIndexStore>::Readonly:
            garnet_core::graph_index::ReadonlyGraphIndex<
                    CommitId = garnet_store::ids::CommitId,
                    ChangeId = garnet_store::ids::ChangeId,
                    OperationId = garnet_store::ids::OperationId,
                >,
    {
        let settings = settings();
        repo.create_workspace(&settings, "contract".into())
            .await
            .unwrap();
        let id = repo
            .repository()
            .list_workspaces(garnet_store::WorkspaceFilter::All)
            .try_collect::<Vec<_>>()
            .await
            .unwrap()
            .into_iter()
            .find(|w| w.name == "contract")
            .unwrap()
            .id;
        let other = repo.fork("trunk".into(), id).await.unwrap();
        let trunk = repo.loader(&settings, other.id.into()).unwrap();
        let workspace = repo.loader(&settings, id).unwrap();
        assert_eq!(
            trunk.op_heads_store().get_op_heads().await.unwrap(),
            workspace.op_heads_store().get_op_heads().await.unwrap()
        );
        use garnet_helpers::FileEdit;
        use jj_lib::{object_id::ObjectId as _, op_store::RefTarget, ref_name::RefName};
        let entries = repo
            .repository()
            .list_workspaces(garnet_store::WorkspaceFilter::All)
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        assert!(entries.contains(&other));
        let fork_heads = workspace.op_heads_store().get_op_heads().await.unwrap();
        let before = trunk.load_at_head(None).await.unwrap();
        let base = other
            .id
            .default_commit(before.view().store_view())
            .unwrap()
            .clone();
        let original = before.store().get_commit_async(&base).await.unwrap();
        let mut tx = before.start_transaction();
        tx.repo_mut()
            .set_local_bookmark_target(RefName::new("main"), RefTarget::normal(base.clone()));
        tx.commit("set up trunk main").await.unwrap();
        let saved = repo
            .edit_file(
                &settings,
                other.id,
                FileEdit {
                    reference: "local:main".into(),
                    delete: false,
                    rename: None,
                    related: None,
                    expected_descendants: None,
                    path: "notes/test.md".into(),
                    create: true,
                    base: base.hex(),
                    content: "trunk file".into(),
                },
            )
            .await
            .unwrap();
        assert_eq!(saved.checkout.as_ref(), Some(&saved.commit));
        let after = trunk.load_at_head(None).await.unwrap();
        let tip = after
            .view()
            .get_local_bookmark(RefName::new("main"))
            .as_normal()
            .unwrap();
        assert_eq!(tip.hex(), saved.commit);
        let file_commit = after.store().get_commit_async(tip).await.unwrap();
        assert_eq!(file_commit.parent_ids(), original.parent_ids());
        assert_eq!(file_commit.change_id(), original.change_id());
        assert_eq!(file_commit.description(), original.description());
        // The index answers how the change evolved without the operation log.
        use futures::TryStreamExt as _;
        let evolved: Vec<_> = garnet_core::evolution(&after, std::slice::from_ref(tip))
            .try_collect()
            .await
            .unwrap();
        assert_eq!(evolved[0].commit.id(), tip);
        assert!(evolved[0].operation.is_some());
        assert!(!evolved[0].predecessor_ids().is_empty());
        assert!(evolved.iter().any(|entry| entry.commit.id() == &base));
        // It also answers which commit last changed a path, absent paths included.
        let objects = repo
            .repository()
            .index_at_operation(after.operation())
            .await
            .unwrap();
        let at = JjId::from_jj(file_commit.id().clone());
        let kind = garnet_core::graph_index::Origin::Path;
        let path = |p| jj_lib::repo_path::RepoPath::from_internal_string(p).unwrap();
        for changed in ["notes/test.md", "notes"] {
            let origin = objects.last_change(&at, path(changed), kind).await;
            assert_eq!(origin.unwrap().map(JjId::into_jj).as_ref(), Some(tip));
        }
        let absent = objects.last_change(&at, path("notes/absent"), kind).await;
        assert!(absent.unwrap().is_none());
        let children: Vec<_> = objects
            .last_changes_in(&at, path("notes"), kind, None)
            .try_collect()
            .await
            .unwrap();
        assert_eq!(children.len(), 1);
        assert_eq!(children[0].0.as_internal_str(), "test.md");
        assert_eq!(children[0].1.as_jj(), tip);
        // And it resolves id prefixes in the store's own types.
        use jj_lib::object_id::PrefixResolution;
        let digits = objects.shortest_commit_prefix_len(&at).await.unwrap();
        let prefix = tip.hex()[..digits].parse().unwrap();
        let found = objects.resolve_commit_prefix(&prefix).await.unwrap();
        assert!(matches!(found, PrefixResolution::SingleMatch(id) if id == at));
        let none = "0123456789abcdef".parse().unwrap();
        let found = objects.resolve_commit_prefix(&none).await.unwrap();
        assert!(matches!(found, PrefixResolution::NoMatch));
        let heads = [at.clone()];
        let change = JjId::from_jj(file_commit.change_id().clone());
        let digits = (objects.shortest_change_prefix_len(&heads, &change).await).unwrap();
        let prefix = file_commit.change_id().reverse_hex()[..digits]
            .parse()
            .unwrap();
        let found = objects
            .resolve_change_prefix(&heads, &prefix)
            .await
            .unwrap();
        let PrefixResolution::SingleMatch(targets) = found else {
            panic!("the change of the saved commit resolves")
        };
        assert!(targets.contains(&(at.clone(), true)));
        assert_eq!(
            other.id.default_commit(after.view().store_view()).unwrap(),
            tip
        );
        assert!(
            !file_commit
                .tree()
                .path_value(&RepoPath::from_internal_string(&saved.path).unwrap())
                .await
                .unwrap()
                .is_absent()
        );
        assert_eq!(
            workspace.op_heads_store().get_op_heads().await.unwrap(),
            fork_heads
        );
        let path = RepoPath::from_internal_string("contract").unwrap();
        let file = repo
            .import_store(&settings)
            .unwrap()
            .write_file(&path, &mut futures::io::Cursor::new(b"shared bytes"))
            .await
            .unwrap();
        let mut output = Vec::new();
        workspace
            .store()
            .read_file(&path, &file)
            .await
            .unwrap()
            .read_to_end(&mut output)
            .await
            .unwrap();
        assert_eq!(output, b"shared bytes");
        let mapped = repo
            .repository()
            .map_file(&path, &JjId::from_jj(file.clone()))
            .await
            .unwrap();
        assert_eq!(mapped.size(), 12);
        assert_eq!(mapped.map(7..12).await.unwrap().concat(), b"bytes");
        assert!(mapped.map(12..13).await.is_err());
        let file = {
            use futures::AsyncWriteExt as _;
            use garnet_core::FileWriter as _;
            let like = JjId::from_jj(file.clone());
            let contents = b"edited shared bytes";
            let mut writer = repo
                .repository()
                .write_file(&path, Some(&like), Some(contents.len() as u64))
                .await
                .unwrap();
            writer.write_all(contents).await.unwrap();
            writer.finish().await.unwrap().into_jj()
        };
        output.clear();
        workspace
            .store()
            .read_file(&path, &file)
            .await
            .unwrap()
            .read_to_end(&mut output)
            .await
            .unwrap();
        assert_eq!(output, b"edited shared bytes");
    }
    let d = TestDaemon::start();
    let session = garnet_api::client::Client::connect(&d.mount()).unwrap();
    exercise(&session).block_on();
    let cache = tempfile::tempdir().unwrap();
    let direct =
        garnet_store::session::Direct::open("memory://direct-contract", cache.path(), &settings())
            .unwrap();
    exercise(&direct).block_on();
}

#[test]
fn generated_file_is_scoped_and_searchable_through_the_mount() {
    use futures::TryStreamExt as _;
    use garnet_core::Revset;
    use garnet_core::data_index::{Event, FileFilter, SearchHit, SearchQuery};
    let id = |function: &str, prefix: &str| {
        Revset::function(function, vec![Revset::String(prefix.to_owned())])
    };
    use garnet_helpers::FileEdit;
    use jj_lib::object_id::ObjectId as _;
    let daemon = TestDaemon::start();
    let session = garnet_api::client::Client::connect(&daemon.mount()).unwrap();
    let selected = session.current_workspace().unwrap();
    let repository = &session;
    daemon.runtime.block_on(async {
        let loader = repository.loader(&settings(), selected).unwrap();
        let current = loader
            .load_at_head(Some(WorkspaceName::DEFAULT))
            .await
            .unwrap();
        // Seed a change authored by someone other than the mounted editor.
        let root = current.store().root_commit();
        let mut tx = current.start_transaction();
        let mut author = settings().signature();
        author.name = "Original Author".into();
        author.email = "original@example.org".into();
        author.timestamp.timestamp.0 -= 86_400_000;
        let seed = tx
            .repo_mut()
            .new_commit(vec![root.id().clone()], root.tree())
            .set_description("Notes")
            .set_author(author)
            .write()
            .await
            .unwrap();
        tx.repo_mut()
            .set_wc_commit(WorkspaceName::DEFAULT.to_owned(), seed.id().clone())
            .unwrap();
        let current = tx.commit("select authored change").await.unwrap();
        let base = seed.id().hex();
        let saved = repository
            .edit_file(
                &settings(),
                selected,
                FileEdit {
                    reference: String::new(),
                    delete: false,
                    rename: None,
                    related: None,
                    expected_descendants: None,
                    path: "notes/test.md".into(),
                    create: true,
                    base,
                    content: "mounted needle".into(),
                },
            )
            .await
            .unwrap();
        assert_eq!(saved.checkout.as_ref(), Some(&saved.commit));
        let original = current
            .store()
            .get_commit_async(
                current
                    .view()
                    .get_wc_commit_id(WorkspaceName::DEFAULT)
                    .unwrap(),
            )
            .await
            .unwrap();
        let after = loader
            .load_at_head(Some(WorkspaceName::DEFAULT))
            .await
            .unwrap();
        let amended = after
            .store()
            .get_commit_async(
                after
                    .view()
                    .get_wc_commit_id(WorkspaceName::DEFAULT)
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(amended.change_id(), original.change_id());
        assert_eq!(amended.parent_ids(), original.parent_ids());
        assert_eq!(amended.author().name, original.author().name);
        assert_eq!(amended.author().email, original.author().email);
        assert_eq!(amended.author().timestamp, amended.committer().timestamp);
        assert_ne!(amended.author().timestamp, original.author().timestamp);
        let meta = repository
            .repository()
            .read_metadata(&amended.id().into())
            .await
            .unwrap()
            .unwrap();
        let events = repository
            .repository()
            .search(
                selected,
                None,
                SearchQuery {
                    // The daemon resolves the names; only an exact id is sent as one.
                    revisions: Revset::Commit(amended.id().into())
                        .ancestors()
                        .intersection(id("commit_id", &amended.id().hex()[..7]))
                        .intersection(id("change_id", &amended.change_id().reverse_hex()[..5])),
                    text: "Notes".into(),
                    search_files: false,
                    ..Default::default()
                },
            )
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        assert!(
            events
                .iter()
                .any(|event| matches!(event, Event::Hit(SearchHit::Commit(hit))
            if hit.commit.as_jj() == amended.id() && hit.change.as_jj() == amended.change_id()))
        );
        let head = loader.op_heads_store().get_op_heads().await.unwrap();
        assert!(matches!(events.last(), Some(Event::Complete { operation })
            if [operation.as_jj().clone()] == head.as_slice()));
        assert_eq!(meta.message, b"Notes");
        assert_eq!(meta.additional_authors.len(), 1);
        assert_eq!(meta.additional_authors[0].email, b"test@example.com");
        assert_eq!(
            loader.op_heads_store().get_op_heads().await.unwrap().len(),
            1
        );
        let fork = repository.fork("offline".into(), selected).await.unwrap();
        repository
            .edit_file(
                &settings(),
                fork.id,
                FileEdit {
                    reference: String::new(),
                    delete: false,
                    rename: None,
                    related: None,
                    expected_descendants: None,
                    path: saved.path.clone(),
                    create: false,
                    base: saved.checkout.clone().unwrap(),
                    content: "offline needle".into(),
                },
            )
            .await
            .unwrap();
        for (id, expected) in [(selected, "mounted needle"), (fork.id, "offline needle")] {
            let events = repository
                .repository()
                .search(
                    id,
                    None,
                    SearchQuery {
                        revisions: Revset::AtCurrentWorkspace,
                        text: "needle".into(),
                        search_commits: false,
                        files: FileFilter {
                            subtree: Some("notes".into()),
                            ..Default::default()
                        },
                        ..Default::default()
                    },
                )
                .try_collect::<Vec<_>>()
                .await
                .unwrap();
            let hits: Vec<_> = events
                .iter()
                .filter_map(|e| {
                    if let Event::Hit(SearchHit::File(h)) = e {
                        Some(h.snippet.as_str())
                    } else {
                        None
                    }
                })
                .collect();
            assert_eq!(hits, [expected]);
        }
        assert_eq!(session.current_workspace(), Some(selected));
    });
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
    let mut locked = workspace.start_working_copy_mutation().await.unwrap();
    let repo = tx.commit("write a file").await.unwrap();
    let stats = locked.locked_wc().check_out(&new_commit).await.unwrap();
    locked.finish(repo.op_id().clone()).await.unwrap();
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
fn mounts_follow_shared_heads_without_running_a_command_on_the_follower() {
    let first = TestDaemon::start();
    let mount = first.root.path().join("follower");
    std::fs::create_dir(&mount).unwrap();
    let follower = first
        .runtime
        .block_on(RunningDaemon::start_headless(
            DaemonConfig {
                store_url: format!("file://{}", first.root.path().join("store").display()),
                local_store_url: None,
                workspace_id: Some("demo".to_owned()),
                mount_point: mount.clone(),
                state_dir: Some(first.root.path().join("follower-state")),
                snapshot_idle: Some(Duration::from_millis(100)),
            },
            &settings(),
        ))
        .unwrap();
    let conn = CheckoutConnection::connect(&garnet_api::checkout_socket_path(&mount)).unwrap();
    let repo = write_file_in_wc(&mut first.workspace(), "shared.txt", "hello\n").block_on();
    let expected = Id::of(repo.op_id());
    first.runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let state = conn
                    .call(|rpc, ctx| async move { rpc.state(ctx).await })
                    .await
                    .unwrap();
                if state.operation_id == expected {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("follower did not advance");
        follower.shutdown();
        follower.wait().await.unwrap();
    });
}

#[test]
fn switches_to_secondary_heads_using_the_primary_objects() {
    switch_to_secondary(false);
}

#[test]
#[ignore = "requires /dev/fuse, fusermount3, and kernel FUSE-over-io_uring support"]
fn kernel_mount_switches_to_secondary_heads_in_place() {
    switch_to_secondary(true);
}

fn switch_to_secondary(kernel: bool) {
    use jj_lib::object_id::ObjectId as _;
    let daemon = TestDaemon::start_with_mount(kernel);
    let original = daemon.connect();
    let mounted = daemon.checkout();
    let live_id = daemon.state().workspace.unwrap();
    let repo = write_file_in_wc(&mut daemon.workspace(), "file.txt", "forked\n").block_on();
    let original_head = repo.op_id().clone();
    let fork = original
        .call_blocking(move |rpc, ctx| async move {
            rpc.fork_workspace(ctx, "local/demo".to_owned(), live_id)
                .await
        })
        .unwrap();
    let fork_id = fork.id;
    assert_ne!(live_id, fork_id);
    assert_eq!(fork.name, "local/demo");
    assert!(
        !daemon
            .root
            .path()
            .join(format!("store/workspaces/{fork_id}/info"))
            .exists()
    );
    let ids = original
        .call_blocking(|rpc, ctx| async move {
            rpc.list_workspaces(ctx, garnet_store::WorkspaceFilter::All)
                .await
        })
        .unwrap();
    assert_eq!(ids.len(), 2);
    assert!(ids.iter().all(|entry| entry.reachable));
    assert!(ids.iter().any(|entry| entry.name == "demo"));
    assert!(ids.contains(&fork));

    mounted
        .call_blocking(move |rpc, ctx| async move {
            rpc.switch_workspace(ctx, fork_id, None, None).await
        })
        .unwrap();
    let now = daemon.checkout();
    assert_eq!(daemon.state().workspace, Some(fork_id));
    let entries = daemon
        .connect()
        .call_blocking(|rpc, ctx| async move {
            rpc.list_workspaces(ctx, garnet_store::WorkspaceFilter::All)
                .await
        })
        .unwrap();
    assert_eq!(entries.len(), 2);
    assert!(entries.iter().all(|entry| entry.reachable));
    // A checkout connection belongs to what the mount showed when it was
    // opened. The repository is still the same store's.
    assert_eq!(
        mounted
            .call_blocking(|rpc, ctx| async move { rpc.lock(ctx).await })
            .unwrap_err(),
        ApiError::WorkspaceChanged
    );
    original
        .call_blocking(|rpc, ctx| async move {
            rpc.write_file(ctx, "file".into(), None, ByteBuf::from(vec![1]))
                .await
        })
        .unwrap();

    let mut workspace = daemon.workspace();
    let offline = workspace.load_at_head().block_on().unwrap();
    assert_eq!(offline.op_id(), &original_head);
    let commit = offline
        .store()
        .get_commit(
            offline
                .view()
                .get_wc_commit_id(WorkspaceName::DEFAULT)
                .unwrap(),
        )
        .unwrap();
    let path = RepoPath::from_internal_string("file.txt").unwrap();
    let value = commit
        .tree()
        .path_value(path)
        .block_on()
        .unwrap()
        .into_resolved()
        .unwrap();
    let Some(TreeValue::File { id, .. }) = value else {
        panic!("missing forked file")
    };
    let mut contents = String::new();
    offline
        .store()
        .read_file(path, &id)
        .block_on()
        .unwrap()
        .read_to_string(&mut contents)
        .block_on()
        .unwrap();
    assert_eq!(contents, "forked\n");
    if kernel {
        assert_eq!(
            std::fs::read_to_string(daemon.mount().join("file.txt")).unwrap(),
            contents
        );
    }
    let edited = write_file_in_wc(&mut workspace, "file.txt", "local edit\n").block_on();
    assert_ne!(edited.op_id(), &original_head);
    let pinned = commit.id().hex();
    now.call_blocking(move |rpc, ctx| async move {
        rpc.switch_workspace(ctx, fork_id, None, Some(pinned)).await
    })
    .unwrap();
    let detached = daemon.checkout();
    assert!(daemon.state().detached);
    assert!(matches!(
        detached.call_blocking(|rpc, ctx| async move { rpc.lock(ctx).await }),
        Err(ApiError::Unsupported(_))
    ));
    if kernel {
        assert_eq!(
            std::fs::read_to_string(daemon.mount().join("file.txt")).unwrap(),
            "forked\n"
        );
    }
    detached
        .call_blocking(move |rpc, ctx| async move {
            rpc.switch_workspace(ctx, live_id, None, None).await
        })
        .unwrap();
    assert_eq!(daemon.state().workspace, Some(live_id));
    assert_eq!(
        daemon
            .workspace()
            .load_at_head()
            .block_on()
            .unwrap()
            .op_id(),
        &original_head
    );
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
    for socket in [
        garnet_api::repository_socket_path(&mount),
        garnet_api::checkout_socket_path(&mount),
    ] {
        let socket = std::fs::symlink_metadata(socket).unwrap();
        assert!(socket.file_type().is_socket());
        assert_eq!(socket.permissions().mode() & 0o777, 0o600);
    }
    assert_eq!(std::fs::read_dir(&mount).unwrap().count(), 1);

    let mut workspace = daemon.workspace();
    let path = mount.join("dir/file.txt");
    assert!(!path.exists());
    let repo = write_file_in_wc(&mut workspace, "dir/file.txt", "hello from FUSE\n").block_on();
    let version = repo
        .store()
        .get_commit_async(
            repo.view()
                .get_wc_commit_id(WorkspaceName::DEFAULT)
                .unwrap(),
        )
        .block_on()
        .unwrap();
    let expected_mtime = std::time::UNIX_EPOCH
        + std::time::Duration::from_millis(version.committer().timestamp.timestamp.0 as u64);
    assert_eq!(
        std::fs::metadata(&path).unwrap().modified().unwrap(),
        expected_mtime
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "hello from FUSE\n");
    assert_eq!(std::fs::metadata(&path).unwrap().len(), 16);
    assert_eq!(
        std::fs::read_dir(mount.join("dir"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .file_name(),
        "file.txt",
    );
    let demo = daemon.state().workspace.unwrap();
    let names = daemon
        .connect()
        .call_blocking(move |rpc, ctx| async move {
            rpc.list_workspaces(ctx, garnet_store::WorkspaceFilter::Id(demo))
                .await
        })
        .unwrap();
    assert_eq!(names[0].name, "demo");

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

    let conn = daemon.checkout();
    let checked_out = conn
        .call_blocking(|client, ctx| async move { client.lock(ctx).await })
        .unwrap();
    let root = daemon.connect().info().root_commit_id.clone();
    conn.call_blocking(|client, ctx| async move { client.reset(ctx, root).await })
        .unwrap();
    let base = conn
        .call_blocking(|client, ctx| async move { client.state(ctx).await })
        .unwrap();
    assert_ne!(base.tree, checked_out.tree);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "new checkout\n");
    let snapshot = conn
        .call_blocking(|client, ctx| async move { client.snapshot(ctx).await })
        .unwrap();
    assert_eq!(snapshot, checked_out.tree);
    conn.call_blocking(|client, ctx| async move { client.unlock(ctx).await })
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
    let first = daemon.checkout();
    let second = daemon.checkout();

    // Mutations need the lock.
    let root = daemon.connect().info().root_commit_id.clone();
    let result = first.call_blocking({
        let root = root.clone();
        |client, ctx| async move { client.check_out(ctx, root).await }
    });
    assert_eq!(result.unwrap_err(), ApiError::LockNotHeld);

    first
        .call_blocking(|client, ctx| async move { client.lock(ctx).await })
        .unwrap();
    let waiter = std::thread::spawn(move || {
        second
            .call_blocking(|client, ctx| async move { client.lock(ctx).await })
            .unwrap();
        second
    });
    std::thread::sleep(Duration::from_millis(200));
    assert!(!waiter.is_finished(), "second client got a held lock");

    // Closing the first connection releases its lock.
    drop(first);
    let second = waiter.join().unwrap();
    second
        .call_blocking(|client, ctx| async move { client.check_out(ctx, root).await })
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
    // The mount signs its own commits; this one is to be signed afresh.
    commit.secure_sig = None;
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

    let read = garnet_core::Backend::read_commit(&DaemonBackend::new(conn), &id.commit().into())
        .block_on()
        .unwrap();
    assert_eq!(read.description, "signed\n");
    assert_eq!(
        read.secure_sig.map(|sig| sig.sig),
        Some(signature.into_vec())
    );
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
    let result = garnet_api::client::Client::connect(dir.path());
    assert!(matches!(
        result,
        Err(jj_lib::workspace::WorkspaceLoadError::NoWorkspaceHere(_))
    ));
}
