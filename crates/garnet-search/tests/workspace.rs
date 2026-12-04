use futures::TryStreamExt;
use garnet_repo::{
    file_edit::{FileEdit, save},
    search::*,
    session::Heads,
};
use jj_lib::{
    backend::{CopyId, TreeValue},
    config::{ConfigLayer, ConfigSource, StackedConfig},
    merged_tree_builder::MergedTreeBuilder,
    object_id::ObjectId as _,
    ref_name::WorkspaceName,
    repo::Repo as _,
    repo_path::RepoPathBuf,
    settings::UserSettings,
    workspace::Workspace,
};

#[tokio::test]
async fn streams_pinned_files_and_history_across_amendments() {
    let dir = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let mut config = StackedConfig::with_defaults();
    let mut user = ConfigLayer::empty(ConfigSource::User);
    user.set_value("user.name", "Ada").unwrap();
    user.set_value("user.email", "ada@example.com").unwrap();
    config.add_layer(user);
    let settings = UserSettings::from_config_and_home_dir(config, None).unwrap();
    let name = WorkspaceName::DEFAULT;
    let (ws, repo) = Workspace::init_simple(&settings, dir.path(), name)
        .await
        .unwrap();
    let loader = ws.repo_loader();
    let parent = repo.store().root_commit();
    let mut tree = MergedTreeBuilder::new(parent.tree());
    let path = RepoPathBuf::from_internal_string("src/unrelated").unwrap();
    let file = repo
        .store()
        .write_file(&path, &mut &b"unrelated code"[..])
        .await
        .unwrap();
    tree.set_or_remove(
        path.clone(),
        Some(TreeValue::File {
            id: file,
            executable: false,
            copy_id: CopyId::placeholder(),
        }),
    );
    let mut tx = repo.start_transaction();
    let wc = tx
        .repo_mut()
        .new_commit(vec![parent.id().clone()], tree.write_tree().await.unwrap())
        .set_description("Edit notes")
        .write()
        .await
        .unwrap();
    tx.repo_mut()
        .set_wc_commit(name.to_owned(), wc.id().clone())
        .unwrap();
    tx.commit("pending work").await.unwrap();
    let workspace = [1; 16].into();
    let a = save(
        loader,
        workspace,
        FileEdit {
            reference: String::new(),
            delete: false,
            rename: None,
            related: None,
            path: "notes/test.md".into(),
            create: true,
            base: wc.id().hex(),
            content: "old needle\nsecond needle".into(),
        },
    )
    .await
    .unwrap();
    let generated = repo
        .store()
        .get_commit_async(&jj_lib::backend::CommitId::try_from_hex(&a.commit).unwrap())
        .await
        .unwrap();
    assert_eq!(generated.change_id(), wc.change_id());
    assert_eq!(generated.parent_ids(), wc.parent_ids());
    assert_eq!(
        generated.tree().path_value(&path).await.unwrap(),
        wc.tree().path_value(&path).await.unwrap()
    );
    let engine = std::sync::Arc::new(garnet_search::Index::new(cache.path()));
    let bind = || {
        engine.bind(
            Heads::Workspace([1; 16].into()),
            loader.op_heads_store().clone(),
            loader.op_store().clone(),
            loader.store().clone(),
        )
    };
    let search = bind();
    let q = FileQuery {
        pattern: "needle".into(),
        subtree: Some("notes".into()),
        limit: 1,
        ..Default::default()
    };
    let mut stream = search.search_files(q.clone());
    assert!(matches!(
        stream.try_next().await.unwrap(),
        Some(Event::Indexing { .. })
    ));
    let edit = FileEdit {
        reference: String::new(),
        delete: false,
        rename: None,
        related: None,
        path: a.path.clone(),
        create: false,
        base: a.checkout.clone().unwrap(),
        content: "new contents".into(),
    };
    let b = save(loader, workspace, edit.clone()).await.unwrap();
    assert!(save(loader, workspace, edit).await.is_err());
    let hits: Vec<_> = stream.try_collect().await.unwrap();
    assert_eq!(
        hits.iter().filter(|e| matches!(e, Event::Hit(_))).count(),
        2
    );
    assert!(matches!(hits.last(),Some(Event::Complete{root}) if Some(root)==a.checkout.as_ref()));
    let current = search
        .search_files(q.clone())
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    assert!(!current.iter().any(|e| matches!(e, Event::Hit(_))));
    let history = search
        .search_files(FileQuery {
            // Amendments replace the revision; the earlier snapshot remains addressable.
            scope: Scope::History {
                from: Some(a.commit.clone()),
            },
            ..q
        })
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    assert_eq!(
        history
            .iter()
            .filter(|e| matches!(e, Event::Hit(_)))
            .count(),
        2
    );
    let commits = search
        .search_commits(CommitQuery {
            description: "Edit notes".into(),
            ..Default::default()
        })
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    assert!(
        commits
            .iter()
            .any(|e| matches!(e,Event::Hit(h) if h.commit==b.commit))
    );
    let files = search
        .search_files(FileQuery {
            include: Some("src/**".into()),
            ..Default::default()
        })
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    assert!(
        files
            .iter()
            .any(|e| matches!(e,Event::Hit(h) if h.path=="src/unrelated"))
    );
}
