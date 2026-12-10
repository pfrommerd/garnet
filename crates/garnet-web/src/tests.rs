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

mod agents;
mod attribution;
mod commit_description;
mod file_actions;
mod history_graph;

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

fn revision_selection(html: &str) -> (&str, String) {
    get_forms(html, "revision-selection")
        .next()
        .expect("revision selection form")
}

fn get_forms<'a>(html: &'a str, class: &str) -> impl Iterator<Item = (&'a str, String)> {
    let class = format!("class=\"{class}\"");
    html.split("<form ")
        .skip(1)
        .filter_map(|rest| rest.split_once('>'))
        .filter(move |(header, _)| header.contains(&class) && header.contains("method=\"get\""))
        .map(|(header, body)| get_form(header, body))
}

fn get_form<'a>(header: &str, body: &'a str) -> (&'a str, String) {
    let action = header
        .split_once("action=\"")
        .unwrap()
        .1
        .split_once('"')
        .unwrap()
        .0;
    let body = body.split_once("</form>").unwrap().0;
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    for input in body.split("<input type=\"hidden\" name=\"").skip(1) {
        let (key, value) = input.split_once("\" value=\"").unwrap();
        query.append_pair(key, &value.split_once('"').unwrap().0.replace("&amp;", "&"));
    }
    let query = query.finish();
    (
        body,
        if query.is_empty() {
            action.to_owned()
        } else if let Some((path, hash)) = action.split_once('#') {
            format!("{path}?{query}#{hash}")
        } else {
            format!("{action}?{query}")
        },
    )
}

#[tokio::test]
async fn revision_filter_uses_the_sidebar_and_round_trips_through_the_search_query() {
    let dir = tempfile::tempdir().unwrap();
    let settings =
        UserSettings::from_config_and_home_dir(StackedConfig::with_defaults(), None).unwrap();
    let (workspace, _) = Workspace::init_simple(&settings, dir.path(), WorkspaceName::DEFAULT)
        .await
        .unwrap();
    let app = super::router(
        HOST.to_owned(),
        super::Sources::Single(
            workspace.repo_loader().clone(),
            crate::repository::WorkspaceId::test("test"),
        ),
    );
    let page = request(&app, "/search", StatusCode::OK).await;
    let sidebar = page.split_once("class=\"search-sidebar\"").unwrap().1;
    let sidebar = sidebar.split_once("</aside>").unwrap().0;
    assert!(sidebar.contains("class=\"text-input\""));
    assert!(sidebar.contains("name=\"revset\""));
    assert!(
        !page
            .split_once("<main>")
            .unwrap()
            .1
            .contains("name=\"revset\"")
    );

    for (path, expected) in [
        (
            "/search?q=needle&regex=1&revset=%3A%3A%40",
            r#":in: "::@" needle"#,
        ),
        (
            "/search?q=%3Ain%3A+%22%3A%3A%40%22+needle&regex=1&revset=",
            "needle",
        ),
    ] {
        let response = app
            .handle(
                Request::builder()
                    .uri(path)
                    .header("host", HOST)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
        assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT);
        let location = response.headers()["location"].to_str().unwrap();
        let pairs: Vec<_> =
            url::form_urlencoded::parse(location.strip_prefix("/search?").unwrap().as_bytes())
                .collect();
        assert_eq!(
            pairs,
            [("regex".into(), "1".into()), ("q".into(), expected.into())]
        );
    }

    let invalid = request(&app, "/search?q=%3Ain%3A+%22%28%22", StatusCode::OK).await;
    assert!(invalid.contains("value=\"(\""));
    assert!(invalid.contains("Remove in: ("));
}

#[tokio::test]
async fn change_history_tracks_rewrites_and_divergence_at_the_selected_operation() {
    let dir = tempfile::tempdir().unwrap();
    let settings =
        UserSettings::from_config_and_home_dir(StackedConfig::with_defaults(), None).unwrap();
    let (workspace, mut repo) =
        Workspace::init_simple(&settings, dir.path(), WorkspaceName::DEFAULT)
            .await
            .unwrap();
    let root = repo.store().root_commit();
    let mut tx = repo.start_transaction();
    let original = tx
        .repo_mut()
        .new_commit(vec![root.id().clone()], root.tree())
        .set_description("Original version")
        .write()
        .await
        .unwrap();
    repo = tx.commit("create change").await.unwrap();
    let original_op = repo.op_id().hex();
    let mut versions = vec![original];
    for description in ["First amendment", "Second amendment"] {
        let mut tx = repo.start_transaction();
        let amended = tx
            .repo_mut()
            .rewrite_commit(versions.last().unwrap())
            .set_description(description)
            .write()
            .await
            .unwrap();
        tx.repo_mut().rebase_descendants().await.unwrap();
        repo = tx.commit(description).await.unwrap();
        versions.push(amended);
    }
    let change = versions[0].change_id();
    let path = format!("/revisions/{}", change.reverse_hex());
    let app = super::router(
        HOST.to_owned(),
        super::Sources::Single(
            workspace.repo_loader().clone(),
            crate::repository::WorkspaceId::test("test"),
        ),
    );
    let page = request(&app, &path, StatusCode::OK).await;
    let mut remaining = page.as_str();
    for version in versions.iter().rev() {
        remaining = remaining.split_once(version.description()).unwrap().1;
        let commit_path = format!("/commit/{}", version.id().hex());
        assert!(remaining.contains(&commit_path));
        let detail = request(
            &app,
            &format!(
                "{commit_path}?workspace={}",
                crate::repository::WorkspaceId::test("test")
            ),
            StatusCode::OK,
        )
        .await;
        assert!(detail.contains(&path) && detail.contains(version.description()));
        assert!(detail.contains(">Authored by</span>") && detail.contains(">Committed by</span>"));
    }
    assert_eq!(page.matches(">Current<").count(), 1);
    // Each version names its committer, even one who is also the author.
    assert_eq!(
        page.matches("<span>committed by</span>").count(),
        versions.len()
    );
    assert!(page.contains(">unknown</span>") && !page.contains("<span>committed</span>"));
    assert!(!page.contains(&format!("/commit/{}", root.id().hex())));
    let old = request(&app, &format!("{path}?op={original_op}"), StatusCode::OK).await;
    assert!(old.contains("Original version") && !old.contains("amendment"));
    let mut tx = repo.start_transaction();
    tx.repo_mut()
        .new_commit(vec![root.id().clone()], root.tree())
        .set_change_id(change.clone())
        .set_description("Divergent version")
        .write()
        .await
        .unwrap();
    let mut repo = tx.commit("diverge").await.unwrap();
    let divergent = request(&app, &path, StatusCode::OK).await;
    assert_eq!(divergent.matches(">Current<").count(), 2);
    assert!(divergent.contains("Divergent version"));
    request(&app, "/revisions/not-a-change", StatusCode::NOT_FOUND).await;
    request(
        &app,
        &format!("/change/{}", change.reverse_hex()),
        StatusCode::NOT_FOUND,
    )
    .await;

    // The same URLs follow workspace refs across operations, but not commit IDs.
    let ws = crate::repository::WorkspaceId::test("test");
    for version in [&versions[0], &versions[2]] {
        let mut tx = repo.start_transaction();
        tx.repo_mut()
            .set_wc_commit(WorkspaceName::DEFAULT.to_owned(), version.id().clone())
            .unwrap();
        tx.repo_mut().set_local_bookmark_target(
            RefName::new("release/test"),
            RefTarget::normal(version.id().clone()),
        );
        repo = tx.commit("move browsing targets").await.unwrap();
        for path in [format!("/tree/{ws}"), format!("/tree/{ws}/release%2Ftest")] {
            assert!(
                request(&app, &path, StatusCode::OK)
                    .await
                    .contains(version.description())
            );
        }
        let pinned = format!("/tree/{}", versions[0].id().hex());
        for path in [pinned.clone(), format!("{pinned}?workspace={ws}")] {
            assert!(
                request(&app, &path, StatusCode::OK)
                    .await
                    .contains(versions[0].description())
            );
        }
    }
}

#[tokio::test]
async fn selector_pages_and_filters_beyond_its_preload() {
    let dir = tempfile::tempdir().unwrap();
    let settings =
        UserSettings::from_config_and_home_dir(StackedConfig::with_defaults(), None).unwrap();
    let (workspace, repo) = Workspace::init_simple(&settings, dir.path(), WorkspaceName::DEFAULT)
        .await
        .unwrap();
    let mut tx = repo.start_transaction();
    let id = repo.store().root_commit_id();
    for i in 0..30 {
        tx.repo_mut().set_local_bookmark_target(
            RefName::new(&format!("branch-{i:02}")),
            RefTarget::normal(id.clone()),
        );
    }
    let head = tx
        .repo_mut()
        .new_commit(vec![id.clone()], repo.store().root_commit().tree())
        .set_description("Unbookmarked head")
        .write()
        .await
        .unwrap();
    tx.commit("populate picker").await.unwrap();
    let app = super::router(
        HOST.into(),
        super::Sources::Single(
            workspace.repo_loader().clone(),
            crate::repository::WorkspaceId::test("test"),
        ),
    );
    let first = request(&app, "/workspace-revisions", StatusCode::OK).await;
    assert_eq!(first.matches("class=\"revision-label\"").count(), 18);
    assert!(first.contains("data-more=\"true\"") && !first.contains(">branch-29<"));
    let next = request(
        &app,
        "/workspace-revisions?offset=18&limit=1",
        StatusCode::OK,
    )
    .await;
    assert_eq!(next.matches("class=\"revision-label\"").count(), 1);
    assert!(next.contains(">branch-17<") && !first.contains(">branch-17<"));
    let filtered = request(
        &app,
        "/workspace-revisions?filter=BRANCH-29",
        StatusCode::OK,
    )
    .await;
    assert!(filtered.contains(">branch-29<") && filtered.contains("data-more=\"false\""));

    let change = head.change_id().reverse_hex();
    let short_change = crate::repository::short(&change);
    let filtered = request(
        &app,
        &format!("/workspace-revisions?filter={short_change}"),
        StatusCode::OK,
    )
    .await;
    let label = format!("Head {}", crate::repository::short(&head.id().hex()));
    assert!(filtered.contains(&format!(
        "<span class=\"revision-label\">{label}</span><small class=\"revision-meta\" title=\"{change}\">{short_change}</small>"
    )));
}

#[tokio::test]
async fn creates_an_issue_on_the_commit_pinned_in_the_url() {
    let dir = tempfile::tempdir().unwrap();
    let settings =
        UserSettings::from_config_and_home_dir(StackedConfig::with_defaults(), None).unwrap();
    let (workspace, repo) = Workspace::init_simple(&settings, dir.path(), WorkspaceName::DEFAULT)
        .await
        .unwrap();
    let root = repo.store().root_commit();
    let mut tx = repo.start_transaction();
    let historical = tx
        .repo_mut()
        .new_commit(vec![root.id().clone()], root.tree())
        .set_description("Historical change")
        .write()
        .await
        .unwrap();
    let working = tx
        .repo_mut()
        .new_commit(vec![historical.id().clone()], historical.tree())
        .set_description("Working change")
        .write()
        .await
        .unwrap();
    tx.repo_mut()
        .set_wc_commit(WorkspaceName::DEFAULT.to_owned(), working.id().clone())
        .unwrap();
    let before = tx.commit("create issue targets").await.unwrap();
    let ws = crate::repository::WorkspaceId::test("test");
    let loader = workspace.repo_loader();
    let app = super::router(
        HOST.into(),
        super::Sources::Single(loader.clone(), ws.clone()),
    );

    let id = historical.id().hex();
    let editor = request(
        &app,
        &format!("/issues/{id}?workspace={ws}&new=1"),
        StatusCode::OK,
    )
    .await;
    let (header, body) = editor
        .split("<form ")
        .skip(1)
        .filter_map(|form| form.split_once('>'))
        .find(|(header, _)| header.contains("class=\"issue-editor issue-compose\""))
        .unwrap();
    let (_, form_url) = get_form(header, body);
    let (_, fields) = form_url.split_once('?').unwrap();
    let preview = format!("/edit-impact?{fields}");
    assert_eq!(request(&app, &preview, StatusCode::OK).await, "1");
    let mut tx = before.start_transaction();
    tx.repo_mut()
        .new_commit(vec![historical.id().clone()], historical.tree())
        .set_description("New dependent change")
        .write()
        .await
        .unwrap();
    let before = tx.commit("add a descendant while editing").await.unwrap();
    let submit = async |expected| {
        app.handle(
            Request::builder()
                .method("POST")
                .uri("/issues")
                .header("host", HOST)
                .header("origin", format!("http://{HOST}"))
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!(
                    "{fields}&action=create&title=Pinned+issue&expected_descendants={expected}"
                )))
                .unwrap(),
        )
        .await
    };
    assert_eq!(submit(1).await.status(), StatusCode::CONFLICT);
    assert_eq!(
        loader.op_heads_store().get_op_heads().await.unwrap(),
        [before.op_id().clone()]
    );
    assert_eq!(request(&app, &preview, StatusCode::OK).await, "2");
    let response = submit(2).await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let location = response.headers()["location"].to_str().unwrap();
    assert!(
        request(&app, location, StatusCode::OK)
            .await
            .contains("Pinned issue")
    );

    let updated = loader.load_at_head(None).await.unwrap();
    let checkout = crate::repository::working_copy_commit(updated.view().store_view()).unwrap();
    let checkout = updated.store().get_commit_async(checkout).await.unwrap();
    assert_eq!(checkout.change_id(), working.change_id());
    let amended = updated
        .store()
        .get_commit_async(&checkout.parent_ids()[0])
        .await
        .unwrap();
    assert_eq!(amended.change_id(), historical.change_id());
    assert!(location.starts_with(&format!("/issues/{}?", amended.id().hex())));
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
        ("README.md", &b"# Welcome\n\n- [x] done\n\n```rs,no_run\nfn main() {}\n```\n\n```unrecognized\n<unknown>\n```\n\n<script>alert(1)</script>\n\n![img](https://elsewhere.test/)\n\n[unsafe](javascript:alert(1))\n"[..]),
        ("src/README.md", &b"# Source layout\n"[..]),
        ("src/a + &?.txt", &b"<example>\n"[..]),
        ("src/demo.rs", &b"/* multiline\r\n<continued> */\r\nfn main() {}"[..]),
        ("image.bin", &b"\0not text\n"[..]),
        (".issues/issue_01h5fskfskefp8qwnsyz5hj55t/info.md", &b"---\ntitle: 'Readme isn''t indexed'\nstatus: closed\nauthor: Ada Lovelace\ntags: needs review, docs\n---\n\nSee **README.md**."[..]),
        (".issues/issue_01h5fskfskefp8qwnsyz5hj55t/comment_01h5fskfskefp8qwnsyz5hj55v.md", &b"---\nauthor: Contributor <contributor@example.com>\ncreated: yesterday\n---\n\nOriginal comment\n\n```python\ndef example(): pass\n```\n"[..]),
        (".issues/issue_01h5fskfskefp8qwnsyz5hj55s.md", &b"# Legacy issue\n"[..]),
        (".issues/issue_01h5fskfskefp8qwnsyz5hj55s/comment_01h5fskfskefp8qwnsyz5hj55v.md", &b"Comment without info.md\n"[..]),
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
    tx.repo_mut().set_local_bookmark_target(
        RefName::new("feature/ui"),
        RefTarget::normal(commit.id().clone()),
    );
    let tip = tx.commit("add files").await.unwrap();
    let id = commit.id().hex();
    let op = tip.op_id().hex();
    let ws = crate::repository::WorkspaceId::test("test");
    let loader = workspace.repo_loader().clone();
    let app = super::router(
        HOST.to_owned(),
        super::Sources::Single(loader.clone(), crate::repository::WorkspaceId::test("test")),
    );

    let bookmark = request(&app, "/issues?ref=local%3Amain&new=1", StatusCode::OK).await;
    assert!(!bookmark.contains("Go to working copy"));
    let older_id = parent.id().hex();
    let older_op = repo.op_id().hex();
    for section in ["issues", "agents"] {
        let working_copy = format!("/{section}/{ws}");
        for url in [
            format!("/{section}?ref={older_id}"),
            format!("/{section}/{older_id}?workspace={ws}"),
            format!("{working_copy}?op={older_op}"),
        ] {
            let historical = request(&app, &url, StatusCode::OK).await;
            assert!(historical.contains(&format!(
                "You’re viewing {section} from a different revision"
            )));
            assert!(
                historical.contains(&format!("href=\"{working_copy}\">Go to working copy</a>"))
            );
        }
        for url in [working_copy, format!("/{section}/{older_id}")] {
            let page = request(&app, &url, StatusCode::OK).await;
            assert!(!page.contains("Go to working copy"));
        }
    }
    let fragment = request(
        &app,
        &format!("/issues?ref={older_id}&fragment=1"),
        StatusCode::OK,
    )
    .await;
    assert!(!fragment.contains("Go to working copy"));
    let editor = request(&app, "/issues?new=1", StatusCode::OK).await;
    assert!(
        editor.contains("Create Issue")
            && editor.contains("name=\"title\"")
            && editor.contains(&id)
    );
    let open = request(&app, "/issues?q=status%3Aopen", StatusCode::OK).await;
    assert!(open.contains("No matching issues."));
    assert_eq!(
        garnet_issues::ids(&commit)
            .await
            .unwrap()
            .into_iter()
            .collect::<Vec<_>>(),
        ["issue_01h5fskfskefp8qwnsyz5hj55t"]
    );
    assert!(
        garnet_issues::find_document(&commit, "issue_01h5fskfskefp8qwnsyz5hj55s")
            .await
            .unwrap()
            .is_none()
    );
    // Even with no open matches, tags on closed issues remain selectable.
    assert!(open.contains("data-filter=\"tag\" data-value=\"needs review\""));
    assert!(open.contains("data-filter=\"author\" data-value=\"Ada Lovelace\""));
    let tagged = request(
        &app,
        "/issues?q=status%3Aclosed&tag=needs+review",
        StatusCode::OK,
    )
    .await;
    assert!(tagged.contains("issue_01h5fskfskefp8qwnsyz5hj55t"));
    let closed = request(&app, "/issues?q=status%3Aclosed&fragment=1", StatusCode::OK).await;
    assert!(closed.contains("id=issue_01h5fskfskefp8qwnsyz5hj55t") && !closed.contains("<header"));
    let detail = request(
        &app,
        "/issues?id=issue_01h5fskfskefp8qwnsyz5hj55t",
        StatusCode::OK,
    )
    .await;
    assert!(detail.contains("<strong>README.md</strong>") && detail.contains("Edit issue"));
    assert!(detail.contains("Add a comment"));
    assert!(detail.contains("committed by Author") && !detail.contains("(edited)"));
    // A later manual Markdown edit is attributed to its actual committer, too.
    let issue_id = "issue_01h5fskfskefp8qwnsyz5hj55t";
    let issue_path = RepoPathBuf::from_internal_string(
        ".issues/issue_01h5fskfskefp8qwnsyz5hj55t/comment_01h5fskfskefp8qwnsyz5hj55v.md",
    )
    .unwrap();
    let mut changed = MergedTreeBuilder::new(commit.tree());
    let mut updated = &b"---\nauthor: Contributor <contributor@example.com>\ncreated: yesterday\n---\n\nUpdated comment"[..];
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
        .set_description("Update issue thread")
        .write()
        .await
        .unwrap();
    let listing = request(
        &app,
        &format!("/tree/{}", edited.id().hex()),
        StatusCode::OK,
    )
    .await;
    let rows = listing
        .split_once("<table class=\"directory-table\"")
        .unwrap()
        .1
        .split_once("</table>")
        .unwrap()
        .0
        .split("</tr>")
        .collect::<Vec<_>>();
    let issue_dir = rows.iter().find(|row| row.contains("/.issues\"")).unwrap();
    assert!(
        issue_dir.contains("Update issue thread")
            && issue_dir.contains(&super::repository::date(
                edited.committer().timestamp,
                "%Y-%m-%d %H:%M %:z"
            ))
    );
    let readme = rows
        .iter()
        .find(|row| row.contains("/README.md\""))
        .unwrap();
    assert!(
        readme.contains("Add first files")
            && readme.contains(&super::repository::date(
                commit.committer().timestamp,
                "%Y-%m-%d %H:%M %:z"
            ))
    );
    assert!(!listing.contains("href=\"/revisions/"));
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
        "/issues?id=issue_01h5fskfskefp8qwnsyz5hj55t&edit=1",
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
            "K".repeat(32)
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
    assert!(
        home.contains("type=\"checkbox\"") && home.contains("data-fence-language=\"rs\">fn main()")
    );
    let source = request(&app, &format!("/tree/{id}/src/demo.rs"), StatusCode::OK).await;
    let patch = request(
        &app,
        &format!("/commit/{id}?path=src/demo.rs"),
        StatusCode::OK,
    )
    .await;
    let continued = "&lt;continued&gt; */";
    assert!(source.contains("id=\"L2\"") && source.contains(continued));
    assert!(patch.contains(&format!("data-new=\"1\">{continued}</span>")));
    for page in [&home, &source, &patch] {
        assert!(!page.contains("<a-k>") && !page.contains("<a-c>"));
    }
    assert!(patch.contains("\\ No newline at end of file"));

    // A cold parse may legitimately miss the response budget. Check the raw
    // HTTP response once each input is warm, without relying on browser JS.
    let native = super::router_with_highlighting(
        HOST.to_owned(),
        super::Sources::Single(loader.clone(), crate::repository::WorkspaceId::test("test")),
        true,
    );
    let highlighted = async |url: &str| {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let html = request(&native, url, StatusCode::OK).await;
                if html.contains("data-prehighlighted=\"true\"") {
                    break html;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("no native highlighting for {url}"))
    };
    for url in ["/".to_owned(), format!("/tree/{id}/README.md")] {
        let rendered = highlighted(&url).await;
        assert!(rendered.contains("<a-k>fn</a-k>"), "{rendered}");
        assert!(rendered.contains("data-fence-language=\"unrecognized\">&lt;unknown&gt;\n"));
        assert!(rendered.contains("\n</code></pre>\n"));
    }
    let fence = highlighted("/issues?id=issue_01h5fskfskefp8qwnsyz5hj55t").await;
    assert!(fence.contains("<code data-prehighlighted=\"true\"><a-k>def</a-k>"));
    let code = highlighted(&format!("/tree/{id}/src/demo.rs")).await;
    assert!(code.contains(&format!("<code><a-c>{continued}</a-c></code>")));
    let diff = highlighted(&format!("/commit/{id}?path=src/demo.rs")).await;
    assert!(diff.contains(&format!("data-new=\"1\"><a-c>{continued}</a-c></span>")));
    let rust_diff = diff
        .split_once("data-source-path=\"src/demo.rs\"")
        .unwrap()
        .1;
    assert!(
        !rust_diff
            .split_once("</section>")
            .unwrap()
            .0
            .contains("data-version=")
    );

    assert!(home.contains("&lt;script&gt;"), "{home}");
    assert!(
        !home.split_once("<main>").unwrap().1.contains("<script")
            && home.contains("src=\"/navigation.js\"")
            && !home
                .split_once("class=\"panel readme\"")
                .unwrap()
                .1
                .contains("<img")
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
    assert!(before_tabs.contains(&format!("/tree/{ws}/main")));
    assert!(after_tabs.contains("name=\"ref\" value=\"@\""));
    let main = request(&app, "/?ref=local%3Amain", StatusCode::OK).await;
    assert!(main.contains("name=\"ref\" value=\"local:main\""));
    assert!(after_tabs.contains("class=\"quick-search\""));
    assert!(!tabs.contains("/search") && !tabs.contains("/commit/"));
    let dir_page = request(&app, &format!("/tree/{ws}/@/src"), StatusCode::OK).await;
    assert!(
        dir_page.contains(&format!("/tree/{ws}/@/src/a%20%2B%20%26%3F.txt")),
        "{dir_page}"
    );
    assert!(dir_page.contains("<h1>Source layout</h1>") && !dir_page.contains("<h1>Welcome</h1>"));
    let sidebar = dir_page
        .split_once("aria-label=\"File tree\"")
        .unwrap()
        .1
        .split_once("</nav>")
        .unwrap()
        .0;
    assert!(sidebar.contains("Toggle .issues") && sidebar.contains("demo.rs"));
    assert!(!sidebar.contains("issue_01h5")); // Sibling folder's children are fetched on expansion.
    let branch = request(
        &app,
        &format!("/tree/{id}/.issues?op={op}&view=branch"),
        StatusCode::OK,
    )
    .await;
    assert!(branch.contains("issue_01h5") && branch.contains(&op) && !branch.contains("demo.rs"));
    request(
        &app,
        &format!("/tree/{id}/image.bin?view=branch"),
        StatusCode::NOT_FOUND,
    )
    .await;
    let preview = request(&app, &format!("/tree/{id}/src/README.md"), StatusCode::OK).await;
    assert!(
        preview.contains("<h1>Source layout</h1>")
            && !preview.contains("Edit file")
            && !preview.contains("popovertarget=\"wc-actions\"")
    );
    assert!(preview.contains(&format!("selected={id}&amp;file=src%2FREADME.md")));
    let picker = request(
        &app,
        &format!("/workspace-revisions?workspace={ws}&selected={id}&file=src%2FREADME.md"),
        StatusCode::OK,
    )
    .await;
    assert!(
        picker.contains("Selected commit")
            && picker.contains(&format!("/tree/{id}/src/README.md?workspace={ws}"))
    );
    let slash = request(
        &app,
        &format!("/tree/{ws}/feature%2Fui/src/README.md"),
        StatusCode::OK,
    )
    .await;
    assert!(
        slash.contains("<h1>Source layout</h1>")
            && slash.contains(&format!("/history/{ws}/feature%2Fui"))
    );
    for target in [ws.to_string(), format!("{ws}/feature%2Fui"), id.clone()] {
        let history = request(&app, &format!("/history/{target}"), StatusCode::OK).await;
        assert!(
            history.contains("Add first files") && history.contains(&format!("/issues/{target}"))
        );
        let issues = request(
            &app,
            &format!("/issues/{target}?id=issue_01h5fskfskefp8qwnsyz5hj55t"),
            StatusCode::OK,
        )
        .await;
        assert!(issues.contains("Original comment"));
        assert_eq!(issues.contains("Edit issue"), target != id);
    }
    let md_code = request(
        &app,
        &format!("/tree/{id}/src/README.md?view=code"),
        StatusCode::OK,
    )
    .await;
    let md_patch = request(
        &app,
        &format!("/commit/{id}?path=src/README.md"),
        StatusCode::OK,
    )
    .await;
    for page in [&md_code, &md_patch] {
        assert!(
            page.contains("# Source layout") && !page.contains("<a-tt>"),
            "{page}"
        );
    }
    let edit = request(
        &app,
        &format!("/tree/{id}/src/README.md?workspace={ws}&view=edit"),
        StatusCode::OK,
    )
    .await;
    assert!(edit.contains("Rendered preview") && edit.contains("/files/save"));
    let file = request(
        &app,
        &format!("/tree/{ws}/main/src/a%20%2B%20%26%3F.txt"),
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
        history.contains("aria-current=\"page\">History</a>")
            && history.contains("Add first files")
            && history.contains("Beginning of history")
            && !history.contains("1970-01-01")
            && history.contains(&format!(
                "data-copy=\"{}\" aria-label=\"Copy change ID\"",
                commit.change_id().reverse_hex()
            ))
            && history.contains(&format!("data-copy=\"{id}\" aria-label=\"Copy commit ID\""))
            && history.contains("class=\"toggle revision-select\""),
        "{history}"
    );
    let root_id = parent.id().hex();
    let inspected = request(
        &app,
        &format!("/commit/{root_id}?workspace={ws}&viewed={id}&ref=local%3Amain&op={op}"),
        StatusCode::OK,
    )
    .await;
    let nav = inspected
        .split_once("<nav aria-label=\"Repository\">")
        .unwrap()
        .1
        .split_once("</nav>")
        .unwrap()
        .0;
    assert!(
        nav.contains(&format!("/tree/{ws}/main")) && nav.contains(&format!("/history/{ws}/main"))
    );
    let (_, select_root) = revision_selection(&inspected);
    assert!(select_root.starts_with(&format!("/commit/{root_id}?workspace={ws}")));
    assert!(select_root.contains(&format!("viewed={root_id}")));
    assert!(select_root.contains("prev=local%3Amain"));
    assert!(
        inspected.contains("Beginning of history")
            && !inspected.contains("(No description)")
            && !inspected.contains("1970-01-01")
    );
    let diff = request(
        &app,
        &format!("/commit/{id}?op={op}&path=src%2Fa+%2B+%26%3F.txt"),
        StatusCode::OK,
    )
    .await;
    assert!(
        diff.contains("from parent")
            && diff.contains("+<span data-new=\"0\">&lt;example&gt;</span>"),
        "{diff}"
    );
    // The card ends with totals for the whole comparison; a rule separates it
    // from the changed-files tree and the selected file's diff.
    let (card, viewer) = diff.split_once("<hr class=\"diff-rule\">").unwrap();
    assert!(
        card.contains("<strong>9</strong> files changed") && card.contains("class=\"additions\">+")
    );
    assert!(!card.contains("diff-tree") && !card.contains("(partial)"));
    let tree = viewer
        .split_once("class=\"diff-tree\"")
        .unwrap()
        .1
        .split_once("</nav>")
        .unwrap()
        .0;
    assert_eq!(tree.matches("<a href=").count(), 9);
    assert_eq!(tree.matches("aria-current=\"page\"").count(), 1);
    assert!(
        tree.contains("title=\"src\"")
            && tree.contains("title=\".issues\"")
            && !tree.contains("title=\"docs")
    );
    let selected = tree
        .split("<a href=")
        .find(|link| link.contains("aria-current=\"page\""))
        .unwrap();
    assert!(
        selected.contains("a + &amp;?.txt")
            && selected.starts_with("\"#diff-")
            && selected.contains("diff-status added")
    );
    assert!(tree.find("title=\"src\"").unwrap() < tree.find("README.md (added)").unwrap());
    // Every changed file's diff is on the page; the tree links jump to them.
    assert_eq!(viewer.matches("class=\"panel patch\"").count(), 9);
    for index in 0..9 {
        assert!(
            tree.contains(&format!("href=\"#diff-{index}\""))
                && viewer.contains(&format!("id=\"diff-{index}\""))
        );
    }
    assert!(
        viewer.contains("# Welcome")
            && viewer.contains("Binary file")
            && !viewer.contains("Load this diff")
    );
    // Diffs are stacked in the tree's order: directories before the files beside them.
    let anchors = |html: &str, prefix: &str| {
        html.split(prefix)
            .skip(1)
            .map(|rest| rest.split('"').next().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    let listed = anchors(tree, "href=\"#");
    assert_eq!(
        listed,
        anchors(
            viewer.split_once("class=\"diff-files\"").unwrap().1,
            "class=\"panel patch\" id=\""
        )
    );
    assert_ne!(
        listed,
        (0..7)
            .map(|index| format!("diff-{index}"))
            .collect::<Vec<_>>()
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
