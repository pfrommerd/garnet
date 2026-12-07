//! A repository served to one connection.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use futures::{AsyncReadExt as _, AsyncWriteExt as _, StreamExt as _};
use garnet_core::data_index::Event;
use garnet_core::{
    CreateMode, FileWriter as _, HeadLog as _, Jj, JjId, MappedFile as _, RecordId,
    WorkspaceFilter, WorkspaceId, WorkspaceInfo, WorkspaceManagerExt as _,
};
use garnet_search::{Page, SearchChangeId, SearchCommitId, SearchOperationId};
use garnet_store::native::Metadata;
use jj_lib::backend;
use jj_lib::object_id::{HexPrefix, PrefixResolution};
use jj_lib::op_store::OpStore;
use jj_lib::signing::SignError;
use jj_lib::store::Store;
use serde_bytes::ByteBuf;
use tarpc::context::Context;
use tokio::sync::{mpsc, oneshot};

use super::index::Command;
use super::{Identity, Options, Served, other};
use crate::PROTOCOL_VERSION;
use crate::service::RepositoryApi;
use crate::wire::revset::WireExpression;
use crate::wire::{
    self, ApiError, ApiResult, Handle, Id, IndexAnswer, IndexQuery, IndexRef, PrefixMatch,
    RepositoryInfo, RevsetAnswer, RevsetPage, RevsetQuestion, RevsetStream, WireCommit,
    WireOperation, WireTree, WireView,
};

/// Hits in a page when the query names no size, as the search engine has it.
const SEARCH_PAGE: usize = 50;
const MAX_SEARCH_PAGE: usize = 200;

struct Shared<R> {
    repository: Arc<R>,
    info: RepositoryInfo,
    options: Options,
    /// jj's view of `repository`, for the index.
    store: Arc<Store>,
    operations: Arc<dyn OpStore>,
    next_token: AtomicU64,
    /// Head-log locks this connection holds. Dropping a sender releases its lock.
    locks: Mutex<HashMap<u64, oneshot::Sender<()>>>,
    index: Mutex<Option<mpsc::UnboundedSender<Command>>>,
}

pub(super) struct Session<R: Served>(Arc<Shared<R>>);

impl<R: Served> Clone for Session<R> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

/// The error a placeholder signer returns to stop a commit from being
/// written once the bytes to sign are known.
#[derive(Debug, thiserror::Error)]
#[error("signing data captured")]
struct SigningDataCaptured;

fn wire<J: jj_lib::object_id::ObjectId, T: JjId<J>>(id: &T) -> Id {
    Id::of(id.as_jj())
}

fn no_signature(commit: &WireCommit) -> ApiResult<()> {
    if commit.secure_sig.is_some() {
        return Err(ApiError::Malformed(
            "a commit to write must not carry a signature".into(),
        ));
    }
    Ok(())
}

impl<R: Served> Session<R> {
    pub fn new(repository: Arc<R>, identity: Identity, options: Options) -> Self {
        let info = RepositoryInfo {
            store_url: identity.store_url,
            protocol_version: PROTOCOL_VERSION,
            server_version: identity.version,
            cache_key: identity.cache_key,
            root_commit_id: wire(repository.root_commit_id()),
            root_change_id: wire(repository.root_change_id()),
            empty_tree_id: wire(repository.empty_tree_id()),
            root_operation_id: wire(repository.root_operation_id()),
            concurrency: repository.concurrency(),
        };
        Self(Arc::new(Shared {
            store: Jj(repository.clone()).into_read_store(),
            operations: Arc::new(Jj(repository.clone())),
            repository,
            info,
            options,
            next_token: AtomicU64::new(0),
            locks: Mutex::default(),
            index: Mutex::default(),
        }))
    }

    fn repository(&self) -> &R {
        &self.0.repository
    }

    /// Whoever serves the repository may refuse writes.
    fn gate(&self) -> ApiResult<()> {
        match &self.0.options.gate {
            Some(gate) => gate(),
            None => Ok(()),
        }
    }

    async fn heads(&self, workspace: WorkspaceId) -> ApiResult<Arc<R::Heads>> {
        (self.repository().open_workspace(workspace).await).map_err(other)
    }

    /// Has this connection's index thread run a command.
    async fn index<T>(
        &self,
        command: impl FnOnce(oneshot::Sender<ApiResult<T>>) -> Command,
    ) -> ApiResult<T> {
        let (reply, answer) = oneshot::channel();
        self.send_index(command(reply))?;
        answer.await.map_err(ApiError::other)?
    }

    fn send_index(&self, command: Command) -> ApiResult<()> {
        let mut worker = self.0.index.lock().unwrap();
        let sender = match &*worker {
            Some(sender) => sender,
            None => worker.insert(
                super::index::spawn(
                    self.0.repository.clone(),
                    self.0.store.clone(),
                    self.0.operations.clone(),
                )
                .map_err(ApiError::other)?,
            ),
        };
        sender.send(command).map_err(|_| {
            ApiError::Other("the index of this connection stopped unexpectedly".into())
        })
    }
}

impl<R: Served> RepositoryApi for Session<R> {
    async fn hello(self, _: Context, protocol_version: u32) -> ApiResult<RepositoryInfo> {
        if protocol_version != PROTOCOL_VERSION {
            return Err(ApiError::ProtocolMismatch {
                daemon: PROTOCOL_VERSION,
                client: protocol_version,
            });
        }
        Ok(self.0.info.clone())
    }

    async fn read_file(self, _: Context, path: String, id: Id) -> ApiResult<ByteBuf> {
        let path = wire::path_from_wire(&path)?;
        let id = JjId::from_jj(id.file());
        let mut reader = self.repository().read_file(&path, &id).await?;
        let mut contents = Vec::new();
        (reader.read_to_end(&mut contents).await).map_err(ApiError::other)?;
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
        let path = wire::path_from_wire(&path)?;
        let id = JjId::from_jj(id.file());
        let file = self.repository().map_file(&path, &id).await?;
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
        self.gate()?;
        let path = wire::path_from_wire(&path)?;
        let like: Option<R::FileId> = like.map(|id| JjId::from_jj(id.file()));
        let size = Some(contents.len() as u64);
        let mut file = (self.repository())
            .write_file(&path, like.as_ref(), size)
            .await?;
        file.write_all(&contents).await.map_err(ApiError::other)?;
        Ok(wire(&file.finish().await?))
    }

    async fn read_symlink(self, _: Context, path: String, id: Id) -> ApiResult<String> {
        let path = wire::path_from_wire(&path)?;
        let id = JjId::from_jj(id.symlink());
        Ok(self.repository().read_symlink(&path, &id).await?)
    }

    async fn write_symlink(self, _: Context, path: String, target: String) -> ApiResult<Id> {
        self.gate()?;
        let path = wire::path_from_wire(&path)?;
        Ok(wire(
            &self.repository().write_symlink(&path, &target).await?,
        ))
    }

    async fn read_tree(self, _: Context, path: String, id: Id) -> ApiResult<WireTree> {
        let path = wire::path_from_wire(&path)?;
        let id = JjId::from_jj(id.tree());
        let tree = self.repository().read_tree(&path, &id).await?;
        Ok(WireTree::from(&tree.into_jj()))
    }

    async fn write_tree(
        self,
        _: Context,
        path: String,
        tree: WireTree,
        like: Option<Id>,
    ) -> ApiResult<Id> {
        self.gate()?;
        let path = wire::path_from_wire(&path)?;
        let tree = garnet_core::Tree::<R>::from_jj(&backend::Tree::try_from(tree)?);
        let like: Option<R::TreeId> = like.map(|id| JjId::from_jj(id.tree()));
        let id = (self.repository())
            .write_tree(&path, tree, like.as_ref())
            .await?;
        Ok(wire(&id))
    }

    async fn read_commit(self, _: Context, id: Id) -> ApiResult<WireCommit> {
        let id = JjId::from_jj(id.commit());
        let commit = self.repository().read_commit(&id).await?;
        Ok(WireCommit::from(&commit.into_jj()))
    }

    async fn commit_signing_data(self, _: Context, commit: WireCommit) -> ApiResult<ByteBuf> {
        // A backend only reveals the bytes to sign by calling the signer, so
        // run the write with a signer that records its input and refuses to
        // sign. Nothing but objects the real write needs anyway (the trees
        // of a conflicted commit) is stored.
        no_signature(&commit)?;
        let commit = garnet_core::Commit::<R>::from_jj(backend::Commit::try_from(commit)?);
        let captured = Mutex::new(None);
        let mut capture = |data: &[u8]| {
            *captured.lock().unwrap() = Some(data.to_vec());
            Err(SignError::Backend(Box::new(SigningDataCaptured)))
        };
        let result = (self.repository())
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
        self.gate()?;
        no_signature(&commit)?;
        let commit = garnet_core::Commit::<R>::from_jj(backend::Commit::try_from(commit)?);
        if signature.is_none() && self.0.options.require_signed_commits {
            return Err(ApiError::Unsupported(
                "Commits must be signed: set signing.backend and signing.key, and leave \
                 signing.behavior at \"force\""
                    .to_owned(),
            ));
        }
        let mut sign = |_data: &[u8]| Ok(signature.clone().unwrap_or_default().into_vec());
        let sign = signature
            .is_some()
            .then_some(&mut sign as &mut backend::SigningFn);
        let (id, stored) = self.repository().write_commit(commit, sign).await?;
        Ok((wire(&id), WireCommit::from(&stored.into_jj())))
    }

    async fn import_commit(self, _: Context, commit: WireCommit) -> ApiResult<(Id, WireCommit)> {
        self.gate()?;
        let commit = backend::Commit::try_from(commit)?;
        if commit.secure_sig.as_ref().is_none_or(|s| s.sig.is_empty()) {
            return Err(ApiError::Malformed(
                "import requires a native signature".into(),
            ));
        }
        if commit.parents.is_empty() {
            return Err(ApiError::Malformed("import has no parents".into()));
        }
        let commit = garnet_core::Commit::<R>::from_jj(commit);
        let (id, stored) = self.repository().write_commit(commit, None).await?;
        Ok((wire(&id), WireCommit::from(&stored.into_jj())))
    }

    async fn backend_gc(self, _: Context, heads: Vec<Id>, keep_newer_millis: u64) -> ApiResult<()> {
        self.gate()?;
        let heads: Vec<R::CommitId> = (heads.iter())
            .map(|id| JjId::from_jj(id.commit()))
            .collect();
        let keep_newer = wire::time_from_millis(keep_newer_millis);
        Ok(self.repository().gc_objects(&heads, keep_newer).await?)
    }

    async fn read_metadata(self, _: Context, commit: Id) -> ApiResult<Option<Metadata>> {
        let commit = JjId::from_jj(commit.commit());
        Ok(self.repository().read_metadata(&commit).await?)
    }

    async fn read_view(self, _: Context, id: Id) -> ApiResult<WireView> {
        let id = JjId::from_jj(id.view());
        Ok(WireView(self.repository().read_view(&id).await?))
    }

    async fn write_view(self, _: Context, view: WireView) -> ApiResult<Id> {
        self.gate()?;
        Ok(wire(&self.repository().write_view(&view.0).await?))
    }

    async fn read_operation(self, _: Context, id: Id) -> ApiResult<WireOperation> {
        let id = JjId::from_jj(id.operation());
        let operation = self.repository().read_operation(&id).await?;
        Ok(WireOperation(operation.into_jj()))
    }

    async fn write_operation(self, _: Context, operation: WireOperation) -> ApiResult<Id> {
        self.gate()?;
        let operation = operation.0;
        if operation.parents.is_empty() {
            return Err(ApiError::Malformed("operation has no parents".into()));
        }
        let operation = garnet_core::Operation::<R>::from_jj(operation);
        Ok(wire(&self.repository().write_operation(operation).await?))
    }

    async fn resolve_operation_id_prefix(
        self,
        _: Context,
        hex_prefix: String,
    ) -> ApiResult<PrefixMatch> {
        let prefix = HexPrefix::try_from_hex(&hex_prefix)
            .ok_or_else(|| ApiError::Malformed(format!("invalid hex prefix '{hex_prefix}'")))?;
        let resolution = (self.repository())
            .resolve_operation_id_prefix(&prefix)
            .await?;
        Ok(match resolution {
            PrefixResolution::NoMatch => PrefixMatch::None,
            PrefixResolution::SingleMatch(id) => PrefixMatch::Single(wire(&id)),
            PrefixResolution::AmbiguousMatch => PrefixMatch::Ambiguous,
        })
    }

    async fn op_store_gc(
        self,
        _: Context,
        head_ids: Vec<Id>,
        keep_newer_millis: u64,
    ) -> ApiResult<()> {
        self.gate()?;
        let heads: Vec<R::OperationId> = (head_ids.iter())
            .map(|id| JjId::from_jj(id.operation()))
            .collect();
        let keep_newer = wire::time_from_millis(keep_newer_millis);
        Ok(self.repository().gc_operations(&heads, keep_newer).await?)
    }

    async fn get_op_heads(self, _: Context, workspace: WorkspaceId) -> ApiResult<Vec<Id>> {
        let heads = self.heads(workspace).await?;
        let heads = heads.heads().await.map_err(ApiError::other)?;
        Ok(heads.iter().map(wire).collect())
    }

    async fn update_op_heads(
        self,
        _: Context,
        workspace: WorkspaceId,
        old_ids: Vec<Id>,
        new_id: Id,
    ) -> ApiResult<()> {
        self.gate()?;
        let old: Vec<_> = (old_ids.iter())
            .map(|id| JjId::from_jj(id.operation()))
            .collect();
        let heads = self.heads(workspace).await?;
        (heads
            .update_heads(&old, &JjId::from_jj(new_id.operation()))
            .await)
            .map_err(ApiError::other)
    }

    async fn lock_op_heads(self, _: Context, workspace: WorkspaceId) -> ApiResult<u64> {
        self.gate()?;
        let heads = self.heads(workspace).await?;
        let (acquired, waiting) = oneshot::channel();
        let (release, released) = oneshot::channel::<()>();
        // jj's lock guard cannot leave its thread, so one holds it until the
        // token comes back or the connection goes away.
        let runtime = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || {
            runtime.block_on(async move {
                match heads.lock().await {
                    Ok(_guard) => {
                        if acquired.send(Ok(())).is_ok() {
                            released.await.ok();
                        }
                    }
                    Err(err) => {
                        acquired.send(Err(ApiError::other(err))).ok();
                    }
                }
            });
        });
        waiting.await.map_err(ApiError::other)??;
        let token = self.0.next_token.fetch_add(1, Ordering::Relaxed);
        self.0.locks.lock().unwrap().insert(token, release);
        Ok(token)
    }

    async fn unlock_op_heads(self, _: Context, token: u64) -> ApiResult<()> {
        self.0.locks.lock().unwrap().remove(&token);
        Ok(())
    }

    async fn list_workspaces(
        self,
        _: Context,
        filter: WorkspaceFilter,
    ) -> ApiResult<Vec<WorkspaceInfo>> {
        self.repository().workspaces(filter).await.map_err(other)
    }

    async fn create_workspace(
        self,
        _: Context,
        name: String,
        bases: Vec<Id>,
        open_existing: bool,
    ) -> ApiResult<WorkspaceInfo> {
        self.gate()?;
        let bases: Vec<_> = (bases.iter())
            .map(|id| JjId::from_jj(id.operation()))
            .collect();
        let mode = if open_existing {
            CreateMode::OpenOrCreate
        } else {
            CreateMode::New
        };
        (self
            .repository()
            .create_workspace(&name, &bases, mode)
            .await)
            .map_err(other)
    }

    async fn fork_workspace(
        self,
        _: Context,
        name: String,
        source: WorkspaceId,
    ) -> ApiResult<WorkspaceInfo> {
        self.gate()?;
        (self.repository().fork_workspace(&name, source).await).map_err(other)
    }

    async fn abandon_workspace(self, _: Context, target: WorkspaceId) -> ApiResult<()> {
        self.gate()?;
        (self.repository().abandon_workspace(target).await).map_err(other)
    }

    async fn resolve_alias(
        self,
        _: Context,
        ns: String,
        fmt: String,
        key: String,
    ) -> ApiResult<Option<RecordId>> {
        (self.repository().resolve(&ns, &fmt, &key).await).map_err(ApiError::other)
    }

    async fn reverse_alias(
        self,
        _: Context,
        ns: String,
        fmt: String,
        id: RecordId,
    ) -> ApiResult<Option<String>> {
        (self.repository().reverse(&ns, &fmt, &id).await).map_err(ApiError::other)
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
        self.gate()?;
        let aliases = self.repository();
        if reverse {
            aliases.cache_reverse(&ns, &fmt, &key, &id).await
        } else {
            aliases.register(&ns, &fmt, &key, &id).await
        }
        .map_err(ApiError::other)
    }

    async fn search(
        self,
        _: Context,
        workspace: WorkspaceId,
        operation: Option<SearchOperationId>,
        query: garnet_search::SearchQuery,
    ) -> ApiResult<Page> {
        // The repository answers with a stream; a page is its start. The
        // client asks again from where the page ended, at the same operation.
        let size = match query.limit {
            0 => SEARCH_PAGE,
            limit => usize::from(limit).min(MAX_SEARCH_PAGE),
        };
        let operation = operation.map(|id| JjId::from_jj(id.into_jj()));
        let query = query
            .try_map_commit(|id| Ok::<_, std::convert::Infallible>(JjId::from_jj(id.into_jj())))
            .unwrap_or_else(|never| match never {});
        let at = |id: &R::OperationId| SearchOperationId::try_from(id.as_jj()).map_err(other);
        let mut events = self.repository().search(workspace, operation, query);
        let mut hits = Vec::new();
        let mut resolved = None;
        while let Some(event) = events.next().await {
            match event.map_err(other)? {
                Event::Snapshot { operation } => resolved = Some(at(&operation)?),
                Event::Indexing { operation } => {
                    return Ok(Page::Indexing {
                        operation: at(&operation)?,
                    });
                }
                Event::Hit(_) if hits.len() == size => {
                    let operation = resolved.ok_or_else(|| {
                        ApiError::Other("search results arrived before their snapshot".into())
                    })?;
                    return Ok(Page::Ready {
                        operation,
                        hits,
                        more: true,
                    });
                }
                Event::Hit(hit) => hits.push(
                    hit.try_map(
                        |commit| SearchCommitId::try_from(commit.as_jj()),
                        |change| SearchChangeId::try_from(change.as_jj()),
                    )
                    .map_err(other)?,
                ),
                Event::Complete { operation } => {
                    return Ok(Page::Ready {
                        operation: at(&operation)?,
                        hits,
                        more: false,
                    });
                }
            }
        }
        Err(ApiError::Other("search ended without completing".into()))
    }

    async fn index_open(self, _: Context, operation: Id) -> ApiResult<u64> {
        self.index(|reply| Command::Open(operation.operation(), reply))
            .await
    }

    async fn index_start_modification(self, _: Context, base: u64) -> ApiResult<u64> {
        self.index(|reply| Command::StartModification(base, reply))
            .await
    }

    async fn index_add_commit(self, _: Context, index: u64, commit: Id) -> ApiResult<()> {
        self.index(|reply| Command::AddCommit(index, commit.commit(), reply))
            .await
    }

    async fn index_merge_in(self, _: Context, index: u64, other: u64) -> ApiResult<()> {
        self.index(|reply| Command::MergeIn(index, other, reply))
            .await
    }

    async fn index_write(self, _: Context, index: u64, operation: Id) -> ApiResult<u64> {
        self.gate()?;
        self.index(|reply| Command::Write(index, operation.operation(), reply))
            .await
    }

    async fn index_query(
        self,
        _: Context,
        index: IndexRef,
        query: IndexQuery,
    ) -> ApiResult<IndexAnswer> {
        self.index(|reply| Command::Query(index, query, reply))
            .await
    }

    async fn revset_evaluate(
        self,
        _: Context,
        index: IndexRef,
        expression: WireExpression,
    ) -> ApiResult<u64> {
        self.index(|reply| Command::Evaluate(index, expression, reply))
            .await
    }

    async fn revset_query(
        self,
        _: Context,
        revset: u64,
        question: RevsetQuestion,
    ) -> ApiResult<RevsetAnswer> {
        self.index(|reply| Command::Ask(revset, question, reply))
            .await
    }

    async fn revset_stream(self, _: Context, revset: u64, stream: RevsetStream) -> ApiResult<u64> {
        self.index(|reply| Command::Stream(revset, stream, reply))
            .await
    }

    async fn revset_next(self, _: Context, cursor: u64, limit: u32) -> ApiResult<RevsetPage> {
        self.index(|reply| Command::Next(cursor, limit, reply))
            .await
    }

    async fn release(self, _: Context, handle: Handle) -> ApiResult<()> {
        // Nothing is open on a connection that never used the index.
        if self.0.index.lock().unwrap().is_none() {
            return Ok(());
        }
        self.send_index(Command::Release(handle))
    }

    async fn index_admin(
        self,
        _: Context,
        op: Id,
        action: garnet_store::index::IndexAction,
    ) -> ApiResult<garnet_store::index::IndexStats> {
        self.gate()?;
        let Some(admin) = &self.0.options.index_admin else {
            return Err(ApiError::Unsupported(
                "This repository's index cannot be administered remotely".into(),
            ));
        };
        (admin.index_admin(op.operation(), action).await).map_err(other)
    }
}
