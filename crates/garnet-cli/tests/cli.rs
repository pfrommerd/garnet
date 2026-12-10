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
        self.start_daemon_with_store(
            name,
            workspace,
            kernel_mount,
            format!("file://{}", self.root.path().join("store").display()),
        )
    }

    fn start_daemon_with_store(
        &mut self,
        name: &str,
        workspace: &str,
        kernel_mount: bool,
        store_url: String,
    ) -> PathBuf {
        let mount_point = self.root.path().join(name);
        std::fs::create_dir(&mount_point).unwrap();
        let config = DaemonConfig {
            store_url,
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

fn post_response(addr: &str, path: &str, fields: &[(&str, &str)]) -> String {
    let body = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(fields.iter().copied())
        .finish();
    let mut conn = TcpStream::connect(addr).unwrap();
    write!(conn,"POST {path} HTTP/1.1\r\nHost: {addr}\r\nOrigin: http://{addr}\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
    let mut response = String::new();
    conn.read_to_string(&mut response).unwrap();
    response
}

fn post_form(addr: &str, path: &str, fields: &[(&str, &str)]) -> String {
    let response = post_response(addr, path, fields);
    assert!(response.starts_with("HTTP/1.1 303"), "{response}");
    response
        .lines()
        .find_map(|line| {
            line.split_once(": ")
                .filter(|(name, _)| name.eq_ignore_ascii_case("location"))
                .map(|(_, v)| v.to_owned())
        })
        .unwrap()
}

#[test]
fn web_and_cli_use_the_same_agent_profiles() {
    use garnet_store::local;
    use jj_lib::backend::{CopyId, TreeValue};
    use jj_lib::merged_tree_builder::MergedTreeBuilder;
    use jj_lib::object_id::ObjectId as _;
    use jj_lib::op_store::RefTarget;
    use jj_lib::ref_name::{RefName, WorkspaceName};
    use jj_lib::repo::Repo as _;
    use jj_lib::repo_path::RepoPathBuf;

    let env = Env::new();
    let cwd = env.root.path();
    let url = format!("file://{}", cwd.join("store").display());
    env.run(cwd, &["-S", &url, "workspace", "create", "agents-test"]);
    let entries = env.run(cwd, &["-S", &url, "workspace", "list", "--full"]);
    let ws = entries
        .split('\t')
        .next()
        .unwrap()
        .trim_start_matches(['@', ' ']);
    let state = cwd.join("agent-state");
    local::write_repo_dir(&state, &url, &garnet_store::op_heads::workspace_log(ws)).unwrap();
    let id = env.runtime.block_on(async {
        let loader = local::load_repo_loader(&env.settings(), &state).unwrap();
        let repo = loader.load_at_head(None).await.unwrap();
        let root = repo.store().root_commit();
        let mut tree = MergedTreeBuilder::new(root.tree());
        let path = RepoPathBuf::from_internal_string(".agents/builder/info.kdl").unwrap();
        let mut bytes = &b"name \"Build Bot\"\nemail \"bot@example.org\"\nkind \"machine\"\n"[..];
        let id = repo.store().write_file(&path, &mut bytes).await.unwrap();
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
            .new_commit(vec![root.id().clone()], tree.write_tree().await.unwrap())
            .set_description(
                "Add builder profile\n\nCo-authored-by: Recorded Builder <bot@example.org>\n",
            )
            .write()
            .await
            .unwrap();
        tx.repo_mut()
            .set_wc_commit(WorkspaceName::DEFAULT.to_owned(), commit.id().clone())
            .unwrap();
        tx.repo_mut().set_local_bookmark_target(
            RefName::new("main"),
            RefTarget::normal(commit.id().clone()),
        );
        tx.commit("add agent").await.unwrap();
        commit.id().hex()
    });

    let agents = |args: &[&str]| {
        let mut command = vec!["-S", url.as_str(), "-W", ws];
        command.extend_from_slice(args);
        env.run(cwd, &command)
    };
    let listing = agents(&["a"]);
    assert!(listing.contains("builder  Build Bot <bot@example.org>  machine"));
    assert_eq!(listing, agents(&["agents", "list", "-r", "main"]));
    assert_eq!(listing, agents(&["agents", "show", "builder", "-r", &id]));
    assert!(agents(&["a", "-r", "root()"]).is_empty());
    let missing = env.command(cwd, &["-S", &url, "-W", ws, "a", "show", "build"]);
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("No agent with that username"));

    let (_server, addr) = start_web(&env, cwd, &["-S", &url, "-W", ws, "web"]);
    let roster = web_get(&addr, &format!("/agents/{id}"));
    assert!(roster.contains("Build Bot") && roster.contains("bot@example.org"));
    let history = web_get(&addr, &format!("/history/{id}"));
    assert!(history.contains("Add builder profile") && history.contains(">builder</span>"));
}

#[test]
fn web_browses_a_store_and_a_mounted_workspace() {
    use garnet_store::local;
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
    {
        let (_server, addr) = start_web(&env, env.root.path(), &["web", "--store", &url]);
        assert!(!web_get(&addr, "/").contains("Directory contents"));
        let issues = web_get(&addr, "/issues");
        assert!(issues.contains("Create Issue") && issues.contains("disabled=\"disabled\""));
        let created = post_form(
            &addr,
            "/selector",
            &[
                ("action", "create"),
                ("name", "trunk"),
                ("workspace", ""),
                ("target", ""),
                ("destination", "/"),
            ],
        );
        assert!(web_get(&addr, &created).contains("Directory contents"));
    }
    let entries = env.run(env.root.path(), &["-S", &url, "w", "l", "--full"]);
    let ws = entries
        .split('\t')
        .next()
        .unwrap()
        .trim_start_matches(['@', ' ']);
    local::write_repo_dir(&state, &url, &garnet_store::op_heads::workspace_log(ws)).unwrap();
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
        tx.repo_mut()
            .set_wc_commit(
                jj_lib::ref_name::WorkspaceName::DEFAULT.to_owned(),
                commit.id().clone(),
            )
            .unwrap();
        tx.commit("seed workspace").await.unwrap();
        commit.id().hex()
    });

    {
        let (_server, bound) = start_web(
            &env,
            env.root.path(),
            &[
                "web",
                "--store",
                &url,
                "--workspace",
                ws,
                "--ip",
                "0.0.0.0",
                "--host",
                "localhost",
            ],
        );
        assert!(bound.starts_with("localhost:"));
        let addr = bound;
        let home = web_get(&addr, "/");
        assert!(
            home.contains("Trunk content") && home.contains("Working copy"),
            "{home}"
        );
        let text = web_get(&addr, &format!("/tree/{id}/docs/example.txt"));
        assert!(text.contains("Shared content"), "{text}");
        // A pinned edit amends main; the previous commit object stays readable.
        let saved = post_form(
            &addr,
            "/files/save",
            &[
                ("workspace", ws),
                ("base", &id),
                ("reference", &id),
                ("path", "docs/example.txt"),
                ("markdown", "Updated in browser\n"),
            ],
        );
        assert!(web_get(&addr, &saved).contains("Updated in browser"));
        assert!(web_get(&addr, &format!("/tree/{id}/docs/example.txt")).contains("Shared content"));
        let updated = url::Url::parse(&format!("http://{addr}{saved}")).unwrap();
        let pinned = updated.path_segments().unwrap().nth(1).unwrap();
        assert!(
            web_get(&addr, &format!("/tree/{pinned}/docs/example.txt"))
                .contains("Updated in browser")
        );
        let issue_cmd = |args: &[&str]| {
            let mut argv = vec!["--store", url.as_str(), "-W", ws, "i"];
            argv.extend_from_slice(args);
            env.run(env.root.path(), &argv)
        };
        let created = issue_cmd(&[
            "n",
            "-r",
            pinned,
            "--title",
            "Parser glitch",
            "--tag",
            "backend",
        ]);
        let mut fields = created.split_whitespace();
        let issue = fields.next().unwrap();
        let first = fields.next().unwrap();
        let edited = issue_cmd(&["e", "-r", first, &issue[..8], "--body", "Description"]);
        let base = edited.split_whitespace().nth(1).unwrap();
        let mut detail = format!("/issues/{base}?workspace={ws}&id={issue}");
        let list_files = |revision: &str| {
            env.run(
                env.root.path(),
                &["--store", &url, "-W", ws, "file", "list", "-r", revision],
            )
        };
        let show = |revision: &str, path: &str| {
            env.run(
                env.root.path(),
                &[
                    "--store", &url, "-W", ws, "file", "show", "-r", revision, path,
                ],
            )
        };
        let issue_folder = format!(".issues/{issue}/");
        let issue_file = format!("{issue_folder}info.md");
        let comment_prefix = format!("{issue_folder}comment_");
        assert_eq!(
            list_files(base)
                .lines()
                .filter(|path| path.starts_with(".issues/"))
                .collect::<Vec<_>>(),
            [issue_file.as_str()]
        );
        let mut initial_comment_path = None;
        let mut revision = String::new();
        for action in ["comment", "edit-comment", "close", "delete"] {
            let page = web_get(&addr, &detail);
            let url = url::Url::parse(&format!("http://{addr}{detail}")).unwrap();
            let params: std::collections::HashMap<_, _> = url.query_pairs().collect();
            let base = url.path_segments().unwrap().nth(1).unwrap();
            let issue = &params["id"];
            assert_ne!(base, &id);
            if matches!(action, "edit-comment" | "close") {
                let files = list_files(base);
                let comments: Vec<_> = files
                    .lines()
                    .filter(|p| p.starts_with(&comment_prefix))
                    .collect();
                assert_eq!(comments.len(), 1, "{files}");
                assert!(comments[0].ends_with(".md"));
                if let Some(original) = &initial_comment_path {
                    assert_eq!(original, comments[0]);
                } else {
                    initial_comment_path = Some(comments[0].to_owned());
                }
                assert!(show(base, &issue_file).ends_with("Description"));
                let comment = show(base, comments[0]);
                assert!(comment.starts_with("---\nauthor:") && comment.contains("\n---\n\n"));
            }
            if action == "close" {
                assert!(page.contains("Discussion needle") && page.contains("(edited)"));
                assert!(!page.contains("edited by ") && !page.contains("committed by "));
            }
            if action == "delete" {
                assert!(page.contains("Reopen issue"));
                let shown = issue_cmd(&["s", "-r", base, &issue[..8]]);
                assert!(shown.contains("Discussion needle") && shown.contains("(edited)"));
                assert!(
                    issue_cmd(&["l", "-r", base, "status:closed", "tag:backend", "needle"])
                        .contains("Parser glitch")
                );
                assert!(issue_cmd(&["l", "-r", base, "Description"]).contains("Parser glitch"));
                let search = format!(
                    "/search?workspace={ws}&from={base}&q=type%3Aissue+status%3Aclosed+tag%3Abackend+needle"
                );
                let mut result = web_get(&addr, &search);
                for _ in 0..50 {
                    if !result.contains("Indexing this revision.") {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                    result = web_get(&addr, &search);
                }
                assert!(
                    result.contains("Parser glitch")
                        && result.contains("#comment-1")
                        && result.contains("data-search-runs=\"11:6\">Discussion needle"),
                    "{result}"
                );
                let files = web_get(
                    &addr,
                    &search.replace("type%3Aissue+status%3Aclosed+tag%3Abackend", "type%3Afile"),
                );
                assert!(files.contains("No matches."));
                // File matches render as highlighted source excerpts, one card per file.
                let hits = web_get(
                    &addr,
                    &search.replace(
                        "type%3Aissue+status%3Aclosed+tag%3Abackend+needle",
                        "type%3Afile+Updated",
                    ),
                );
                let card = hits
                    .split_once("class=\"panel search-hit\"")
                    .unwrap_or_else(|| panic!("{hits}"))
                    .1;
                assert!(
                    card.contains(">docs/example.txt</a>") && card.contains("1 match<"),
                    "{card}"
                );
                assert!(
                    card.contains("data-source-path=\"docs/example.txt\"")
                        && card.contains(
                            "<template data-version=\"new\">Updated in browser</template>"
                        )
                );
                assert!(card.contains("<li class=\"match\">") && card.contains("view=code#L1\""));
                assert!(
                    card.contains(
                        "data-new=\"0\" data-search-runs=\"0:7\">Updated in browser</code>"
                    ),
                    "{card}"
                );
                revision = base.to_string();
            }
            detail = post_form(
                &addr,
                "/issues",
                &[
                    ("workspace", ws),
                    ("base", base),
                    ("reference", base),
                    ("id", issue),
                    ("action", action),
                    ("comment_index", "0"),
                    (
                        "markdown",
                        if action == "edit-comment" {
                            "Discussion needle"
                        } else {
                            "Initial comment"
                        },
                    ),
                ],
            );
        }
        let deleted = url::Url::parse(&format!("http://{addr}{detail}")).unwrap();
        let files = list_files(deleted.path_segments().unwrap().nth(1).unwrap());
        assert!(!files.lines().any(|p| p.starts_with(&issue_folder)));
        assert!(web_get(&addr, &detail).contains("No matching issues."));
        assert!(
            web_get(&addr, &format!("/issues?workspace={ws}&ref={revision}"))
                .contains("Parser glitch")
        );
        assert!(
            web_get(&addr, &format!("/issues?workspace={ws}&ref=local%3Amain"))
                .contains("No matching issues.")
        );
        assert!(!env.root.path().join("store/trunk").exists());
    }

    env.run(
        env.root.path(),
        &["-S", &url, "w", "fork", "web-test", "--from", ws],
    );
    let mount = env.mount("web-mount", "web-test");
    env.run(&mount, &["new", "main", "-m", "Local working copy"]);
    let sub = mount.join("sub");
    std::fs::create_dir(&sub).unwrap();
    let (_server, addr) = start_web(&env, &sub, &["web"]);
    assert!(addr.starts_with("127.0.0.1:"));
    let home = web_get(&addr, "/");
    assert!(home.contains("<title>Garnet · Browse</title>"));
    let trunk = web_get(&addr, &format!("/?workspace={ws}&ref=local%3Amain"));
    assert!(trunk.contains("Trunk content") && !trunk.contains("Local working copy"));
    let mounted_key = home
        .split_once("data-current=\"")
        .unwrap()
        .1
        .split('"')
        .next()
        .unwrap();
    // Editing main updates the mounted descendant without switching away from it.
    let main = env.run(
        &mount,
        &["log", "--no-graph", "-r", "main", "-T", "commit_id"],
    );
    let change = || env.run(&mount, &["log", "--no-graph", "-r", "@", "-T", "change_id"]);
    let before = change();
    let location = post_form(
        &addr,
        "/files/save",
        &[
            ("workspace", mounted_key),
            ("base", main.trim()),
            ("reference", "local:main"),
            ("path", "docs/example.txt"),
            ("markdown", "Inherited edit\n"),
            ("expected_descendants", "1"),
        ],
    );
    assert!(web_get(&addr, &location).contains("Inherited edit"));
    assert_eq!(change(), before);
    assert!(
        env.run(&mount, &["file", "show", "docs/example.txt"])
            .contains("Inherited edit")
    );
    let bookmarked = post_form(
        &addr,
        "/selector",
        &[
            ("action", "bookmark"),
            ("name", "historical"),
            ("workspace", mounted_key),
            ("target", &id),
            ("destination", "/"),
        ],
    );
    let duplicate = post_response(
        &addr,
        "/selector",
        &[
            ("action", "bookmark"),
            ("name", "historical"),
            ("workspace", mounted_key),
            ("target", &id),
            ("destination", "/"),
        ],
    );
    assert!(duplicate.starts_with("HTTP/1.1 400") && duplicate.contains("Bookmark already exists"));
    assert!(bookmarked.contains("/historical"));
    assert!(
        web_get(
            &addr,
            &format!("/workspace-revisions?workspace={mounted_key}")
        )
        .contains("/historical")
    );
    assert!(
        !web_get(&addr, &format!("/workspace-revisions?workspace={ws}")).contains("/historical")
    );
    assert!(web_get(&addr, &bookmarked).contains("Trunk content"));
    let forked = post_form(
        &addr,
        "/selector",
        &[
            ("action", "fork"),
            ("name", "from-selector"),
            ("workspace", ws),
            ("target", ""),
            ("destination", "/"),
        ],
    );
    assert!(web_get(&addr, &forked).contains("Trunk content"));
    assert!(web_get(&addr, "/").contains("Local working copy"));
    let historical = web_get(&addr, &format!("/?ref={id}"));
    assert!(historical.contains("Trunk content") && !historical.contains("Local working copy"));
    env.run(&mount, &["w", "fork", "other-workspace", "--from", ws]);
    let other = env.mount("web-other", "other-workspace");
    env.run(
        &other,
        &["new", "main", "-m", "Different workspace contents"],
    );
    let overridden = env.run(
        &mount,
        &[
            "-W",
            "other-workspace",
            "log",
            "--no-graph",
            "-r",
            "@",
            "-T",
            "description",
        ],
    );
    assert!(overridden.contains("Different workspace contents"));
    let catalog = web_get(&addr, "/");
    let option = catalog.split_once(">other-workspace</a>").unwrap().0;
    let other_url = option
        .rsplit_once("href=\"")
        .unwrap()
        .1
        .split('"')
        .next()
        .unwrap();
    assert!(other_url.starts_with("/tree/"));
    assert!(web_get(&addr, &other_url).contains("Different workspace contents"));
    let (_direct, direct_addr) = start_web(&env, env.root.path(), &["web", "--store", &url]);
    assert!(web_get(&direct_addr, &other_url).contains("Different workspace contents"));
    assert!(
        home.contains("Local working copy") && home.contains("Working copy"),
        "{home}"
    );
    let text = web_get(&addr, &format!("/tree/{id}/docs/example.txt"));
    assert!(text.contains("Shared content"), "{text}");

    env.run(&mount, &["describe", "-m", "New recorded snapshot"]);
    let refreshed = web_get(&addr, "/");
    assert!(refreshed.contains("New recorded snapshot"), "{refreshed}");
    let created = env.run(
        &mount,
        &["issue", "new", "--title", "Mounted issue", "--tag", "mount"],
    );
    let issue = created.split_whitespace().next().unwrap();
    env.run(&mount, &["i", "close", issue]);
    assert!(
        env.run(&mount, &["issue", "list", "status:closed", "tag:mount"])
            .contains("Mounted issue")
    );
    env.run(&mount, &["i", "reopen", issue]);
    env.run(&mount, &["i", "delete", "--yes", issue]);
    assert!(!env.run(&mount, &["i", "l"]).contains(issue));
}

#[test]
fn web_working_copy_actions_and_empty_history() {
    let mut env = Env::new();
    let url = format!("file://{}", env.root.path().join("store").display());
    for mounted in [false, true] {
        let name = if mounted { "mounted" } else { "direct" };
        let cwd = if mounted {
            env.mount("wc-actions", name)
        } else {
            env.run(env.root.path(), &["-S", &url, "workspace", "create", name]);
            env.root.path().to_owned()
        };
        let run = |args: &[&str]| {
            let mut cmd = if mounted {
                vec![]
            } else {
                vec!["-S", url.as_str(), "-W", name]
            };
            cmd.extend_from_slice(args);
            env.run(&cwd, &cmd)
        };
        let log =
            |rev: &str, template: &str| run(&["log", "--no-graph", "-r", rev, "-T", template]);
        let ws = run(&["workspace", "list", "--full"])
            .lines()
            .find(|line| line.starts_with('@'))
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .to_owned();
        let (_web, addr) = if mounted {
            start_web(&env, &cwd, &["web"])
        } else {
            start_web(&env, &cwd, &["-S", &url, "-W", name, "web"])
        };
        let working = log("@", "commit_id");
        let root = log("root()", "commit_id");
        let history = web_get(&addr, &format!("/history/{ws}"));
        assert!(
            history.contains("Working copy")
                && history.contains(&format!("/commit/{working}"))
                && history.contains("Beginning of history")
        );
        let current_page = web_get(&addr, &format!("/tree/{ws}"));
        assert!(current_page.contains("popovertarget=\"wc-actions\""));
        assert!(current_page.contains(">Working Copy ▾</button>"));
        let current_menu = current_page
            .split_once("action=\"/working-copy\"")
            .unwrap()
            .1;
        let current_menu = current_menu.split_once("</form>").unwrap().0;
        assert!(
            current_menu.contains("value=\"new\"")
                && current_menu.contains(">Start a fresh commit here<")
        );
        assert!(
            !current_menu.contains("value=\"switch\"")
                && !current_menu.contains("value=\"rebase\"")
        );
        let action = |action, expected, target| {
            post_response(
                &addr,
                "/working-copy",
                &[
                    ("workspace", ws.as_str()),
                    ("action", action),
                    ("expected", expected),
                    ("target", target),
                ],
            )
        };
        let response = action("new", &working, &working);
        assert!(response.starts_with("HTTP/1.1 303"), "{response}");
        assert_eq!(log("@-", "commit_id"), working);
        assert!(action("new", &working, &working).contains("Working copy changed"));
        let working = log("@", "commit_id");
        let other_page = web_get(&addr, &format!("/tree/{root}?workspace={ws}"));
        assert!(other_page.contains("popovertarget=\"wc-actions\""));
        assert!(other_page.contains(">Make Working Copy ▾</button>"));
        let other_menu = other_page.split_once("action=\"/working-copy\"").unwrap().1;
        let other_menu = other_menu.split_once("</form>").unwrap().0;
        for (value, label) in [
            ("switch", "Switch"),
            ("new", "Start a fresh commit here"),
            ("rebase", "Rebase"),
        ] {
            assert!(other_menu.contains(&format!("value=\"{value}\"")));
            assert!(other_menu.contains(&format!(">{label}<")));
        }
        assert!(action("new", &working, &root).starts_with("HTTP/1.1 303"));
        assert_eq!(log("@-", "commit_id"), root);
        let working = log("@", "commit_id");
        run(&["bookmark", "create", "base", "-r", "@"]);
        assert!(action("new", &working, &root).starts_with("HTTP/1.1 303"));
        let issue = run(&["issue", "new", "--title", "Preserve my file"]);
        let file = format!(".issues/{}/info.md", issue.split_whitespace().next().unwrap());
        let contents = run(&["file", "show", "-r", "@", &file]);
        run(&["describe", "-m", "keep my change"]);
        let before = log("@", "commit_id");
        let change = log("@", "change_id");
        assert!(action("rebase", &before, &working).starts_with("HTTP/1.1 303"));
        assert_eq!(log("@-", "commit_id"), working);
        assert_eq!(log("@", "change_id"), change);
        assert_eq!(run(&["file", "show", "-r", "@", &file]), contents);
        assert_eq!(log("@", "description.first_line()"), "keep my change");
        let rebased = log("@", "commit_id");
        assert!(action("switch", &before, &working).contains("Working copy changed"));
        assert!(action("switch", &rebased, &working).starts_with("HTTP/1.1 303"));
        assert_eq!(log("@", "commit_id"), working);
        assert!(action("rebase", &working, &rebased).contains("descendant"));
    }
}

#[test]
fn everyday_commands_work_headless() {
    everyday_commands(false);
}

#[test]
fn cli_amendments_refresh_the_author_date() {
    let mut env = Env::new();
    let mount = env.mount("a", "demo");
    let log = |template| env.run(&mount, &["log", "--no-graph", "-r", "@", "-T", template]);
    let assert_refreshed = || {
        let authored = log("author.timestamp()");
        assert_eq!(authored, log("committer.timestamp()"));
        assert!(!authored.starts_with("2000-01-01"));
    };
    let set_old_date = || {
        env.run(
            &mount,
            &["metaedit", "--author-timestamp", "2000-01-01T00:00:00Z"],
        );
        assert!(log("author.timestamp()").starts_with("2000-01-01"));
    };
    env.run(&mount, &["describe", "-m", "Original description"]);
    set_old_date();
    env.run(&mount, &["describe", "-m", "Amended description"]);
    assert_refreshed();
    assert_eq!(log("author.email()"), "test@example.com");

    set_old_date();
    env.run(&mount, &["metaedit", "--author", "Alice <alice@example.org>"]);
    assert_refreshed();
    assert_eq!(log("author.email()"), "alice@example.org");
}

#[test]
fn parallel_split_keeps_bookmark_on_selected_commit_and_reparents_child() {
    let mut env = Env::new();
    let mount = env.mount("a", "demo");
    env.run(&mount, &["describe", "-m", "remaining"]);
    env.run(&mount, &["bookmark", "create", "topic", "-r", "@"]);
    env.run(&mount, &["new", "-m", "child"]);
    env.run(
        &mount,
        &[
            "split",
            "--parallel",
            "-r",
            "topic",
            "-m",
            "selected",
            "all()",
        ],
    );
    let descriptions = |revs| {
        env.run(
            &mount,
            &["log", "--no-graph", "-T", "description", "-r", revs],
        )
    };
    assert_eq!(descriptions("topic"), "selected\n");
    assert_eq!(descriptions("parents(@) & topic"), "selected\n");
    assert_eq!(descriptions("parents(@) ~ topic"), "remaining\n");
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
fn slash_separated_workspace_names_are_distinct_and_selectable() {
    let mut env = Env::new();
    let cwd = env.root.path().to_owned();
    let url = format!("file://{}", cwd.join("store").display());
    let direct = |env: &Env, args: &[&str]| {
        let mut argv = vec!["-S", url.as_str()];
        argv.extend_from_slice(args);
        env.run(&cwd, &argv)
    };
    direct(&env, &["workspace", "create", "team"]);
    direct(&env, &["workspace", "create", "team/api"]);
    direct(
        &env,
        &["-W", "team/api", "workspace", "fork", "team/api/tests"],
    );
    assert!(
        !env.command(&cwd, &["-S", &url, "workspace", "create", "team/api"])
            .status
            .success()
    );
    let mount = env.mount("api", "team/api");
    env.run(&mount, &["workspace", "fork", "local/team/topic"]);
    assert!(
        env.run(&mount, &["-W", "local/team/topic", "workspace", "list"])
            .contains("local/team/topic")
    );
    let (_web, addr) = start_web(&env, &mount, &["web"]);
    assert!(web_get(&addr, "/").contains("team/api"));
    direct(&env, &["workspace", "abandon", "team/api/tests"]);
    direct(&env, &["workspace", "create", "team/api/tests"]);
    direct(&env, &["workspace", "abandon", "team"]);
    assert!(direct(&env, &["-W", "team/api", "workspace", "list"]).contains("team/api/tests"));
    for invalid in [
        "/bad",
        "bad/",
        "team//api",
        "team/../api",
        "team%2Fapi",
        "local/reserved",
    ] {
        assert!(
            !env.command(&cwd, &["-S", &url, "workspace", "create", invalid])
                .status
                .success(),
            "{invalid}"
        );
    }
}

#[test]
fn global_store_operates_on_one_workspace_without_a_daemon() {
    let env = Env::new();
    let cwd = env.root.path();
    let url = format!("file://{}", cwd.join("store").display());
    env.run(cwd, &["workspace", "create", "example", "-S", &url]);
    env.run(
        cwd,
        &[
            "-S",
            &url,
            "-W",
            "example",
            "new",
            "root()",
            "-m",
            "direct change",
        ],
    );
    let log = env.run(
        cwd,
        &[
            "log",
            "--store",
            &url,
            "--workspace",
            "example",
            "-r",
            "@",
            "-T",
            "description",
        ],
    );
    assert!(log.contains("direct change"), "{log}");
    for args in [
        ["-S", &url, "workspace", "switch", "example"],
        ["workspace", "switch", "example", "--store", &url],
    ] {
        let output = env.command(cwd, &args);
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("--store"));
    }
    env.run(
        cwd,
        &["-S", &url, "workspace", "fork", "copy", "--from", "example"],
    );
    env.run(cwd, &["-S", &url, "workspace", "abandon", "example"]);
    let workspaces = env.run(cwd, &["-S", &url, "workspace", "list"]);
    assert!(workspaces.contains("copy") && !workspaces.contains("example"));
    assert!(
        !env.command(cwd, &["-R", ".", "log", "--store", &url])
            .status
            .success()
    );
}

#[test]
fn gndb_repository_follows_direct_cli_writes() {
    let mut env = Env::new();
    let cwd = env.root.path().to_owned();
    let db = cwd.join("repo.gndb");
    let url = url::Url::from_file_path(&db).unwrap().to_string();
    env.run(&cwd, &["-S", &url, "workspace", "create", "demo"]);
    assert!(db.is_file());

    let mount = env.start_daemon_with_store("mounted", "demo", false, url.clone());
    env.run(
        &cwd,
        &[
            "-S",
            &url,
            "-W",
            "demo",
            "new",
            "root()",
            "-m",
            "written directly",
        ],
    );
    let latest = &["log", "--no-graph", "-r", "all()", "-T", "description"];
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let log = env.run(&mount, latest);
        if log.contains("written directly") {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "daemon still sees {log:?}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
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

    let change = env.run(&mount, &["log", "-r", "@", "--no-graph", "-T", "change_id"]);
    let issue = env.run(&mount, &["issue", "new", "--title", "Visible in mount"]);
    let mut fields = issue.split_whitespace();
    let issue_path = mount.join(format!(".issues/{}/info.md", fields.next().unwrap()));
    let base = fields.next().unwrap();
    assert!(
        std::fs::read_to_string(issue_path)
            .unwrap()
            .contains("Visible in mount")
    );
    let (_server, addr) = start_web(&env, &mount, &["web"]);
    let home = web_get(&addr, "/");
    let workspace = home
        .split_once("data-current=\"")
        .unwrap()
        .1
        .split('"')
        .next()
        .unwrap();
    std::fs::write(mount.join("other.txt"), "local work").unwrap();
    post_form(
        &addr,
        "/files/save",
        &[
            ("workspace", workspace),
            ("reference", "@"),
            ("base", base),
            ("path", "hello.txt"),
            ("markdown", "from browser\n"),
        ],
    );
    assert_eq!(std::fs::read_to_string(file).unwrap(), "from browser\n");
    assert_eq!(
        env.run(&mount, &["file", "show", "other.txt"]),
        "local work"
    );
    assert_eq!(
        env.run(&mount, &["log", "-r", "@", "--no-graph", "-T", "change_id"]),
        change
    );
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
        .cli(root, &["-S", &url, "mount", "mounted"])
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
fn workspace_remote_fetch_and_push() {
    let mut env = Env::new();
    let dest = env.mount("a", "trunk");
    let local = env.mount("b", "consumer");
    let workspace_id = |mount: &Path| {
        env.run(mount, &["w", "l", "--full"])
            .lines()
            .find_map(|line| line.strip_prefix("@ "))
            .unwrap()
            .split('\t')
            .next()
            .unwrap()
            .to_string()
    };
    let source = workspace_id(&dest);
    let consumer = workspace_id(&local);
    writeln!(std::fs::OpenOptions::new().append(true).open(env.root.path().join("config.toml")).unwrap(), "[workspace-remotes.{consumer}.master]\nworkspace-id = '{source}'\nbookmarks = {{ tip = '@', foo = 'release' }}").unwrap();
    let rev =
        |mount: &Path, r: &str| env.run(mount, &["log", "--no-graph", "-r", r, "-T", "commit_id"]);
    env.run(&dest, &["bookmark", "create", "release"]);
    env.run(&dest, &["new", "-m", "source working copy"]);
    let local_wc = rev(&local, "@");
    env.run(&local, &["fetch", "--remote", "master", "-b", "tip"]);
    assert_eq!(rev(&local, "tip@master"), rev(&dest, "@"));
    assert!(
        !env.command(&local, &["log", "-r", "foo@master"])
            .status
            .success()
    );
    env.run(&local, &["fetch"]);
    assert_eq!(rev(&local, "foo@master"), rev(&dest, "release"));
    assert_eq!(rev(&local, "@"), local_wc);
    env.run(&local, &["bookmark", "create", "foo"]);
    assert!(
        !env.command(&local, &["push", "--remote", "master", "-b", "tip"])
            .status
            .success()
    );
    env.run(&dest, &["bookmark", "set", "release", "-r", "@"]);
    assert!(
        !env.command(&local, &["push", "--remote", "master", "-b", "foo"])
            .status
            .success()
    );
    env.run(&local, &["fetch", "--remote", "master"]);
    assert_eq!(rev(&local, "foo"), local_wc);
    env.run(&local, &["push", "--remote", "master", "-b", "foo"]);
    assert_eq!(rev(&local, "foo@master"), local_wc);
    assert_eq!(rev(&dest, "release"), local_wc);
    assert_eq!(rev(&dest, "@"), rev(&local, "tip@master"));
}

#[test]
fn workspace_commands_route_heads_by_name() {
    let mut env = Env::new();
    let a = env.mount("a", "first");
    let b = env.mount("b", "second");
    env.run(&a, &["describe", "-m", "first workspace"]);
    env.run(&b, &["describe", "-m", "second workspace"]);
    let list = env.run(&a, &["workspace", "list"]);
    assert_eq!(env.run(&a, &["w", "l"]), list);
    let entries: Vec<_> = list
        .lines()
        .map(|row| row.split_once('\t').unwrap())
        .collect();
    assert_eq!(
        entries.iter().map(|(_, value)| *value).collect::<Vec<_>>(),
        ["first\treachable", "second\treachable"]
    );
    let colored = env.run(&a, &["--color", "always", "w", "l"]);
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
    assert!(env.run(&a, &["w", "l"]).contains("local/duplicate"));
    assert!(!env.run(&b, &["w", "l"]).contains("local/duplicate"));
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
    assert!(!env.run(&a, &["w", "l"]).contains("local/scratch"));
    env.run(&b, &["w", "switch", "from-f"]);
    assert_eq!(env.run(&b, DESCRIPTIONS), "first workspace\n");
    env.run(&a, &["workspace", "switch", "second"]);
    assert_eq!(env.run(&a, DESCRIPTIONS), "second workspace\n");
}

#[test]
fn empty_mount_create_fork_and_abandon() {
    let mut env = Env::new();
    let mount = env.mount("m", "");
    assert_eq!(env.run(&mount, &["w", "l"]).trim(), "");
    assert!(
        !env.command(&mount, &["describe", "-m", "no workspace"])
            .status
            .success()
    );
    env.run(&mount, &["w", "create", "feature"]);
    assert!(!env.run(&mount, &["w", "l"]).contains('@'));
    env.run(&mount, &["w", "switch", "feature"]);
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
    assert!(!env.run(&mount, &["w", "l"]).contains("feature-copy"));
    env.run(&mount, &["w", "switch", "feat"]);
    assert_eq!(env.run(&mount, DESCRIPTIONS), "original\n");
    env.run(&mount, &["w", "create", "from-trunk"]);
    assert_eq!(env.run(&mount, DESCRIPTIONS), "original\n");
    env.run(&mount, &["w", "switch", "from-trunk"]);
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
        stderr.contains("gn -S <STORE_URL> mount <PATH>"),
        "{stderr}"
    );
    assert!(!stderr.contains("gn git init"), "{stderr}");
}

#[test]
fn mount_resolves_workspace_from_repository_before_creating_path() {
    let mut env = Env::new();
    env.mount("source", "main");
    let root = env.root.path();
    let output = env.command(root, &["-R", "source", "mount", "dest", "-W", "missing"]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("No reachable workspace matching 'missing'"),
        "{stderr}"
    );
    assert!(!root.join("dest").exists());
}

#[test]
fn mount_reports_an_invalid_mount_point() {
    let env = Env::new();
    let root = env.root.path();
    std::fs::write(root.join("not-a-directory"), "").unwrap();
    let url = format!("file://{}", root.join("store").display());
    let output = env.command(root, &["mount", "not-a-directory", "-S", &url]);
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
        env.cli(
            root,
            &["-S", &url, "mount", "mounted", "--state-dir", "state"],
        )
        .spawn()
        .unwrap(),
    );
    let mount = root.join("mounted");
    let socket = garnet_api::checkout_socket_path(&mount);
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
    assert_eq!(env.run(&mount, &["w", "l"]).trim(), "");
    assert!(std::fs::write(mount.join("file"), "no workspace").is_err());
    env.run(&mount, &["w", "create", "test-mount"]);
    assert!(std::fs::write(mount.join("file"), "still unattached").is_err());
    env.run(&mount, &["w", "switch", "test-mount"]);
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
#[cfg(feature = "git-ssh")]
fn ssh_fetch_and_leased_push_use_configured_transport() {
    use std::os::unix::fs::PermissionsExt as _;

    let mut env = Env::new();
    let mount = env.start_daemon_with_store("m", "demo", false, "memory://ssh-fetch".into());
    let repo = env.root.path().join("source");
    assert!(
        Command::new("git")
            .args(["init", "-q", "-b", "main"])
            .arg(&repo)
            .status()
            .unwrap()
            .success()
    );
    let ssh = env.root.path().join("ssh-test");
    std::fs::write(
        &ssh,
        "#!/bin/sh\n[ \"$1\" = git@alias ] || exit 1\ncase \"$2\" in git-upload-pack*) exec git-upload-pack \"$SOURCE\";; git-receive-pack*) exec git-receive-pack \"$SOURCE\";; *) exit 1;; esac\n",
    )
    .unwrap();
    std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
    for message in ["first", "next"] {
        std::fs::write(repo.join("contents"), message).unwrap();
        assert!(
            Command::new("git")
                .current_dir(&repo)
                .args(["add", "contents"])
                .status()
                .unwrap()
                .success()
        );
        assert!(
            Command::new("git")
                .current_dir(&repo)
                .args([
                    "-c",
                    "user.name=Tester",
                    "-c",
                    "user.email=test@example.com",
                    "-c",
                    "commit.gpgsign=false",
                    "commit",
                    "-qm",
                    message
                ])
                .status()
                .unwrap()
                .success()
        );
        if message == "next" {
            // Exercise signature persistence across separate CLI processes
            // and the daemon RPC. The final pushed ID includes this header.
            let read = Command::new("git")
                .current_dir(&repo)
                .args(["cat-file", "commit", "HEAD"])
                .output()
                .unwrap();
            assert!(read.status.success());
            let raw=String::from_utf8(read.stdout).unwrap().replacen("\n\n","\ngpgsig -----BEGIN SSH SIGNATURE-----\n fixture\n -----END SSH SIGNATURE-----\n\n",1);
            let mut write = Command::new("git")
                .current_dir(&repo)
                .args(["hash-object", "-w", "-t", "commit", "--stdin"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            write
                .stdin
                .take()
                .unwrap()
                .write_all(raw.as_bytes())
                .unwrap();
            let id = write.wait_with_output().unwrap();
            assert!(id.status.success());
            assert!(
                Command::new("git")
                    .current_dir(&repo)
                    .args([
                        "update-ref",
                        "HEAD",
                        std::str::from_utf8(&id.stdout).unwrap().trim()
                    ])
                    .status()
                    .unwrap()
                    .success()
            );
        }
        let output = env
            .cli(
                &mount,
                &["git", "fetch", "--remote", "git@alias:source.git"],
            )
            .env("GIT_SSH_COMMAND", &ssh)
            .env("GIT_SSH_VARIANT", "simple")
            .env("SOURCE", &repo)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            env.run(
                &mount,
                &["log", "--no-graph", "-r", "main", "-T", "description"]
            ),
            format!("{message}\n")
        );
    }
    env.run(&mount, &["bookmark", "create", "uploaded", "-r", "main"]);
    let push = || {
        env.cli(
            &mount,
            &[
                "git",
                "push",
                "--bookmark",
                "uploaded",
                "--remote",
                "git@alias:source.git",
            ],
        )
        .env("GIT_SSH_COMMAND", &ssh)
        .env("GIT_SSH_VARIANT", "simple")
        .env("SOURCE", &repo)
        .output()
        .unwrap()
    };
    let created = push();
    assert!(
        created.status.success(),
        "{}",
        String::from_utf8_lossy(&created.stderr)
    );
    assert!(
        Command::new("git")
            .current_dir(&repo)
            .args(["branch", "-f", "uploaded", "main~1"])
            .status()
            .unwrap()
            .success()
    );
    env.run(&mount, &["bookmark", "delete", "uploaded"]);
    let rejected = push();
    assert!(!rejected.status.success());
    assert!(
        Command::new("git")
            .current_dir(&repo)
            .args(["show-ref", "--verify", "--quiet", "refs/heads/uploaded"])
            .status()
            .unwrap()
            .success()
    );
    env.run(
        &mount,
        &["git", "fetch", "--remote", repo.to_str().unwrap()],
    );
    env.run(&mount, &["w", "create", "from-trunk"]);
    env.run(&mount, &["w", "switch", "from-trunk"]);
    env.run(
        &mount,
        &["git", "fetch", "--remote", repo.to_str().unwrap()],
    );
    let dest = env.root.path().join("export.git");
    assert!(
        Command::new("git")
            .args(["init", "--bare", "-q"])
            .arg(&dest)
            .status()
            .unwrap()
            .success()
    );
    env.run(
        &mount,
        &[
            "git",
            "push",
            "--bookmark",
            "main",
            "--remote",
            dest.to_str().unwrap(),
        ],
    );
    let tip = |dir: &Path| {
        Command::new("git")
            .current_dir(dir)
            .args(["rev-parse", "--verify", "refs/heads/main"])
            .output()
            .unwrap()
    };
    // Objects fetched from the source still exist in shared scratch. An empty
    // second SSH destination must nonetheless receive the signed variant.
    let network_dest = env.root.path().join("network-export.git");
    assert!(
        Command::new("git")
            .args(["init", "--bare", "-q"])
            .arg(&network_dest)
            .status()
            .unwrap()
            .success()
    );
    let sent = env
        .cli(
            &mount,
            &[
                "git",
                "push",
                "--bookmark",
                "main",
                "--remote",
                "git@alias:fresh.git",
            ],
        )
        .env("GIT_SSH_COMMAND", &ssh)
        .env("GIT_SSH_VARIANT", "simple")
        .env("SOURCE", &network_dest)
        .output()
        .unwrap();
    assert!(
        sent.status.success(),
        "{}",
        String::from_utf8_lossy(&sent.stderr)
    );
    let pushed = tip(&dest);
    assert!(pushed.status.success());
    assert_eq!(tip(&network_dest).stdout, pushed.stdout);
    assert_ne!(pushed.stdout, tip(&repo).stdout);
    let raw = Command::new("git")
        .current_dir(&dest)
        .args(["cat-file", "commit", "main"])
        .output()
        .unwrap();
    assert!(raw.status.success());
    let raw = String::from_utf8(raw.stdout).unwrap();
    assert!(raw.contains("\ngarnet-signature-v1 "));
    assert!(!raw.contains("\ngpgsig "));
    assert!(!raw.contains("\ngarnet-native-v1 "));
    assert_eq!(
        env.run(
            &mount,
            &["log", "--no-graph", "-r", "main", "-T", "description"]
        ),
        "next\n"
    );
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires Landlock and util-linux setpriv with Landlock support"]
fn client_needs_only_its_scratch_and_the_mount_socket() {
    let mut env = Env::new();
    let mount = env.mount("isolated", "");
    let client = env.root.path().join("client");
    std::fs::create_dir(&client).unwrap();
    let src = client.join("source");
    let dst = client.join("out.git");
    let git = |args: &[&str]| {
        assert!(
            Command::new("git")
                .current_dir(&client)
                .args(args)
                .status()
                .unwrap()
                .success()
        )
    };
    git(&["init", "-q", "-b", "main", "source"]);
    git(&[
        "-C",
        "source",
        "-c",
        "user.name=Test",
        "-c",
        "user.email=test@example.com",
        "-c",
        "commit.gpgsign=false",
        "commit",
        "-qm",
        "imported",
        "--allow-empty",
    ]);
    git(&["init", "--bare", "-q", "out.git"]);
    let binary = Path::new(env!("CARGO_BIN_EXE_gn"));
    let isolated = |program: &Path, args: &[&str]| {
        let mut c = Command::new(std::env::var_os("SETPRIV").unwrap_or_else(|| "setpriv".into()));
        let rights = "read-file,read-dir,write-file,make-reg,make-dir,remove-file,remove-dir,refer";
        c.args([
            "--no-new-privs",
            "--landlock-access",
            &format!("fs:{rights}"),
        ]);
        let mut rule = |access: &str, p: &Path| {
            if p.exists() {
                c.args([
                    "--landlock-rule",
                    &format!("path-beneath:{access}:{}", p.display()),
                ]);
            }
        };
        for path in [
            "/nix/store",
            "/bin",
            "/usr",
            "/lib",
            "/lib64",
            "/etc",
            "/dev",
            "/proc",
        ] {
            rule("read-file,read-dir", Path::new(path));
        }
        rule("write-file", Path::new("/dev/null"));
        rule("read-file,read-dir", binary.parent().unwrap());
        rule("read-file,read-dir", &mount);
        rule(rights, &client);
        rule("read-file", &env.root.path().join("sign"));
        rule("read-file", &env.root.path().join("config.toml"));
        c.arg("--")
            .arg(program)
            .args(args)
            .current_dir(&mount)
            .env("HOME", &client)
            .env("TMPDIR", &client)
            .env("XDG_CACHE_HOME", client.join("cache"))
            .env("XDG_CONFIG_HOME", client.join("config"))
            .env("XDG_DATA_HOME", client.join("data"))
            .env("XDG_STATE_HOME", client.join("state"))
            .env("GN_CONFIG", env.root.path().join("config.toml"))
            .output()
            .unwrap()
    };
    // Canary files prove that the child cannot read either directory.
    for dir in ["store", "isolated-state"] {
        let canary = env.root.path().join(dir).join("canary");
        std::fs::write(&canary, "private").unwrap();
        let out = isolated(Path::new("cat"), &[canary.to_str().unwrap()]);
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("Permission denied"),
            "{out:?}"
        );
    }
    let run = |args: &[&str]| {
        let out = isolated(binary, args);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    run(&["w", "create", "test"]);
    assert!(!run(&["w", "l"]).contains('@'));
    run(&["w", "switch", "test"]);
    run(&["git", "fetch", "--remote", src.to_str().unwrap()]);
    run(&[
        "git",
        "push",
        "--remote",
        dst.to_str().unwrap(),
        "--bookmark",
        "main",
    ]);
    assert!(run(&["debug", "index"]).contains("Number of commits"));
    run(&["debug", "reindex"]);
    assert_eq!(
        run(&["log", "-r", "main", "--no-graph", "-T", "description"]),
        "imported\n"
    );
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
        if name == "one" {
            std::fs::write(path.join("original"), "content").unwrap();
            git(&path, &["add", "original"]);
            git(&path, &["commit", "-qm", "introduce file"]);
            git(&path, &["mv", "original", "moved"]);
        }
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
    let revision_id =
        |rev: &str| env.run(&mount, &["log", "-r", rev, "--no-graph", "-T", "commit_id"]);
    assert_eq!(
        env.run(&mount, &["file", "last-change", "-r", "one", "moved"])
            .trim(),
        revision_id("one").trim()
    );
    assert_eq!(
        env.run(
            &mount,
            &["file", "last-change", "--content", "-r", "one", "moved"]
        )
        .trim(),
        revision_id("one-").trim()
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
    assert!(git(&dest, &["cat-file", "commit", "one"]).contains("\ngarnet-signature-v1 "));
    assert_ne!(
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
