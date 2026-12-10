mod common;

use std::sync::Arc;

use common::TestWorkspace;
use common::attach;
use common::origins;
use common::read_file;
use common::tree_with_files;
use common::wc_commit;
use garnet_store::local::WorkspaceChoice;
use jj_lib::object_id::HexPrefix;
use jj_lib::object_id::ObjectId as _;
use jj_lib::object_id::PrefixResolution;
use jj_lib::repo::ReadonlyRepo;
use jj_lib::repo::Repo as _;
use pollster::block_on;

/// Amends the working-copy commit with the given files and description.
async fn amend(
    repo: &Arc<ReadonlyRepo>,
    files: &[(&str, &str)],
    description: &str,
) -> Arc<ReadonlyRepo> {
    let commit = wc_commit(repo).await;
    let tree = tree_with_files(repo, &commit.tree(), files).await;
    let mut tx = repo.start_transaction();
    tx.repo_mut()
        .rewrite_commit(&commit)
        .set_tree(tree)
        .set_description(description)
        .write()
        .await
        .unwrap();
    tx.repo_mut().rebase_descendants().await.unwrap();
    tx.commit(format!("amend: {description}")).await.unwrap()
}

async fn roundtrip(url: &str) {
    let TestWorkspace {
        repo,
        id,
        dir: _dir,
        ..
    } = attach(url, WorkspaceChoice::New).await;
    let repo = amend(
        &repo,
        &[("a.txt", "hello\n"), ("dir/b.txt", "nested\n")],
        "first",
    )
    .await;
    let commit = wc_commit(&repo).await;
    assert_eq!(commit.description(), "first");
    assert_eq!(commit.id().as_bytes().len(), 32);

    // A second client attached to the same workspace sees the same commit
    // and file contents, read back from the store.
    let other = attach(url, WorkspaceChoice::Existing(id)).await;
    let other_commit = wc_commit(&other.repo).await;
    assert_eq!(other_commit.id(), commit.id());
    assert_eq!(other_commit.change_id(), commit.change_id());
    let tree = other_commit.tree();
    assert_eq!(
        read_file(&other.repo, &tree, "a.txt").await.as_deref(),
        Some("hello\n")
    );
    assert_eq!(
        read_file(&other.repo, &tree, "dir/b.txt").await.as_deref(),
        Some("nested\n")
    );
}

#[test]
fn roundtrip_in_memory_store() {
    block_on(roundtrip(&common::memory_url()));
}

#[test]
fn roundtrip_in_directory_store() {
    let store_dir = tempfile::tempdir().unwrap();
    block_on(roundtrip(&common::file_url(store_dir.path())));
}

#[test]
fn roundtrip_in_redb_store() {
    let store_dir = tempfile::tempdir().unwrap();
    let url = url::Url::from_file_path(store_dir.path().join("repo.gndb")).unwrap();
    block_on(roundtrip(url.as_str()));
}

#[test]
fn concurrent_operations_are_merged() {
    block_on(async {
        let url = common::memory_url();
        let first = attach(&url, WorkspaceChoice::New).await;
        let base = amend(&first.repo, &[("base.txt", "base\n")], "base").await;

        // Two writers start from the same operation and each add a commit.
        let mut heads = vec![];
        for name in ["left", "right"] {
            let mut tx = base.start_transaction();
            let parent = wc_commit(&base).await;
            let tree = tree_with_files(&base, &parent.tree(), &[(name, name)]).await;
            let commit = tx
                .repo_mut()
                .new_commit(vec![parent.id().clone()], tree)
                .set_description(name)
                .write()
                .await
                .unwrap();
            tx.commit(format!("add {name}")).await.unwrap();
            heads.push(commit.id().clone());
        }

        // Loading at head merges the two operations into one.
        let merged = first.load_at_head().await;
        assert_eq!(merged.operation().parent_ids().len(), 2);
        for head in &heads {
            assert!(merged.view().heads().contains(head));
        }
        let reloaded = first.load_at_head().await;
        assert_eq!(reloaded.op_id(), merged.op_id());
    });
}

#[test]
fn workspaces_have_separate_logs() {
    block_on(async {
        let url = common::memory_url();
        let a = attach(&url, WorkspaceChoice::New).await;
        let a_repo = amend(&a.repo, &[("a.txt", "a\n")], "in a").await;
        let a_commit = wc_commit(&a_repo).await;

        let b = attach(&url, WorkspaceChoice::New).await;
        assert_ne!(a.id, b.id);
        assert!(!b.repo.view().heads().contains(a_commit.id()));
        // The objects are shared even though the views are not.
        let seen = b
            .repo
            .store()
            .get_commit_async(a_commit.id())
            .await
            .unwrap();
        assert_eq!(seen.description(), "in a");

        // A's log is unaffected by B's operations.
        amend(&b.repo, &[("b.txt", "b\n")], "in b").await;
        let a_again = a.load_at_head().await;
        assert_eq!(a_again.op_id(), a_repo.op_id());
    });
}

#[test]
fn attaching_to_missing_workspace_fails() {
    block_on(async {
        let url = common::memory_url();
        let dir = tempfile::tempdir().unwrap();
        let repo_dir = dir.path().join("repo");
        let result = garnet_store::local::open_workspace(
            &common::settings(),
            &repo_dir,
            &url,
            &WorkspaceChoice::Existing("nope".to_owned()),
        )
        .await;
        assert!(result.is_err());
        assert!(!repo_dir.exists());
    });
}

#[test]
fn conflicted_commit_roundtrips() {
    block_on(async {
        let url = common::memory_url();
        let ws = attach(&url, WorkspaceChoice::New).await;
        let base = amend(&ws.repo, &[("f.txt", "base\n")], "base").await;
        let parent = wc_commit(&base).await;

        let mut tx = base.start_transaction();
        let mut sides = vec![];
        for content in ["left\n", "right\n"] {
            let tree = tree_with_files(&base, &parent.tree(), &[("f.txt", content)]).await;
            let commit = tx
                .repo_mut()
                .new_commit(vec![parent.id().clone()], tree)
                .write()
                .await
                .unwrap();
            sides.push(commit);
        }
        // Rebasing one side onto the other produces a conflicted tree.
        let merged_tree =
            jj_lib::merged_tree::MergedTree::merge(jj_lib::merge::Merge::from_vec(vec![
                (sides[0].tree(), "left".to_owned()),
                (parent.tree(), "base".to_owned()),
                (sides[1].tree(), "right".to_owned()),
            ]))
            .await
            .unwrap();
        assert!(!merged_tree.tree_ids().is_resolved());
        let conflicted = tx
            .repo_mut()
            .new_commit(
                vec![sides[0].id().clone(), sides[1].id().clone()],
                merged_tree.clone(),
            )
            .write()
            .await
            .unwrap();
        let repo = tx.commit("make conflict").await.unwrap();

        // Read it back through a fresh connection to the store.
        let other = attach(&url, WorkspaceChoice::Existing(ws.id.clone())).await;
        let read = other
            .repo
            .store()
            .get_commit_async(conflicted.id())
            .await
            .unwrap();
        assert_eq!(read.tree().tree_ids(), merged_tree.tree_ids());
        assert_eq!(read.parent_ids(), conflicted.parent_ids());
        let native = garnet_store::native::Revision::decode(
            &read.store_commit().secure_sig.as_ref().unwrap().data,
        )
        .unwrap();
        assert_eq!(native.trees.len(), 3);
        let path = jj_lib::repo_path::RepoPath::from_internal_string("f.txt").unwrap();
        use garnet_core::graph_index::{GraphIndex as _, GraphIndexStore as _};
        let objects = common::objects(&other.repo)
            .index_at_operation(other.repo.operation())
            .await
            .unwrap();
        let at = read.id().into();
        let kind = garnet_core::graph_index::Origin::Path;
        let origin = objects.last_change(&at, path, kind).await.unwrap();
        assert_eq!(origin.as_deref(), Some(read.id()));
        use garnet_core::graph_index::ReadonlyGraphIndex as _;
        let mutable = objects.start_modification();
        assert_eq!(mutable.last_change(&at, path, kind).await.unwrap(), origin);
        let missing = jj_lib::repo_path::RepoPath::from_internal_string("absent").unwrap();
        let absent = objects.last_change(&at, missing, kind).await.unwrap();
        assert_eq!(absent, None);
        use futures::TryStreamExt as _;
        let root = jj_lib::repo_path::RepoPath::root();
        let children: Vec<_> = objects
            .last_changes_in(&at, root, kind, None)
            .try_collect()
            .await
            .unwrap();
        assert_eq!(children.len(), 1);
        assert_eq!(children[0].0.as_internal_str(), "f.txt");
        assert_eq!(&children[0].1, read.id());
        drop(repo);
    });
}

#[test]
fn history_rebinds_self_and_attributes_reverts_to_the_reverting_commit() {
    block_on(async {
        use jj_lib::repo_path::RepoPath;
        let ws = attach(&common::memory_url(), WorkspaceChoice::New).await;
        let repo = amend(
            &ws.repo,
            &[("dir/file", "initial"), ("old", "old")],
            "initial",
        )
        .await;
        let a = wc_commit(&repo).await;
        let mut tx = repo.start_transaction();
        let tree = tree_with_files(&repo, &a.tree(), &[("dir/file", "edit")]).await;
        let b = tx
            .repo_mut()
            .new_commit(vec![a.id().clone()], tree)
            .write()
            .await
            .unwrap();
        let c = tx
            .repo_mut()
            .new_commit(vec![b.id().clone()], a.tree())
            .write()
            .await
            .unwrap();
        let d = tx
            .repo_mut()
            .new_commit(vec![c.id().clone()], c.tree())
            .write()
            .await
            .unwrap();
        use garnet_core::graph_index::Origin;
        let top = origins(&repo, &d, RepoPath::root(), Origin::Path).await;
        assert_eq!(top["dir"], *c.id());
        assert_eq!(top["old"], *a.id());
        let inner = origins(
            &repo,
            &d,
            RepoPath::from_internal_string("dir").unwrap(),
            Origin::Path,
        )
        .await;
        assert_eq!(inner["file"], *c.id());
        assert_eq!(
            garnet_core::graph_index::GraphIndex::last_change(
                &garnet_core::graph_index::GraphIndexStore::index_at_operation(
                    common::objects(&repo).as_ref(),
                    repo.operation()
                )
                .await
                .unwrap(),
                &d.id().into(),
                RepoPath::root(),
                Origin::Content
            )
            .await
            .unwrap()
            .as_deref(),
            Some(c.id())
        );
        let mut unsigned = d.store_commit().as_ref().clone();
        unsigned.secure_sig = None;
        assert!(
            repo.store()
                .backend()
                .write_commit(unsigned, None)
                .await
                .is_err()
        );
    });
}

#[test]
fn paths_and_contents_have_independent_origins() {
    use garnet_core::graph_index::Origin;
    use jj_lib::repo_path::RepoPath;
    block_on(async {
        let ws = attach(&common::memory_url(), WorkspaceChoice::New).await;
        let repo = &ws.repo;
        let empty = repo.store().root_commit();
        let before = tree_with_files(
            repo,
            &empty.tree(),
            &[
                ("dir/a", "same"),
                ("dir/b", "same"),
                ("keep", "source"),
                ("dup1", "?"),
                ("dup2", "?"),
                ("before", "old"),
                ("dest", "original"),
                ("replacement", "replacement"),
                ("mode", "x"),
            ],
        )
        .await;
        let mut tx = repo.start_transaction();
        let a = tx
            .repo_mut()
            .new_commit(vec![empty.id().clone()], before)
            .write()
            .await
            .unwrap();
        let after = tree_with_files(
            repo,
            &empty.tree(),
            &[
                ("moved/a", "same"),
                ("moved/b", "same"),
                ("keep", "source"),
                ("copy", "source"),
                ("ambiguous", "?"),
                ("after", "edited"),
                ("dest", "replacement"),
                ("mode", "x"),
            ],
        )
        .await;
        let mut builder = jj_lib::merged_tree_builder::MergedTreeBuilder::new(after.clone());
        let mode = RepoPath::from_internal_string("mode").unwrap();
        let mut v = after
            .path_value(mode)
            .await
            .unwrap()
            .into_resolved()
            .unwrap()
            .unwrap();
        if let jj_lib::backend::TreeValue::File { executable, .. } = &mut v {
            *executable = true;
        } else {
            panic!("not a file")
        }
        builder.set_or_remove(mode.to_owned(), Some(v));
        let b = tx
            .repo_mut()
            .new_commit(vec![a.id().clone()], builder.write_tree().await.unwrap())
            .write()
            .await
            .unwrap();
        let content = origins(&repo, &b, RepoPath::root(), Origin::Content).await;
        for name in ["mode", "keep", "moved", "dest"] {
            assert_eq!(&content[name], a.id(), "{name}");
        }
        for name in ["copy", "ambiguous", "after"] {
            assert_eq!(&content[name], b.id(), "{name}");
        }
        let path = origins(&repo, &b, RepoPath::root(), Origin::Path).await;
        // The same signed revision answers from a fresh cache, without rewriting objects.
        use futures::TryStreamExt as _;
        use garnet_core::graph_index::{GraphIndex as _, GraphIndexStore as _};
        let objects = common::objects(&repo);
        let scratch = tempfile::tempdir().unwrap();
        let rebuilt = garnet_store::index::LocalGraphIndexStore::open(
            scratch.path(),
            Arc::new(objects.backend.clone()),
        )
        .unwrap();
        let at = b.id().into();
        let index = rebuilt.index_at_operation(repo.operation()).await.unwrap();
        let rows: std::collections::BTreeMap<_, _> = index
            .last_changes_in(&at, RepoPath::root(), Origin::Path, None)
            .map_ok(|(name, id)| (name.as_internal_str().to_owned(), id.0))
            .try_collect()
            .await
            .unwrap();
        assert_eq!(rows, path);

        for name in ["mode", "moved", "copy", "ambiguous", "after", "dest"] {
            assert_eq!(&path[name], b.id(), "{name}");
        }
        let moved = RepoPath::from_internal_string("moved").unwrap();
        for (kind, id) in [(Origin::Path, b.id()), (Origin::Content, a.id())] {
            let rows = origins(&repo, &b, moved, kind).await;
            assert_eq!(&rows["a"], id);
            assert_eq!(&rows["b"], id);
        }
    });
}

#[test]
fn amendments_refresh_author_dates_and_keep_distinct_authors() {
    use garnet_store::native::{MetaId, Revision};
    block_on(async {
        let url = common::memory_url();
        let ws = attach(&url, WorkspaceChoice::New).await;
        let repo = amend(&ws.repo, &[("src/a", "first")], "shared long description").await;
        let mut previous = wc_commit(&repo).await;
        let original = previous.author().clone();
        let parents = previous.parent_ids().to_vec();
        let change = previous.change_id().clone();
        let rev = |c: &jj_lib::commit::Commit| {
            Revision::decode(&c.store_commit().secure_sig.as_ref().unwrap().data).unwrap()
        };
        let initial = rev(&previous).metadata_id;
        let mut last_meta = initial;
        for (i, name) in ["Bob", "Bob", "Carol"].iter().enumerate() {
            let tree = tree_with_files(&repo, &previous.tree(), &[("src/a", &i.to_string())]).await;
            let mut tx = repo.start_transaction();
            let mut editor = original.clone();
            editor.name = name.to_string();
            editor.email = format!("{name}@example.org");
            editor.timestamp.timestamp.0 += (i as i64 + 1) * 1000;
            previous = tx
                .repo_mut()
                .rewrite_commit(&previous)
                .set_committer(editor)
                .set_tree(tree)
                .write()
                .await
                .unwrap();
            let id = rev(&previous).metadata_id;
            assert_ne!(id, last_meta);
            last_meta = id;
            assert_eq!(previous.author().name, original.name);
            assert_eq!(previous.author().email, original.email);
            assert_eq!(previous.author().timestamp, previous.committer().timestamp);
            assert_eq!(previous.parent_ids(), parents);
            assert_eq!(previous.change_id(), &change);
        }
        let backend =
            &garnet_core::Jj::<garnet_store::repository::StoreRepository>::of(&repo.store())
                .unwrap()
                .backend;
        let id = rev(&previous).metadata_id;
        let cold = garnet_store::odb::Odb::new(backend.odb().remote().clone());
        let meta = cold.metadata(id).await.unwrap();
        assert_eq!(meta.message, b"shared long description");
        assert_eq!(
            meta.additional_authors
                .iter()
                .map(|p| p.name.as_slice())
                .collect::<Vec<_>>(),
            [b"Bob".as_slice(), b"Carol"]
        );
        let text = id.to_string();
        assert_eq!(text.parse::<MetaId>().unwrap(), id);
        let hash = &text[5..];
        assert!(
            cold.remote()
                .exists(&format!("content/meta/{}/{}", &hash[..2], &hash[2..]))
                .await
                .unwrap()
        );
        let raw = cold
            .map_commit(previous.id().as_bytes().try_into().unwrap())
            .await
            .unwrap()
            .unwrap();
        assert!(!raw.windows(meta.message.len()).any(|s| s == meta.message));
        assert_eq!(bincode::serialize(&id).unwrap(), id.0);
        assert!(
            cold.remote()
                .list("content/history")
                .await
                .unwrap()
                .is_empty()
        );

        // Moving the same change to a new parent must not credit the rebaser.
        let mut tx = repo.start_transaction();
        let root = repo.store().root_commit();
        let new_base = tx
            .repo_mut()
            .new_commit(vec![root.id().clone()], root.tree())
            .set_description("New base")
            .write()
            .await
            .unwrap();
        let mut integrator = original.clone();
        integrator.email = "integrator@example.org".into();
        integrator.timestamp.timestamp.0 += 4000;
        let rebased = tx
            .repo_mut()
            .rewrite_commit(&previous)
            .set_parents(vec![new_base.id().clone()])
            .set_committer(integrator)
            .write()
            .await
            .unwrap();
        assert_eq!(rev(&rebased).metadata_id, id);
        assert_eq!(rebased.author(), previous.author());

        let mut editor = original.clone();
        editor.timestamp.timestamp.0 += 5000;
        let described = tx
            .repo_mut()
            .rewrite_commit(&rebased)
            .set_committer(editor)
            .set_description("Revised description")
            .write()
            .await
            .unwrap();
        let changed = rev(&described).metadata_id;
        assert_ne!(changed, id);
        let new_meta = cold.metadata(changed).await.unwrap();
        assert_eq!(new_meta.additional_authors, meta.additional_authors);
        assert_eq!(new_meta.message, b"Revised description");
        assert_eq!(new_meta.author.to_jj(), *described.author());
        assert_eq!(described.author().timestamp, described.committer().timestamp);

        let explicitly_dated = tx
            .repo_mut()
            .rewrite_commit(&described)
            .set_author(original.clone())
            .set_description("Explicit author date")
            .write()
            .await
            .unwrap();
        assert_eq!(explicitly_dated.author(), &original);
        let format = gix_hash::Kind::Sha1;
        let git = garnet_store::git_projection::render(
            backend,
            described.id(),
            described.store_commit(),
            gix_hash::ObjectId::null(format),
            &[],
            format,
            None,
        )
        .unwrap();
        assert!(git.ends_with(b"Revised description\n\nCo-authored-by: Bob <Bob@example.org>\nCo-authored-by: Carol <Carol@example.org>\n"));
    });
}

#[test]
fn operation_id_prefixes_resolve() {
    block_on(async {
        let url = common::memory_url();
        let ws = attach(&url, WorkspaceChoice::New).await;
        let repo = amend(&ws.repo, &[("a", "a")], "one").await;
        let op_store = repo.op_store();
        let hex = repo.op_id().hex();
        for len in [1, 2, 3, 12, hex.len()] {
            let prefix = HexPrefix::try_from_hex(&hex[..len]).unwrap();
            match op_store.resolve_operation_id_prefix(&prefix).await.unwrap() {
                PrefixResolution::SingleMatch(id) => assert_eq!(&id, repo.op_id()),
                // Short prefixes may also match another operation.
                PrefixResolution::AmbiguousMatch => assert!(len < 3),
                PrefixResolution::NoMatch => panic!("prefix of length {len} did not resolve"),
            }
        }
        let missing = HexPrefix::try_from_hex("ffffffffffffffffffff").unwrap();
        assert_eq!(
            op_store
                .resolve_operation_id_prefix(&missing)
                .await
                .unwrap(),
            PrefixResolution::NoMatch
        );
    });
}
