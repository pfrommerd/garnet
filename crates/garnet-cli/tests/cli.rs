//! End-to-end tests that run the `garnet` binary against a mount daemon the
//! way a user would.

use std::path::Path;
use std::path::PathBuf;
use std::process::Command;

use garnet_daemon::DaemonConfig;
use garnet_daemon::RunningDaemon;

/// A store in a temporary directory and daemons that mount it.
struct Env {
    root: tempfile::TempDir,
    runtime: tokio::runtime::Runtime,
    daemons: Vec<RunningDaemon>,
}

impl Env {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("store")).unwrap();
        std::fs::write(
            root.path().join("config.toml"),
            "[user]\nname = \"Test\"\nemail = \"test@example.com\"\n",
        )
        .unwrap();
        Self {
            root,
            runtime: tokio::runtime::Runtime::new().unwrap(),
            daemons: Vec::new(),
        }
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
            workspace_id: Some(workspace.to_owned()),
            mount_point: mount_point.clone(),
            state_dir: Some(self.root.path().join(format!("{name}-state"))),
        };
        let settings = garnet_daemon::default_settings().unwrap();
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
        Command::new(env!("CARGO_BIN_EXE_garnet"))
            .current_dir(cwd)
            .args(args)
            .env("JJ_CONFIG", self.root.path().join("config.toml"))
            .env("HOME", self.root.path())
            .output()
            .unwrap()
    }

    /// Runs `garnet` in `cwd` and returns stdout, panicking on failure.
    fn run(&self, cwd: &Path, args: &[&str]) -> String {
        let output = self.command(cwd, args);
        assert!(
            output.status.success(),
            "garnet {args:?} failed:\n{}\n{}",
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
fn two_mounts_of_one_workspace_share_history() {
    let mut env = Env::new();
    let a = env.mount("a", "shared");
    env.run(&a, &["describe", "-m", "made in a"]);

    // A daemon started later sees what the first mount wrote.
    let b = env.mount("b", "shared");
    assert_eq!(env.run(&b, DESCRIPTIONS), "made in a\n");
}

#[test]
fn a_directory_without_a_daemon_is_not_a_repo() {
    let env = Env::new();
    let dir = env.root.path().join("plain");
    std::fs::create_dir(&dir).unwrap();
    let output = env.command(&dir, &["status"]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("There is no garnet repo"), "{stderr}");
}

#[test]
fn git_remotes_are_managed_inside_a_mount() {
    let mut env = Env::new();
    let mount = env.mount("a", "demo");
    env.run(
        &mount,
        &["git", "remote", "add", "origin", "/somewhere/repo.git"],
    );
    assert_eq!(
        env.run(&mount, &["git", "remote", "list"]),
        "origin /somewhere/repo.git\n"
    );
}
