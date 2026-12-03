//! End-to-end tests that run the `gn` binary against a mount daemon the
//! way a user would.

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::TcpStream;
use std::path::Path;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use garnet_daemon::DaemonConfig;
use garnet_daemon::RunningDaemon;
use jj_lib::config::{ConfigLayer, ConfigSource, StackedConfig};
use jj_lib::settings::UserSettings;

/// A store in a temporary directory and daemons that mount it.
struct Env {
    root: tempfile::TempDir,
    runtime: tokio::runtime::Runtime,
    daemons: Vec<RunningDaemon>,
}

impl Env {
    fn new() -> Self {
        use std::os::unix::fs::PermissionsExt as _;
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("store")).unwrap();
        // Commits must be signed. This stands in for gpg.
        let signer = root.path().join("sign");
        std::fs::write(
            &signer,
            "#!/bin/sh\ncat >/dev/null\necho '-----BEGIN PGP SIGNATURE-----'\necho test\n",
        )
        .unwrap();
        std::fs::set_permissions(&signer, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(
            root.path().join("config.toml"),
            format!(
                "[user]\nname = \"Test\"\nemail = \"test@example.com\"\n\
                 [signing]\nbackend = \"gpg\"\nbehavior = \"force\"\n\
                 [signing.backends.gpg]\nprogram = \"{}\"\n",
                signer.display()
            ),
        )
        .unwrap();
        Self {
            root,
            runtime: tokio::runtime::Runtime::new().unwrap(),
            daemons: Vec::new(),
        }
    }

    /// The settings of the user who runs `gn mount`.
    fn settings(&self) -> UserSettings {
        let text = std::fs::read_to_string(self.root.path().join("config.toml")).unwrap();
        let mut config = StackedConfig::with_defaults();
        config.add_layer(ConfigLayer::parse(ConfigSource::User, &text).unwrap());
        UserSettings::from_config_and_home_dir(config, None).unwrap()
    }

    /// Starts a daemon for `workspace` and returns its mount point.
    fn mount(&mut self, name: &str, workspace: &str) -> PathBuf {
        self.start_daemon(name, workspace, false)
    }

    fn start_daemon(&mut self, name: &str, workspace: &str, kernel_mount: bool) -> PathBuf {
        let mount_point = self.root.path().join(name);
        std::fs::create_dir(&mount_point).unwrap();
        let config = DaemonConfig {
            store_url: format!("file://{}", self.root.path().join("store").display()),
            local_store_url: None,
            workspace_id: (!workspace.is_empty()).then(|| workspace.to_owned()),
            mount_point: mount_point.clone(),
            state_dir: Some(self.root.path().join(format!("{name}-state"))),
            snapshot_idle: Some(Duration::from_millis(100)),
        };
        let settings = self.settings();
        let daemon = self
            .runtime
            .block_on(async {
                if kernel_mount {
                    RunningDaemon::start(config, &settings).await
                } else {
                    RunningDaemon::start_headless(config, &settings).await
                }
            })
            .unwrap();
        self.daemons.push(daemon);
        mount_point
    }

    fn command(&self, cwd: &Path, args: &[&str]) -> std::process::Output {
        self.cli(cwd, args).output().unwrap()
    }

    fn cli(&self, cwd: &Path, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_gn"));
        command
            .current_dir(cwd)
            .args(args)
            .env("GN_CONFIG", self.root.path().join("config.toml"))
            .env("HOME", self.root.path());
        command
    }

    /// Runs `gn` in `cwd` and returns stdout, panicking on failure.
    fn run(&self, cwd: &Path, args: &[&str]) -> String {
        let output = self.command(cwd, args);
        assert!(
            output.status.success(),
            "gn {args:?} failed:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        for daemon in self.daemons.drain(..) {
            daemon.shutdown();
            assert!(self.runtime.block_on(daemon.wait()).is_ok());
        }
    }
}

const DESCRIPTIONS: &[&str] = &["log", "--no-graph", "-T", "description", "-r", "::@"];

struct ChildProcess(Child);

impl Drop for ChildProcess {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn start_web(env: &Env, cwd: &Path, args: &[&str]) -> (ChildProcess, String) {
    let mut server = ChildProcess(
        env.cli(cwd, args)
            .env("TMPDIR", env.root.path())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut stdout = BufReader::new(server.0.stdout.take().unwrap());
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut url = String::new();
        let result = stdout.read_line(&mut url).map(|_| url);
        let _ = sender.send(result);
    });
    let url = receiver
        .recv_timeout(Duration::from_secs(10))
        .expect("server startup timed out")
        .unwrap();
    let addr = url
        .trim()
        .strip_prefix("http://")
        .and_then(|url| url.strip_suffix('/'))
        .unwrap_or_else(|| panic!("bad startup URL: {url:?}"));
    assert!(
        addr.starts_with("127.0.0.1:"),
        "unexpected listener: {addr}"
    );
    (server, addr.to_owned())
}

fn web_get(addr: &str, path: &str) -> String {
    let mut conn = TcpStream::connect(addr).unwrap();
    conn.set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    write!(
        conn,
        "GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut response = String::new();
    conn.read_to_string(&mut response).unwrap();
    assert!(
        response.starts_with("HTTP/1.1 200 OK"),
        "{path}: {response}"
    );
    response
}

#[test]
fn web_browses_the_trunk_and_a_mounted_workspace() {
    use garnet_store::local;
    use garnet_store::op_heads::TRUNK_LOG;
    use jj_lib::backend::{CopyId, TreeValue};
    use jj_lib::merged_tree_builder::MergedTreeBuilder;
    use jj_lib::object_id::ObjectId as _;
    use jj_lib::op_store::RefTarget;
    use jj_lib::ref_name::RefName;
    use jj_lib::repo::Repo as _;
    use jj_lib::repo_path::RepoPathBuf;

    let mut env = Env::new();
    let url = format!("file://{}", env.root.path().join("store").display());
    let state = env.root.path().join("trunk-state");
    let settings = env.settings();
    local::write_repo_dir(&state, &url, TRUNK_LOG).unwrap();
    let id = env.runtime.block_on(async {
        let loader = local::load_repo_loader(&settings, &state).unwrap();
        let repo = loader.load_at_head(None).await.unwrap();
        let parent = repo.store().root_commit();
        let path = RepoPathBuf::from_internal_string("docs/example.txt").unwrap();
        let id = repo
            .store()
            .write_file(&path, &mut &b"Shared content\n"[..])
            .await
            .unwrap();
        let mut tree = MergedTreeBuilder::new(parent.tree());
        tree.set_or_remove(
            path,
            Some(TreeValue::File {
                id,
                executable: false,
                copy_id: CopyId::placeholder(),
            }),
        );
        let mut tx = repo.start_transaction();
        let commit = tx
            .repo_mut()
            .new_commit(vec![parent.id().clone()], tree.write_tree().await.unwrap())
            .set_description("Trunk content")
            .write()
            .await
            .unwrap();
        tx.repo_mut().set_local_bookmark_target(
            RefName::new("main"),
            RefTarget::normal(commit.id().clone()),
        );
        tx.commit("seed trunk").await.unwrap();
        commit.id().hex()
    });

    {
        let (_server, addr) = start_web(&env, env.root.path(), &["web", "--store", &url]);
        let home = web_get(&addr, "/");
        assert!(
            home.contains("Trunk content") && !home.contains("Working copy"),
            "{home}"
        );
        let text = web_get(&addr, &format!("/tree/{id}?path=docs%2Fexample.txt"));
        assert!(text.contains("Shared content"), "{text}");
        assert!(!env.root.path().join("store/workspaces").exists());
    }

    let mount = env.mount("web-mount", "web-test");
    env.run(&mount, &["new", "main", "-m", "Local working copy"]);
    let sub = mount.join("sub");
    std::fs::create_dir(&sub).unwrap();
    let (_server, addr) = start_web(&env, &sub, &["web"]);
    let home = web_get(&addr, "/");
    assert!(
        home.contains("Local working copy") && home.contains("Working copy"),
        "{home}"
    );
    let text = web_get(&addr, &format!("/tree/{id}?path=docs%2Fexample.txt"));
    assert!(text.contains("Shared content"), "{text}");

    env.run(&mount, &["describe", "-m", "New recorded snapshot"]);
    let refreshed = web_get(&addr, "/");
    assert!(refreshed.contains("New recorded snapshot"), "{refreshed}");
}

#[test]
fn everyday_commands_work_headless() {
    everyday_commands(false);
}

#[test]
#[ignore = "requires /dev/fuse, fusermount3, and kernel FUSE-over-io_uring support"]
fn everyday_commands_work_inside_a_kernel_mount() {
    everyday_commands(true);
}

fn everyday_commands(kernel_mount: bool) {
    let mut env = Env::new();
    let mount = env.start_daemon("a", "demo", kernel_mount);

    env.run(&mount, &["describe", "-m", "first"]);
    env.run(&mount, &["new", "-m", "second"]);
    env.run(&mount, &["new", "-m", "third"]);
    assert_eq!(env.run(&mount, DESCRIPTIONS), "third\nsecond\nfirst\n");

    env.run(&mount, &["squash", "-m", "second and third"]);
    assert_eq!(
        env.run(
            &mount,
            &["log", "--no-graph", "-T", "description", "-r", "@-"]
        ),
        "second and third\n"
    );

    env.run(&mount, &["undo"]);
    assert_eq!(env.run(&mount, DESCRIPTIONS), "third\nsecond\nfirst\n");

    let op_log = env.run(
        &mount,
        &["op", "log", "--no-graph", "-T", "description ++ \"\\n\""],
    );
    assert!(op_log.contains("new empty commit"), "{op_log}");
    assert!(op_log.contains("create workspace demo"), "{op_log}");
}

#[test]
fn commands_work_from_a_subdirectory() {
    let mut env = Env::new();
    let mount = env.mount("a", "demo");
    let sub = mount.join("sub/dir");
    std::fs::create_dir_all(&sub).unwrap();
    env.run(&sub, &["describe", "-m", "from below"]);
    assert_eq!(env.run(&mount, DESCRIPTIONS), "from below\n");
    assert_eq!(
        env.run(&sub, &["workspace", "root"]).trim_end(),
        mount.to_str().unwrap()
    );
}

#[test]
#[ignore = "requires /dev/fuse, fusermount3, and kernel FUSE-over-io_uring support"]
fn files_written_in_a_kernel_mount_are_seen_by_commands() {
    let mut env = Env::new();
    let mount = env.start_daemon("a", "demo", true);
    let file = mount.join("hello.txt");
    const SIGNED: &[&str] = &[
        "log",
        "--no-graph",
        "-r",
        "@",
        "-T",
        "if(signature, \"signed\", \"unsigned\")",
    ];

    std::fs::write(&file, "hello\n").unwrap();
    std::fs::create_dir(mount.join("target")).unwrap();
    std::fs::write(mount.join(".gitignore"), "target/\n").unwrap();
    std::fs::write(mount.join("target/out"), "built\n").unwrap();
    let status = env.run(&mount, &["status"]);
    assert!(status.contains("A hello.txt"), "{status}");
    assert!(status.contains("A .gitignore"), "{status}");
    assert!(!status.contains("target"), "{status}");
    env.run(&mount, &["describe", "-m", "add hello"]);
    assert_eq!(env.run(&mount, SIGNED), "signed");

    env.run(&mount, &["new"]);
    std::fs::write(&file, "hello again\n").unwrap();
    let diff = env.run(&mount, &["diff", "--git"]);
    assert!(diff.contains("-hello\n+hello again\n"), "{diff}");

    // Editing the parent snapshots the change, then shows the parent's
    // files; coming back shows the change again. Ignored files stay.
    env.run(&mount, &["prev", "--edit"]);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "hello\n");
    env.run(&mount, &["next", "--edit"]);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "hello again\n");
    assert_eq!(
        std::fs::read_to_string(mount.join("target/out")).unwrap(),
        "built\n"
    );
    assert_eq!(env.run(&mount, SIGNED), "signed");
}

#[test]
fn user_config_path_uses_garnet_namespace() {
    let env = Env::new();
    let root = env.root.path();
    let xdg = root.join("xdg");
    let output = env
        .cli(root, &["config", "path", "--user"])
        .env_remove("GN_CONFIG")
        .env("XDG_CONFIG_HOME", &xdg)
        .env("JJ_CONFIG", root.join("jj.toml"))
        .output()
        .unwrap();
    assert!(output.status.success(), "{:?}", output.stderr);
    assert_eq!(
        Path::new(String::from_utf8_lossy(&output.stdout).trim()),
        xdg.join("gn/config.toml")
    );
}

#[test]
fn default_signing_key_is_ssh_specific() {
    let env = Env::new();
    let get = |args: &[&str]| {
        env.cli(env.root.path(), args)
            .env("GN_CONFIG", "")
            .output()
            .unwrap()
    };
    let key = get(&["config", "get", "signing.key"]);
    assert!(key.status.success());
    assert_eq!(
        String::from_utf8_lossy(&key.stdout).trim(),
        "~/.ssh/id_ed25519.pub"
    );
    let gpg = get(&[
        "--config",
        "signing.backend='gpg'",
        "config",
        "get",
        "signing.key",
    ]);
    assert!(!gpg.status.success());
}

#[test]
fn mount_needs_a_signing_key() {
    let env = Env::new();
    let root = env.root.path();
    let config = root.join("unsigned.toml");
    std::fs::write(
        &config,
        "[user]\nname = \"Test\"\nemail = \"test@example.com\"\n[signing]\nbackend = \"none\"\n",
    )
    .unwrap();
    let url = format!("file://{}", root.join("store").display());
    let output = env
        .cli(root, &["mount", &url, "mounted"])
        .env("GN_CONFIG", &config)
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("signs every commit"), "{stderr}");
}

#[test]
fn commands_refuse_to_write_unsigned_commits() {
    let mut env = Env::new();
    let mount = env.mount("a", "demo");
    let config = env.root.path().join("unsigned.toml");
    std::fs::write(
        &config,
        "[user]\nname = \"Test\"\nemail = \"test@example.com\"\n[signing]\nbackend = \"none\"\n",
    )
    .unwrap();
    let output = env
        .cli(&mount, &["describe", "-m", "unsigned"])
        .env("GN_CONFIG", &config)
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("must be signed"), "{stderr}");
    assert_eq!(env.run(&mount, DESCRIPTIONS), "");
}

#[test]
fn two_mounts_of_one_workspace_share_history() {
    let mut env = Env::new();
    let a = env.mount("a", "shared");
    env.run(&a, &["describe", "-m", "made in a"]);

    // A daemon started later sees what the first mount wrote.
    let b = env.mount("b", "shared");
    assert_eq!(env.run(&b, DESCRIPTIONS), "made in a\n");
}

#[test]
fn workspace_commands_route_heads_by_name() {
    let mut env = Env::new();
    let a = env.mount("a", "first");
    let b = env.mount("b", "second");
    env.run(&a, &["describe", "-m", "first workspace"]);
    env.run(&b, &["describe", "-m", "second workspace"]);
    let list = env.run(&a, &["workspace", "list"]);
    assert_eq!(env.run(&a, &["w", "ls"]), list);
    let entries: Vec<_> = list
        .lines()
        .map(|row| row.split_once('\t').unwrap())
        .collect();
    assert_eq!(
        entries.iter().map(|(_, value)| *value).collect::<Vec<_>>(),
        ["first\treachable", "second\treachable"]
    );
    let colored = env.run(&a, &["--color", "always", "w", "ls"]);
    assert!(colored.contains("\x1b["));
    assert!(entries[0].0.starts_with("@ "));
    assert_eq!(entries[1].0.trim().len(), 8);
    env.run(&a, &["workspace", "switch", entries[1].0.trim()]);
    assert_eq!(env.run(&a, DESCRIPTIONS), "second workspace\n");
    env.run(&a, &["w", "fork", "duplicate"]);
    env.run(&a, &["w", "fork", "local/duplicate"]);
    let duplicate = env.command(&a, &["w", "create", "local/duplicate"]);
    assert!(!duplicate.status.success());
    assert!(
        String::from_utf8_lossy(&duplicate.stderr)
            .contains("Workspace 'local/duplicate' already exists")
    );
    env.run(&a, &["w", "abandon", "duplicate"]);
    assert!(env.run(&a, &["w", "ls"]).contains("local/duplicate"));
    assert!(!env.run(&b, &["w", "ls"]).contains("local/duplicate"));
    env.run(&a, &["workspace", "fork", "local/scratch"]);
    let switched = env.command(&a, &["workspace", "switch", "local/sc"]);
    assert!(switched.status.success());
    assert!(
        String::from_utf8_lossy(&switched.stderr).contains("Switch to workspace local/scratch (")
    );
    env.run(&a, &["describe", "-m", "local change"]);
    assert_eq!(env.run(&a, DESCRIPTIONS), "local change\n");
    env.run(&a, &["diff"]);
    env.run(&a, &["w", "fork", "published"]);
    env.run(&b, &["w", "switch", "pub"]);
    assert_eq!(env.run(&b, DESCRIPTIONS), "local change\n");
    env.run(&a, &["w", "fork", "--from", "fir", "from-first"]);
    env.run(&a, &["w", "abandon", "local/sc"]);
    assert!(!env.run(&a, &["w", "ls"]).contains("local/scratch"));
    env.run(&b, &["w", "switch", "from-f"]);
    assert_eq!(env.run(&b, DESCRIPTIONS), "first workspace\n");
    env.run(&a, &["workspace", "switch", "second"]);
    assert_eq!(env.run(&a, DESCRIPTIONS), "second workspace\n");
}

#[test]
fn empty_mount_create_fork_and_abandon() {
    let mut env = Env::new();
    let mount = env.mount("m", "");
    assert_eq!(env.run(&mount, &["w", "ls"]), "");
    assert!(
        !env.command(&mount, &["describe", "-m", "no workspace"])
            .status
            .success()
    );
    env.run(&mount, &["w", "create", "feature"]);
    env.run(&mount, &["describe", "-m", "original"]);
    env.run(&mount, &["w", "fork", "feature-copy"]);
    assert!(
        !env.command(&mount, &["w", "switch", "feat"])
            .status
            .success()
    );
    env.run(&mount, &["w", "switch", "feature-c"]);
    assert_eq!(env.run(&mount, DESCRIPTIONS), "original\n");
    env.run(&mount, &["describe", "-m", "independent"]);
    env.run(&mount, &["w", "abandon"]);
    let log = env.command(&mount, &["log"]);
    assert_eq!(
        String::from_utf8_lossy(&log.stderr).trim(),
        "Note: no workspace selected."
    );
    assert_eq!(log.status.code(), Some(1));
    assert!(!env.run(&mount, &["w", "ls"]).contains("feature-copy"));
    env.run(&mount, &["w", "switch", "feat"]);
    assert_eq!(env.run(&mount, DESCRIPTIONS), "original\n");
    env.run(&mount, &["w", "create", "from-trunk"]);
    assert_eq!(env.run(&mount, DESCRIPTIONS), "");
}

#[test]
fn a_directory_without_a_daemon_is_not_a_repo() {
    let env = Env::new();
    let dir = env.root.path().join("plain");
    std::fs::create_dir(&dir).unwrap();
    let output = env.command(&dir, &["status"]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("There is no Garnet repo"), "{stderr}");
}

#[test]
fn web_in_a_git_directory_suggests_mounting_a_workspace() {
    let env = Env::new();
    std::fs::create_dir(env.root.path().join(".git")).unwrap();
    let output = env.command(env.root.path(), &["web"]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("gn mount <STORE_URL> <MOUNT_POINT>"),
        "{stderr}"
    );
    assert!(!stderr.contains("gn git init"), "{stderr}");
}

#[test]
fn mount_reports_an_invalid_mount_point() {
    let env = Env::new();
    let root = env.root.path();
    std::fs::write(root.join("not-a-directory"), "").unwrap();
    let url = format!("file://{}", root.join("store").display());
    let output = env.command(root, &["mount", &url, "not-a-directory"]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("Cannot create mount point"), "{stderr}");
}

#[test]
#[ignore = "requires /dev/fuse, fusermount3, and kernel FUSE-over-io_uring support"]
fn mount_command_serves_until_interrupted() {
    use nix::sys::signal::{Signal, kill};
    use nix::unistd::Pid;

    let env = Env::new();
    let root = env.root.path();
    let url = format!("file://{}", root.join("store").display());
    let mut process = ChildProcess(
        env.cli(root, &["mount", &url, "mounted", "--state-dir", "state"])
            .spawn()
            .unwrap(),
    );
    let mount = root.join("mounted");
    let socket = garnet_api::socket_path(&mount);
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !socket.exists() {
        assert_eq!(
            process.0.try_wait().unwrap(),
            None,
            "mount exited before serving"
        );
        assert!(
            std::time::Instant::now() < deadline,
            "mount startup timed out"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(env.run(&mount, &["w", "ls"]), "");
    assert!(std::fs::write(mount.join("file"), "no workspace").is_err());
    env.run(&mount, &["w", "create", "test-mount"]);
    std::fs::write(mount.join("file"), "attached").unwrap();
    env.run(&mount, &["w", "abandon"]);
    assert!(!mount.join("file").exists());
    assert!(std::fs::write(mount.join("file"), "unattached").is_err());
    kill(
        Pid::from_raw(process.0.id().try_into().unwrap()),
        Signal::SIGINT,
    )
    .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(status) = process.0.try_wait().unwrap() {
            assert!(
                status.success(),
                "mount did not shut down cleanly: {status}"
            );
            break;
        }
        assert!(std::time::Instant::now() < deadline, "unmount timed out");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!socket.exists());
}

#[test]
fn git_sync_uses_direct_urls_and_independent_tracking() {
    let mut env = Env::new();
    let mount = env.mount("a", "demo");
    let git = |dir: &Path, args: &[&str]| {
        let output = Command::new("git")
            .current_dir(dir)
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    for name in ["one", "two"] {
        let path = env.root.path().join(name);
        std::fs::create_dir(&path).unwrap();
        git(&path, &["init", "-q", "-b", name]);
        git(&path, &["commit", "-qm", name, "--allow-empty"]);
        env.run(
            &mount,
            &[
                "git",
                "fetch",
                "--remote",
                url::Url::from_directory_path(&path).unwrap().as_str(),
            ],
        );
    }
    let bookmarks = env.run(&mount, &["bookmark", "list"]);
    assert!(
        bookmarks.contains("one:") && bookmarks.contains("two:"),
        "{bookmarks}"
    );
    let dest = env.root.path().join("destination.git");
    git(
        env.root.path(),
        &["init", "--bare", "-q", dest.to_str().unwrap()],
    );
    env.run(
        &mount,
        &[
            "git",
            "push",
            "--remote",
            dest.to_str().unwrap(),
            "--bookmark",
            "one",
        ],
    );
    assert_eq!(
        git(&dest, &["rev-parse", "one"]),
        git(&env.root.path().join("one"), &["rev-parse", "HEAD"])
    );
    assert!(!env.command(&mount, &["git", "fetch"]).status.success());
    assert!(
        !env.command(&mount, &["git", "remote", "list"])
            .status
            .success()
    );
    assert!(!env.root.path().join("store/git/remotes").exists());
}

#[test]
fn acl_show_reports_no_restrictions_without_owner_files() {
    let mut env = Env::new();
    let mount = env.mount("a", "demo");
    assert_eq!(
        env.run(&mount, &["acl", "show"]),
        "everyone: read write create own\n"
    );
    assert_eq!(
        env.run(&mount, &["acl", "show", "not/there/yet"]),
        "everyone: read write create own\n"
    );
}

#[test]
#[ignore = "requires /dev/fuse, fusermount3, and kernel FUSE-over-io_uring support"]
fn acl_show_applies_owner_files_from_the_root_down() {
    const ALICE: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIIqI4910CfGV/VLbLTy6XXLKZwm/HZQSG/N0iAG0D29c";
    const BOB: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIIE5dw6ofRdfVqNUZsNMfszLjYqRtO43ol32D1uPybOU";
    let mut env = Env::new();
    let mount = env.start_daemon("a", "demo", true);

    std::fs::write(
        mount.join(".owner"),
        format!("restrict * own\ngrant \"{ALICE}\" own name=alice\n"),
    )
    .unwrap();
    std::fs::create_dir_all(mount.join("src/vault")).unwrap();
    std::fs::write(mount.join("src/lib.rs"), "").unwrap();
    std::fs::write(mount.join("src/.owner"), "").unwrap();
    std::fs::write(
        mount.join("src/vault/.owner"),
        format!("restrict * read write create\ngrant \"{BOB} bob@example.com\" read\n"),
    )
    .unwrap();

    let root = format!("everyone: read write create\n{ALICE}: read write create own\n");
    assert_eq!(env.run(&mount, &["acl", "show"]), root);
    // An empty file changes nothing, and a file has its directory's access.
    assert_eq!(env.run(&mount, &["acl", "show", "src"]), root);
    assert_eq!(env.run(&mount, &["acl", "show", "src/lib.rs"]), root);
    assert_eq!(
        env.run(&mount, &["acl", "show", "src/vault/deeper"]),
        format!("everyone: none\n{BOB}: read\n{ALICE}: own\n")
    );
    // Paths are relative to the current directory.
    assert_eq!(
        env.run(&mount.join("src"), &["acl", "show", "vault"]),
        format!("everyone: none\n{BOB}: read\n{ALICE}: own\n")
    );
    // The parent revision has no files yet.
    env.run(&mount, &["new"]);
    assert_eq!(
        env.run(&mount, &["acl", "show", "-r", "@--", "src/vault"]),
        "everyone: read write create own\n"
    );

    std::fs::write(mount.join("src/.owner"), "grant * everything\n").unwrap();
    let output = env.command(&mount, &["acl", "show", "src/vault"]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("Invalid 'src/.owner'"), "{stderr}");
    assert!(
        stderr.contains("Unknown permission 'everything'"),
        "{stderr}"
    );
}
