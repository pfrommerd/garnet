use super::*;

const CUSTOM_PNG: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR\x00\x00\x00\x01\x00\x00\x00\x01\x08\x02\x00\x00\x00\x90\x77\x53\xde\x00\x00\x00\x0cIDAT\x78\x9c\x63\xf8\xcf\xc0\x00\x00\x03\x01\x01\x00\xc9\xfe\x92\xef\x00\x00\x00\x00IEND\xae\x42\x60\x82";

#[tokio::test]
async fn creates_an_agent_without_overwriting_existing_profiles() {
    let dir = tempfile::tempdir().unwrap();
    let settings =
        UserSettings::from_config_and_home_dir(StackedConfig::with_defaults(), None).unwrap();
    let (workspace, repo) = Workspace::init_simple(&settings, dir.path(), WorkspaceName::DEFAULT)
        .await
        .unwrap();
    let ws = crate::repository::WorkspaceId::test("test");
    let base = crate::repository::working_copy_commit(repo.view().store_view())
        .unwrap()
        .hex();
    let app = crate::router(
        HOST.into(),
        crate::Sources::Single(workspace.repo_loader().clone(), ws.clone()),
    );
    let roster = request(&app, &format!("/agents/{ws}"), StatusCode::OK).await;
    assert!(roster.contains("Create Agent"));
    let form = request(&app, &format!("/agents/{ws}?new=1"), StatusCode::OK).await;
    assert!(form.contains("name=\"username\"") && form.contains(&base));
    assert!(form.contains("<h1 id=\"agent-create-title\">Create Agent</h1>"));
    let email = form
        .split("<input")
        .filter_map(|tag| tag.split_once('>'))
        .find(|(attrs, _)| attrs.contains("name=\"email\""))
        .map(|(attrs, _)| attrs)
        .unwrap();
    assert!(
        email.contains("type=\"email\"") && email.contains("class=\"text-input"),
        "{email}"
    );
    assert!(email.contains("aria-describedby=\"agent-email-description\""));
    let options: Vec<_> = form
        .split("<input ")
        .skip(1)
        .filter_map(|tag| tag.split_once('>'))
        .filter(|(attrs, _)| attrs.contains("name=\"kind\""))
        .map(|(attrs, _)| attrs)
        .collect();
    assert_eq!(options.len(), 2);
    assert!(options.iter().all(|attrs| attrs.contains("type=\"radio\"")));
    assert!(options[0].contains("value=\"machine\"") && options[0].contains("checked"));
    assert!(options[1].contains("value=\"human\"") && !options[1].contains("checked"));

    let post = async |username: &str, origin: bool| {
        let mut req = Request::builder()
            .method("POST")
            .uri("/agents")
            .header("host", HOST)
            .header("content-type", "application/x-www-form-urlencoded");
        if origin {
            req = req.header("origin", format!("http://{HOST}"));
        }
        app.handle(req.body(Body::from(format!(
            "workspace={ws}&reference=%40&base={base}&username={username}&name=Build+%22Bot%22&email=bot%40example.org&kind=human"
        ))).unwrap()).await
    };
    assert_eq!(post("builder", false).await.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        post("dir%2Fbuilder", true).await.status(),
        StatusCode::BAD_REQUEST
    );
    let created = post("builder", true).await;
    assert_eq!(created.status(), StatusCode::SEE_OTHER);
    let location = created.headers()["location"].to_str().unwrap();
    let roster = request(&app, location, StatusCode::OK).await;
    assert!(roster.contains("@builder") && roster.contains("bot@example.org"));
    assert_eq!(
        post("builder", true).await.status(),
        StatusCode::BAD_REQUEST
    );
    let repo = workspace.repo_loader().load_at_head(None).await.unwrap();
    let id = crate::repository::working_copy_commit(repo.view().store_view()).unwrap();
    let commit = repo.store().get_commit_async(id).await.unwrap();
    let agent = garnet_agents::resolve(&commit, "builder")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(agent.name, "Build \"Bot\"");
    assert_eq!(agent.kind, Some(garnet_agents::Kind::Human));
}

#[tokio::test]
async fn agents_roster_and_icons_follow_the_selected_revision() {
    let dir = tempfile::tempdir().unwrap();
    let settings =
        UserSettings::from_config_and_home_dir(StackedConfig::with_defaults(), None).unwrap();
    let (workspace, repo) = Workspace::init_simple(&settings, dir.path(), WorkspaceName::DEFAULT)
        .await
        .unwrap();
    let root = repo.store().root_commit();
    let mut tree = MergedTreeBuilder::new(root.tree());
    for (path, mut content) in [
        (
            ".agents/ada/info.kdl",
            &b"name \"Ada\"\nemail \"ada@example.org\"\nkind \"human\""[..],
        ),
        (
            ".agents/build bot/info.kdl",
            &b"name \"Release Bot\"\nemail \"bot@example.org\"\nkind \"machine\""[..],
        ),
        (".agents/build bot/icon.png", CUSTOM_PNG),
        (
            ".agents/invalid-icon/info.kdl",
            &b"name \"Other\"\nemail \"other@example.org\""[..],
        ),
        (".agents/invalid-icon/icon.png", &b"not a PNG"[..]),
        (".agents/malformed/info.kdl", &b"name \"Missing Email\""[..]),
    ] {
        let path = RepoPathBuf::from_internal_string(path).unwrap();
        let id = repo.store().write_file(&path, &mut content).await.unwrap();
        tree.set_or_remove(
            path,
            Some(TreeValue::File {
                id,
                executable: false,
                copy_id: CopyId::placeholder(),
            }),
        );
    }
    let mut tx = repo.start_transaction();
    let commit = tx
        .repo_mut()
        .new_commit(vec![root.id().clone()], tree.write_tree().await.unwrap())
        .write()
        .await
        .unwrap();
    tx.repo_mut()
        .set_wc_commit(WorkspaceName::DEFAULT.to_owned(), commit.id().clone())
        .unwrap();
    tx.repo_mut()
        .set_local_bookmark_target(RefName::new("old"), RefTarget::normal(root.id().clone()));
    tx.commit("add profiles").await.unwrap();
    let ws = crate::repository::WorkspaceId::test("test");
    let app = crate::router(
        HOST.into(),
        crate::Sources::Single(workspace.repo_loader().clone(), ws.clone()),
    );
    let commit_id = commit.id().hex();
    let icon_base = format!("/agent/{commit_id}");

    let roster = request(&app, "/agents", StatusCode::OK).await;
    assert!(roster.contains("ada@example.org") && roster.contains("bot@example.org"));
    assert!(roster.contains(&format!("{icon_base}/build%20bot/icon")));
    assert!(roster.find("ada@example.org") < roster.find("bot@example.org"));
    assert!(!roster.contains("Missing Email"));
    let code = request(&app, &format!("/tree/{ws}/old"), StatusCode::OK).await;
    assert!(code.contains(&format!("href=\"/agents/{ws}/old\"")));
    for url in [
        format!("/agents/{ws}/old"),
        format!("/agents/{}", root.id().hex()),
    ] {
        assert!(
            request(&app, &url, StatusCode::OK)
                .await
                .contains("No agents in this revision.")
        );
    }

    let mut icons = Vec::new();
    for username in ["ada", "invalid-icon", "build%20bot"] {
        let response = app
            .handle(
                Request::builder()
                    .uri(format!("{icon_base}/{username}/icon"))
                    .header("host", HOST)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["content-type"], "image/png");
        assert_eq!(response.headers()["x-content-type-options"], "nosniff");
        assert!(
            response.headers()["content-security-policy"]
                .to_str()
                .unwrap()
                .contains("img-src 'self'")
        );
        icons.push(to_bytes(response.into_body(), 256 * 1024).await.unwrap());
    }
    assert!(icons[0].starts_with(b"\x89PNG\r\n\x1a\n"));
    assert_eq!(icons[0], icons[1]);
    assert_eq!(icons[2].as_ref(), CUSTOM_PNG);
    assert_ne!(icons[0], icons[2]);
    for url in [
        format!("{icon_base}/missing/icon"),
        format!("/agent/{}/ada/icon", root.id().hex()),
    ] {
        request(&app, &url, StatusCode::NOT_FOUND).await;
    }
}
