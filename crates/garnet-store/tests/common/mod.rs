#![allow(dead_code)]

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use garnet_store::local;
use garnet_store::local::WorkspaceChoice;
use jj_lib::backend::TreeValue;
use jj_lib::commit::Commit;
use jj_lib::config::ConfigLayer;
use jj_lib::config::ConfigSource;
use jj_lib::config::StackedConfig;
use jj_lib::merged_tree::MergedTree;
use jj_lib::ref_name::WorkspaceName;
use jj_lib::repo::ReadonlyRepo;
use jj_lib::repo::Repo as _;
use jj_lib::repo::RepoLoader;
use jj_lib::repo_path::RepoPath;
use jj_lib::settings::UserSettings;

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// Returns a URL for a fresh in-memory store.
pub fn memory_url() -> String {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("memory://test-{}-{n}/repo", std::process::id())
}

/// Returns a URL for a store in a temporary directory.
pub fn file_url(dir: &Path) -> String {
    format!("file://{}", dir.display())
}

pub fn settings() -> UserSettings {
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

/// A workspace opened from a store, with its local state in a temp dir.
pub struct TestWorkspace {
    pub dir: tempfile::TempDir,
    pub loader: RepoLoader,
    pub repo: Arc<ReadonlyRepo>,
    pub id: String,
}

impl TestWorkspace {
    /// Reloads the repo at the workspace's current operation head.
    pub async fn load_at_head(&self) -> Arc<ReadonlyRepo> {
        self.loader
            .load_at_head(Some(WorkspaceName::DEFAULT))
            .await
            .unwrap()
    }
}

pub async fn attach(url: &str, choice: WorkspaceChoice) -> TestWorkspace {
    attach_with_settings(url, choice, &settings()).await
}

pub async fn attach_with_settings(
    url: &str,
    choice: WorkspaceChoice,
    settings: &UserSettings,
) -> TestWorkspace {
    let dir = tempfile::tempdir().unwrap();
    let opened = local::open_workspace(settings, &dir.path().join("repo"), url, &choice)
        .await
        .unwrap();
    TestWorkspace {
        dir,
        loader: opened.loader,
        repo: opened.repo,
        id: opened.id,
    }
}

pub async fn wc_commit(repo: &Arc<ReadonlyRepo>) -> Commit {
    let id = repo
        .view()
        .get_wc_commit_id(WorkspaceName::DEFAULT)
        .unwrap()
        .clone();
    repo.store().get_commit_async(&id).await.unwrap()
}

/// Builds a tree with the given files on top of `base`.
pub async fn tree_with_files(
    repo: &Arc<ReadonlyRepo>,
    base: &MergedTree,
    files: &[(&str, &str)],
) -> MergedTree {
    use jj_lib::merged_tree_builder::MergedTreeBuilder;
    let store = repo.store();
    let mut builder = MergedTreeBuilder::new(base.clone());
    for (path, content) in files {
        let path = RepoPath::from_internal_string(path).unwrap();
        let id = store
            .write_file(path, &mut content.as_bytes())
            .await
            .unwrap();
        builder.set_or_remove(
            path.to_owned(),
            Some(TreeValue::File {
                id,
                executable: false,
                copy_id: jj_lib::backend::CopyId::placeholder(),
            }),
        );
    }
    builder.write_tree().await.unwrap()
}

pub async fn read_file(repo: &Arc<ReadonlyRepo>, tree: &MergedTree, path: &str) -> Option<String> {
    use futures::AsyncReadExt as _;
    let path = RepoPath::from_internal_string(path).unwrap();
    let value = tree.path_value(path).await.unwrap();
    let value = value.into_resolved().ok()??;
    let TreeValue::File { id, .. } = value else {
        return None;
    };
    let mut reader = repo.store().read_file(path, &id).await.unwrap();
    let mut out = String::new();
    reader.read_to_string(&mut out).await.unwrap();
    Some(out)
}

/// The commit that last changed each child of `dir`, as `at` sees it.
#[allow(dead_code)]
pub async fn origins(
    repo: &ReadonlyRepo,
    at: &Commit,
    dir: &RepoPath,
    kind: garnet_core::graph_index::Origin,
) -> std::collections::BTreeMap<String, jj_lib::backend::CommitId> {
    use futures::TryStreamExt as _;
    use garnet_core::graph_index::{GraphIndex as _, GraphIndexStore as _};
    objects(repo)
        .index_at_operation(repo.operation())
        .await
        .unwrap()
        .last_changes_in(&at.id().into(), dir, kind, None)
        .map_ok(|(name, id)| (name.as_internal_str().to_owned(), id.0))
        .try_collect()
        .await
        .unwrap()
}

/// The Garnet repository behind a jj repository.
pub fn objects(repo: &ReadonlyRepo) -> &Arc<garnet_store::repository::StoreRepository> {
    garnet_core::Jj::of(repo.store()).expect("Garnet backend")
}
