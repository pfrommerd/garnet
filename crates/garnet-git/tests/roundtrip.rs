//! Native store round trips with real SHA-1 and SHA-256 Git repositories.

#[path = "../../garnet-store/tests/common/mod.rs"]
mod common;

use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use common::TestWorkspace;
async fn attach(url: &str, choice: WorkspaceChoice) -> TestWorkspace {
    use jj_lib::config::{ConfigLayer, ConfigSource};
    use std::{os::unix::fs::PermissionsExt as _, sync::OnceLock};
    static SIGNER: OnceLock<tempfile::TempDir> = OnceLock::new();
    let dir = SIGNER.get_or_init(|| {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("sign");
        std::fs::write(&p, "#!/bin/sh\nsha256sum\n").unwrap();
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
        d
    });
    let settings = common::settings();
    let mut config = settings.config().clone();
    config.add_layer(ConfigLayer::parse(ConfigSource::User, &format!("signing.backend='gpg'\nsigning.behavior='force'\nsigning.backends.gpg.program='{}'\ndebug.commit-timestamp='2025-01-01T00:00:00Z'", dir.path().join("sign").display())).unwrap());
    common::attach_with_settings(url, choice, &settings.with_new_config(config).unwrap()).await
}
use common::read_file;
use common::tree_with_files;
use garnet_git::GitBridge;
use garnet_git::sync;
use garnet_git::sync::GitSyncError;
use garnet_git::sync::PushSelection;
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

fn aliases_of(repo: &Arc<ReadonlyRepo>) -> garnet_store::S3Aliases {
    let repository =
        garnet_core::Jj::<garnet_store::repository::StoreRepository>::of(repo.store()).unwrap();
    repository.aliases.clone()
}

type Bridge = GitBridge<garnet_store::repository::StoreRepository>;
fn bridge_for(repo: &Arc<ReadonlyRepo>, dir: &Path) -> Bridge {
    let objects = garnet_core::Jj::<garnet_store::repository::StoreRepository>::of(repo.store())
        .expect("garnet repository");
    GitBridge::from_repository(dir, repo.store().clone(), objects.clone())
}

/// Fetches from `url` and commits the result.
async fn fetch(
    bridge: &Bridge,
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
    bridge: &Bridge,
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
fn fetch_restores_a_missing_aliased_commit() {
    use garnet_core::AliasStore as _;

    block_on(async {
        let remote = GitRemote::new();
        let head = remote.commit(&[("file", "base\n")], "base");
        let scratch = tempfile::tempdir().unwrap();
        let ws = attach(&common::memory_url(), WorkspaceChoice::New).await;
        let bridge = bridge_for(&ws.repo, scratch.path());
        let (repo, _) = fetch(&bridge, &ws.repo, &remote.url()).await.unwrap();
        let main = bookmark(&repo, "main").unwrap();

        let ws = attach(&common::memory_url(), WorkspaceChoice::New).await;
        aliases_of(&ws.repo)
            .register(
                "git-jj-v1",
                "sha256",
                &head,
                main.as_bytes().try_into().unwrap(),
            )
            .await
            .unwrap();
        let bridge = bridge_for(&ws.repo, scratch.path());
        let (repo, stats) = fetch(&bridge, &ws.repo, &remote.url()).await.unwrap();
        assert_eq!(stats.commits, 1);
        assert_eq!(bookmark(&repo, "main"), Some(main));
    });
}

#[test]
fn fetch_requires_an_import_signer_before_publishing() {
    block_on(async {
        let remote = GitRemote::new();
        remote.commit(&[("file", "content")], "unsigned Git source");
        let url = common::memory_url();
        let created = common::attach(&url, WorkspaceChoice::New).await;
        let settings = common::settings();
        let mut config = settings.config().clone();
        config.add_layer(
            jj_lib::config::ConfigLayer::parse(
                jj_lib::config::ConfigSource::User,
                "signing.backend='none'\nsigning.behavior='drop'",
            )
            .unwrap(),
        );
        let ws = common::attach_with_settings(
            &url,
            WorkspaceChoice::Existing(created.id),
            &settings.with_new_config(config).unwrap(),
        )
        .await;
        let scratch = tempfile::tempdir().unwrap();
        let bridge = bridge_for(&ws.repo, scratch.path());
        let err = fetch(&bridge, &ws.repo, &remote.url()).await.unwrap_err();
        assert!(
            err.to_string().contains("requires a native signer"),
            "{err}"
        );
        assert!(bookmark(&ws.repo, "main").is_none());
    });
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
        // An empty destination gets the newly attested history, including new
        // parent SHAs. Branch names, tree contents and topology survive.
        let destination = tempfile::tempdir().unwrap();
        git(
            destination.path(),
            &["init", "--bare", "-q", "--object-format=sha1"],
        );
        let empty_cache = tempfile::tempdir().unwrap();
        let exporter = bridge_for(&repo, empty_cache.path());
        push(
            &exporter,
            &repo,
            destination.path().to_str().unwrap(),
            &PushSelection::All,
        )
        .await
        .unwrap();
        let refs = ["for-each-ref", "--format=%(refname) %(tree)", "refs/heads"];
        assert_eq!(git(destination.path(), &refs), git(&source, &refs));
        assert_eq!(
            git(destination.path(), &["rev-list", "--count", "--branches"]),
            expected.to_string()
        );
        git(destination.path(), &["fsck", "--no-dangling"]);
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
fn sha1_roundtrip_rejects_lossy_commits_before_publishing_a_bookmark() {
    use garnet_core::AliasStore as _;
    block_on(async {
        let dir = tempfile::tempdir().unwrap();
        use gix::objs::Write as _;
        use gix::refs::transaction::PreviousValue;
        let mut git_repo = gix::init_bare(dir.path()).unwrap();
        git_repo.committer_or_set_generic_fallback().unwrap();
        let odb = &git_repo.objects;
        let tree = odb.write_buf(gix::objs::Kind::Tree, b"").unwrap();
        let headers =
            format!("tree {tree}\nauthor A <a@b> 123 +0000\ncommitter B <b@b> 124 +0130\n");
        let ws = attach(&common::memory_url(), WorkspaceChoice::New).await;
        let cache = tempfile::tempdir().unwrap();
        let bridge = bridge_for(&ws.repo, cache.path());
        for suffix in [
            b"\nnon-UTF8: \xff\n".as_slice(),
            b"change-id invalid\n\nmessage\n",
        ] {
            let bad = odb
                .write_buf(
                    gix::objs::Kind::Commit,
                    &[headers.as_bytes(), suffix].concat(),
                )
                .unwrap();
            git_repo
                .reference("refs/heads/main", bad, PreviousValue::Any, "fixture")
                .unwrap();
            let err = fetch(&bridge, &ws.repo, dir.path().to_str().unwrap())
                .await
                .unwrap_err();
            assert!(err.to_string().contains(&bad.to_string()), "{err}");
            assert!(bookmark(&ws.repo, "main").is_none());
        }
        let source = odb
            .write_buf(
                gix::objs::Kind::Commit,
                format!("{headers}change-id kspwttpzonnrkyuktqzxuuotzvnqolwq\n\nmessage\n")
                    .as_bytes(),
            )
            .unwrap();
        git_repo
            .reference("refs/heads/main", source, PreviousValue::Any, "fixture")
            .unwrap();
        let (repo, _) = fetch(&bridge, &ws.repo, dir.path().to_str().unwrap())
            .await
            .unwrap();
        let id = bookmark(&repo, "main").unwrap();
        let backend = aliases_of(&repo);
        let n = id.as_bytes().try_into().unwrap();
        assert_eq!(
            backend
                .resolve("git-jj-v1", "sha1", &source.to_string())
                .await
                .unwrap(),
            Some(n)
        );
        assert_eq!(
            backend.reverse("git-jj-v1", "sha1", &n).await.unwrap(),
            Some(source.to_string())
        );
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
        assert_eq!(
            git_repo
                .find_reference("refs/heads/copy")
                .unwrap()
                .id()
                .detach(),
            source
        );
        assert_eq!(
            backend
                .reverse("git-jj-v1", "sha1", &n)
                .await
                .unwrap()
                .unwrap(),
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
        assert_eq!(
            restored
                .store()
                .get_commit_async(&bookmark(&restored, "copy").unwrap())
                .await
                .unwrap()
                .description(),
            "message\n"
        );
    });
}

#[test]
fn imported_git_signatures_keep_their_preimage_and_object_id() {
    use gix::{objs::Write as _, refs::transaction::PreviousValue};
    block_on(async {
        for (format, field, armor) in [
            (gix::hash::Kind::Sha1, "gpgsig", "PGP"),
            (gix::hash::Kind::Sha256, "gpgsig-sha256", "SSH"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let init = |p: &Path| {
                gix::ThreadSafeRepository::init(
                    p,
                    gix::create::Kind::Bare,
                    gix::create::Options {
                        object_hash: Some(format),
                        ..Default::default()
                    },
                )
                .unwrap()
                .to_thread_local()
            };
            let mut source = init(&dir.path().join("source.git"));
            source.committer_or_set_generic_fallback().unwrap();
            // A sharded native file ID is not a Git object ID, even for SHA-256.
            let blob = source
                .objects
                .write_buf(gix::objs::Kind::Blob, &vec![42; 150_000])
                .unwrap();
            let mut tree_bytes = b"100644 large\0".to_vec();
            tree_bytes.extend_from_slice(blob.as_bytes());
            let tree = source
                .objects
                .write_buf(gix::objs::Kind::Tree, &tree_bytes)
                .unwrap();
            let headers = format!(
                "tree {tree}\nauthor A <a@b> 123 -0000\ncommitter B <b@b> 124 +0130\nx-before one\n continuation\n"
            );
            let rest = "change-id kspwttpzonnrkyuktqzxuuotzvnqolwq\ngarnet-native-v1 opaque-legacy-payload\n\nsigned message\n";
            let sig = format!(
                "-----BEGIN {armor} SIGNATURE-----\n\nabcd\n-----END {armor} SIGNATURE-----\n"
            );
            let folded = sig.split_inclusive('\n').collect::<Vec<_>>().join(" ");
            let raw = format!("{headers}{field} {folded}{rest}");
            let id = source
                .objects
                .write_buf(gix::objs::Kind::Commit, raw.as_bytes())
                .unwrap();
            source
                .reference("refs/heads/main", id, PreviousValue::Any, "fixture")
                .unwrap();
            let ws = attach(&common::memory_url(), WorkspaceChoice::New).await;
            let scratch = tempfile::tempdir().unwrap();
            let bridge = bridge_for(&ws.repo, scratch.path());
            let (repo, _) = fetch(&bridge, &ws.repo, source.git_dir().to_str().unwrap())
                .await
                .unwrap();
            let native = bookmark(&repo, "main").unwrap();
            // Read through the backend, bypassing the just-written jj commit cache.
            let backend =
                &garnet_core::Jj::<garnet_store::repository::StoreRepository>::of(&repo.store())
                    .unwrap()
                    .backend;
            let bytes = backend
                .odb()
                .map_commit(native.as_bytes().try_into().unwrap())
                .await
                .unwrap()
                .unwrap();
            let record = garnet_store::native::Revision::decode(&bytes).unwrap();
            use garnet_store::git_metadata as meta;
            assert_eq!(record.committer.name, b"Test User");
            assert_eq!(
                backend
                    .odb()
                    .metadata(record.metadata_id)
                    .await
                    .unwrap()
                    .author
                    .name,
                b"A"
            );
            let origin = repo.store().get_commit_async(&native).await.unwrap();
            let time = garnet_store::history::change_time(&origin);
            assert_eq!((time.timestamp.0, time.tz_offset), (124_000, 90));
            assert_eq!(
                meta::get(&record, meta::COMMITTER).unwrap(),
                b"B <b@b> 124 +0130"
            );
            assert_eq!(
                meta::get(&record, meta::SIGNATURE).unwrap(),
                format!("{field} {folded}").as_bytes()
            );
            assert!(record.headers.iter().all(|h| h.namespace.is_empty()));
            let read = repo.store().backend().read_commit(&native).await.unwrap();
            let author_time = read.author.timestamp;
            let committer_time = read.committer.timestamp;
            assert_eq!(
                (author_time.timestamp.0, author_time.tz_offset),
                (123_000, 0)
            );
            assert_eq!(
                (committer_time.timestamp.0, committer_time.tz_offset),
                (124_000, 90)
            );
            let attestation = read.secure_sig.as_ref().unwrap();
            assert_eq!(attestation.data, record.signing_bytes().unwrap());
            assert_eq!(Some(&attestation.sig), record.signature.as_ref());
            use sha2::{Digest as _, Sha256};
            assert_eq!(
                attestation.sig,
                format!("{:x}  -\n", Sha256::digest(&attestation.data)).as_bytes()
            );
            let mut child = read;
            child.secure_sig = None;
            child.parents = vec![native.clone()];
            child.description = "native child\n".into();
            let mut signed_bytes = Vec::new();
            let (child_id, _) = repo
                .store()
                .backend()
                .write_commit(
                    child,
                    Some(&mut |bytes| {
                        signed_bytes = bytes.to_vec();
                        Ok(sig.as_bytes().to_vec())
                    }),
                )
                .await
                .unwrap();
            let mut tx = repo.start_transaction();
            tx.repo_mut()
                .add_head(&repo.store().get_commit_async(&child_id).await.unwrap())
                .await
                .unwrap();
            tx.repo_mut().set_local_bookmark_target(
                RefName::new("child"),
                RefTarget::normal(child_id.clone()),
            );
            let repo = tx.commit("name signed child").await.unwrap();
            drop(bridge);
            drop(scratch);
            drop(source);
            let dst = init(&dir.path().join("dst.git"));
            let fresh = tempfile::tempdir().unwrap();
            let bridge = bridge_for(&repo, fresh.path());
            push(
                &bridge,
                &repo,
                dst.git_dir().to_str().unwrap(),
                &PushSelection::All,
            )
            .await
            .unwrap();
            let exported = dst
                .find_reference("refs/heads/main")
                .unwrap()
                .peel_to_commit()
                .unwrap();
            assert_ne!(exported.id, id);
            assert!(exported.signature().unwrap().is_none());
            let expected = format!(
                "{headers}{}garnet-signature-v1 {}\n\nsigned message\n",
                rest.lines().next().unwrap().to_owned() + "\n",
                garnet_store::gitfmt::hex(record.signature.as_ref().unwrap())
            );
            assert_eq!(exported.data, expected.as_bytes());
            // Both alternatives now exist locally; prefer the object with no Garnet header.
            dst.objects
                .write_buf(gix::objs::Kind::Commit, raw.as_bytes())
                .unwrap();
            let mut tx = repo.start_transaction();
            tx.repo_mut()
                .set_local_bookmark_target(RefName::new("copy"), RefTarget::normal(native.clone()));
            let with_copy = tx.commit("copy").await.unwrap();
            push(
                &bridge,
                &with_copy,
                dst.git_dir().to_str().unwrap(),
                &PushSelection::Bookmarks(vec!["copy".into()]),
            )
            .await
            .unwrap();
            assert_eq!(
                dst.find_reference("refs/heads/copy").unwrap().id().detach(),
                id
            );
            let exported_child = dst
                .find_reference("refs/heads/child")
                .unwrap()
                .peel_to_commit()
                .unwrap();
            assert!(exported_child.signature().unwrap().is_none());
            // A natively authored commit has no source reverse alias. Select its
            // unsigned variant too, using the parent preferred in this destination.
            let child_text = std::str::from_utf8(&exported_child.data).unwrap();
            let without: String = child_text
                .split_inclusive('\n')
                .filter(|l| !l.starts_with("garnet-signature-v1 "))
                .collect();
            let without = without.replace(
                &format!("parent {}\n", exported.id),
                &format!("parent {id}\n"),
            );
            let bare_child = dst
                .objects
                .write_buf(gix::objs::Kind::Commit, without.as_bytes())
                .unwrap();
            let mut tx = with_copy.start_transaction();
            tx.repo_mut().set_local_bookmark_target(
                RefName::new("child-copy"),
                RefTarget::normal(child_id.clone()),
            );
            let with_child_copy = tx.commit("copy child").await.unwrap();
            push(
                &bridge,
                &with_child_copy,
                dst.git_dir().to_str().unwrap(),
                &PushSelection::Bookmarks(vec!["child-copy".into()]),
            )
            .await
            .unwrap();
            assert_eq!(
                dst.find_reference("refs/heads/child-copy")
                    .unwrap()
                    .id()
                    .detach(),
                bare_child
            );
            assert!(garnet_store::native::Revision::is_native(&signed_bytes));
            let fresh_ws = attach(&common::memory_url(), WorkspaceChoice::New).await;
            let bridge = bridge_for(&fresh_ws.repo, fresh.path());
            let (restored, _) = fetch(&bridge, &fresh_ws.repo, dst.git_dir().to_str().unwrap())
                .await
                .unwrap();
            let imported = restored
                .store()
                .get_commit_async(&bookmark(&restored, "child").unwrap())
                .await
                .unwrap();
            assert_eq!(imported.description(), "native child\n");
            assert_ne!(imported.id(), &child_id);
            assert!(
                String::from_utf8_lossy(&exported_child.data).contains(&format!(
                    "garnet-signature-v1 {}\n",
                    garnet_store::gitfmt::hex(sig.as_bytes())
                ))
            );
        }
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

        // Fresh native attestations preserve Git content and the explicit change ID.
        let restored = attach(&common::memory_url(), WorkspaceChoice::New).await;
        let scratch2 = tempfile::tempdir().unwrap();
        let bridge2 = bridge_for(&restored.repo, scratch2.path());
        let (restored_repo, stats) = fetch(&bridge2, &restored.repo, &remote.url())
            .await
            .unwrap();
        assert_eq!(stats.commits, 3);
        let restored_commit = restored_repo
            .store()
            .get_commit_async(&bookmark(&restored_repo, "main").unwrap())
            .await
            .unwrap();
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
fn git_sync_only_exchanges_local_bookmarks() {
    use jj_lib::op_store::{RemoteRef, RemoteRefState};
    use jj_lib::ref_name::RemoteName;

    block_on(async {
        let source = GitRemote::new();
        let tip = source.commit(&[("file", "base")], "base");
        git(
            &source.bare,
            &["update-ref", "refs/remotes/origin/git-only", &tip],
        );
        let ws = attach(&common::memory_url(), WorkspaceChoice::New).await;
        let scratch = tempfile::tempdir().unwrap();
        let bridge = bridge_for(&ws.repo, scratch.path());
        let (repo, _) = fetch(&bridge, &ws.repo, &source.url()).await.unwrap();
        assert_eq!(repo.view().local_bookmarks().count(), 1);
        assert!(repo.view().all_remote_bookmarks().next().is_none());

        let symbol = RefName::new("workspace-only").to_remote_symbol(RemoteName::new("peer"));
        let mut tx = repo.start_transaction();
        tx.repo_mut().set_remote_bookmark(
            symbol,
            RemoteRef {
                target: RefTarget::normal(bookmark(&repo, "main").unwrap()),
                state: RemoteRefState::New,
            },
        );
        let repo = tx.commit("add workspace remote bookmark").await.unwrap();
        let dest = GitRemote::new();
        let (repo, _) = push(&bridge, &repo, &dest.url(), &PushSelection::All)
            .await
            .unwrap();
        assert_eq!(
            git(&dest.bare, &["for-each-ref", "--format=%(refname)"]),
            "refs/heads/main"
        );
        assert_eq!(repo.view().all_remote_bookmarks().count(), 1);
        assert!(repo.view().get_remote_bookmark(symbol).is_present());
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
        assert!(repo.view().all_remote_bookmarks().next().is_none());

        let mut tx = repo.start_transaction();
        tx.repo_mut()
            .set_local_bookmark_target(RefName::new("extra"), RefTarget::absent());
        let repo = tx.commit("delete bookmark").await.unwrap();
        let (repo, stats) = push(&bridge, &repo, &remote.url(), &PushSelection::All)
            .await
            .unwrap();
        assert_eq!(stats.deleted_bookmarks, ["extra"]);
        assert!(repo.view().all_remote_bookmarks().next().is_none());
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
            .get_commit_async(&bookmark(&restored_repo, "conflict").unwrap())
            .await
            .unwrap();
        assert_eq!(read.tree().tree_ids(), merged.tree_ids());
    });
}
