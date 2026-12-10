//! The filesystem core on an in-memory store, without a kernel mount.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use futures::AsyncReadExt as _;
use garnet_fuse::{Filesystem, Ino, NodeKind, ROOT_INO, SetAttr};
use garnet_store::local::{self, WorkspaceChoice};
use jj_lib::backend::{CopyId, TreeValue};
use jj_lib::config::{ConfigLayer, ConfigSource, StackedConfig};
use jj_lib::merged_tree::MergedTree;
use jj_lib::merged_tree_builder::MergedTreeBuilder;
use jj_lib::repo::Repo as _;
use jj_lib::repo_path::RepoPath;
use jj_lib::settings::UserSettings;
use jj_lib::store::Store;

const RENAME_NOREPLACE: u32 = 1;
const RENAME_EXCHANGE: u32 = 2;

fn settings() -> UserSettings {
    let mut config = StackedConfig::with_defaults();
    let mut layer = ConfigLayer::parse(
        ConfigSource::User,
        r#"
        user.name = "Test User"
        user.email = "test@example.com"
        signing.backend = "gpg"
        signing.behavior = "force"
        operation.hostname = "host"
        operation.username = "user"
        "#,
    )
    .unwrap();
    layer
        .set_value(
            "signing.backends.gpg.program",
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../garnet-store/tests/common/sign"
            ),
        )
        .unwrap();
    config.add_layer(layer);
    UserSettings::from_config_and_home_dir(config, None).unwrap()
}

struct Fixture {
    _dir: tempfile::TempDir,
    store: Arc<Store>,
    fs: Filesystem<garnet_store::repository::StoreRepository>,
}

/// A filesystem over the empty tree of a fresh in-memory store.
async fn fixture() -> Fixture {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let url = format!("memory://fuse-core-{}-{n}/repo", std::process::id());
    let dir = tempfile::tempdir().unwrap();
    let opened = local::open_workspace(
        &settings(),
        &dir.path().join("repo"),
        &url,
        &WorkspaceChoice::New,
    )
    .await
    .unwrap();
    let store = opened.repo.store().clone();
    let fs = Filesystem::new(
        store.empty_merged_tree(),
        garnet_core::Jj::<garnet_store::repository::StoreRepository>::of(&store)
            .unwrap()
            .clone(),
        dir.path().join("scratch"),
        false,
    );
    Fixture {
        _dir: dir,
        store,
        fs,
    }
}

impl Fixture {
    /// Creates or replaces a file, as `echo > file` would.
    async fn write(&self, parent: Ino, name: &str, contents: &[u8]) -> Ino {
        let flags = libc::O_WRONLY | libc::O_TRUNC;
        let attr = self
            .fs
            .create(parent, name, 0o644, flags, true)
            .await
            .unwrap();
        self.fs.write(attr.ino, 0, contents).await.unwrap();
        self.fs.release(attr.ino);
        attr.ino
    }

    async fn read(&self, ino: Ino) -> Vec<u8> {
        let size = self.fs.getattr(ino).await.unwrap().size;
        self.fs.read(ino, 0, size as usize + 1).await.unwrap()
    }

    async fn ino(&self, parent: Ino, name: &str) -> Ino {
        self.fs.lookup(parent, name).await.unwrap().ino
    }

    async fn names(&self, dir: Ino) -> Vec<String> {
        let entries = self.fs.readdir(dir).await.unwrap();
        entries.into_iter().map(|(name, _)| name).collect()
    }

    /// The contents of a file in a tree, or `None` if the path has none.
    async fn stored(&self, tree: &MergedTree, path: &str) -> Option<Vec<u8>> {
        let path = RepoPath::from_internal_string(path).unwrap();
        let value = tree
            .path_value(path)
            .await
            .unwrap()
            .into_resolved()
            .unwrap();
        let Some(TreeValue::File { id, .. }) = value else {
            return None;
        };
        let mut contents = Vec::new();
        let mut reader = self.store.read_file(path, &id).await.unwrap();
        reader.read_to_end(&mut contents).await.unwrap();
        Some(contents)
    }

    /// `tree` with a file added, replaced, or (with `None`) removed.
    async fn with_file(&self, tree: &MergedTree, path: &str, contents: Option<&str>) -> MergedTree {
        let path = RepoPath::from_internal_string(path).unwrap();
        let mut builder = MergedTreeBuilder::new(tree.clone());
        let value = match contents {
            None => None,
            Some(contents) => Some(TreeValue::File {
                id: self
                    .store
                    .write_file(path, &mut contents.as_bytes())
                    .await
                    .unwrap(),
                executable: false,
                copy_id: CopyId::placeholder(),
            }),
        };
        builder.set_or_remove(path.to_owned(), value);
        builder.write_tree().await.unwrap()
    }
}

async fn version(
    parent: &jj_lib::commit::Commit,
    tree: MergedTree,
    time: i64,
) -> jj_lib::commit::Commit {
    let mut data = parent.store_commit().as_ref().clone();
    data.parents = vec![parent.id().clone()];
    data.root_tree = tree.tree_ids().clone();
    data.committer.timestamp.timestamp.0 = time;
    data.secure_sig = None;
    parent
        .store()
        .write_commit(data, Some(&mut |_| Ok(b"test".to_vec())))
        .await
        .unwrap()
}

#[tokio::test]
async fn clean_mtimes_use_the_callers_change_time() {
    use std::time::Duration;
    let mut f = fixture().await;
    f.fs = f.fs.with_change_time(Arc::new(|commit| {
        let mut time = commit.committer().timestamp;
        time.timestamp.0 -= 1000;
        time
    }));
    let root = f.store.root_commit();
    let tree = f.with_file(&root.tree(), "a", Some("a")).await;
    let commit = version(&root, tree, 2000).await;
    f.fs.check_out_commit(commit).await.unwrap();
    let expected = Duration::from_secs(1);
    assert_eq!(f.fs.getattr(ROOT_INO).await.unwrap().mtime, expected);
    assert_eq!(f.fs.lookup(ROOT_INO, "a").await.unwrap().mtime, expected);
}

#[tokio::test]
async fn clean_mtimes_follow_history_even_when_checkout_bytes_do_not_change() {
    use std::time::Duration;
    let f = fixture().await;
    let root = f.store.root_commit();
    let a = version(
        &root,
        f.with_file(&root.tree(), "src/a", Some("a")).await,
        1000,
    )
    .await;
    let b = version(&a, f.with_file(&a.tree(), "README", Some("b")).await, 2000).await;
    f.fs.check_out_commit(b.clone()).await.unwrap();
    let src = f.fs.lookup(ROOT_INO, "src").await.unwrap();
    let file = f.fs.lookup(src.ino, "a").await.unwrap();
    assert_eq!(src.mtime, Duration::from_secs(1));
    assert_eq!(file.mtime, src.mtime);
    assert_eq!(
        f.fs.lookup(ROOT_INO, "README").await.unwrap().mtime,
        Duration::from_secs(2)
    );
    let renamed = f.with_file(&b.tree(), "src/a", None).await;
    let renamed = version(&b, f.with_file(&renamed, "lib/a", Some("a")).await, 2500).await;
    f.fs.check_out_commit(renamed.clone()).await.unwrap();
    let lib = f.fs.lookup(ROOT_INO, "lib").await.unwrap();
    assert_eq!(lib.mtime, Duration::from_secs(1));
    assert_eq!(
        f.fs.lookup(lib.ino, "a").await.unwrap().mtime,
        Duration::from_secs(1)
    );
    let paths: std::collections::BTreeMap<_, _> = {
        use futures::TryStreamExt as _;
        use garnet_core::{RepositoryExt as _, graph_index::GraphIndex as _};
        garnet_core::Jj::<garnet_store::repository::StoreRepository>::of(&f.store)
            .unwrap()
            .root_index()
            .await
            .unwrap()
            .last_changes_in(
                &renamed.id().into(),
                RepoPath::from_internal_string("lib").unwrap(),
                garnet_core::graph_index::Origin::Path,
                None,
            )
            .map_ok(|(name, id)| (name.as_internal_str().to_owned(), id.0))
            .try_collect()
            .await
            .unwrap()
    };
    assert_eq!(&paths["a"], renamed.id());
    f.fs.check_out_commit(b.clone()).await.unwrap();
    let dir = f.fs.lookup(ROOT_INO, "src").await.unwrap();
    let file = f.fs.lookup(dir.ino, "a").await.unwrap();
    let independent = version(&root, b.tree(), 3000).await;
    f.fs.check_out_commit(independent).await.unwrap();
    f.fs.rename(ROOT_INO, "src", ROOT_INO, "local-move", 0)
        .await
        .unwrap();
    assert_eq!(
        f.fs.getattr(file.ino).await.unwrap().mtime,
        Duration::from_secs(3)
    );
    f.fs.rename(ROOT_INO, "local-move", ROOT_INO, "src", 0)
        .await
        .unwrap();
    let chmod =
        f.fs.setattr(
            file.ino,
            SetAttr {
                mode: Some(0o755),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(chmod.mtime, Duration::from_secs(3));
    f.fs.write(file.ino, 0, b"edited").await.unwrap();
    f.fs.check_out_commit(b).await.unwrap();
    assert!(f.fs.getattr(file.ino).await.unwrap().mtime > Duration::from_secs(3));
}

#[tokio::test(flavor = "multi_thread")]
async fn written_files_reach_the_snapshot() {
    let f = fixture().await;
    let fs = &f.fs;
    assert!(!fs.is_dirty());
    f.write(ROOT_INO, "a.txt", b"hello\n").await;
    let dir = fs.mkdir(ROOT_INO, "dir").await.unwrap().ino;
    let script = f.write(dir, "run.sh", b"#!/bin/sh\n").await;
    let mode = Some(0o755);
    fs.setattr(
        script,
        SetAttr {
            mode,
            ..SetAttr::default()
        },
    )
    .await
    .unwrap();
    let link = fs.symlink(dir, "link", "../a.txt").await.unwrap();
    assert_eq!(link.kind, NodeKind::Symlink);
    assert_eq!(link.size, 8);
    fs.mkdir(ROOT_INO, "empty").await.unwrap();
    assert!(fs.is_dirty());

    let tree = fs.snapshot().await.unwrap();
    assert!(!fs.is_dirty());
    assert_eq!(f.stored(&tree, "a.txt").await.unwrap(), b"hello\n");
    assert_eq!(f.stored(&tree, "dir/run.sh").await.unwrap(), b"#!/bin/sh\n");
    let value = |path: &'static str| {
        let tree = tree.clone();
        async move {
            let path = RepoPath::from_internal_string(path).unwrap();
            tree.path_value(path)
                .await
                .unwrap()
                .into_resolved()
                .unwrap()
        }
    };
    assert!(matches!(
        value("dir/run.sh").await,
        Some(TreeValue::File {
            executable: true,
            ..
        })
    ));
    let Some(TreeValue::Symlink(id)) = value("dir/link").await else {
        panic!("dir/link is not a symlink");
    };
    let path = RepoPath::from_internal_string("dir/link").unwrap();
    assert_eq!(f.store.read_symlink(path, &id).await.unwrap(), "../a.txt");
    // Trees cannot hold an empty directory, but the mount keeps showing it.
    assert_eq!(value("empty").await, None);
    assert_eq!(f.names(ROOT_INO).await, ["a.txt", "dir", "empty"]);

    // Nothing changed, so nothing is written, and the files read the same
    // from the store as they did from the scratch files.
    assert_eq!(fs.snapshot().await.unwrap().tree_ids(), tree.tree_ids());
    assert_eq!(fs.tree().tree_ids(), tree.tree_ids());
    let a = f.ino(ROOT_INO, "a.txt").await;
    assert_eq!(f.read(a).await, b"hello\n");
    assert_eq!(fs.readlink(link.ino).await.unwrap(), "../a.txt");
    assert_eq!(fs.getattr(script).await.unwrap().perm, 0o755);
}

#[tokio::test(flavor = "multi_thread")]
async fn stored_files_are_changed_in_place() {
    let f = fixture().await;
    let fs = &f.fs;
    let mut expected: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    let ino = f.write(ROOT_INO, "big", &expected).await;
    fs.snapshot().await.unwrap();

    // A few bytes in the middle of a file that is otherwise in the store.
    fs.open(ino, libc::O_RDWR).await.unwrap();
    fs.write(ino, 200_000, b"0123456789").await.unwrap();
    expected[200_000..200_010].copy_from_slice(b"0123456789");
    assert_eq!(f.read(ino).await, expected);
    assert_eq!(
        fs.read(ino, 199_998, 6).await.unwrap(),
        &expected[199_998..200_004]
    );

    // Cutting the file short and writing past the new end leaves zeros in
    // between, not what the store has there.
    let size = Some(150_000);
    fs.setattr(
        ino,
        SetAttr {
            size,
            ..SetAttr::default()
        },
    )
    .await
    .unwrap();
    fs.write(ino, 250_000, b"tail").await.unwrap();
    expected.truncate(150_000);
    expected.resize(250_000, 0);
    expected.extend_from_slice(b"tail");
    assert_eq!(fs.getattr(ino).await.unwrap().size, 250_004);
    assert_eq!(f.read(ino).await, expected);
    fs.release(ino);

    let tree = fs.snapshot().await.unwrap();
    assert!(f.stored(&tree, "big").await.unwrap() == expected);
    assert!(f.read(ino).await == expected);

    // Opening for writing with O_TRUNC empties the file.
    fs.open(ino, libc::O_WRONLY | libc::O_TRUNC).await.unwrap();
    fs.release(ino);
    let tree = fs.snapshot().await.unwrap();
    assert_eq!(f.stored(&tree, "big").await.unwrap(), b"");
}

#[tokio::test(flavor = "multi_thread")]
async fn renames_and_removals_reach_the_snapshot() {
    let f = fixture().await;
    let fs = &f.fs;
    let dir = fs.mkdir(ROOT_INO, "dir").await.unwrap().ino;
    let sub = fs.mkdir(dir, "sub").await.unwrap().ino;
    f.write(dir, "one", b"1").await;
    f.write(dir, "two", b"2").await;
    f.write(sub, "deep", b"deep").await;
    f.write(ROOT_INO, "top", b"top").await;
    fs.snapshot().await.unwrap();

    assert_eq!(fs.remove(ROOT_INO, "dir", true).await, Err(libc::ENOTEMPTY));
    assert_eq!(fs.remove(ROOT_INO, "dir", false).await, Err(libc::EISDIR));
    assert_eq!(fs.remove(dir, "one", true).await, Err(libc::ENOTDIR));
    assert_eq!(fs.remove(dir, "gone", false).await, Err(libc::ENOENT));
    assert_eq!(
        fs.rename(dir, "one", dir, "two", RENAME_NOREPLACE).await,
        Err(libc::EEXIST)
    );
    assert_eq!(
        fs.rename(ROOT_INO, "top", ROOT_INO, "dir", 0).await,
        Err(libc::EISDIR)
    );

    // A whole directory moves as one entry.
    fs.rename(ROOT_INO, "dir", ROOT_INO, "moved", 0)
        .await
        .unwrap();
    let moved = f.ino(ROOT_INO, "moved").await;
    assert_eq!(moved, dir);
    fs.rename(moved, "one", moved, "uno", 0).await.unwrap();
    fs.remove(moved, "two", false).await.unwrap();
    // Replacing a file by renaming over it.
    f.write(ROOT_INO, "new", b"new top").await;
    fs.rename(ROOT_INO, "new", ROOT_INO, "top", 0)
        .await
        .unwrap();
    // Swapping two entries.
    f.write(ROOT_INO, "left", b"L").await;
    f.write(ROOT_INO, "right", b"R").await;
    fs.rename(ROOT_INO, "left", ROOT_INO, "right", RENAME_EXCHANGE)
        .await
        .unwrap();

    let tree = fs.snapshot().await.unwrap();
    for gone in [
        "dir/one",
        "dir/two",
        "dir/sub/deep",
        "moved/one",
        "moved/two",
        "new",
    ] {
        assert_eq!(f.stored(&tree, gone).await, None, "{gone}");
    }
    assert_eq!(f.stored(&tree, "moved/uno").await.unwrap(), b"1");
    assert_eq!(f.stored(&tree, "moved/sub/deep").await.unwrap(), b"deep");
    assert_eq!(f.stored(&tree, "top").await.unwrap(), b"new top");
    assert_eq!(f.stored(&tree, "left").await.unwrap(), b"R");
    assert_eq!(f.stored(&tree, "right").await.unwrap(), b"L");

    // Emptying a directory removes it from the tree; then it can go.
    let sub = f.ino(moved, "sub").await;
    fs.remove(sub, "deep", false).await.unwrap();
    fs.remove(moved, "sub", true).await.unwrap();
    fs.remove(moved, "uno", false).await.unwrap();
    fs.remove(ROOT_INO, "moved", true).await.unwrap();
    let tree = fs.snapshot().await.unwrap();
    assert_eq!(f.names(ROOT_INO).await, ["left", "right", "top"]);
    let path = RepoPath::from_internal_string("moved").unwrap();
    assert!(tree.path_value(path).await.unwrap().is_absent());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unlinked_file_stays_readable_while_open() {
    let f = fixture().await;
    let fs = &f.fs;
    let ino = f.write(ROOT_INO, "file", b"contents").await;
    fs.open(ino, libc::O_RDONLY).await.unwrap();
    fs.remove(ROOT_INO, "file", false).await.unwrap();
    assert_eq!(fs.lookup(ROOT_INO, "file").await.unwrap_err(), libc::ENOENT);
    assert_eq!(f.read(ino).await, b"contents");
    let tree = fs.snapshot().await.unwrap();
    assert_eq!(f.stored(&tree, "file").await, None);
    assert_eq!(f.read(ino).await, b"contents");
    fs.release(ino);
    fs.forget(ino, 1);
    assert_eq!(fs.getattr(ino).await.unwrap_err(), libc::ESTALE);
}

#[tokio::test(flavor = "multi_thread")]
async fn ignored_build_outputs_do_not_pin_file_descriptors() {
    // Lower the limit only in a child: other tests can run in parallel.
    const CHILD: &str = "GARNET_TEST_LOW_NOFILE";
    if std::env::var_os(CHILD).is_none() {
        let result = std::process::Command::new("sh")
            .args(["-c", "ulimit -n 64 && exec \"$0\" --exact ignored_build_outputs_do_not_pin_file_descriptors"])
            .arg(std::env::current_exe().unwrap()).env(CHILD,"1").output().unwrap();
        assert!(
            result.status.success(),
            "{}{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        return;
    }
    let f = fixture().await;
    f.write(ROOT_INO, ".gitignore", b"/target/\n").await;
    let target = f.fs.mkdir(ROOT_INO, "target").await.unwrap().ino;
    for i in 0..256u32 {
        let ino = f.write(target, &i.to_string(), &i.to_le_bytes()).await;
        f.fs.forget(ino, 1);
    }
    let snapshot = f.fs.snapshot().await.unwrap();
    assert!(f.stored(&snapshot, "target/0").await.is_none());
    for i in 0..256u32 {
        assert_eq!(
            f.read(f.ino(target, &i.to_string()).await).await,
            i.to_le_bytes()
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn nested_ignore_rules_can_reinclude_a_file() {
    let f = fixture().await;
    f.write(ROOT_INO, ".gitignore", b"*.tmp\n").await;
    let sub = f.fs.mkdir(ROOT_INO, "sub").await.unwrap().ino;
    f.write(sub, ".gitignore", b"!keep.tmp\n").await;
    f.write(ROOT_INO, "keep.tmp", b"ignored at root").await;
    f.write(sub, "keep.tmp", b"included").await;
    let ignored = f.write(sub, "other.tmp", b"local").await;
    let tree = f.fs.snapshot().await.unwrap();
    assert_eq!(f.stored(&tree, "sub/keep.tmp").await.unwrap(), b"included");
    assert!(f.stored(&tree, "keep.tmp").await.is_none());
    assert!(f.stored(&tree, "sub/other.tmp").await.is_none());
    assert_eq!(f.read(ignored).await, b"local");
}

#[tokio::test(flavor = "multi_thread")]
async fn ignored_paths_stay_out_of_the_snapshot() {
    let f = fixture().await;
    let fs = &f.fs;
    f.write(ROOT_INO, ".gitignore", b"target/\n*.tmp\n").await;
    let target = fs.mkdir(ROOT_INO, "target").await.unwrap().ino;
    let out = f.write(target, "out.bin", b"built").await;
    f.write(ROOT_INO, "notes.tmp", b"scratch").await;
    f.write(ROOT_INO, "keep.txt", b"keep").await;
    let src = fs.mkdir(ROOT_INO, "src").await.unwrap().ino;
    f.write(src, "main.rs", b"fn main() {}").await;
    f.write(src, "main.tmp", b"swap").await;

    let tree = fs.snapshot().await.unwrap();
    assert!(!fs.is_dirty());
    assert_eq!(f.stored(&tree, "keep.txt").await.unwrap(), b"keep");
    assert_eq!(
        f.stored(&tree, "src/main.rs").await.unwrap(),
        b"fn main() {}"
    );
    for ignored in ["target/out.bin", "notes.tmp", "src/main.tmp"] {
        assert_eq!(f.stored(&tree, ignored).await, None, "{ignored}");
    }
    // They are still there to read, and writing them changes no snapshot.
    assert_eq!(f.read(out).await, b"built");
    assert_eq!(
        f.names(ROOT_INO).await,
        [".gitignore", "keep.txt", "notes.tmp", "src", "target"]
    );
    f.write(target, "out.bin", b"rebuilt").await;
    assert!(!fs.is_dirty());
    assert_eq!(fs.snapshot().await.unwrap().tree_ids(), tree.tree_ids());

    // A rename decides again: out of an ignored name the file is recorded,
    // into one it leaves the tree.
    fs.rename(ROOT_INO, "notes.tmp", ROOT_INO, "notes.txt", 0)
        .await
        .unwrap();
    fs.rename(ROOT_INO, "keep.txt", ROOT_INO, "keep.tmp", 0)
        .await
        .unwrap();
    fs.rename(target, "out.bin", src, "out.bin", 0)
        .await
        .unwrap();
    let tree = fs.snapshot().await.unwrap();
    assert_eq!(f.stored(&tree, "notes.txt").await.unwrap(), b"scratch");
    assert_eq!(f.stored(&tree, "src/out.bin").await.unwrap(), b"rebuilt");
    assert_eq!(f.stored(&tree, "keep.txt").await, None);
    assert_eq!(f.stored(&tree, "keep.tmp").await, None);
    let keep = f.ino(ROOT_INO, "keep.tmp").await;
    assert_eq!(f.read(keep).await, b"keep");

    // Changing the rules applies to files created afterwards.
    f.write(ROOT_INO, ".gitignore", b"target/\n").await;
    f.write(ROOT_INO, "later.tmp", b"tracked now").await;
    let tree = fs.snapshot().await.unwrap();
    assert_eq!(f.stored(&tree, "later.tmp").await.unwrap(), b"tracked now");
    assert_eq!(f.stored(&tree, "keep.tmp").await, None);
}

#[tokio::test(flavor = "multi_thread")]
async fn rules_written_after_the_files_still_apply() {
    let f = fixture().await;
    let fs = &f.fs;
    let build = fs.mkdir(ROOT_INO, "build").await.unwrap().ino;
    f.write(build, "early", b"early").await;
    f.write(ROOT_INO, "scratch.tmp", b"scratch").await;
    f.write(ROOT_INO, "kept", b"kept").await;
    f.write(ROOT_INO, ".gitignore", b"build/\n*.tmp\n").await;
    // Created after the rule, inside a directory that was not marked.
    f.write(build, "late", b"late").await;

    let tree = fs.snapshot().await.unwrap();
    assert!(!fs.is_dirty());
    assert_eq!(f.stored(&tree, "kept").await.unwrap(), b"kept");
    for ignored in ["build/early", "build/late", "scratch.tmp"] {
        assert_eq!(f.stored(&tree, ignored).await, None, "{ignored}");
    }
    assert_eq!(f.names(build).await, ["early", "late"]);

    // What a snapshot has recorded stays tracked when a rule comes later.
    f.write(ROOT_INO, ".gitignore", b"build/\n*.tmp\nkept\n")
        .await;
    f.write(ROOT_INO, "kept", b"changed").await;
    let tree = fs.snapshot().await.unwrap();
    assert_eq!(f.stored(&tree, "kept").await.unwrap(), b"changed");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_checkout_keeps_changes_that_are_in_no_snapshot() {
    let f = fixture().await;
    let fs = &f.fs;
    f.write(ROOT_INO, ".gitignore", b"*.log\n").await;
    f.write(ROOT_INO, "a", b"a1").await;
    f.write(ROOT_INO, "b", b"b1").await;
    let dir = fs.mkdir(ROOT_INO, "dir").await.unwrap().ino;
    f.write(dir, "x", b"x1").await;
    f.write(dir, "debug.log", b"log").await;
    let first = fs.snapshot().await.unwrap();

    let second = f.with_file(&first, "a", Some("a2")).await;
    let second = f.with_file(&second, "b", Some("b2")).await;
    let second = f.with_file(&second, "c", Some("c2")).await;
    let second = f.with_file(&second, "dir/x", None).await;
    let second = f.with_file(&second, "dir/y", Some("y2")).await;

    // A file held open shows what it had when it was opened.
    let old_a = f.ino(ROOT_INO, "a").await;
    fs.open(old_a, libc::O_RDONLY).await.unwrap();
    // `b` is edited and a file is added without a snapshot in between.
    let b = f.write(ROOT_INO, "b", b"b local").await;
    f.write(ROOT_INO, "new", b"new local").await;

    let counts = fs.check_out(second.clone()).await.unwrap();
    assert_eq!(counts.skipped_files, 1);
    assert_eq!(fs.tree().tree_ids(), second.tree_ids());
    assert_eq!(f.read(old_a).await, b"a1");
    let a = f.ino(ROOT_INO, "a").await;
    assert_ne!(a, old_a);
    assert_eq!(f.read(a).await, b"a2");
    assert_eq!(f.read(b).await, b"b local");
    assert_eq!(f.ino(ROOT_INO, "b").await, b);
    let c = f.ino(ROOT_INO, "c").await;
    assert_eq!(f.read(c).await, b"c2");
    assert_eq!(f.names(dir).await, ["debug.log", "y"]);
    assert_eq!(
        f.names(ROOT_INO).await,
        [".gitignore", "a", "b", "c", "dir", "new"]
    );

    // The next snapshot is the new tree with the local changes on top.
    let tree = fs.snapshot().await.unwrap();
    let expected = f.with_file(&second, "b", Some("b local")).await;
    let expected = f.with_file(&expected, "new", Some("new local")).await;
    assert_eq!(tree.tree_ids(), expected.tree_ids());

    // Checking out a tree without the directory removes it, except for
    // what is ignored inside it.
    let third = f.with_file(&tree, "dir/y", None).await;
    let counts = fs.check_out(third).await.unwrap();
    assert_eq!(counts.removed_files, 1);
    assert_eq!(counts.skipped_files, 0);
    assert_eq!(f.names(dir).await, ["debug.log"]);
    let log = f.ino(dir, "debug.log").await;
    assert_eq!(f.read(log).await, b"log");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reset_changes_the_base_and_not_the_files() {
    let f = fixture().await;
    let fs = &f.fs;
    f.write(ROOT_INO, "a", b"a").await;
    let tree = fs.snapshot().await.unwrap();
    fs.reset(f.store.empty_merged_tree());
    assert_eq!(fs.tree().tree_ids(), f.store.empty_merged_tree().tree_ids());
    assert_eq!(fs.snapshot().await.unwrap().tree_ids(), tree.tree_ids());
    assert_eq!(fs.tree().tree_ids(), tree.tree_ids());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_read_only_filesystem_refuses_changes() {
    let f = fixture().await;
    f.write(ROOT_INO, "a", b"a").await;
    let tree = f.fs.snapshot().await.unwrap();
    f.fs.replace_attachment(
        tree,
        garnet_core::Jj::<garnet_store::repository::StoreRepository>::of(&f.store)
            .unwrap()
            .clone(),
        true,
    );
    let fs = &f.fs;
    let a = f.ino(ROOT_INO, "a").await;
    assert_eq!(f.read(a).await, b"a");
    assert_eq!(fs.open(a, libc::O_WRONLY).await, Err(libc::EROFS));
    assert_eq!(fs.write(a, 0, b"b").await, Err(libc::EROFS));
    assert_eq!(fs.mkdir(ROOT_INO, "d").await.unwrap_err(), libc::EROFS);
    assert_eq!(fs.remove(ROOT_INO, "a", false).await, Err(libc::EROFS));
    assert_eq!(
        fs.rename(ROOT_INO, "a", ROOT_INO, "b", 0).await,
        Err(libc::EROFS)
    );
    let create = fs.create(ROOT_INO, "c", 0o644, libc::O_WRONLY, true).await;
    assert_eq!(create.unwrap_err(), libc::EROFS);
}
