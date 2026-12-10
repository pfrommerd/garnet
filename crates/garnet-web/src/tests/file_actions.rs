use super::*;

#[tokio::test]
async fn create_rename_and_delete_in_the_listed_revision() {
    let dir = tempfile::tempdir().unwrap();
    let settings =
        UserSettings::from_config_and_home_dir(StackedConfig::with_defaults(), None).unwrap();
    let (workspace, repo) = Workspace::init_simple(&settings, dir.path(), WorkspaceName::DEFAULT)
        .await
        .unwrap();
    let ws = crate::repository::WorkspaceId::test("test");
    let app = super::super::router(
        HOST.into(),
        super::super::Sources::Single(workspace.repo_loader().clone(), ws.clone()),
    );
    let initial = crate::repository::working_copy_commit(repo.view().store_view())
        .unwrap()
        .hex();
    let page = request(&app, &format!("/tree/{ws}?view=new"), StatusCode::OK).await;
    assert!(
        page.contains("name=\"filename\"") && page.contains("name=\"action\" value=\"create\"")
    );
    let post = async |base: &str, body: &str| {
        app.handle(
            Request::builder()
                .method("POST")
                .uri("/files/save")
                .header("host", HOST)
                .header("origin", format!("http://{HOST}"))
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!(
                    "workspace={ws}&reference=%40&base={base}&{body}"
                )))
                .unwrap(),
        )
        .await
        .status()
    };
    let head = async || {
        let repo = workspace.repo_loader().load_at_head(None).await.unwrap();
        crate::repository::working_copy_commit(repo.view().store_view())
            .unwrap()
            .hex()
    };
    assert_eq!(
        post(
            &initial,
            "action=create&path=&filename=old.rs&markdown=hello"
        )
        .await,
        StatusCode::SEE_OTHER
    );
    let created = head().await;
    let edit_page = request(
        &app,
        &format!("/tree/{ws}/@/old.rs?view=edit"),
        StatusCode::OK,
    )
    .await;
    let toolbar = edit_page
        .split_once("class=\"toolbar path-bar\"")
        .unwrap()
        .1;
    let (breadcrumb, rest) = toolbar.split_once("</nav>").unwrap();
    assert!(breadcrumb.contains("name=\"filename\"") && breadcrumb.contains("value=\"old.rs\""));
    assert!(rest.find("Save Changes").unwrap() < rest.find("Working Copy").unwrap());
    assert_eq!(
        post(&created, "action=create&path=&filename=old.rs&markdown=").await,
        StatusCode::BAD_REQUEST
    );
    let listing = request(&app, &format!("/tree/{ws}"), StatusCode::OK).await;
    assert!(
        listing.contains("id=\"file-action-pane\"")
            && listing.contains("data-rebase-label=\"Rename\"")
            && listing.contains("data-rebase-label=\"Delete\"")
    );
    let preview = format!("/edit-impact?workspace={ws}&reference=%40&base={created}");
    assert_eq!(request(&app, &preview, StatusCode::OK).await, "0");
    assert_eq!(
        post(
            &created,
            "action=rename&path=old.rs&filename=new.rs&expected_descendants=1"
        )
        .await,
        StatusCode::CONFLICT
    );
    assert_eq!(head().await, created);
    assert_eq!(
        post(
            &created,
            "action=rename&path=old.rs&filename=new.rs&expected_descendants=0"
        )
        .await,
        StatusCode::SEE_OTHER
    );
    let renamed = head().await;
    let listing = request(&app, &format!("/tree/{ws}"), StatusCode::OK).await;
    assert!(listing.find("Actions for new.rs").unwrap() < listing.find("Create new file").unwrap());
    assert_eq!(
        post(&created, "action=delete&path=old.rs").await,
        StatusCode::BAD_REQUEST
    );
    let page = request(&app, &format!("/tree/{ws}/@/new.rs"), StatusCode::OK).await;
    assert!(page.contains("hello"));
    let response = app.handle(Request::builder().method("POST").uri("/files/save")
        .header("host", HOST).header("origin", format!("http://{HOST}"))
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(format!("workspace={ws}&reference=%40&base={renamed}&path=new.rs&filename=updated.rs&markdown=updated%20contents&expected_descendants=0"))).unwrap()).await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let location = response.headers()["location"].to_str().unwrap();
    assert!(location.contains("updated.rs"));
    assert!(
        request(&app, location, StatusCode::OK)
            .await
            .contains("updated contents")
    );
    let renamed = head().await;
    assert_eq!(
        post(
            &renamed,
            "action=delete&path=updated.rs&expected_descendants=1"
        )
        .await,
        StatusCode::CONFLICT
    );
    assert_eq!(head().await, renamed);
    assert_eq!(
        post(
            &renamed,
            "action=delete&path=updated.rs&expected_descendants=0"
        )
        .await,
        StatusCode::SEE_OTHER
    );
    let listing = request(&app, &format!("/tree/{ws}"), StatusCode::OK).await;
    assert!(listing.contains("Create new file") && !listing.contains("Actions for new.rs"));

    // Seed a nested entry and verify that a folder rename moves its whole tree.
    let seeded = garnet_helpers::FileEdit {
        path: "src/demo.txt".into(),
        create: true,
        base: head().await,
        content: "nested".into(),
        ..Default::default()
    }
    .apply(workspace.repo_loader())
    .await
    .unwrap();
    assert_eq!(
        post(&seeded.commit, "action=rename&path=src&filename=lib").await,
        StatusCode::SEE_OTHER
    );
    let moved = head().await;
    assert!(
        request(&app, &format!("/tree/{ws}/@/lib/demo.txt"), StatusCode::OK)
            .await
            .contains("nested")
    );
    assert_eq!(
        post(
            &moved,
            "action=create&path=lib&filename=other.txt&markdown="
        )
        .await,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        post(&moved, "action=delete&path=lib").await,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        post(&head().await, "action=delete&path=lib").await,
        StatusCode::SEE_OTHER
    );
    request(
        &app,
        &format!("/tree/{ws}/@/lib/demo.txt"),
        StatusCode::NOT_FOUND,
    )
    .await;
}

#[tokio::test]
async fn an_edit_merges_divergent_heads_first() {
    let dir = tempfile::tempdir().unwrap();
    let settings =
        UserSettings::from_config_and_home_dir(StackedConfig::with_defaults(), None).unwrap();
    let (workspace, repo) = Workspace::init_simple(&settings, dir.path(), WorkspaceName::DEFAULT)
        .await
        .unwrap();
    let loader = workspace.repo_loader();
    // Two writers that each started from the same operation.
    for side in ["one", "two"] {
        let mut tx = repo.start_transaction();
        tx.repo_mut()
            .new_commit(
                vec![repo.store().root_commit_id().clone()],
                repo.store().empty_merged_tree(),
            )
            .set_description(side)
            .write()
            .await
            .unwrap();
        tx.commit(side).await.unwrap();
    }
    let heads = async || loader.op_heads_store().get_op_heads().await.unwrap();
    assert_eq!(heads().await.len(), 2);

    let base = crate::repository::working_copy_commit(repo.view().store_view())
        .unwrap()
        .hex();
    let saved = garnet_helpers::FileEdit {
        path: "merged.txt".into(),
        create: true,
        base,
        content: "saved on both sides".into(),
        ..Default::default()
    }
    .apply(loader)
    .await
    .unwrap();
    assert_eq!(heads().await.len(), 1);
    let after = loader.load_at_head(None).await.unwrap();
    assert_eq!(
        crate::repository::working_copy_commit(after.view().store_view())
            .unwrap()
            .hex(),
        saved.commit
    );
    // Both writers' commits are still there under the edit's operation.
    let described: Vec<_> = futures::future::join_all(
        (after.view().heads().iter()).map(|id| after.store().get_commit_async(id)),
    )
    .await
    .into_iter()
    .map(|commit| commit.unwrap().description().to_owned())
    .collect();
    assert!(described.iter().any(|d| d == "one") && described.iter().any(|d| d == "two"));

    // The same holds for moving the working copy.
    let mut tx = repo.start_transaction();
    tx.repo_mut()
        .set_local_bookmark_target("late".as_ref(), RefTarget::absent());
    tx.commit("a writer that did not see the edit")
        .await
        .unwrap();
    assert_eq!(heads().await.len(), 2);
    garnet_helpers::CheckoutEdit {
        action: garnet_helpers::CheckoutAction::New,
        target: repo.store().root_commit_id().hex(),
        expected: saved.commit,
    }
    .apply(loader)
    .await
    .unwrap();
    assert_eq!(heads().await.len(), 1);
}
