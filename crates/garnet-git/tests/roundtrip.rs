//! Native store round trips with real SHA-1 and SHA-256 Git repositories.

#[path = "../../garnet-store/tests/common/mod.rs"]
mod common;

use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use common::TestWorkspace;
use common::attach;
use common::read_file;
use common::tree_with_files;
use garnet_git::GitBridge;
use garnet_git::sync;
use garnet_git::sync::GitSyncError;
use garnet_git::sync::PushSelection;
use garnet_store::S3Backend;
use garnet_store::local::WorkspaceChoice;
use jj_lib::backend::CommitId;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::RefTarget;
use jj_lib::ref_name::RefName;
use jj_lib::repo::ReadonlyRepo;
use jj_lib::repo::Repo as _;
use pollster::block_on;

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Git User")
        .env("GIT_AUTHOR_EMAIL", "git@example.com")
        .env("GIT_AUTHOR_DATE", "2026-01-02T03:04:05+01:00")
        .env("GIT_COMMITTER_NAME", "Git User")
        .env("GIT_COMMITTER_EMAIL", "git@example.com")
        .env("GIT_COMMITTER_DATE", "2026-01-02T03:04:05+01:00")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

/// A bare SHA-256 remote plus a clone to make commits in.
struct GitRemote {
    _dir: tempfile::TempDir,
    bare: std::path::PathBuf,
    work: std::path::PathBuf,
}

impl GitRemote {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let bare = dir.path().join("remote.git");
        let work = dir.path().join("work");
        std::fs::create_dir(&bare).unwrap();
        git(
            &bare,
            &[
                "init",
                "-q",
                "--bare",
                "--object-format=sha256",
                "-b",
                "main",
            ],
        );
        std::fs::create_dir(&work).unwrap();
        git(
            &work,
            &["init", "-q", "--object-format=sha256", "-b", "main"],
        );
        git(&work, &["remote", "add", "origin", bare.to_str().unwrap()]);
        Self {
            _dir: dir,
            bare,
            work,
        }
    }

    fn url(&self) -> String {
        self.bare.to_str().unwrap().to_owned()
    }

    fn commit(&self, files: &[(&str, &str)], message: &str) -> String {
        for (path, content) in files {
            let path = self.work.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }
        git(&self.work, &["add", "-A"]);
        git(&self.work, &["commit", "-q", "-m", message]);
        git(&self.work, &["push", "-q", "origin", "HEAD:main"]);
        git(&self.work, &["rev-parse", "HEAD"])
    }
}

fn bridge_for(repo: &Arc<ReadonlyRepo>, dir: &Path) -> GitBridge {
    let backend = repo
        .store()
        .backend_impl::<S3Backend>()
        .expect("garnet backend");
    GitBridge::open(dir, backend.odb().clone()).unwrap()
}

/// Fetches from `url` and commits the result.
async fn fetch(
    bridge: &GitBridge,
    repo: &Arc<ReadonlyRepo>,
    url: &str,
) -> Result<(Arc<ReadonlyRepo>, sync::FetchStats), GitSyncError> {
    let mut tx = repo.start_transaction();
    let stats = sync::fetch(bridge, tx.repo_mut(), url).await?;
    if !tx.repo().has_changes() {
        return Ok((repo.clone(), stats));
    }
    Ok((tx.commit("fetch").await.unwrap(), stats))
}

/// Pushes to `url` and commits the result.
async fn push(
    bridge: &GitBridge,
    repo: &Arc<ReadonlyRepo>,
    url: &str,
    selection: &PushSelection,
) -> Result<(Arc<ReadonlyRepo>, sync::PushStats), GitSyncError> {
    let mut tx = repo.start_transaction();
    let stats = sync::push(bridge, tx.repo_mut(), url, selection)?;
    if !tx.repo().has_changes() {
        return Ok((repo.clone(), stats));
    }
    Ok((tx.commit("push").await.unwrap(), stats))
}

fn bookmark(repo: &ReadonlyRepo, name: &str) -> Option<CommitId> {
    repo.view()
        .get_local_bookmark(RefName::new(name))
        .as_normal()
        .cloned()
}

#[test]
fn fetch_imports_commits_with_native_ids() {
    block_on(async {
        let remote = GitRemote::new();
        std::os::unix::fs::symlink("a.txt", remote.work.join("link")).unwrap();
        remote.commit(
            &[("a.txt", "one\n"), ("dir/sub/b.txt", "nested\n")],
            "first",
        );
        std::fs::write(remote.work.join("run.sh"), "#!/bin/sh\n").unwrap();
        git(
            &remote.work,
            &["update-index", "--add", "--chmod=+x", "run.sh"],
        );
        let head = remote.commit(&[("a.txt", "one\ntwo\n")], "second");

        let ws = attach(&common::memory_url(), WorkspaceChoice::New).await;
        let scratch = tempfile::tempdir().unwrap();
        let bridge = bridge_for(&ws.repo, scratch.path());
        let (repo, stats) = fetch(&bridge, &ws.repo, &remote.url()).await.unwrap();
        assert_eq!(stats.commits, 2);
        assert_eq!(stats.updated_bookmarks, ["main"]);

        // Garnet addresses the native record, independently of Git.
        let main = bookmark(&repo, "main").unwrap();
        assert_ne!(main.hex(), head);
        let commit = repo.store().get_commit_async(&main).await.unwrap();
        assert_eq!(commit.description(), "second\n");
        assert_eq!(commit.author().name, "Git User");
        let tree = commit.tree();
        assert_eq!(
            read_file(&repo, &tree, "a.txt").await.as_deref(),
            Some("one\ntwo\n")
        );
        assert_eq!(
            read_file(&repo, &tree, "dir/sub/b.txt").await.as_deref(),
            Some("nested\n")
        );

        // Fetching again is a no-op.
        let (again, stats) = fetch(&bridge, &repo, &remote.url()).await.unwrap();
        assert_eq!(stats.commits, 0);
        assert_eq!(again.op_id(), repo.op_id());

        // An incremental fetch imports only what is new, even though the
        // scratch repository kept no objects.
        let next = remote.commit(&[("dir/sub/c.txt", "new\n")], "third");
        let (repo, stats) = fetch(&bridge, &again, &remote.url()).await.unwrap();
        assert_eq!(stats.commits, 1);
        assert_eq!(stats.blobs, 1);
        assert_ne!(bookmark(&repo, "main").unwrap().hex(), next);
        assert_ne!(bookmark(&repo, "main").unwrap(), main);
    });
}

/// Full-history acceptance test. Use a ripgrep mirror for a small real repo;
/// TMPDIR must have sufficient space for an independent file:// store.
#[test]
#[ignore = "requires a non-shallow local SHA-1 Git repository"]
fn full_history_import() {
    block_on(async {
        let source = std::path::PathBuf::from(
            std::env::var_os("GARNET_TEST_GIT_REPO").expect("set GARNET_TEST_GIT_REPO"),
        );
        assert_eq!(git(&source, &["rev-parse", "--show-object-format"]), "sha1");
        assert_eq!(
            git(&source, &["rev-parse", "--is-shallow-repository"]),
            "false"
        );
        let expected: usize = git(&source, &["rev-list", "--count", "--branches"])
            .parse()
            .unwrap();
        let store = tempfile::tempdir().unwrap();
        let ws = attach(&common::file_url(store.path()), WorkspaceChoice::New).await;
        let scratch = tempfile::tempdir().unwrap();
        let bridge = bridge_for(&ws.repo, scratch.path());
        let (repo, stats) = fetch(&bridge, &ws.repo, source.to_str().unwrap())
            .await
            .unwrap();
        assert_eq!(stats.commits, expected);
        let branch = git(&source, &["symbolic-ref", "--short", "HEAD"]);
        let tip = bookmark(&repo, &branch).unwrap();
        let commit = repo.store().get_commit_async(&tip).await.unwrap();
        let file = std::env::var("GARNET_TEST_FILE").unwrap_or_else(|_| "README.md".into());
        let contents = read_file(&repo, &commit.tree(), &file).await.unwrap();
        assert_eq!(
            contents.trim(),
            git(&source, &["show", &format!("HEAD:{file}")])
        );
        let (_, again) = fetch(&bridge, &repo, source.to_str().unwrap())
            .await
            .unwrap();
        assert_eq!(again, Default::default());
        eprintln!(
            "Imported {} commits, {} trees, {} blobs",
            stats.commits, stats.trees, stats.blobs
        );
    });
}

/// Creates a commit on top of `parent` and points `name` at it.
async fn commit_on(
    repo: &Arc<ReadonlyRepo>,
    parent: &CommitId,
    files: &[(&str, &str)],
    description: &str,
    name: &str,
) -> Arc<ReadonlyRepo> {
    let parent = repo.store().get_commit_async(parent).await.unwrap();
    let tree = tree_with_files(repo, &parent.tree(), files).await;
    let mut tx = repo.start_transaction();
    let commit = tx
        .repo_mut()
        .new_commit(vec![parent.id().clone()], tree)
        .set_description(description)
        .write()
        .await
        .unwrap();
    tx.repo_mut()
        .set_local_bookmark_target(RefName::new(name), RefTarget::normal(commit.id().clone()));
    tx.commit("test commit").await.unwrap()
}

#[test]
fn sha1_headers_and_reverse_alias_survive_export() {
    use garnet_store::aliases::CommitAliases;
    block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let git_repo = git2::Repository::init_bare(dir.path()).unwrap();
        let odb = git_repo.odb().unwrap();
        let tree = odb.write(git2::ObjectType::Tree, b"").unwrap();
        let mut raw = format!("tree {tree}\nauthor A <a@b> 123 -0000\ncommitter B <b@b> 124 +0130\nx-example one\ngpgsig test\n continuation\nx-example two\n\n").into_bytes();
        raw.extend(b"non-UTF8: \xff\n");
        let source = odb.write(git2::ObjectType::Commit, &raw).unwrap();
        git_repo
            .reference("refs/heads/main", source, false, "fixture")
            .unwrap();
        let ws = attach(&common::memory_url(), WorkspaceChoice::New).await;
        let cache = tempfile::tempdir().unwrap();
        let bridge = bridge_for(&ws.repo, cache.path());
        let (repo, _) = fetch(&bridge, &ws.repo, dir.path().to_str().unwrap())
            .await
            .unwrap();
        let id = bookmark(&repo, "main").unwrap();
        let backend = repo.store().backend_impl::<S3Backend>().unwrap();
        let n = id.as_bytes().try_into().unwrap();
        assert_eq!(
            backend
                .resolve("git", "sha1", &source.to_string())
                .await
                .unwrap(),
            Some(n)
        );
        assert_eq!(backend.reverse("git", "sha1", &n).await.unwrap(), None);
        let mut tx = repo.start_transaction();
        tx.repo_mut()
            .set_local_bookmark_target(RefName::new("copy"), RefTarget::normal(id));
        let repo = tx.commit("name a copy").await.unwrap();
        push(
            &bridge,
            &repo,
            dir.path().to_str().unwrap(),
            &PushSelection::All,
        )
        .await
        .unwrap();
        assert_eq!(git_repo.refname_to_id("refs/heads/copy").unwrap(), source);
        assert_eq!(
            backend.reverse("git", "sha1", &n).await.unwrap().unwrap(),
            source.to_string()
        );
        let other = GitRemote::new();
        push(
            &bridge,
            &repo,
            &other.url(),
            &PushSelection::Bookmarks(vec!["copy".into()]),
        )
        .await
        .unwrap();
        let fresh = attach(&common::memory_url(), WorkspaceChoice::New).await;
        let cache = tempfile::tempdir().unwrap();
        let bridge = bridge_for(&fresh.repo, cache.path());
        let (restored, _) = fetch(&bridge, &fresh.repo, &other.url()).await.unwrap();
        assert_eq!(bookmark(&restored, "copy").unwrap().as_bytes(), n);
    });
}

#[test]
fn push_then_restore_into_an_empty_store() {
    block_on(async {
        let remote = GitRemote::new();
        let base = remote.commit(&[("a.txt", "one\n")], "from git");

        let TestWorkspace {
            repo, dir: _dir, ..
        } = attach(&common::memory_url(), WorkspaceChoice::New).await;
        let scratch = tempfile::tempdir().unwrap();
        let bridge = bridge_for(&repo, scratch.path());
        let (repo, _) = fetch(&bridge, &repo, &remote.url()).await.unwrap();

        let base_id = bookmark(&repo, "main").unwrap();
        assert_ne!(base_id.hex(), base);
        let repo = commit_on(
            &repo,
            &base_id,
            &[("b.txt", "from jj\n")],
            "from jj",
            "main",
        )
        .await;
        let repo = commit_on(
            &repo,
            repo.store().root_commit_id(),
            &[("x/y.txt", "feature\n")],
            "unrelated history",
            "feature",
        )
        .await;
        let main = bookmark(&repo, "main").unwrap();
        let feature = bookmark(&repo, "feature").unwrap();

        let (repo, stats) = push(&bridge, &repo, &remote.url(), &PushSelection::All)
            .await
            .unwrap();
        assert_eq!(stats.updated_bookmarks, ["feature", "main"]);

        // Plain Git sees exported IDs and accepts every object.
        assert_ne!(git(&remote.bare, &["rev-parse", "main"]), main.hex());
        assert_ne!(git(&remote.bare, &["rev-parse", "feature"]), feature.hex());
        git(&remote.bare, &["fsck", "--strict", "--no-dangling"]);
        assert_eq!(git(&remote.bare, &["show", "main:b.txt"]), "from jj");
        let raw = git(&remote.bare, &["cat-file", "-p", "main"]);
        let commit = repo.store().get_commit_async(&main).await.unwrap();
        assert!(raw.contains(&format!("change-id {}", commit.change_id().reverse_hex())));

        // Nothing to do the second time.
        let (_, stats) = push(&bridge, &repo, &remote.url(), &PushSelection::All)
            .await
            .unwrap();
        assert_eq!(stats, Default::default());

        // Restore into a brand new store: ids and change ids are preserved.
        let restored = attach(&common::memory_url(), WorkspaceChoice::New).await;
        let scratch2 = tempfile::tempdir().unwrap();
        let bridge2 = bridge_for(&restored.repo, scratch2.path());
        let (restored_repo, stats) = fetch(&bridge2, &restored.repo, &remote.url())
            .await
            .unwrap();
        assert_eq!(stats.commits, 3);
        assert_eq!(bookmark(&restored_repo, "main"), Some(main.clone()));
        assert_eq!(bookmark(&restored_repo, "feature"), Some(feature));
        let restored_commit = restored_repo.store().get_commit_async(&main).await.unwrap();
        assert_eq!(restored_commit.change_id(), commit.change_id());
        assert_eq!(
            read_file(&restored_repo, &restored_commit.tree(), "b.txt")
                .await
                .as_deref(),
            Some("from jj\n")
        );
    });
}

#[test]
fn push_is_rejected_when_the_remote_moved() {
    block_on(async {
        let remote = GitRemote::new();
        let base = remote.commit(&[("a.txt", "one\n")], "base");
        let ws = attach(&common::memory_url(), WorkspaceChoice::New).await;
        let scratch = tempfile::tempdir().unwrap();
        let bridge = bridge_for(&ws.repo, scratch.path());
        let (repo, _) = fetch(&bridge, &ws.repo, &remote.url()).await.unwrap();

        // Someone else pushes to the remote after our fetch.
        let theirs = remote.commit(&[("their.txt", "theirs\n")], "theirs");
        let base_id = bookmark(&repo, "main").unwrap();
        assert_ne!(base_id.hex(), base);
        let repo = commit_on(&repo, &base_id, &[("ours.txt", "ours\n")], "ours", "main").await;

        let selection = PushSelection::Bookmarks(vec!["main".to_owned()]);
        let err = push(&bridge, &repo, &remote.url(), &selection)
            .await
            .unwrap_err();
        assert!(matches!(err, GitSyncError::RemoteMoved { .. }), "{err}");
        assert_eq!(git(&remote.bare, &["rev-parse", "main"]), theirs);
    });
}

#[test]
fn deleted_bookmarks_are_deleted_on_the_remote() {
    block_on(async {
        let remote = GitRemote::new();
        remote.commit(&[("a.txt", "one\n")], "base");
        git(&remote.work, &["push", "-q", "origin", "HEAD:extra"]);
        let ws = attach(&common::memory_url(), WorkspaceChoice::New).await;
        let scratch = tempfile::tempdir().unwrap();
        let bridge = bridge_for(&ws.repo, scratch.path());
        let (repo, _) = fetch(&bridge, &ws.repo, &remote.url()).await.unwrap();
        assert!(bookmark(&repo, "extra").is_some());

        let mut tx = repo.start_transaction();
        tx.repo_mut()
            .set_local_bookmark_target(RefName::new("extra"), RefTarget::absent());
        let repo = tx.commit("delete bookmark").await.unwrap();
        let (repo, stats) = push(&bridge, &repo, &remote.url(), &PushSelection::All)
            .await
            .unwrap();
        assert_eq!(stats.deleted_bookmarks, ["extra"]);
        assert_eq!(git(&remote.bare, &["branch", "--list", "extra"]), "");

        // And a branch deleted on the remote disappears on fetch.
        git(&remote.bare, &["branch", "-D", "main"]);
        let (repo, stats) = fetch(&bridge, &repo, &remote.url()).await.unwrap();
        assert_eq!(stats.deleted_bookmarks, ["main"]);
        assert!(bookmark(&repo, "main").is_none());
    });
}

#[test]
fn conflicted_commits_survive_a_round_trip() {
    block_on(async {
        let remote = GitRemote::new();
        let ws = attach(&common::memory_url(), WorkspaceChoice::New).await;
        let repo = &ws.repo;
        let root = repo.store().root_commit();
        let base_tree = tree_with_files(repo, &root.tree(), &[("f.txt", "base\n")]).await;
        let left = tree_with_files(repo, &base_tree, &[("f.txt", "left\n")]).await;
        let right = tree_with_files(repo, &base_tree, &[("f.txt", "right\n")]).await;
        let merged = jj_lib::merged_tree::MergedTree::merge(jj_lib::merge::Merge::from_vec(vec![
            (left, "left".to_owned()),
            (base_tree, "base".to_owned()),
            (right, "right".to_owned()),
        ]))
        .await
        .unwrap();
        assert!(!merged.tree_ids().is_resolved());
        let mut tx = repo.start_transaction();
        let commit = tx
            .repo_mut()
            .new_commit(vec![root.id().clone()], merged.clone())
            .set_description("conflicted")
            .write()
            .await
            .unwrap();
        tx.repo_mut().set_local_bookmark_target(
            RefName::new("conflict"),
            RefTarget::normal(commit.id().clone()),
        );
        let repo = tx.commit("conflict").await.unwrap();

        let scratch = tempfile::tempdir().unwrap();
        let bridge = bridge_for(&repo, scratch.path());
        push(&bridge, &repo, &remote.url(), &PushSelection::All)
            .await
            .unwrap();
        git(&remote.bare, &["fsck", "--strict", "--no-dangling"]);
        let listing = git(&remote.bare, &["ls-tree", "--name-only", "conflict"]);
        assert!(listing.contains(".jjconflict-side-0"), "{listing}");
        assert!(listing.contains("JJ-CONFLICT-README"), "{listing}");

        let restored = attach(&common::memory_url(), WorkspaceChoice::New).await;
        let scratch2 = tempfile::tempdir().unwrap();
        let bridge2 = bridge_for(&restored.repo, scratch2.path());
        let (restored_repo, _) = fetch(&bridge2, &restored.repo, &remote.url())
            .await
            .unwrap();
        let read = restored_repo
            .store()
            .get_commit_async(commit.id())
            .await
            .unwrap();
        assert_eq!(read.tree().tree_ids(), merged.tree_ids());
    });
}
