use jj_lib::backend::{CopyId, TreeValue};
use jj_lib::config::{ConfigLayer, ConfigSource, StackedConfig};
use jj_lib::merged_tree_builder::MergedTreeBuilder;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::RefTarget;
use jj_lib::ref_name::{RefName, WorkspaceName};
use jj_lib::repo::Repo as _;
use jj_lib::repo_path::RepoPathBuf;
use jj_lib::settings::UserSettings;
use jj_lib::workspace::Workspace;
use topcoat::router::request::Request;
use topcoat::router::{Body, Router, StatusCode, to_bytes};

const HOST: &str = "127.0.0.1:12345";

#[test]
fn only_the_advertised_authority_is_accepted() {
    let browser = super::LocalBrowser {
        authority: "garnet.example:3000".into(),
    };
    assert!(browser.accepts_host("GARNET.example:3000"));
    for host in ["garnet.example", "localhost:3000", "garnet.example:3000:80"] {
        assert!(!browser.accepts_host(host));
    }
    let default_port = super::LocalBrowser {
        authority: "[::1]".into(),
    };
    assert!(default_port.accepts_host("[::1]:80"));
}

async fn request(app: &Router, path: &str, status: StatusCode) -> String {
    let response = app
        .handle(
            Request::builder()
                .uri(path)
                .header("host", HOST)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    let code = response.status();
    let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    let body = String::from_utf8(body.to_vec()).unwrap();
    assert_eq!(code, status, "{path}: {body}");
    body
}

#[tokio::test]
async fn browses_a_stock_jj_repo_without_reconciling_heads() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = StackedConfig::with_defaults();
    let mut user = ConfigLayer::empty(ConfigSource::User);
    user.set_value("user.name", "Author").unwrap();
    user.set_value("user.email", "test@example.com").unwrap();
    config.add_layer(user);
    let settings = UserSettings::from_config_and_home_dir(config, None).unwrap();
    let (workspace, repo) = Workspace::init_simple(&settings, dir.path(), WorkspaceName::DEFAULT)
        .await
        .unwrap();
    let parent = repo.store().root_commit();
    let mut tree = MergedTreeBuilder::new(parent.tree());
    for (name, mut contents) in [
        ("README.md", &b"# Welcome\n\n<script>alert(1)</script>\n\n![img](https://elsewhere.test/)\n\n[unsafe](javascript:alert(1))\n"[..]),
        ("src/a + &?.txt", &b"<example>\n"[..]),
        ("image.bin", &b"\0not text\n"[..]),
        (".issues/kkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkk.md", &b"---\ntitle: 'Readme isn''t indexed'\nstatus: closed\ntags: needs review, docs\n---\n\nSee **README.md**.\n\n---\ntype: comment\nauthor: Contributor <contributor@example.com>\ncreated: yesterday\n---\n\nOriginal comment"[..]),
    ] {
        let path = RepoPathBuf::from_internal_string(name).unwrap();
        let id = repo.store().write_file(&path, &mut contents).await.unwrap();
        tree.set_or_remove(path, Some(TreeValue::File { id, executable: false, copy_id: CopyId::placeholder() }));
    }
    let mut tx = repo.start_transaction();
    let commit = tx
        .repo_mut()
        .new_commit(vec![parent.id().clone()], tree.write_tree().await.unwrap())
        .set_description("Add first files")
        .write()
        .await
        .unwrap();
    tx.repo_mut()
        .set_wc_commit(WorkspaceName::DEFAULT.to_owned(), commit.id().clone())
        .unwrap();
    tx.repo_mut()
        .set_local_bookmark_target(RefName::new("main"), RefTarget::normal(commit.id().clone()));
    let tip = tx.commit("add files").await.unwrap();
    let id = commit.id().hex();
    let op = tip.op_id().hex();
    let loader = workspace.repo_loader().clone();
    let app = super::router(
        HOST.to_owned(),
        super::Sources::Single(loader.clone(), [1; 16].into()),
    );

    let trunk = super::router(
        HOST.to_owned(),
        super::Sources::Single(loader.clone(), garnet_repo::WorkspaceId::TRUNK),
    );
    let trunk_home = request(&trunk, "/", StatusCode::OK).await;
    assert!(
        trunk_home.contains("name=\"ref\" value=\"local:main\"")
            && !trunk_home.contains("Working copy")
    );
    assert!(
        request(&trunk, "/issues?new=1", StatusCode::OK)
            .await
            .contains("Create issue")
    );
    request(&app, "/issues?ref=local%3Amain&new=1", StatusCode::OK).await;
    let editor = request(&app, "/issues?new=1", StatusCode::OK).await;
    assert!(
        editor.contains("Create issue")
            && editor.contains("name=\"title\"")
            && editor.contains(&id)
    );
    let open = request(&app, "/issues?q=status%3Aopen", StatusCode::OK).await;
    assert!(open.contains("No matching issues."));
    // Even with no open matches, tags on closed issues remain selectable.
    assert!(open.contains("<option value=\"needs review\">needs review</option>"));
    let tagged = request(
        &app,
        "/issues?q=status%3Aclosed&tag=needs+review",
        StatusCode::OK,
    )
    .await;
    assert!(tagged.contains("kkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkk"));
    let closed = request(&app, "/issues?state=closed&fragment=1", StatusCode::OK).await;
    assert!(closed.contains("id=kkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkk") && !closed.contains("<header"));
    let detail = request(
        &app,
        "/issues?id=kkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkk",
        StatusCode::OK,
    )
    .await;
    assert!(detail.contains("<strong>README.md</strong>") && detail.contains("Edit issue"));
    assert!(detail.contains("Add a comment"));
    assert!(detail.contains("committed by Author") && !detail.contains("(edited)"));
    // A later manual Markdown edit is attributed to its actual committer, too.
    let issue_id = "k".repeat(32);
    let issue_path =
        RepoPathBuf::from_internal_string(garnet_issues::path(&issue_id).unwrap()).unwrap();
    let mut changed = MergedTreeBuilder::new(commit.tree());
    let mut updated=&b"---\ntitle: 'Readme isn''t indexed'\nstatus: open\n---\n\nSee **README.md**.\n\n---\ntype: comment\nauthor: Contributor <contributor@example.com>\ncreated: yesterday\n---\n\nUpdated comment"[..];
    let blob = repo
        .store()
        .write_file(&issue_path, &mut updated)
        .await
        .unwrap();
    changed.set_or_remove(
        issue_path,
        Some(TreeValue::File {
            id: blob,
            executable: false,
            copy_id: CopyId::placeholder(),
        }),
    );
    let mut sig = commit.committer().clone();
    sig.name = "Reviewer".into();
    sig.email = "reviewer@example.com".into();
    let mut edit_tx = tip.start_transaction();
    let edited = edit_tx
        .repo_mut()
        .new_commit(
            vec![commit.id().clone()],
            changed.write_tree().await.unwrap(),
        )
        .set_committer(sig)
        .write()
        .await
        .unwrap();
    let thread = request(
        &app,
        &format!("/issues?ref={}&id={issue_id}", edited.id().hex()),
        StatusCode::OK,
    )
    .await;
    assert_eq!(thread.matches("(edited)").count(), 1);
    assert!(thread.contains("committed by Author") && thread.contains("edited by Reviewer"));
    let edit = request(
        &app,
        "/issues?id=kkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkk&edit=1",
        StatusCode::OK,
    )
    .await;
    assert!(edit.contains("name=\"title\"") && !edit.contains("status: closed"));
    let post = Request::builder()
        .method("POST")
        .uri("/issues")
        .header("host", HOST)
        .header("origin", "http://unrelated.example")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(format!(
            "workspace={}&id=&base={id}&markdown=draft",
            "k".repeat(32)
        )))
        .unwrap();
    assert_eq!(app.handle(post).await.status(), StatusCode::FORBIDDEN);
    for (origin, expected) in [
        (format!("http://{HOST}"), StatusCode::OK),
        ("http://elsewhere.example".into(), StatusCode::FORBIDDEN),
    ] {
        let page = Request::builder()
            .uri("/")
            .header("host", HOST)
            .header("origin", origin)
            .body(Body::empty())
            .unwrap();
        assert_eq!(app.handle(page).await.status(), expected);
    }
    let home = request(&app, "/", StatusCode::OK).await;
    assert!(home.contains("<h1>Welcome</h1>"), "{home}");
    assert!(home.contains("&lt;script&gt;"), "{home}");
    assert!(
        !home.split_once("<main>").unwrap().1.contains("<script")
            && home.contains("src=\"/navigation.js\"")
            && !home.contains("<img")
            && !home.contains("javascript:"),
        "{home}"
    );
    assert!(home.contains("Add first files"), "{home}");
    let header = home
        .split_once("<header")
        .unwrap()
        .1
        .split_once("</header>")
        .unwrap()
        .0;
    let (before_tabs, rest) = header.split_once("<nav").unwrap();
    let (tabs, after_tabs) = rest.split_once("</nav>").unwrap();
    assert!(before_tabs.contains("workspace=test") && before_tabs.contains("local%3Amain"));
    assert!(after_tabs.contains("name=\"ref\" value=\"@\""));
    let main = request(&app, "/?ref=local%3Amain", StatusCode::OK).await;
    assert!(main.contains("name=\"ref\" value=\"local:main\""));
    assert!(after_tabs.contains("class=\"quick-search\""));
    assert!(!tabs.contains("/search") && !tabs.contains("/commit/"));
    let dir_page = request(
        &app,
        &format!("/tree/{id}?op={op}&path=src"),
        StatusCode::OK,
    )
    .await;
    assert!(
        dir_page.contains("path=src%2Fa+%2B+%26%3F.txt"),
        "{dir_page}"
    );
    let file = request(
        &app,
        &format!("/tree/{id}?op={op}&path=src%2Fa+%2B+%26%3F.txt"),
        StatusCode::OK,
    )
    .await;
    assert!(
        file.contains("id=\"L1\"") && file.contains("&lt;example&gt;"),
        "{file}"
    );
    let binary = request(&app, &format!("/tree/{id}?path=image.bin"), StatusCode::OK).await;
    assert!(binary.contains("Binary file"), "{binary}");
    let history = request(&app, &format!("/history/{id}?op={op}"), StatusCode::OK).await;
    assert!(
        history.contains("Commit history")
            && history.contains("Add first files")
            && history.contains("change "),
        "{history}"
    );
    let diff = request(
        &app,
        &format!("/commit/{id}?op={op}&path=src%2Fa+%2B+%26%3F.txt"),
        StatusCode::OK,
    )
    .await;
    assert!(
        diff.contains("Comparing against parent") && diff.contains("+&lt;example&gt;"),
        "{diff}"
    );
    request(
        &app,
        &format!("/tree/{id}?path=../bad"),
        StatusCode::BAD_REQUEST,
    )
    .await;
    request(&app, "/commit/not-an-id", StatusCode::NOT_FOUND).await;

    let css = request(&app, "/styles.css", StatusCode::OK).await;
    assert!(css.contains(".file-list"));
    for (host, fetch_site) in [("untrusted.example", "none"), (HOST, "cross-site")] {
        let response = app
            .handle(
                Request::builder()
                    .uri("/")
                    .header("host", host)
                    .header("sec-fetch-site", fetch_site)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    let mut tx = repo.start_transaction();
    tx.repo_mut().set_local_bookmark_target(
        RefName::new("other"),
        RefTarget::normal(parent.id().clone()),
    );
    let other = tx.commit("concurrent operation").await.unwrap();
    let mut heads = loader.op_heads_store().get_op_heads().await.unwrap();
    heads.sort();
    assert_eq!(heads.len(), 2);
    let chooser = request(&app, "/", StatusCode::OK).await;
    assert!(
        chooser.contains("Choose an operation head")
            && chooser.contains(&other.op_id().hex())
            && chooser.contains(&op),
        "{chooser}"
    );
    request(&app, &format!("/?op={op}"), StatusCode::OK).await;
    let mut current = loader.op_heads_store().get_op_heads().await.unwrap();
    current.sort();
    assert_eq!(current, heads, "the web browser must not reconcile heads");
}
