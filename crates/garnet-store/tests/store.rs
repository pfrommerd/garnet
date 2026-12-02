mod common;

use std::sync::Arc;

use common::TestWorkspace;
use common::attach;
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
        drop(repo);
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
