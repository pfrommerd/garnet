use super::*;

#[tokio::test]
async fn history_expands_toward_newer_commits_and_keeps_forks_along_older_history() {
    let dir = tempfile::tempdir().unwrap();
    let settings =
        UserSettings::from_config_and_home_dir(StackedConfig::with_defaults(), None).unwrap();
    let (workspace, repo) = Workspace::init_simple(&settings, dir.path(), WorkspaceName::DEFAULT)
        .await
        .unwrap();
    let root = repo.store().root_commit();
    let mut tx = repo.start_transaction();
    let fork = tx
        .repo_mut()
        .new_commit(vec![root.id().clone()], root.tree())
        .set_description("Old fork point")
        .write()
        .await
        .unwrap();
    tx.repo_mut()
        .new_commit(vec![fork.id().clone()], fork.tree())
        .set_description("Side branch off old fork")
        .write()
        .await
        .unwrap();
    let mut head = fork;
    let mut anchor = None;
    let mut selected_id = None;
    for n in 1..=70 {
        head = tx
            .repo_mut()
            .new_commit(vec![head.id().clone()], head.tree())
            .set_description(format!("Spine {n}"))
            .write()
            .await
            .unwrap();
        if n == 45 {
            anchor = Some(head.id().hex());
        }
        if n == 40 {
            selected_id = Some(head.id().hex());
        }
    }
    tx.repo_mut()
        .set_wc_commit(WorkspaceName::DEFAULT.to_owned(), head.id().clone())
        .unwrap();
    tx.commit("build a long history").await.unwrap();
    let ws = crate::repository::WorkspaceId::test("test");
    let app = super::super::router(
        HOST.to_owned(),
        super::super::Sources::Single(workspace.repo_loader().clone(), ws.clone()),
    );
    let url = format!("/history/{}?workspace={ws}", anchor.unwrap());
    let initial = request(&app, &url, StatusCode::OK).await;
    assert!(initial.contains(">Spine 45<"));
    assert!(!initial.contains(">Spine 70<") && !initial.contains(">Side branch off old fork<"));
    assert!(initial.contains("d=\"M9 48 V100\""));
    assert!(initial.contains("d=\"M9 0 V52\""));

    let expansion = |direction| {
        initial
            .split_once(&format!("data-history-more=\"{direction}\" href=\""))
            .unwrap()
            .1
            .split_once('"')
            .unwrap()
            .0
            .replace("&amp;", "&")
    };
    let newer = request(
        &app,
        &format!("{}&fragment=evolution", expansion("newer")),
        StatusCode::OK,
    )
    .await;
    assert!(newer.contains(">Spine 70<") && newer.contains(">Spine 45<"));
    assert!(!newer.contains("data-history-more=\"newer\""));
    let selected_id = selected_id.unwrap();
    let row = format!("data-history-commit=\"{selected_id}\"");
    let (_, select) = revision_selection(newer.split_once(&row).unwrap().1);
    assert!(select.starts_with(&format!("/history/{selected_id}?workspace={ws}")));
    assert!(!select.contains("offset=") && !select.contains("count="));
    let selected = request(&app, &select, StatusCode::OK).await;
    assert!(selected.contains(">Spine 40<") && !selected.contains(">Spine 70<"));
    assert_eq!(
        selected.matches("data-history-commit=").count(),
        crate::repository::HISTORY_LENGTH
    );
    let selected_card = selected
        .split_once(&row)
        .unwrap()
        .1
        .split_once("</article>")
        .unwrap()
        .0;
    assert!(selected_card.contains("data-current-commit=\"true\""));
    let (_, restore) = revision_selection(selected_card);
    assert!(!restore.contains("offset=") && !restore.contains("count="));
    let restored = request(&app, &restore, StatusCode::OK).await;
    assert!(restored.contains(">Spine 45<") && !restored.contains(">Spine 70<"));
    let older = request(
        &app,
        &format!("{}&fragment=evolution", expansion("older")),
        StatusCode::OK,
    )
    .await;
    assert!(older.contains(">Spine 45<") && older.contains(">Side branch off old fork<"));
    assert!(
        older.find(">Side branch off old fork<").unwrap() < older.find(">Old fork point<").unwrap()
    );
    assert_eq!(
        older.matches("class=\"history-band\"").count(),
        older.matches("data-history-commit=").count()
    );
}

#[tokio::test]
async fn history_draws_forks_merges_and_path_relevant_branches() {
    let dir = tempfile::tempdir().unwrap();
    let settings =
        UserSettings::from_config_and_home_dir(StackedConfig::with_defaults(), None).unwrap();
    let (workspace, repo) = Workspace::init_simple(&settings, dir.path(), WorkspaceName::DEFAULT)
        .await
        .unwrap();
    let root = repo.store().root_commit();
    let mut tx = repo.start_transaction();
    let base = tx
        .repo_mut()
        .new_commit(vec![root.id().clone()], root.tree())
        .set_description("Graph base")
        .write()
        .await
        .unwrap();
    let path = RepoPathBuf::from_internal_string("src/main.rs").unwrap();
    let file_id = repo
        .store()
        .write_file(&path, &mut &b"fn main() {}\n"[..])
        .await
        .unwrap();
    let mut tree = MergedTreeBuilder::new(base.tree());
    tree.set_or_remove(
        path,
        Some(TreeValue::File {
            id: file_id,
            executable: false,
            copy_id: CopyId::placeholder(),
        }),
    );
    let relevant = tx
        .repo_mut()
        .new_commit(vec![base.id().clone()], tree.write_tree().await.unwrap())
        .set_description("Branch edits source")
        .write()
        .await
        .unwrap();
    let sibling = tx
        .repo_mut()
        .new_commit(vec![base.id().clone()], base.tree())
        .set_description("Sibling branch")
        .write()
        .await
        .unwrap();
    let merge = tx
        .repo_mut()
        .new_commit(
            vec![relevant.id().clone(), sibling.id().clone()],
            relevant.tree(),
        )
        .set_description("Merge both branches")
        .write()
        .await
        .unwrap();
    tx.repo_mut()
        .set_wc_commit(WorkspaceName::DEFAULT.to_owned(), merge.id().clone())
        .unwrap();
    tx.repo_mut()
        .set_local_bookmark_target(RefName::new("main"), RefTarget::normal(base.id().clone()));
    tx.commit("make graph").await.unwrap();
    let ws = crate::repository::WorkspaceId::test("test");
    let app = super::super::router(
        HOST.to_owned(),
        super::super::Sources::Single(workspace.repo_loader().clone(), ws.clone()),
    );
    let url = format!("/history/{}?workspace={ws}", base.id().hex());
    let graph = request(&app, &url, StatusCode::OK).await;
    let merge_row = graph.find(">Merge both branches<").unwrap();
    let base_row = graph.find(">Graph base<").unwrap();
    assert!(merge_row < base_row);
    assert!(graph[merge_row..base_row].contains(">Branch edits source<"));
    assert!(graph[merge_row..base_row].contains(">Sibling branch<"));
    assert!(!graph.contains("data-history-column=\"side\""));

    // Changing the browsing commit leaves the graph centered on the base, but
    // moves the sibling (not an ancestor or descendant of the selection) right.
    let browse_branch = request(
        &app,
        &format!("{url}&viewed={}", relevant.id().hex()),
        StatusCode::OK,
    )
    .await;
    let row = |id: &str| format!("data-history-commit=\"{id}\"");
    let sibling_at = browse_branch.find(&row(&sibling.id().hex())).unwrap();
    let sibling_band = browse_branch[..sibling_at]
        .rsplit_once("class=\"history-band\"")
        .unwrap()
        .1;
    let right_rail = sibling_band
        .split_once("data-history-rail=\"right\"")
        .unwrap()
        .1;
    assert!(right_rail.contains("<circle r=\"4\""));
    assert!(
        browse_branch[sibling_at..]
            .split_once('>')
            .unwrap()
            .0
            .contains("data-history-column=\"side\"")
    );
    let main = browse_branch
        .split_once(&row(&merge.id().hex()))
        .unwrap()
        .1
        .split_once('>')
        .unwrap()
        .0;
    assert!(main.contains("data-history-column=\"main\""));

    let branch_url = format!("/history/{}?workspace={ws}", relevant.id().hex());
    let branch_graph = request(&app, &branch_url, StatusCode::OK).await;
    assert!(branch_graph.contains("class=\"history-bridge\" data-crossing=\"true\""));
    let bands: Vec<_> = branch_graph
        .split("class=\"history-band\">")
        .skip(1)
        .collect();
    assert!(
        bands
            .iter()
            .all(|band| band.matches("data-history-commit=").count() == 1)
    );
    let main = bands
        .iter()
        .position(|band| band.contains(">Branch edits source<"))
        .unwrap();
    let side = bands
        .iter()
        .position(|band| band.contains(">Sibling branch<"))
        .unwrap();
    // The newer sibling keeps its position instead of being moved after the main card.
    assert!(side < main);
    for (band, marker_side) in [(bands[main], "left"), (bands[side], "right")] {
        let rail = band
            .split_once(&format!("data-history-rail=\"{marker_side}\""))
            .unwrap()
            .1;
        assert!(
            rail.split_once("</div>")
                .unwrap()
                .0
                .contains("y=\"50%\" width=\"1\"")
        );
    }
    let single_side = request(
        &app,
        &format!("{branch_url}&offset=1&count=1"),
        StatusCode::OK,
    )
    .await;
    assert!(single_side.contains("data-history-column=\"side\""));
    assert_eq!(single_side.matches("class=\"history-band\"").count(), 1);
    let (_, right_rail) = single_side
        .split_once("class=\"history-band\"")
        .unwrap()
        .1
        .split_once("data-history-rail=\"right\"")
        .unwrap();
    assert!(right_rail.contains("y=\"50%\" width=\"1\""));
    assert!(graph.contains("class=\"history-tracks\""));
    assert!(graph.contains("class=\"direct\""));
    assert!(graph.contains("class=\"history-markers\""));
    assert!(graph.contains("<circle r=\"4\" class=\"selected\""));
    let cards = graph.split_once("class=\"history-graph\"").unwrap().1;
    assert!(!cards.contains(">Browse<"));
    assert!(!cards.contains("data-lane="));
    assert_eq!(cards.matches("data-browsing-change=\"true\"").count(), 1);

    // The graph is centered on the base, but the workspace is browsing the merge.
    let inspected_url = format!("{url}&viewed={}&evolution=1", merge.id().hex());
    let inspected = request(&app, &inspected_url, StatusCode::OK).await;
    let marker_selected = |html: &str, id: &str| {
        let graph = html.split_once("class=\"history-graph\"").unwrap().1;
        let before_card = graph
            .split_once(&format!("data-history-commit=\"{id}\""))
            .unwrap()
            .0;
        before_card
            .rsplit_once("class=\"history-band\"")
            .unwrap()
            .1
            .contains("<circle r=\"4\" class=\"selected\"")
    };
    assert!(marker_selected(&inspected, &base.id().hex()));
    assert!(!marker_selected(&inspected, &merge.id().hex()));

    // Evolution makes the inspected version and its lineage primary, not the
    // other branch selected in the workspace picker.
    let browsing_sibling = format!("{branch_url}&viewed={}", sibling.id().hex());
    for evolving in [false, true] {
        let url = format!("{browsing_sibling}&evolution={}", usize::from(evolving));
        let page = request(&app, &url, StatusCode::OK).await;
        let graph = page.split_once("class=\"history-graph\"").unwrap().1;
        for (commit, primary) in [
            (&base, true),
            (&merge, true),
            (&relevant, evolving),
            (&sibling, !evolving),
        ] {
            let (_, attrs) = graph.split_once(&row(&commit.id().hex())).unwrap();
            let column = if primary { "main" } else { "side" };
            assert!(
                attrs
                    .split_once('>')
                    .unwrap()
                    .0
                    .contains(&format!("data-history-column=\"{column}\""))
            );
        }
    }

    let (_, off) = get_forms(&inspected, "history-clock")
        .find(|(body, _)| body.contains("aria-pressed=\"true\""))
        .unwrap();
    let off = off.split_once('#').unwrap().0;
    let closed = request(&app, &format!("{off}&fragment=evolution"), StatusCode::OK).await;
    assert!(!closed.contains("data-evolution-selected="));
    assert!(!marker_selected(&closed, &base.id().hex()));
    assert!(marker_selected(&closed, &merge.id().hex()));

    assert!(graph.contains("aria-label=\"Select this commit\""));
    let (clock, on) = get_forms(&graph, "history-clock").next().unwrap();
    let button = clock
        .split_once("<button ")
        .unwrap()
        .1
        .split_once('>')
        .unwrap()
        .0;
    assert!(button.contains("class=\"toggle\"") && button.contains("data-slot=\"toggle\""));
    assert!(button.contains("type=\"submit\"") && button.contains("aria-pressed=\"false\""));
    assert!(!button.contains("hidden"));
    assert!(graph.contains("/history-transitions.css"));
    assert!(!graph.contains("history-clock-live") && !graph.contains("history-clock-fallback"));
    let opened = request(&app, on.split_once('#').unwrap().0, StatusCode::OK).await;
    assert!(
        get_forms(&opened, "history-clock")
            .any(|(clock, _)| clock.contains("aria-pressed=\"true\""))
    );

    let filtered = request(&app, &format!("{url}&path=src"), StatusCode::OK).await;
    assert!(filtered.contains("Changes in <code>src</code>"));
    assert!(filtered.contains(">Branch edits source<") && filtered.contains(">Graph base<"));
    assert!(!filtered.contains(">Sibling branch<"));

    let head = request(&app, &format!("{url}&offset=0&count=2"), StatusCode::OK).await;
    assert!(head.contains(">Merge both branches<") && !head.contains(">Graph base<"));
    let older = head
        .split_once("data-history-more=\"older\" href=\"")
        .unwrap()
        .1
        .split_once('"')
        .unwrap()
        .0
        .replace("&amp;", "&");
    let expanded = request(&app, &format!("{older}&fragment=evolution"), StatusCode::OK).await;
    assert!(expanded.contains(">Merge both branches<") && expanded.contains(">Graph base<"));

    let tail = request(&app, &format!("{url}&offset=2&count=2"), StatusCode::OK).await;
    assert!(!tail.contains(">Merge both branches<") && tail.contains(">Graph base<"));
    let newer = tail
        .split_once("data-history-more=\"newer\" href=\"")
        .unwrap()
        .1
        .split_once('"')
        .unwrap()
        .0
        .replace("&amp;", "&");
    let expanded = request(&app, &format!("{newer}&fragment=evolution"), StatusCode::OK).await;
    assert!(expanded.contains(">Merge both branches<") && expanded.contains(">Graph base<"));

    let bookmark_url = format!("/history/{ws}/main?offset=0&count=3");
    let bookmarked = request(&app, &bookmark_url, StatusCode::OK).await;
    let relevant_row = row(&relevant.id().hex());
    let merge_row = row(&merge.id().hex());
    let (select, select_relevant) =
        revision_selection(bookmarked.split_once(&relevant_row).unwrap().1);
    assert!(select.contains("m5.5 4.5-3.5 3.5 3.5 3.5M10.5"));
    assert!(select_relevant.starts_with(&branch_url));
    assert!(!select_relevant.contains("offset=") && !select_relevant.contains("count="));
    assert!(select_relevant.contains("prev=local%3Amain"));
    let selected = request(&app, &select_relevant, StatusCode::OK).await;
    assert!(selected.contains(&format!(
        "href=\"/tree/{}?workspace={ws}",
        relevant.id().hex()
    )));
    let relevant_card = selected.split_once(&relevant_row).unwrap().1;
    let (undo, restore_bookmark) = revision_selection(relevant_card);
    assert!(undo.contains("aria-pressed=\"true\""));
    assert!(
        restore_bookmark.starts_with(&format!("/history/{ws}/main?"))
            && !restore_bookmark.contains("prev=")
    );
    let restored = request(&app, &restore_bookmark, StatusCode::OK).await;
    assert!(restored.contains(&format!("href=\"/tree/{ws}/main?")));
    assert!(!restored.contains("data-history-more=\"older\""));
    let (_, evolution) = get_forms(relevant_card, "history-clock").next().unwrap();
    assert!(evolution.contains("prev=local%3Amain"));
    let (_, select_merge) = revision_selection(selected.split_once(&merge_row).unwrap().1);
    assert!(select_merge.contains(&format!("prev={}", relevant.id().hex())));
    let selected_merge = request(&app, &select_merge, StatusCode::OK).await;
    let (_, restore_relevant) =
        revision_selection(selected_merge.split_once(&merge_row).unwrap().1);
    assert!(restore_relevant.starts_with(&branch_url));
    assert!(!restore_relevant.contains("prev="));
    let restored = request(&app, &restore_relevant, StatusCode::OK).await;
    assert!(restored.contains(&format!(
        "href=\"/tree/{}?workspace={ws}",
        relevant.id().hex()
    )));
}
