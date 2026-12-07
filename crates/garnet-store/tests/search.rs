use std::sync::Arc;
use std::time::Duration;

mod common;

use futures::TryStreamExt as _;
use garnet_search::*;
use garnet_store::local::WorkspaceChoice;
use jj_lib::{
    backend::{CommitId, CopyId, TreeValue},
    commit::Commit,
    config::{ConfigLayer, ConfigSource},
    merged_tree_builder::MergedTreeBuilder,
    op_store::RefTarget,
    ref_name::{RefName, WorkspaceName},
    repo::{ReadonlyRepo, Repo as _},
    repo_path::RepoPathBuf,
    settings::UserSettings,
};

/// A commit on `parent` with `files` written over its tree.
async fn commit(
    repo: &Arc<ReadonlyRepo>,
    parent: &Commit,
    description: &str,
    files: &[(&str, &str)],
) -> (Arc<ReadonlyRepo>, Commit) {
    let mut tree = MergedTreeBuilder::new(parent.tree());
    for (path, text) in files {
        let path = RepoPathBuf::from_internal_string(*path).unwrap();
        let id = (repo.store().write_file(&path, &mut text.as_bytes()))
            .await
            .unwrap();
        let file = TreeValue::File {
            id,
            executable: false,
            copy_id: CopyId::placeholder(),
        };
        tree.set_or_remove(path, Some(file));
    }
    let mut tx = repo.start_transaction();
    let commit = tx
        .repo_mut()
        .new_commit(vec![parent.id().clone()], tree.write_tree().await.unwrap())
        .set_description(description)
        .write()
        .await
        .unwrap();
    (tx.commit(description).await.unwrap(), commit)
}

async fn check_out(repo: &Arc<ReadonlyRepo>, commit: &Commit) -> Arc<ReadonlyRepo> {
    let mut tx = repo.start_transaction();
    tx.repo_mut()
        .set_wc_commit(WorkspaceName::DEFAULT.to_owned(), commit.id().clone())
        .unwrap();
    tx.commit("check out").await.unwrap()
}

async fn bookmark(repo: &Arc<ReadonlyRepo>, name: &str, commit: &Commit) -> Arc<ReadonlyRepo> {
    let mut tx = repo.start_transaction();
    tx.repo_mut()
        .set_local_bookmark_target(RefName::new(name), RefTarget::normal(commit.id().clone()));
    tx.commit("bookmark").await.unwrap()
}

fn revset(text: &str) -> RevsetQuery {
    RevsetQuery::parse(text).unwrap()
}

/// Every event of a search, waiting out indexing.
async fn run(
    search: &Bound,
    operation: Option<SearchOperationId>,
    q: SearchQuery,
) -> garnet_core::Result<Vec<Event>> {
    tokio::time::timeout(
        Duration::from_secs(60),
        search.search(operation, q).try_collect(),
    )
    .await
    .expect("search finishes")
}

fn commits(events: &[Event]) -> Vec<CommitId> {
    let hit = |e: &Event| match e {
        Event::Hit(SearchHit::Commit(hit)) => Some(hit.commit.into_jj()),
        _ => None,
    };
    events.iter().filter_map(hit).collect()
}

fn files(events: &[Event]) -> Vec<(CommitId, String, Option<usize>)> {
    let hit = |e: &Event| match e {
        Event::Hit(SearchHit::File(hit)) => {
            Some((hit.commit.into_jj(), hit.path.clone(), hit.line))
        }
        _ => None,
    };
    events.iter().filter_map(hit).collect()
}

fn pinned(events: &[Event]) -> SearchOperationId {
    match events.last() {
        Some(Event::Complete { operation }) => *operation,
        other => panic!("stream ended with {other:?}"),
    }
}

async fn selected(search: &Bound, text: &str) -> Vec<CommitId> {
    let q = SearchQuery {
        revisions: revset(text),
        search_files: false,
        ..Default::default()
    };
    let mut ids = commits(&run(search, None, q).await.unwrap());
    ids.sort();
    ids
}

fn sorted<const N: usize>(commits: [&Commit; N]) -> Vec<CommitId> {
    let mut ids: Vec<_> = commits.iter().map(|c| c.id().clone()).collect();
    ids.sort();
    ids
}

// jj evaluates on blocking threads while the test awaits them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_search_covers_the_files_and_commits_a_revset_selects() {
    let cache = tempfile::tempdir().unwrap();
    let mut config = common::settings().config().clone();
    let mut user = ConfigLayer::empty(ConfigSource::User);
    user.set_value("revset-aliases.'unmerged()'", "main..@")
        .unwrap();
    user.set_value("revset-aliases.'since(x)'", "x..@").unwrap();
    config.add_layer(user);
    let settings = UserSettings::from_config_and_home_dir(config, None).unwrap();
    let ws =
        common::attach_with_settings(&common::memory_url(), WorkspaceChoice::New, &settings).await;
    let (loader, repo) = (&ws.loader, ws.repo.clone());
    // A new workspace starts with an empty change of its own.
    let w = common::wc_commit(&repo).await;
    let root = repo.store().root_commit();

    // root - a (main) - b (@)
    //             \ c (side)
    let (repo, a) = commit(
        &repo,
        &root,
        "Add needle notes",
        &[
            ("notes/test.md", "old needle\nsecond needle"),
            ("src/unrelated", "unrelated code"),
        ],
    )
    .await;
    let (repo, b) = commit(
        &repo,
        &a,
        "Edit notes",
        &[("notes/test.md", "new contents")],
    )
    .await;
    let (repo, c) = commit(&repo, &a, "Side work", &[("side.txt", "a side needle")]).await;
    let repo = bookmark(&repo, "main", &a).await;
    let repo = bookmark(&repo, "side", &c).await;
    let repo = check_out(&repo, &b).await;

    let engine = Arc::new(Index::new(cache.path()));
    let search = engine.bind(
        Heads::Workspace([1; 16].into()),
        loader.op_heads_store().clone(),
        loader.clone(),
    );
    let needle = |revisions: &str| SearchQuery {
        revisions: revset(revisions),
        text: "needle".into(),
        ..Default::default()
    };

    // The default is `::@`. Nothing is indexed until something is searched.
    let q = SearchQuery {
        text: "needle".into(),
        ..Default::default()
    };
    assert_eq!(q.revisions, revset("::@"));
    let mut stream = search.search(None, q.clone());
    let first = stream.try_next().await.unwrap();
    let Some(Event::Indexing { operation }) = first else {
        panic!("expected indexing, got {first:?}");
    };
    assert_eq!(&operation.into_jj(), repo.op_id());
    let rest: Vec<_> = stream.try_collect().await.unwrap();
    // Commit hits come first. The file is reported as it stood in `a`, the
    // only selected revision whose version of it matches.
    assert!(matches!(rest[0], Event::Hit(SearchHit::Commit(_))));
    assert_eq!(commits(&rest), [a.id().clone()]);
    let in_a = |path: &str, line| (a.id().clone(), path.to_owned(), Some(line));
    assert_eq!(
        files(&rest),
        [in_a("notes/test.md", 1), in_a("notes/test.md", 2)]
    );
    assert_eq!(pinned(&rest), operation);

    // Each flag alone, and neither.
    let only_files = SearchQuery {
        search_text: false,
        ..q.clone()
    };
    let events = run(&search, None, only_files).await.unwrap();
    assert!(commits(&events).is_empty());
    assert_eq!(files(&events).len(), 2);
    let only_text = SearchQuery {
        search_files: false,
        ..q.clone()
    };
    let events = run(&search, None, only_text).await.unwrap();
    assert_eq!(commits(&events), [a.id().clone()]);
    assert!(files(&events).is_empty());
    let neither = SearchQuery {
        search_files: false,
        search_text: false,
        ..q.clone()
    };
    assert!(run(&search, None, neither).await.is_err());

    // Exactly the selected revisions are searched: `@` alone holds no match,
    // and nothing is expanded to its ancestors.
    let events = run(&search, None, needle("@")).await.unwrap();
    assert!(commits(&events).is_empty() && files(&events).is_empty());
    // A file is searched as it stands in a revision, changed there or not.
    let events = run(&search, None, needle("side ~ ::main")).await.unwrap();
    assert!(commits(&events).is_empty());
    let in_c = |path: &str, line| (c.id().clone(), path.to_owned(), Some(line));
    let mut found = files(&events);
    found.sort();
    let mut expected = [
        in_c("notes/test.md", 1),
        in_c("notes/test.md", 2),
        in_c("side.txt", 1),
    ];
    expected.sort();
    assert_eq!(found, expected);
    // A version shared by several revisions is reported once.
    let events = run(&search, None, needle("all()")).await.unwrap();
    let notes = (files(&events).into_iter())
        .filter(|(_, path, _)| path == "notes/test.md")
        .count();
    assert_eq!(notes, 2);
    let filtered = SearchQuery {
        files: FileFilter {
            subtree: Some("notes".into()),
            ..Default::default()
        },
        ..needle("side")
    };
    assert_eq!(files(&run(&search, None, filtered).await.unwrap()).len(), 2);

    // The revset means what it means to jj.
    assert_eq!(selected(&search, "main..@").await, sorted([&b]));
    assert_eq!(selected(&search, "main::@").await, sorted([&a, &b]));
    assert_eq!(selected(&search, "::@").await, sorted([&root, &a, &b]));
    assert_eq!(selected(&search, "::@ ~ root()").await, sorted([&a, &b]));
    assert_eq!(selected(&search, "~::@").await, sorted([&c, &w]));
    assert_eq!(selected(&search, "main+").await, sorted([&b, &c]));
    assert_eq!(
        selected(
            &search,
            "ancestors(@, 2) | remote_bookmarks(remote=glob:\"*\")"
        )
        .await,
        sorted([&a, &b])
    );
    assert_eq!(
        selected(&search, "heads(all())").await,
        sorted([&b, &c, &w])
    );
    assert_eq!(
        selected(&search, "bookmarks(glob:\"s*\") | present(missing)").await,
        sorted([&c])
    );
    assert_eq!(
        selected(&search, "description(substring:\"notes\")").await,
        sorted([&a, &b])
    );
    assert_eq!(
        selected(&search, "author(substring:\"test@\") & ..")
            .await
            .len(),
        4
    );
    // Aliases are the searcher's, expanded where the revset is evaluated.
    assert_eq!(selected(&search, "unmerged()").await, sorted([&b]));
    assert_eq!(selected(&search, "since(root())").await, sorted([&a, &b]));
    // An embedded fileset selects revisions by what they changed.
    assert_eq!(selected(&search, "files(side.txt)").await, sorted([&c]));
    assert_eq!(
        selected(&search, "files(glob:\"notes/*.md\") & ::@").await,
        sorted([&a, &b])
    );
    // An exact id needs no name, and need not be visible to be searched.
    let exact = SearchQuery {
        revisions: RevsetQuery::Commit(SearchCommitId::try_from(c.id()).unwrap()).ancestors(),
        search_files: false,
        ..Default::default()
    };
    let mut ids = commits(&run(&search, None, exact).await.unwrap());
    ids.sort();
    assert_eq!(ids, sorted([&root, &a, &c]));
    for bad in ["nonexistent", "unknown_function()", "ancestors(@, bogus=1)"] {
        let q = SearchQuery {
            revisions: revset(bad),
            ..Default::default()
        };
        assert!(run(&search, None, q).await.is_err(), "{bad}");
    }

    // A stream keeps the view it started in while the workspace moves on.
    let paged = SearchQuery {
        limit: 1,
        ..q.clone()
    };
    let mut stream = search.search(None, paged);
    let before = match stream.try_next().await.unwrap() {
        Some(Event::Snapshot { operation }) => operation,
        other => panic!("expected a snapshot, got {other:?}"),
    };
    assert!(matches!(
        stream.try_next().await.unwrap(),
        Some(Event::Hit(SearchHit::Commit(_)))
    ));
    let (repo, d) = commit(
        &repo,
        &root,
        "Start over",
        &[("fresh.txt", "a fresh needle")],
    )
    .await;
    let repo = check_out(&repo, &d).await;
    let rest: Vec<_> = stream.try_collect().await.unwrap();
    assert_eq!(
        files(&rest),
        [in_a("notes/test.md", 1), in_a("notes/test.md", 2)]
    );
    assert_eq!(pinned(&rest), before);

    // A new search resolves `@` afresh; the old view stays searchable by its operation.
    let events = run(&search, None, q.clone()).await.unwrap();
    assert_eq!(&pinned(&events).into_jj(), repo.op_id());
    assert!(commits(&events).is_empty());
    assert_eq!(
        files(&events),
        [(d.id().clone(), "fresh.txt".to_owned(), Some(1))]
    );
    let events = run(&search, Some(before), q.clone()).await.unwrap();
    assert_eq!(pinned(&events), before);
    assert_eq!(commits(&events), [a.id().clone()]);
    assert_eq!(files(&events).len(), 2);
    assert_eq!(selected(&search, "at_operation(@-, @)").await, sorted([&b]));

    // Another handle on the same index finds everything already there.
    let again = engine.bind(
        Heads::Workspace([1; 16].into()),
        loader.op_heads_store().clone(),
        loader.clone(),
    );
    let mut stream = again.search(Some(before), q);
    assert!(matches!(
        stream.try_next().await.unwrap(),
        Some(Event::Snapshot { .. })
    ));
}
