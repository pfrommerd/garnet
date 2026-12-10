use super::*;

fn pressed_clocks(html: &str) -> impl Iterator<Item = String> {
    get_forms(html, "history-clock").filter_map(|(body, url)| {
        (body.contains("<button ") && body.contains("aria-pressed=\"true\"")).then_some(url)
    })
}

async fn submit(
    app: &Router,
    url: &str,
    description: &str,
    descendants: usize,
) -> topcoat::router::response::Response {
    let body = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("description", description)
        .append_pair("descendants", &descendants.to_string())
        .finish();
    app.handle(
        Request::builder()
            .method("POST")
            .uri(url)
            .header("host", HOST)
            .header("origin", format!("http://{HOST}"))
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(body))
            .unwrap(),
    )
    .await
}

async fn conflict(response: topcoat::router::response::Response) -> String {
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    String::from_utf8(body.to_vec()).unwrap()
}

#[tokio::test]
async fn amends_a_description_rebases_descendants_and_preserves_stale_drafts() {
    let dir = tempfile::tempdir().unwrap();
    let settings =
        UserSettings::from_config_and_home_dir(StackedConfig::with_defaults(), None).unwrap();
    let (workspace, repo) = Workspace::init_simple(&settings, dir.path(), WorkspaceName::DEFAULT)
        .await
        .unwrap();
    let root = repo.store().root_commit();
    let path = RepoPathBuf::from_internal_string("example.txt").unwrap();
    let file = repo
        .store()
        .write_file(&path, &mut &b"versioned content\n"[..])
        .await
        .unwrap();
    let mut tree = MergedTreeBuilder::new(root.tree());
    tree.set_or_remove(
        path,
        Some(TreeValue::File {
            id: file,
            executable: false,
            copy_id: CopyId::placeholder(),
        }),
    );
    let mut tx = repo.start_transaction();
    let original = tx
        .repo_mut()
        .new_commit(vec![root.id().clone()], tree.write_tree().await.unwrap())
        .set_description("Original description")
        .write()
        .await
        .unwrap();
    let child = tx
        .repo_mut()
        .new_commit(vec![original.id().clone()], original.tree())
        .set_description("Child")
        .write()
        .await
        .unwrap();
    let leaf = tx
        .repo_mut()
        .new_commit(vec![child.id().clone()], child.tree())
        .set_description("Leaf")
        .write()
        .await
        .unwrap();
    tx.repo_mut()
        .set_wc_commit(WorkspaceName::DEFAULT.to_owned(), leaf.id().clone())
        .unwrap();
    let bookmark = RefName::new("subject");
    tx.repo_mut()
        .set_local_bookmark_target(bookmark, RefTarget::normal(original.id().clone()));
    let before = tx.commit("create stack").await.unwrap();
    let loader = workspace.repo_loader();
    let ws = crate::repository::WorkspaceId::test("test");
    let app = super::super::router(
        HOST.to_owned(),
        super::super::Sources::Single(loader.clone(), ws.clone()),
    );
    let detail = format!("/commit/{}?workspace={ws}", original.id().hex());
    let page = request(&app, &detail, StatusCode::OK).await;
    let nav = page
        .split_once("<nav aria-label=\"Repository\">")
        .unwrap()
        .1
        .split_once("</nav>")
        .unwrap()
        .0;
    assert!(nav.contains(&format!("href=\"/tree/{ws}?")));
    assert!(!nav.contains(&format!("/tree/{}", original.id().hex())));
    let (select, selected_url) = revision_selection(&page);
    assert!(select.contains("aria-pressed=\"false\""));
    assert!(select.contains("m5.5 4.5-3.5 3.5 3.5 3.5M10.5"));
    assert!(selected_url.starts_with(&detail));
    assert!(selected_url.contains("prev=%40"));
    let selected_page = request(&app, &selected_url, StatusCode::OK).await;
    assert!(selected_page.contains(">Original description</pre>"));
    assert!(selected_page.contains(&format!(
        "href=\"/tree/{}?workspace={ws}",
        original.id().hex()
    )));
    let (undo, undo_url) = revision_selection(&selected_page);
    assert!(undo.contains("aria-pressed=\"true\""));
    assert!(undo_url.contains("ref=%40") && !undo_url.contains("prev="));
    let restored = request(&app, &undo_url, StatusCode::OK).await;
    assert!(restored.contains(&format!("href=\"/tree/{ws}?")));
    assert!(
        revision_selection(&restored)
            .0
            .contains("aria-pressed=\"false\"")
    );
    let detached_url = format!("/commit/{}", original.id().hex());
    let detached = request(&app, &detached_url, StatusCode::OK).await;
    let (_, select_detached) = revision_selection(&detached);
    let selected_detached = request(&app, &select_detached, StatusCode::OK).await;
    let (undo, restore_detached) = revision_selection(&selected_detached);
    assert!(undo.contains("aria-pressed=\"true\""));
    assert_eq!(restore_detached, detached_url);
    let pinned_context = request(
        &app,
        &format!("{detail}&viewed={}", child.id().hex()),
        StatusCode::OK,
    )
    .await;
    let nav = pinned_context
        .split_once("<nav aria-label=\"Repository\">")
        .unwrap()
        .1
        .split_once("</nav>")
        .unwrap()
        .0;
    assert!(nav.contains(&format!("href=\"/tree/{}?workspace={ws}", child.id().hex())));
    assert!(
        page.find("aria-label=\"Edit description\"").unwrap()
            < page.find("aria-label=\"Select this commit\"").unwrap()
    );
    let (edit_button, editor_path) = get_forms(&page, "commit-edit").next().unwrap();
    assert!(
        edit_button.contains("data-slot=\"toggle\"") && edit_button.contains("type=\"submit\"")
    );
    assert!(editor_path.contains(&format!("op={}", before.op_id().hex())));
    assert!(editor_path.contains("edit=description"));
    let (history_button, _) = get_forms(&page, "history-clock").next().unwrap();
    assert!(!history_button.contains(" disabled"));
    let editor = request(&app, &editor_path, StatusCode::OK).await;
    let (history_button, _) = get_forms(&editor, "history-clock").next().unwrap();
    assert!(history_button.contains(" disabled"));
    assert!(editor.contains("title=\"Editing description\""));
    assert!(editor.contains("Change and Rebase 2 Commits"));
    assert!(editor.contains("Original description</textarea>"));
    assert!(editor.contains("aria-label=\"Commit description\""));
    assert!(!editor.contains("<label for=\"commit-description\""));
    let leaf_path = format!(
        "/commit/{}?workspace={ws}&edit=description",
        leaf.id().hex()
    );
    let leaf_editor = request(&app, &leaf_path, StatusCode::OK).await;
    assert!(leaf_editor.contains("commit-empty-diff\">No file changes."));
    assert!(leaf_editor.contains(">Change Description<"));
    let root_path = format!(
        "/commit/{}?workspace={ws}&edit=description",
        root.id().hex()
    );
    let root_page = request(&app, &root_path, StatusCode::OK).await;
    assert!(root_page.contains("The root commit cannot be edited."));
    assert!(!root_page.contains("name=\"description\""));

    let retry = conflict(submit(&app, &detail, "My draft", 1).await).await;
    let (history_button, _) = get_forms(&retry, "history-clock").next().unwrap();
    assert!(history_button.contains(" disabled"));
    assert!(retry.contains("My draft</textarea>"));
    assert!(retry.contains("Review the new count"));
    assert!(retry.contains("Change and Rebase 2 Commits"));
    assert_eq!(
        loader.op_heads_store().get_op_heads().await.unwrap(),
        [before.op_id().clone()]
    );

    let saved = submit(&app, &detail, "Updated description\r\n\r\nMore detail", 2).await;
    assert_eq!(saved.status(), StatusCode::SEE_OTHER);
    let after = loader.load_at_head(None).await.unwrap();
    let amended_id = after
        .view()
        .get_local_bookmark(bookmark)
        .as_normal()
        .unwrap();
    let amended = after.store().get_commit_async(amended_id).await.unwrap();
    let amended_url = format!("/commit/{}?workspace={ws}", amended_id.hex());
    assert_eq!(saved.headers()["location"], amended_url);
    assert_ne!(amended.id(), original.id());
    assert_eq!(amended.change_id(), original.change_id());
    assert_eq!(amended.description(), "Updated description\n\nMore detail");
    assert_eq!(amended.tree_ids(), original.tree_ids());
    assert_eq!(amended.author(), original.author());
    let new_leaf = after
        .store()
        .get_commit_async(
            after
                .view()
                .get_wc_commit_id(WorkspaceName::DEFAULT)
                .unwrap(),
        )
        .await
        .unwrap();
    let new_child = after
        .store()
        .get_commit_async(&new_leaf.parent_ids()[0])
        .await
        .unwrap();
    assert_eq!(new_leaf.change_id(), leaf.change_id());
    assert_eq!(new_child.change_id(), child.change_id());
    assert_eq!(new_child.parent_ids(), std::slice::from_ref(amended_id));

    let old_editor = request(&app, &editor_path, StatusCode::OK).await;
    let heading = old_editor
        .split_once("<h2>Change ")
        .unwrap()
        .1
        .split_once("</h2>")
        .unwrap()
        .0;
    assert!(heading.contains("outdated-badge") && heading.contains(">Outdated<"));
    assert!(old_editor.contains("Only the current version of this change can be edited."));
    assert!(!old_editor.contains("name=\"description\""));

    let latest_evolution = format!("/history/{}?workspace={ws}&evolution=1", amended_id.hex());
    let older_evolution = format!(
        "/history/{}?workspace={ws}&evolution=1",
        original.id().hex()
    );
    let newest = request(&app, &latest_evolution, StatusCode::OK).await;
    assert!(newest.contains("Version 2 of 2") && newest.contains("data-evolution=\"older\""));
    assert!(!newest.contains("data-evolution=\"newer\"") && !newest.contains("outdated-badge"));
    assert!(newest.contains(&format!("data-copy=\"{}\"", new_child.id().hex())));
    assert!(
        newest
            .split_once("class=\"history-graph\"")
            .unwrap()
            .1
            .contains(">Working copy<")
    );
    let oldest = request(&app, &older_evolution, StatusCode::OK).await;
    assert!(oldest.contains("Version 1 of 2") && oldest.contains("data-evolution=\"newer\""));
    assert!(!oldest.contains("data-evolution=\"older\""));
    assert!(oldest.contains("Original description</a>") && oldest.contains(">Outdated<"));
    let (above_graph, graph) = oldest.split_once("class=\"history-graph\"").unwrap();
    let inspected = above_graph
        .split_once("<a class=\"summary\" href=\"")
        .unwrap()
        .1
        .split_once('"')
        .unwrap()
        .0
        .replace("&amp;", "&");
    assert!(
        inspected.contains("ref=%40")
            && inspected.contains(&format!("viewed={}", new_leaf.id().hex()))
    );
    assert!(
        above_graph.contains("history-evolution-pinned")
            && above_graph.contains(">Original description</a>")
            && above_graph.contains("data-evolution=\"newer\"")
            && !above_graph.contains("data-browsing-change=")
            && !above_graph.contains("history-tracks")
    );
    assert!(
        graph.contains(">Original description<")
            && graph.contains("id=\"history-inline-version\"")
            && graph.contains("<circle r=\"4\" class=\"selected\"")
            && graph.contains("data-evolution=\"newer\"")
    );
    assert!(oldest.contains(&format!("data-copy=\"{}\"", child.id().hex())));
    assert!(!oldest.contains(&format!("data-copy=\"{}\"", new_child.id().hex())));
    let old_leaf = oldest
        .split_once(&format!("data-history-commit=\"{}\"", leaf.id().hex()))
        .unwrap()
        .1
        .split_once("</article>")
        .unwrap()
        .0;
    assert!(old_leaf.contains(">Working copy<") && old_leaf.contains(">Outdated<"));
    assert!(
        old_leaf.contains("data-browsing-change=\"true\"")
            && pressed_clocks(old_leaf).next().is_none()
    );
    assert!(!oldest.contains(">Close evolution<"));
    assert_eq!(pressed_clocks(&oldest).count(), 2);
    assert_eq!(oldest.matches("id=\"history-clock\"").count(), 1);
    let toggle = pressed_clocks(&oldest).next().unwrap();
    let off = toggle.split_once('#').unwrap().0;
    assert!(!off.contains("evolution=1"));
    let closed = request(&app, off, StatusCode::OK).await;
    assert!(
        pressed_clocks(&closed).next().is_none() && !closed.contains("data-evolution=\"newer\"")
    );
    let graph_fragment = request(
        &app,
        &format!("{older_evolution}&fragment=evolution"),
        StatusCode::OK,
    )
    .await;
    assert!(
        graph_fragment.starts_with("<div data-evolution-fragment=\"history\"")
            && !graph_fragment.contains("<header")
    );

    let paged = request(&app, &format!("{older_evolution}&offset=3"), StatusCode::OK).await;
    let (above_graph, graph) = paged.split_once("class=\"history-graph\"").unwrap();
    let pinned = above_graph
        .split_once("class=\"history-evolution-pinned\"")
        .unwrap()
        .1
        .split_once("</section>")
        .unwrap()
        .0;
    assert!(pinned.contains(">Original description</a>") && pinned.contains(">Outdated<"));
    assert!(pressed_clocks(pinned).count() == 1 && pinned.contains("data-evolution=\"newer\""));
    assert!(pinned.contains("offset=3#history-clock") && !pinned.contains("history-tracks"));
    assert!(graph.contains(">Beginning of history<") && !graph.contains(">Original description<"));
    assert!(!graph.contains("id=\"history-inline-version\""));

    let next_page = request(
        &app,
        &format!("{latest_evolution}&offset=3&fragment=evolution"),
        StatusCode::OK,
    )
    .await;
    assert!(
        next_page.contains("history-evolution-pinned")
            && next_page.contains(">Updated description</a>")
    );

    let detail_fragment = request(
        &app,
        &format!("{amended_url}&evolution=1&fragment=evolution"),
        StatusCode::OK,
    )
    .await;
    assert!(detail_fragment.starts_with("<div data-evolution-fragment=\"commit\""));
    let card = detail_fragment
        .find("class=\"panel commit-detail\"")
        .unwrap();
    assert!(detail_fragment.find("data-evolution=\"older\"").unwrap() < card);
    assert!(
        detail_fragment
            .find("data-evolution-edge=\"newer\"")
            .unwrap()
            > card
    );
    assert!(
        pressed_clocks(&detail_fragment).count() == 1
            && detail_fragment.contains("Updated description")
    );
    assert!(detail_fragment.contains("data-source-path=\"example.txt\""));
    let older_link = detail_fragment
        .split("<a class=\"button evolution-arrow\" href=\"")
        .nth(1)
        .unwrap()
        .split_once('#')
        .unwrap()
        .0
        .replace("&amp;", "&");
    assert!(older_link.starts_with(&format!("/commit/{}?", original.id().hex())));
    let older_detail = request(
        &app,
        &format!("{older_link}&fragment=evolution"),
        StatusCode::OK,
    )
    .await;
    assert!(
        older_detail.contains("data-evolution=\"newer\"")
            && older_detail.contains("data-evolution-edge=\"older\"")
    );
    assert!(
        older_detail.contains(">Original description</pre>") && older_detail.contains(">Outdated<")
    );
    assert!(
        older_detail.contains("Edit description unavailable")
            && older_detail.contains("data-source-path=\"example.txt\"")
    );
    let (_, select_older) = revision_selection(&older_detail);
    assert!(select_older.starts_with(&format!("/commit/{}?", original.id().hex())));
    assert!(select_older.contains("evolution=1"));

    let stale = conflict(submit(&app, &editor_path, "Another draft", 2).await).await;
    assert!(stale.contains("Another draft</textarea>"));
    assert!(!stale.contains("Change and Rebase 2 Commits"));
    let unchanged = submit(&app, &amended_url, amended.description(), 2).await;
    assert_eq!(unchanged.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        loader.op_heads_store().get_op_heads().await.unwrap(),
        [after.op_id().clone()]
    );

    let mut tx = after.start_transaction();
    tx.repo_mut()
        .new_commit(amended.parent_ids().to_vec(), amended.tree())
        .set_change_id(amended.change_id().clone())
        .set_description("Divergent description")
        .write()
        .await
        .unwrap();
    let divergent = tx.commit("create divergent change").await.unwrap();
    let page = request(&app, &amended_url, StatusCode::OK).await;
    assert!(page.contains("Resolve the divergent versions of this change before editing."));
    assert!(!page.contains("outdated-badge"));
    let rejected = conflict(submit(&app, &amended_url, "Blocked draft", 2).await).await;
    assert!(rejected.contains("Blocked draft</textarea>"));
    assert_eq!(
        loader.op_heads_store().get_op_heads().await.unwrap(),
        [divergent.op_id().clone()]
    );
}
