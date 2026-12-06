//! The daemon's implementation of the `garnet-api` service.

use garnet_core::{AliasStore as _, Backend as _};
use garnet_store::native::Metadata;
use std::sync::Arc;
use std::sync::Mutex;

use futures::AsyncReadExt as _;
use garnet_api::ApiError;
use garnet_api::ApiResult;
use garnet_api::Daemon;
use garnet_api::PROTOCOL_VERSION;
use garnet_api::wire;
use garnet_api::wire::CheckoutCounts;
use garnet_api::wire::DaemonInfo;
use garnet_api::wire::Id;
use garnet_api::wire::PrefixMatch;
use garnet_api::wire::TreeState;
use garnet_api::wire::WireCommit;
use garnet_api::wire::WireTree;
use garnet_api::wire::WorkingCopyState;
use garnet_core::RecordId;
use garnet_core::graph_index::Origin;
use jj_lib::backend;
use jj_lib::backend::Backend;
use jj_lib::object_id::HexPrefix;
use jj_lib::object_id::PrefixResolution;
use jj_lib::op_store::OpStore;
use jj_lib::signing::SignError;
use jj_lib::store::Store;
use serde_bytes::ByteBuf;
use tarpc::context::Context;
use tokio::sync::watch;

use crate::attachment::MountState;
use crate::working_copy::WorkingCopy;

/// State shared by every connection.
pub struct Shared {
    pub(crate) workspaces: Arc<crate::attachment::Workspaces>,
    pub info: DaemonInfo,
    pub store: Arc<Store>,
    pub op_store: Arc<dyn OpStore>,
    /// Loads the repository for the snapshots the daemon commits itself.
    pub loader: jj_lib::repo::RepoLoader,
    pub heads: garnet_core::HeadsHandle,
    pub access: tokio::sync::RwLock<()>,
    pub filesystem: Arc<crate::attachment::Filesystem>,
    pub working_copy: WorkingCopy,
    pub shutdown: watch::Sender<bool>,
}

/// One client connection.
#[derive(Clone)]
pub struct Session {
    shared: Arc<Shared>,
    mount: Arc<MountState>,
    id: u64,
}

impl Session {
    pub fn new(mount: Arc<MountState>, id: u64) -> Self {
        let shared = mount.active.read().unwrap().clone();
        Self { mount, shared, id }
    }

    fn require_current(&self) -> ApiResult<()> {
        if self.mount.current(&self.shared) {
            Ok(())
        } else {
            Err(ApiError::WorkspaceChanged)
        }
    }

    fn require_writable(&self) -> ApiResult<()> {
        self.require_current()?;
        if self.shared.info.detached {
            return Err(ApiError::Unsupported(
                "The mounted checkout is detached and read-only".into(),
            ));
        }
        Ok(())
    }

    async fn write_guard(&self) -> ApiResult<tokio::sync::RwLockReadGuard<'_, ()>> {
        let guard = self.shared.access.read().await;
        self.require_writable()?;
        Ok(guard)
    }

    /// Immutable repository objects are independent of the checkout.
    /// Still reject requests on a connection whose attachment has changed.
    async fn repository_guard(&self) -> ApiResult<tokio::sync::RwLockReadGuard<'_, ()>> {
        let guard = self.shared.access.read().await;
        self.require_current()?;
        Ok(guard)
    }

    /// Called when the connection closes.
    pub fn disconnected(&self) {
        self.shared.working_copy.disconnected(self.id);
    }

    fn backend(&self) -> &dyn Backend {
        self.shared.store.backend()
    }
    async fn index_stats(
        &self,
        id: Id,
        action: garnet_store::index::IndexAction,
    ) -> ApiResult<garnet_store::index::IndexStats> {
        let shared = self.shared.clone();
        tokio::task::spawn_blocking(move || {
            tokio::runtime::Handle::current().block_on(async {
                let op = shared.loader.load_operation(&id.operation()).await?;
                shared
                    .workspaces
                    .repository
                    .index_admin(&op, &shared.store, action)
                    .await
                    .map_err(|e| ApiError::Other(wire::error_chain(e.as_ref())))
            })
        })
        .await
        .map_err(ApiError::other)?
    }

    async fn heads(&self, heads: garnet_search::Heads) -> ApiResult<garnet_core::HeadsHandle> {
        use garnet_core::WorkspaceManager as _;
        let id = heads.id();
        if Some(id) == self.shared.info.workspace_id {
            return Ok(self.shared.heads.clone());
        }
        self.shared
            .workspaces
            .open_workspace(id)
            .await
            .map(|heads| Arc::new(garnet_core::Jj(heads)) as garnet_core::HeadsHandle)
            .map_err(|e| ApiError::Other(wire::error_chain(e.as_ref())))
    }

    fn working_copy_state(&self) -> WorkingCopyState {
        let (workspace_name, operation_id) = self.shared.working_copy.current();
        WorkingCopyState {
            workspace_name,
            operation_id: Id::of(&operation_id),
            tree: TreeState::from(&self.shared.filesystem.tree()),
        }
    }
}

/// The error a placeholder signer returns to stop a commit from being
/// written once the bytes to sign are known.
#[derive(Debug, thiserror::Error)]
#[error("signing data captured")]
struct SigningDataCaptured;

impl Session {
    async fn mutate_workspace<T, F, Fut>(
        self,
        workspace: garnet_core::WorkspaceId,
        apply: F,
    ) -> ApiResult<T>
    where
        T: Send + 'static,
        F: FnOnce(jj_lib::repo::RepoLoader) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = garnet_core::Result<(T, Option<String>, String)>>,
    {
        // Finish the commit and mount update even if the HTTP client goes away.
        tokio::spawn(async move {
            let active = Some(workspace) == self.shared.info.workspace_id;
            let _wc = if active {
                Some(self.shared.working_copy.guard_when_idle(u64::MAX - 4).await)
            } else {
                None
            };
            let _gate = self.shared.access.write().await;
            self.require_current()?;
            let loader = if active {
                self.require_writable()?;
                crate::snapshot::commit(self.shared.clone())
                    .await
                    .map_err(|e| ApiError::Other(e.to_string()))?;
                self.shared.loader.clone()
            } else {
                use garnet_core::WorkspaceManager as _;
                let workspaces = &self.shared.workspaces;
                let heads = workspaces
                    .open_workspace(workspace)
                    .await
                    .map_err(|e| ApiError::Other(wire::error_chain(e.as_ref())))?;
                workspaces
                    .loader(self.shared.loader.settings(), heads, None)
                    .map_err(|e| ApiError::Other(e.to_string()))?
            };
            let shared = self.shared.clone();
            tokio::task::spawn_blocking(move || {
                tokio::runtime::Handle::current().block_on(async move {
                    let (saved, checkout, operation) = apply(loader).await?;
                    if active {
                        if let Some(checkout) = &checkout {
                            let commit = shared
                                .store
                                .get_commit_async(
                                    &backend::CommitId::try_from_hex(checkout)
                                        .ok_or("invalid saved commit")?,
                                )
                                .await?;
                            shared.filesystem.check_out_commit(commit).await?;
                        }
                        shared.working_copy.set_operation_id(
                            jj_lib::op_store::OperationId::try_from_hex(&operation)
                                .ok_or("invalid saved operation")?,
                        );
                    }
                    Ok::<_, garnet_core::Error>(saved)
                })
            })
            .await
            .map_err(ApiError::other)?
            .map_err(|e| ApiError::Other(e.to_string()))
        })
        .await
        .map_err(ApiError::other)?
    }
}
impl Daemon for Session {
    async fn edit_file(
        self,
        _: Context,
        workspace: garnet_core::WorkspaceId,
        edit: garnet_store::file_edit::FileEdit,
    ) -> ApiResult<garnet_store::file_edit::Saved> {
        let writer = self.shared.workspaces.backend.clone();
        self.mutate_workspace(workspace, move |loader| async move {
            let saved =
                garnet_store::file_edit::save(&loader, workspace, edit, Some(&writer)).await?;
            let checkout = saved.checkout.clone();
            let operation = saved.operation.clone();
            Ok((saved, checkout, operation))
        })
        .await
    }
    async fn edit_checkout(
        self,
        _: Context,
        workspace: garnet_core::WorkspaceId,
        edit: garnet_store::checkout_edit::Edit,
    ) -> ApiResult<garnet_store::checkout_edit::Updated> {
        self.mutate_workspace(workspace, move |loader| async move {
            let updated = garnet_store::checkout_edit::apply(&loader, workspace, edit).await?;
            let checkout = Some(updated.checkout.clone());
            let operation = updated.operation.clone();
            Ok((updated, checkout, operation))
        })
        .await
    }
    async fn search_files(
        self,
        _: Context,
        scope: garnet_search::Heads,
        query: garnet_search::FileQuery,
    ) -> ApiResult<garnet_search::Page<garnet_search::FileHit>> {
        use garnet_search::Batches as _;
        let _gate = self.repository_guard().await?;
        self.shared
            .workspaces
            .repository
            .search
            .bind(
                scope,
                self.heads(scope).await?,
                self.shared.op_store.clone(),
                self.shared.store.clone(),
            )
            .file_batch(query)
            .await
            .map_err(|e| ApiError::Other(e.to_string()))
    }
    async fn search_commits(
        self,
        _: Context,
        scope: garnet_search::Heads,
        query: garnet_search::CommitQuery,
    ) -> ApiResult<garnet_search::Page<garnet_search::CommitHit>> {
        use garnet_search::Batches as _;
        let _gate = self.repository_guard().await?;
        self.shared
            .workspaces
            .repository
            .search
            .bind(
                scope,
                self.heads(scope).await?,
                self.shared.op_store.clone(),
                self.shared.store.clone(),
            )
            .commit_batch(query)
            .await
            .map_err(|e| ApiError::Other(e.to_string()))
    }
    async fn ensure_index(self, _: Context, op: Id) -> ApiResult<()> {
        let _gate = self.repository_guard().await?;
        let shared = self.shared.clone();
        tokio::task::spawn_blocking(move || {
            tokio::runtime::Handle::current().block_on(async {
                use garnet_core::graph_index::GraphIndexStore as _;
                let op = shared.loader.load_operation(&op.operation()).await?;
                shared
                    .workspaces
                    .index_at_operation(&op)
                    .await
                    .map_err(ApiError::other)?;
                Ok(())
            })
        })
        .await
        .map_err(ApiError::other)?
    }
    async fn index_admin(
        self,
        _: Context,
        op: Id,
        action: garnet_store::index::IndexAction,
    ) -> ApiResult<garnet_store::index::IndexStats> {
        let _gate = self.shared.access.read().await;
        self.require_current()?;
        self.index_stats(op, action).await
    }
    async fn index_snapshot(
        self,
        _: Context,
        op: Id,
        cached: Vec<String>,
    ) -> ApiResult<wire::IndexSnapshot> {
        let shared = self.shared.clone();
        tokio::task::spawn_blocking(move || {
            tokio::runtime::Handle::current().block_on(async {
                let op = shared.loader.load_operation(&op.operation()).await?;
                shared
                    .workspaces
                    .repository
                    .index_snapshot(&op, cached)
                    .await
                    .map_err(|e| ApiError::Other(wire::error_chain(e.as_ref())))
            })
        })
        .await
        .map_err(ApiError::other)?
    }
    async fn hello(self, _: Context, protocol_version: u32) -> ApiResult<DaemonInfo> {
        if protocol_version != PROTOCOL_VERSION {
            return Err(ApiError::ProtocolMismatch {
                daemon: PROTOCOL_VERSION,
                client: protocol_version,
            });
        }
        Ok(self.shared.info.clone())
    }

    async fn read_file(self, _: Context, path: String, id: Id) -> ApiResult<ByteBuf> {
        let path = wire::path_from_wire(&path)?;
        let mut reader = self.backend().read_file(&path, &id.file()).await?;
        let mut contents = Vec::new();
        reader
            .read_to_end(&mut contents)
            .await
            .map_err(ApiError::other)?;
        Ok(ByteBuf::from(contents))
    }

    async fn read_file_range(
        self,
        _: Context,
        path: String,
        id: Id,
        offset: u64,
        len: u32,
    ) -> ApiResult<ByteBuf> {
        use garnet_core::MappedFile as _;
        let _gate = self.repository_guard().await?;
        let path = wire::path_from_wire(&path)?;
        let file = self
            .shared
            .workspaces
            .backend
            .map_file(&path, &id.file().into())
            .await?;
        let end = offset
            .checked_add(u64::from(len))
            .filter(|&end| end <= file.size());
        let Some(end) = end.filter(|_| len <= 1024 * 1024) else {
            return Err(ApiError::Malformed("invalid file range".into()));
        };
        let mut contents = Vec::with_capacity(len as usize);
        for part in file.map(offset..end).await.map_err(ApiError::other)? {
            contents.extend_from_slice(&part);
        }
        Ok(ByteBuf::from(contents))
    }

    async fn write_file(
        self,
        _: Context,
        path: String,
        like: Option<Id>,
        contents: ByteBuf,
    ) -> ApiResult<Id> {
        use futures::AsyncWriteExt as _;
        use garnet_core::FileWriter as _;
        let _gate = self.repository_guard().await?;
        let path = wire::path_from_wire(&path)?;
        let like = like.map(|id| id.file().into());
        let backend = &self.shared.workspaces.backend;
        let size = Some(contents.len() as u64);
        let mut file = backend.write_file(&path, like.as_ref(), size).await?;
        file.write_all(&contents).await.map_err(ApiError::other)?;
        Ok(Id::of(&file.finish().await?))
    }

    async fn read_symlink(self, _: Context, path: String, id: Id) -> ApiResult<String> {
        let path = wire::path_from_wire(&path)?;
        Ok(self.backend().read_symlink(&path, &id.symlink()).await?)
    }

    async fn write_symlink(self, _: Context, path: String, target: String) -> ApiResult<Id> {
        let _gate = self.repository_guard().await?;
        let path = wire::path_from_wire(&path)?;
        let id = self.backend().write_symlink(&path, &target).await?;
        Ok(Id::of(&id))
    }

    async fn read_tree(self, _: Context, path: String, id: Id) -> ApiResult<WireTree> {
        let path = wire::path_from_wire(&path)?;
        let tree = self.backend().read_tree(&path, &id.tree()).await?;
        Ok(WireTree::from(&tree))
    }

    async fn write_tree(
        self,
        _: Context,
        path: String,
        tree: WireTree,
        like: Option<Id>,
    ) -> ApiResult<Id> {
        let _gate = self.repository_guard().await?;
        let path = wire::path_from_wire(&path)?;
        let tree = garnet_store::ids::Tree::from_jj(&backend::Tree::try_from(tree)?);
        let like = like.map(|id| id.tree().into());
        let backend = &self.shared.workspaces.backend;
        Ok(Id::of(
            &backend.write_tree(&path, tree, like.as_ref()).await?,
        ))
    }

    async fn read_commit(self, _: Context, id: Id) -> ApiResult<WireCommit> {
        let commit = self.backend().read_commit(&id.commit()).await?;
        Ok(WireCommit::from(&commit))
    }

    async fn commit_signing_data(self, _: Context, commit: WireCommit) -> ApiResult<ByteBuf> {
        // jj's backend interface only reveals the bytes to sign by calling
        // the signer, so run the write with a signer that records its input
        // and refuses to sign. Nothing but objects the real write needs
        // anyway (the trees of a conflicted commit) is stored.
        if commit.secure_sig.is_some() {
            return Err(ApiError::Malformed(
                "a commit to write must not carry a signature".into(),
            ));
        }
        let commit = backend::Commit::try_from(commit)?;
        let captured = Mutex::new(None);
        let mut capture = |data: &[u8]| {
            *captured.lock().unwrap() = Some(data.to_vec());
            Err(SignError::Backend(Box::new(SigningDataCaptured)))
        };
        let result = self
            .backend()
            .write_commit(commit, Some(&mut capture))
            .await;
        match (captured.into_inner().unwrap(), result) {
            (Some(data), _) => Ok(ByteBuf::from(data)),
            (None, Err(err)) => Err(err.into()),
            (None, Ok(_)) => Err(ApiError::Unsupported(
                "The store's backend does not sign commits".to_owned(),
            )),
        }
    }

    async fn write_commit(
        self,
        _: Context,
        commit: WireCommit,
        signature: Option<ByteBuf>,
    ) -> ApiResult<(Id, WireCommit)> {
        let _gate = self.repository_guard().await?;
        if commit.secure_sig.is_some() {
            return Err(ApiError::Malformed(
                "a commit to write must not carry a signature".into(),
            ));
        }
        let commit = backend::Commit::try_from(commit)?;
        // Every commit written through a mount is signed.
        let Some(signature) = signature else {
            return Err(ApiError::Unsupported(
                "Commits must be signed: set signing.backend and signing.key, and leave \
                 signing.behavior at \"force\""
                    .to_owned(),
            ));
        };
        let mut sign = |_data: &[u8]| Ok(signature.to_vec());
        let (id, stored) = self.backend().write_commit(commit, Some(&mut sign)).await?;
        Ok((Id::of(&id), WireCommit::from(&stored)))
    }

    async fn import_commit(self, _: Context, commit: WireCommit) -> ApiResult<(Id, WireCommit)> {
        let _gate = self.repository_guard().await?;
        let commit = backend::Commit::try_from(commit)?;
        if commit.secure_sig.as_ref().is_none_or(|s| s.sig.is_empty()) {
            return Err(ApiError::Malformed(
                "import requires a native signature".into(),
            ));
        }
        if commit.parents.is_empty() {
            return Err(ApiError::Malformed("import has no parents".into()));
        }
        let (id, stored) = self.backend().write_commit(commit, None).await?;
        Ok((Id::of(&id), WireCommit::from(&stored)))
    }

    async fn backend_gc(self, _: Context, heads: Vec<Id>, keep_newer_millis: u64) -> ApiResult<()> {
        let _gate = self.write_guard().await?;
        let heads: Vec<_> = heads.iter().map(Id::commit).collect();
        let keep_newer = wire::time_from_millis(keep_newer_millis);
        Ok(self.backend().gc(&heads, keep_newer).await?)
    }

    async fn read_view(self, _: Context, id: Id) -> ApiResult<wire::WireView> {
        let view = self.shared.op_store.read_view(&id.view()).await?;
        Ok(wire::WireView(view))
    }

    async fn write_view(self, _: Context, view: wire::WireView) -> ApiResult<Id> {
        let _gate = self.repository_guard().await?;
        let view = view.0;
        Ok(Id::of(&self.shared.op_store.write_view(&view).await?))
    }

    async fn read_operation(self, _: Context, id: Id) -> ApiResult<wire::WireOperation> {
        let operation = self.shared.op_store.read_operation(&id.operation()).await?;
        Ok(wire::WireOperation(operation))
    }

    async fn write_operation(self, _: Context, operation: wire::WireOperation) -> ApiResult<Id> {
        let _gate = self.repository_guard().await?;
        let operation = operation.0;
        if operation.parents.is_empty() {
            return Err(ApiError::Malformed("operation has no parents".into()));
        }
        Ok(Id::of(
            &self.shared.op_store.write_operation(&operation).await?,
        ))
    }

    async fn resolve_operation_id_prefix(
        self,
        _: Context,
        hex_prefix: String,
    ) -> ApiResult<PrefixMatch> {
        let prefix = HexPrefix::try_from_hex(&hex_prefix)
            .ok_or_else(|| ApiError::Malformed(format!("invalid hex prefix '{hex_prefix}'")))?;
        let resolution = self
            .shared
            .op_store
            .resolve_operation_id_prefix(&prefix)
            .await?;
        Ok(match resolution {
            PrefixResolution::NoMatch => PrefixMatch::None,
            PrefixResolution::SingleMatch(id) => PrefixMatch::Single(Id::of(&id)),
            PrefixResolution::AmbiguousMatch => PrefixMatch::Ambiguous,
        })
    }

    async fn op_store_gc(
        self,
        _: Context,
        head_ids: Vec<Id>,
        keep_newer_millis: u64,
    ) -> ApiResult<()> {
        let _gate = self.write_guard().await?;
        let head_ids: Vec<_> = head_ids.iter().map(Id::operation).collect();
        let keep_newer = wire::time_from_millis(keep_newer_millis);
        Ok(self.shared.op_store.gc(&head_ids, keep_newer).await?)
    }

    async fn get_op_heads(self, _: Context, heads: garnet_search::Heads) -> ApiResult<Vec<Id>> {
        if matches!(heads,garnet_search::Heads::Workspace(id) if Some(id)==self.shared.info.workspace_id)
            && self.shared.info.detached
        {
            return Ok(vec![Id::of(&self.shared.working_copy.current().1)]);
        }
        let heads = self
            .heads(heads)
            .await?
            .get_op_heads()
            .await
            .map_err(ApiError::other)?;
        Ok(heads.iter().map(Id::of).collect())
    }

    async fn update_op_heads(
        self,
        _: Context,
        heads: garnet_search::Heads,
        old_ids: Vec<Id>,
        new_id: Id,
    ) -> ApiResult<()> {
        let _gate = self.write_guard().await?;
        let old_ids: Vec<_> = old_ids.iter().map(Id::operation).collect();
        self.heads(heads)
            .await?
            .update_op_heads(&old_ids, &new_id.operation())
            .await
            .map_err(ApiError::other)
    }

    async fn wc_state(self, _: Context) -> ApiResult<WorkingCopyState> {
        let _gate = self.shared.access.read().await;
        self.require_current()?;
        Ok(self.working_copy_state())
    }

    async fn wc_lock(self, _: Context) -> ApiResult<WorkingCopyState> {
        self.require_writable()?;
        self.shared.working_copy.lock(self.id).await;
        if let Err(err) = self.require_writable() {
            self.shared.working_copy.unlock(self.id);
            return Err(err);
        }
        Ok(self.working_copy_state())
    }

    async fn list_workspaces(
        self,
        _: Context,
        store: Option<String>,
        filter: garnet_core::WorkspaceFilter,
    ) -> ApiResult<Vec<garnet_core::WorkspaceInfo>> {
        self.mount.list(&self.shared, store, filter).await
    }

    async fn switch_workspace(
        self,
        _: Context,
        id: garnet_core::WorkspaceId,
        store: Option<String>,
        revision: Option<String>,
    ) -> ApiResult<garnet_core::WorkspaceInfo> {
        self.mount.switch(&self.shared, id, store, revision).await
    }

    async fn fork_workspace(
        self,
        _: Context,
        name: String,
        from: garnet_core::WorkspaceId,
    ) -> ApiResult<garnet_core::WorkspaceInfo> {
        self.mount.fork(&self.shared, name, from).await
    }

    async fn create_workspace(
        self,
        _: Context,
        name: String,
    ) -> ApiResult<garnet_core::WorkspaceInfo> {
        self.mount.create(&self.shared, name).await
    }

    async fn abandon_workspace(
        self,
        _: Context,
        target: garnet_core::WorkspaceId,
    ) -> ApiResult<()> {
        self.mount.abandon(&self.shared, target).await
    }

    async fn last_change(
        self,
        _: Context,
        at: Id,
        path: String,
        kind: Origin,
    ) -> ApiResult<Option<Id>> {
        use garnet_core::{RepositoryExt as _, graph_index::GraphIndex as _};
        let repo = self.shared.workspaces.repo.clone();
        let path = wire::path_from_wire(&path)?;
        let runtime = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || {
            runtime.block_on(async move {
                let index = repo
                    .root_index()
                    .await
                    .map_err(|e| ApiError::Other(wire::error_chain(e.as_ref())))?;
                let changed = index.last_change(&at.commit().into(), &path, kind).await?;
                Ok(changed.map(|id| Id::of(&id)))
            })
        })
        .await
        .map_err(ApiError::other)?
    }
    async fn last_changes_in(
        self,
        _: Context,
        at: Id,
        dir: String,
        kind: Origin,
        after: Option<String>,
        limit: u32,
    ) -> ApiResult<Vec<(String, Id)>> {
        use futures::{StreamExt as _, TryStreamExt as _};
        use garnet_core::{RepositoryExt as _, graph_index::GraphIndex as _};
        let repo = self.shared.workspaces.repo.clone();
        let (at, dir) = (at.commit().into(), wire::path_from_wire(&dir)?);
        let after = after
            .map(jj_lib::repo_path::RepoPathComponentBuf::new)
            .transpose()
            .map_err(ApiError::malformed)?;
        let runtime = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || {
            runtime.block_on(async move {
                let index = repo
                    .root_index()
                    .await
                    .map_err(|e| ApiError::Other(wire::error_chain(e.as_ref())))?;
                let page = index
                    .last_changes_in(&at, &dir, kind, after)
                    .take(limit.min(1024) as usize)
                    .map_ok(|(name, id)| (name.as_internal_str().to_owned(), Id::of(&id)));
                Ok(std::pin::pin!(page).try_collect().await?)
            })
        })
        .await
        .map_err(ApiError::other)?
    }
    async fn read_metadata(self, _: Context, commit: Id) -> ApiResult<Option<Metadata>> {
        let backend = &self.shared.workspaces.backend;
        Ok(backend.read_metadata(&commit.commit().into()).await?)
    }
    async fn resolve_alias(
        self,
        _: Context,
        ns: String,
        fmt: String,
        key: String,
    ) -> ApiResult<Option<RecordId>> {
        self.shared
            .workspaces
            .resolve(&ns, &fmt, &key)
            .await
            .map_err(ApiError::other)
    }
    async fn reverse_alias(
        self,
        _: Context,
        ns: String,
        fmt: String,
        id: RecordId,
    ) -> ApiResult<Option<String>> {
        self.shared
            .workspaces
            .reverse(&ns, &fmt, &id)
            .await
            .map_err(ApiError::other)
    }
    async fn register_alias(
        self,
        _: Context,
        ns: String,
        fmt: String,
        key: String,
        id: RecordId,
        reverse: bool,
    ) -> ApiResult<()> {
        let _gate = self.repository_guard().await?;
        let records = &self.shared.workspaces.aliases;
        if reverse {
            records.cache_reverse(&ns, &fmt, &key, &id).await
        } else {
            records.register(&ns, &fmt, &key, &id).await
        }
        .map_err(ApiError::other)
    }

    async fn wc_snapshot(self, _: Context) -> ApiResult<TreeState> {
        let _gate = self.write_guard().await?;
        self.shared.working_copy.require_lock(self.id)?;
        let tree = crate::snapshot::tree(self.shared.filesystem.clone())
            .await
            .map_err(|err| ApiError::Other(wire::error_chain(err.as_ref())))?;
        Ok(TreeState::from(&tree))
    }

    async fn wc_check_out(self, _: Context, commit_id: Id) -> ApiResult<CheckoutCounts> {
        let _gate = self.write_guard().await?;
        self.shared.working_copy.require_lock(self.id)?;
        let commit = self
            .shared
            .store
            .get_commit_async(&commit_id.commit())
            .await?;
        let counts = crate::snapshot::check_out(self.shared.filesystem.clone(), commit)
            .await
            .map_err(|err| ApiError::Other(wire::error_chain(err.as_ref())))?;
        Ok(CheckoutCounts {
            updated_files: counts.updated_files,
            added_files: counts.added_files,
            removed_files: counts.removed_files,
            skipped_files: counts.skipped_files,
        })
    }

    async fn wc_reset(self, _: Context, commit_id: Id) -> ApiResult<()> {
        let _gate = self.write_guard().await?;
        self.shared.working_copy.require_lock(self.id)?;
        let commit = self
            .shared
            .store
            .get_commit_async(&commit_id.commit())
            .await?;
        self.shared.filesystem.reset(commit.tree());
        self.shared.filesystem.set_history(commit);
        Ok(())
    }

    async fn wc_rename_workspace(self, _: Context, name: String) -> ApiResult<()> {
        let _gate = self.write_guard().await?;
        self.shared.working_copy.require_lock(self.id)?;
        self.shared.working_copy.set_workspace_name(name);
        Ok(())
    }

    async fn wc_finish(self, _: Context, operation_id: Id) -> ApiResult<()> {
        let _gate = self.write_guard().await?;
        self.shared.working_copy.require_lock(self.id)?;
        self.shared
            .working_copy
            .set_operation_id(operation_id.operation());
        self.shared.working_copy.unlock(self.id);
        Ok(())
    }

    async fn wc_unlock(self, _: Context) -> ApiResult<()> {
        let _gate = self.write_guard().await?;
        self.shared.working_copy.unlock(self.id);
        Ok(())
    }

    async fn shutdown(self, _: Context) -> ApiResult<()> {
        let _gate = self.shared.access.read().await;
        self.require_current()?;
        // The daemon records what was written once the mount is gone.
        self.shared.shutdown.send_replace(true);
        Ok(())
    }
}
