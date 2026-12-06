//! Rebuildable path and content origins for immutable commits.
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};

use futures::{FutureExt as _, StreamExt as _, TryStreamExt as _, future::BoxFuture};
use jj_lib::backend::{
    Backend, BackendError, BackendResult, Commit as Data, CommitId, MergedTreeValue as Value,
    MergedTreeValueExt as _, Tree, TreeValue,
};
use jj_lib::commit::Commit;
use jj_lib::merge::{Merge, SameChange};
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo_path::{RepoPath, RepoPathComponent, RepoPathComponentBuf};
use jj_lib::tree::TreeMergeExt as _;
use serde::{Deserialize, Serialize};

use crate::native::Revision;

use crate::ids;
use garnet_core::JjId as _;
use garnet_core::graph_index::Origin;

/// Which commit an origin names. History directories are shared between
/// commits, so the commit that wrote one is left implicit as `Here`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Owner<C> {
    Here,
    Commit(C),
}
impl<C: Clone> Owner<C> {
    pub fn bind(&self, parent: &Owner<C>) -> Owner<C> {
        match self {
            Self::Here => parent.clone(),
            other => other.clone(),
        }
    }
    pub fn resolve(&self, commit: &C) -> C {
        match self {
            Self::Here => commit.clone(),
            Self::Commit(id) => id.clone(),
        }
    }
}
/// A history directory of ids `H`, and the commit of ids `C` it was written by.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct HistoryRef<H, C> {
    pub id: H,
    pub owner: Owner<C>,
}
impl<H: Clone, C: Clone> HistoryRef<H, C> {
    pub fn bind(&self, owner: &Owner<C>) -> Self {
        Self {
            owner: self.owner.bind(owner),
            id: self.id.clone(),
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Roots<H, C> {
    pub terms: Vec<HistoryRef<H, C>>,
    /// Only unresolved snapshots need an additional directory for the logical
    /// result. Side attribution alone cannot date the introduction of a conflict.
    pub merged: Option<HistoryRef<H, C>>,
    pub root_change: Owner<C>,
}
impl<H, C> Roots<H, C> {
    pub fn view(&self) -> &HistoryRef<H, C> {
        self.merged.as_ref().unwrap_or(&self.terms[0])
    }
}

type HistoryTreeId = [u8; 32];
type Ref = HistoryRef<HistoryTreeId, ids::CommitId>;
type CommitRoots = Roots<HistoryTreeId, ids::CommitId>;

#[derive(Debug)]
pub(crate) struct ChangeTreeIndex {
    dir: std::path::PathBuf,
    build: tokio::sync::Mutex<()>,
    loaded: Mutex<VecDeque<(HistoryTreeId, Arc<Directory>)>>,
}
impl ChangeTreeIndex {
    pub(crate) fn open(index_dir: &std::path::Path) -> std::io::Result<Self> {
        let dir = index_dir.join("change-tree-v1");
        std::fs::create_dir_all(dir.join("dirs"))?;
        std::fs::create_dir_all(dir.join("commits"))?;
        Ok(Self {
            dir,
            build: Default::default(),
            loaded: Default::default(),
        })
    }

    fn put(&self, sub: &str, name: &str, data: &[u8]) -> BackendResult<()> {
        use std::io::Write as _;
        let dir = self.dir.join(sub);
        let mut file = tempfile::NamedTempFile::new_in(&dir).map_err(err)?;
        file.write_all(data).map_err(err)?;
        file.persist(dir.join(name)).map_err(err)?;
        Ok(())
    }

    fn cached(&self, id: &CommitId) -> BackendResult<Option<CommitRoots>> {
        match std::fs::read(self.dir.join("commits").join(id.hex())) {
            Ok(bytes) => crate::native::decode(&bytes).map(Some).map_err(err),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(err(e)),
        }
    }

    async fn ensure(
        &self,
        backend: &dyn Backend,
        at: &CommitId,
    ) -> BackendResult<Option<CommitRoots>> {
        if at == backend.root_commit_id() {
            return Ok(None);
        }
        if let Some(roots) = self.cached(at)? {
            return Ok(Some(roots));
        }
        let _guard = self.build.lock().await;
        let mut known = HashMap::new();
        let mut pending = vec![(at.clone(), None)];
        let mut building = HashSet::new();
        while let Some((commit, data)) = pending.pop() {
            if commit == *backend.root_commit_id() || known.contains_key(&commit) {
                continue;
            }
            if let Some(data) = data {
                let roots = build(self, backend, &data, &known).await?;
                self.put(
                    "commits",
                    &commit.hex(),
                    &bincode::serialize(&roots).map_err(err)?,
                )?;
                building.remove(&commit);
                known.insert(commit, (data, roots));
            } else {
                let data = backend.read_commit(&commit).await?;
                if let Some(roots) = self.cached(&commit)? {
                    known.insert(commit, (data, roots));
                } else {
                    if !building.insert(commit.clone()) {
                        return Err(err("cycle in commit graph"));
                    }
                    let parents = data.parents.clone();
                    pending.push((commit, Some(data)));
                    pending.extend(parents.into_iter().rev().map(|id| (id, None)));
                }
            }
        }
        Ok(known.remove(at).map(|(_, roots)| roots))
    }
}
fn err(e: impl std::fmt::Display) -> BackendError {
    BackendError::Other(e.to_string().into())
}
fn id(value: &CommitId) -> BackendResult<crate::ids::CommitId> {
    if value.as_bytes().len() != <crate::ids::CommitId as garnet_core::Id>::LENGTH {
        return Err(err("commit id of the wrong length"));
    }
    Ok(value.into())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Entry {
    path: Owner<ids::CommitId>,
    content: Owner<ids::CommitId>,
    children: Option<Ref>,
}
impl Entry {
    fn bind(&self, context: &Owner<ids::CommitId>) -> Self {
        Self {
            path: self.path.bind(context),
            content: self.content.bind(context),
            children: self.children.as_ref().map(|r| r.bind(context)),
        }
    }
    fn origin(&self, kind: Origin) -> Owner<ids::CommitId> {
        match kind {
            Origin::Path => self.path.clone(),
            Origin::Content => self.content.clone(),
        }
    }
}
type Directory = BTreeMap<String, Entry>;
type Contents = BTreeMap<String, Value>;
type Source = (Value, Ref);
async fn lookup(b: &ChangeTreeIndex, r: &Ref, name: &str) -> BackendResult<Option<Entry>> {
    Ok(read(b, r).await?.get(name).cloned())
}
async fn read(b: &ChangeTreeIndex, r: &Ref) -> BackendResult<Arc<Directory>> {
    {
        let mut loaded = b.loaded.lock().unwrap();
        if let Some(i) = loaded.iter().position(|(id, _)| *id == r.id) {
            let entry = loaded.remove(i).expect("known directory position");
            let dir = entry.1.clone();
            loaded.push_front(entry);
            return Ok(dir);
        }
    }
    let bytes = std::fs::read(b.dir.join("dirs").join(crate::gitfmt::hex(&r.id))).map_err(err)?;
    if blake3::hash(&bytes).as_bytes() != &r.id {
        return Err(err("change-tree directory identity mismatch"));
    }
    let contents = Arc::new(crate::native::decode::<Directory>(&bytes).map_err(err)?);
    let mut loaded = b.loaded.lock().unwrap();
    if loaded.len() == 16 {
        loaded.pop_back();
    }
    loaded.push_front((r.id, contents.clone()));
    Ok(contents)
}
async fn write(
    b: &ChangeTreeIndex,
    entries: &Directory,
    base: Option<HistoryTreeId>,
) -> BackendResult<Ref> {
    let data = bincode::serialize(entries).map_err(err)?;
    let id = *blake3::hash(&data).as_bytes();
    if base != Some(id) {
        b.put("dirs", &crate::gitfmt::hex(&id), &data)?;
    }
    Ok(HistoryRef {
        id,
        owner: Owner::Here,
    })
}
fn root(data: &Data) -> Value {
    data.root_tree.map(|t| Some(TreeValue::Tree(t.clone())))
}
fn child_path(path: &str, name: &str) -> String {
    if path.is_empty() {
        name.to_owned()
    } else {
        format!("{path}/{name}")
    }
}
/// mtime tracks bytes, not chmod or copy IDs. Non-files use their tree value.
fn identity(v: &Value) -> Value {
    v.map(|term| match term {
        Some(TreeValue::File { id, .. }) => Some(TreeValue::File {
            id: id.clone(),
            executable: false,
            copy_id: jj_lib::backend::CopyId::placeholder(),
        }),
        other => other.clone(),
    })
}
/// Per-commit cache: the rename pass and the writer inspect the same changed
/// directories. Never enumerate below an unchanged content subtree.
struct Builder<'a> {
    b: &'a dyn Backend,
    objects: Option<&'a ChangeTreeIndex>,
    contents: HashMap<Value, Arc<Contents>>,
    histories: HashMap<HistoryTreeId, Arc<Directory>>,
}
impl<'a> Builder<'a> {
    fn new(b: &'a dyn Backend, objects: Option<&'a ChangeTreeIndex>) -> Self {
        Self {
            b,
            objects,
            contents: HashMap::new(),
            histories: HashMap::new(),
        }
    }
    async fn contents(&mut self, value: &Value) -> BackendResult<Arc<Contents>> {
        if let Some(c) = self.contents.get(value) {
            return Ok(c.clone());
        }
        let mut terms = vec![];
        for term in value.iter() {
            terms.push(match term {
                Some(TreeValue::Tree(id)) => self.b.read_tree(RepoPath::root(), id).await?,
                _ => Tree::default(),
            })
        }
        let trees = Merge::from_vec(terms);
        let names: BTreeSet<_> = trees
            .iter()
            .flat_map(|t| t.entries().map(|e| e.name()))
            .collect();
        let mut entries = Contents::new();
        for n in names {
            let raw = trees.map(|t| t.value(n).cloned());
            // A format rule, independent of a reader's local merge preferences.
            let v = raw
                .resolve_trivial(SameChange::Accept)
                .map_or_else(|| raw.clone(), |v| Merge::resolved(v.clone()));
            if v.is_present() {
                entries.insert(n.as_internal_str().to_owned(), v);
            }
        }
        let entries = Arc::new(entries);
        self.contents.insert(value.clone(), entries.clone());
        Ok(entries)
    }
    async fn history(&mut self, r: &Ref) -> BackendResult<Arc<Directory>> {
        if let Some(h) = self.histories.get(&r.id) {
            return Ok(h.clone());
        }
        let h = read(self.objects.expect("indexed reader"), r).await?;
        self.histories.insert(r.id, h.clone());
        Ok(h)
    }
    async fn entry(&mut self, mut r: Ref, path: &str) -> BackendResult<Entry> {
        let mut parts = path.split('/').peekable();
        while let Some(name) = parts.next() {
            let e = lookup(self.objects.expect("history reader"), &r, name)
                .await?
                .ok_or_else(|| err("missing history entry"))?
                .bind(&r.owner);
            if parts.peek().is_none() {
                return Ok(e);
            }
            r = e.children.ok_or_else(|| err("missing history subtree"))?;
        }
        Err(err("expected non-root history entry"))
    }
    /// Git does not identify renames. Match one removed path to one added path
    /// of the same identity, per parent. A copy or ambiguous match starts fresh.
    async fn rename_paths(
        &mut self,
        old: &Value,
        new: &Value,
    ) -> BackendResult<HashMap<String, String>> {
        let mut removed = HashMap::<Value, Option<String>>::new();
        let mut added = HashMap::<Value, Option<String>>::new();
        let mut todo = vec![(String::new(), old.clone(), new.clone())];
        while let Some((path, a, b)) = todo.pop() {
            if a == b {
                continue;
            }
            if !path.is_empty() && identity(&a) != identity(&b) {
                // Count disappearing/appearing values, not just disappearing
                // names: a rename may replace another file, or swap two names.
                for (map, v) in [(&mut removed, &a), (&mut added, &b)] {
                    if v.is_present() {
                        map.entry(identity(v))
                            .and_modify(|p| *p = None)
                            .or_insert_with(|| Some(path.clone()));
                    }
                }
            }
            if a.is_tree() || b.is_tree() {
                let before = self.contents(&a).await?;
                let after = self.contents(&b).await?;
                for name in before.keys().chain(after.keys()).collect::<BTreeSet<_>>() {
                    let absent = Merge::absent();
                    let a = before.get(name).unwrap_or(&absent);
                    let b = after.get(name).unwrap_or(&absent);
                    if a != b {
                        todo.push((child_path(&path, name), a.clone(), b.clone()));
                    }
                }
            }
        }
        let mut matches = HashMap::new();
        for (value, dest) in added {
            if let (Some(dest), Some(Some(src))) = (dest, removed.get(&value)) {
                matches.insert(dest, src.clone());
            }
        }
        Ok(matches)
    }
    fn directory<'b>(
        &'b mut self,
        path: String,
        tree: Value,
        parents: Vec<Source>,
        moves: &'b HashMap<String, Entry>,
        moved_dir: Option<Ref>,
    ) -> BoxFuture<'b, BackendResult<Ref>> {
        async move {
            // A match in a later parent cannot shortcut: some descendants may
            // have been supplied independently by the earlier parent.
            if let Some((first, r)) = parents.first()
                && *first == tree
            {
                return Ok(r.clone());
            }
            let entries = self.contents(&tree).await?;
            let base = parents
                .first()
                .map(|(_, r)| r.id)
                .or_else(|| moved_dir.as_ref().map(|r| r.id));
            let mut sources = vec![];
            for (v, r) in parents {
                sources.push((self.contents(&v).await?, self.history(&r).await?, r.owner));
            }
            let moved = if let Some(r) = moved_dir {
                Some((self.history(&r).await?, r.owner))
            } else {
                None
            };
            let mut result = Directory::new();
            for (name, value) in entries.iter() {
                let full = child_path(&path, name);
                let mut path_origin = None;
                let mut content_origin = None;
                let mut children = vec![];
                for (values, origins, owner) in &sources {
                    let Some(previous) = values.get(name) else {
                        continue;
                    };
                    let old = origins
                        .get(name)
                        .ok_or_else(|| err("missing history entry"))?
                        .bind(owner);
                    if previous == value {
                        path_origin.get_or_insert(old.path);
                    }
                    if identity(previous) == identity(value) {
                        content_origin.get_or_insert(old.content);
                    }
                    if let Some(child) = old.children {
                        children.push((previous.clone(), child));
                    }
                }
                // An unambiguously moved whole directory also identifies its
                // descendants, even if several files have identical bytes.
                let from_move = moved
                    .as_ref()
                    .and_then(|(d, o)| d.get(name).map(|e| e.bind(o)))
                    .or_else(|| moves.get(&full).cloned());
                let content = content_origin
                    .or_else(|| from_move.as_ref().map(|e| e.content.clone()))
                    .unwrap_or(Owner::Here);
                let children = if value.is_tree() {
                    Some(
                        self.directory(
                            full,
                            value.clone(),
                            children,
                            moves,
                            from_move.and_then(|e| e.children),
                        )
                        .await?,
                    )
                } else {
                    None
                };
                result.insert(
                    name.clone(),
                    Entry {
                        path: path_origin.unwrap_or(Owner::Here),
                        content,
                        children,
                    },
                );
            }
            write(self.objects.expect("history writer"), &result, base).await
        }
        .boxed()
    }
    async fn snapshot(&mut self, tree: Value, parents: Vec<Source>) -> BackendResult<Ref> {
        if let Some((first, r)) = parents.first()
            && first == &tree
        {
            return Ok(r.clone());
        }
        let mut moves = HashMap::new();
        for parent in &parents {
            for (path, src) in self.rename_paths(&parent.0, &tree).await? {
                if let std::collections::hash_map::Entry::Vacant(slot) = moves.entry(path) {
                    slot.insert(self.entry(parent.1.clone(), &src).await?);
                }
            }
        }
        self.directory(String::new(), tree, parents, &moves, None)
            .await
    }
}

type Parent = (Data, CommitRoots);
async fn build(
    objects: &ChangeTreeIndex,
    b: &dyn Backend,
    data: &Data,
    known: &HashMap<CommitId, Parent>,
) -> BackendResult<CommitRoots> {
    let mut writer = Builder::new(b, Some(objects));
    let tree = root(data);
    let mut parents = vec![];
    let mut root_change = None;
    for p in &data.parents {
        if p == b.root_commit_id() {
            if tree == Merge::resolved(Some(TreeValue::Tree(b.empty_tree_id().clone()))) {
                root_change.get_or_insert(Owner::Commit(id(p)?));
            }
            continue;
        }
        let (parent, h) = &known[p];
        let v = root(parent);
        let owner = Owner::Commit(id(p)?);
        if v == tree {
            root_change.get_or_insert(h.root_change.bind(&owner));
        }
        parents.push((v, h.view().bind(&owner)));
    }
    let view = writer.snapshot(tree, parents).await?;
    let (terms, merged) = if data.root_tree.is_resolved() {
        (vec![view], None)
    } else {
        let mut terms = vec![];
        for (i, t) in data.root_tree.iter().enumerate() {
            let v = Merge::resolved(Some(TreeValue::Tree(t.clone())));
            let mut sides = vec![];
            for p in &data.parents {
                let Some((parent, h)) = known.get(p) else {
                    continue;
                };
                let first = if h.terms.len() == data.root_tree.iter().count() {
                    i
                } else {
                    0
                };
                let parent_terms: Vec<_> = parent.root_tree.iter().zip(&h.terms).collect();
                for j in std::iter::once(first).chain((0..h.terms.len()).filter(|j| *j != first)) {
                    let (t, r) = parent_terms[j];
                    sides.push((
                        Merge::resolved(Some(TreeValue::Tree(t.clone()))),
                        r.bind(&Owner::Commit(id(p)?)),
                    ));
                }
            }
            let history = if let Some((_, r)) = sides.iter().find(|(side, _)| side == &v) {
                r.clone()
            } else {
                writer.snapshot(v, sides).await?
            };
            terms.push(history);
        }
        (terms, Some(view))
    };
    Ok(Roots {
        terms,
        merged,
        root_change: root_change.unwrap_or(Owner::Here),
    })
}
async fn directory_ref(
    b: &ChangeTreeIndex,
    at: &CommitId,
    path: &RepoPath,
    r: &Ref,
) -> BackendResult<Option<Ref>> {
    let mut r = r.bind(&Owner::Commit(id(at)?));
    for component in path.components() {
        let Some(child) = lookup(b, &r, component.as_internal_str())
            .await?
            .and_then(|e| e.children)
        else {
            return Ok(None);
        };
        r = child.bind(&r.owner);
    }
    Ok(Some(r))
}
/// The commit clock associated with a file version. Git imports are attested
/// by the importer now, but preserve their original committer in the signed
/// payload. Do not turn every file's mtime into the time of the import.
pub fn change_time(commit: &Commit) -> jj_lib::backend::Timestamp {
    fn imported(commit: &Commit) -> Option<jj_lib::backend::Timestamp> {
        let sig = commit.store_commit().secure_sig.as_ref()?;
        let native = Revision::decode(&sig.data).ok()?;
        let line = &native
            .headers
            .iter()
            .find(|h| h.namespace.is_empty() && h.key == crate::native::GIT_COMMITTER)?
            .value;
        let end = line.iter().rposition(|b| *b == b'>')?;
        let mut fields = std::str::from_utf8(&line[end + 1..])
            .ok()?
            .split_ascii_whitespace();
        let millis = fields.next()?.parse::<i64>().ok()?.checked_mul(1000)?;
        let tz = fields.next()?;
        let sign = match tz.as_bytes().first()? {
            b'-' => -1,
            b'+' => 1,
            _ => return None,
        };
        let hhmm = tz.get(1..)?.parse::<i32>().ok()?;
        if tz.len() != 5 || hhmm % 100 >= 60 || hhmm / 100 >= 24 {
            return None;
        }
        Some(jj_lib::backend::Timestamp {
            timestamp: jj_lib::backend::MillisSinceEpoch(millis),
            tz_offset: sign * (hhmm / 100 * 60 + hhmm % 100),
        })
    }
    imported(commit).unwrap_or(commit.committer().timestamp)
}

pub(crate) async fn last_change(
    cache: &ChangeTreeIndex,
    objects: &dyn Backend,
    at: &ids::CommitId,
    path: &RepoPath,
    kind: Origin,
) -> BackendResult<Option<ids::CommitId>> {
    let roots = cache.ensure(objects, at.as_jj()).await?;
    let Some((dir, name)) = path.split() else {
        return Ok(Some(
            roots.map_or_else(|| at.clone(), |r| r.root_change.resolve(at)),
        ));
    };
    let Some(roots) = roots else {
        return Ok(None);
    };
    let Some(r) = directory_ref(cache, at.as_jj(), dir, roots.view()).await? else {
        return Ok(None);
    };
    Ok(lookup(cache, &r, name.as_internal_str())
        .await?
        .map(|e| e.origin(kind).bind(&r.owner).resolve(at)))
}

pub(crate) fn last_changes_in<'a>(
    cache: &'a ChangeTreeIndex,
    objects: &'a dyn Backend,
    at: &'a ids::CommitId,
    dir: &'a RepoPath,
    kind: Origin,
    after: Option<RepoPathComponentBuf>,
) -> impl futures::Stream<Item = BackendResult<(RepoPathComponentBuf, ids::CommitId)>> + Send + 'a {
    async_stream::try_stream! {
        let Some(roots) = cache.ensure(objects, at.as_jj()).await? else { return; };
        let Some(r) = directory_ref(cache, at.as_jj(), dir, roots.view()).await? else { return; };
        use std::ops::Bound::{Excluded, Unbounded};
        let entries = read(cache, &r).await?;
        let start = after.as_ref().map_or(Unbounded, |name| Excluded(name.as_internal_str()));
        for (name, entry) in entries.range::<str, _>((start, Unbounded)) {
            let origin = entry.origin(kind).bind(&r.owner).resolve(at);
            yield (RepoPathComponentBuf::new(name.clone()).map_err(err)?, origin);
        }
    }
}

/// Where each child of `dir` last changed, found by following parents. For
/// repositories of other backends, whose commits carry no history.
pub async fn walked_changes_in(
    at: &Commit,
    dir: &RepoPath,
    kind: Origin,
) -> BackendResult<Vec<(RepoPathComponentBuf, CommitId)>> {
    let entries = legacy_entries(at, dir).await?;
    let rows: Vec<_> = (entries.iter())
        .map(|(name, value)| (name.as_str(), value))
        .collect();
    let found = match kind {
        Origin::Path => legacy_changes(at, dir, &rows).await?,
        Origin::Content => legacy_content(at, dir, &rows).await?,
    };
    (entries.iter().zip(found))
        .map(|((name, _), commit)| {
            let name = RepoPathComponentBuf::new(name.clone()).map_err(err)?;
            Ok((name, commit.id().clone()))
        })
        .collect()
}

/// Load each distinct commit once.
pub async fn load_commits(
    store: &Arc<jj_lib::store::Store>,
    ids: impl IntoIterator<Item = CommitId>,
) -> BackendResult<HashMap<CommitId, Commit>> {
    let unique: BTreeSet<_> = ids.into_iter().collect();
    futures::stream::iter(unique)
        .map(|id| async move {
            let commit = store.get_commit_async(&id).await?;
            Ok::<_, BackendError>((id, commit))
        })
        .buffer_unordered(store.concurrency().max(1))
        .try_collect()
        .await
}

async fn legacy_entries(commit: &Commit, dir: &RepoPath) -> BackendResult<Vec<(String, Value)>> {
    let tree = commit.tree();
    let Some(sides) = tree.trees().await?.sub_tree_recursive(dir).await? else {
        return Ok(vec![]);
    };
    let names: BTreeSet<_> = sides
        .iter()
        .flat_map(|side| side.entries_non_recursive())
        .map(|entry| entry.name().to_owned())
        .collect();
    Ok(names
        .into_iter()
        .map(|name| {
            let value = sides.value(&name).map(|side| side.cloned());
            (name.as_internal_str().to_owned(), value)
        })
        .collect())
}
/// For backends without a history index, follow contents when a rename is
/// encountered, using exactly the same matching rule as the writer.
async fn legacy_content(
    commit: &Commit,
    dir: &RepoPath,
    entries: &[(&str, &Value)],
) -> BackendResult<Vec<Commit>> {
    let mut origins = vec![];
    for (name, value) in entries {
        let key = identity(value);
        let mut path = dir.join(RepoPathComponent::new(name).expect("directory child"));
        let mut c = commit.clone();
        'walk: loop {
            let parents = c.parents().await?;
            for parent in &parents {
                let v = parent.tree().path_value(&path).await?;
                if identity(&v) == key {
                    c = parent.clone();
                    continue 'walk;
                }
            }
            for parent in parents {
                let matches = Builder::new(c.store().backend(), None)
                    .rename_paths(&root(parent.store_commit()), &root(c.store_commit()))
                    .await?;
                // An exact directory move identifies even duplicate contents below it.
                let dest = path.as_internal_file_string();
                if let Some((to, from)) = matches
                    .iter()
                    .filter(|(to, _)| {
                        dest == to.as_str()
                            || dest
                                .strip_prefix(to.as_str())
                                .is_some_and(|tail| tail.starts_with('/'))
                    })
                    .min_by_key(|(to, _)| to.len())
                {
                    path = jj_lib::repo_path::RepoPathBuf::from_internal_string(format!(
                        "{from}{}",
                        &dest[to.len()..]
                    ))
                    .map_err(err)?;
                    c = parent;
                    continue 'walk;
                }
            }
            break;
        }
        origins.push(c);
    }
    Ok(origins)
}
/// Old records only contain path history. Preserve the v1 lookup for them.
async fn legacy_changes(
    commit: &Commit,
    path: &RepoPath,
    entries: &[(&str, &Value)],
) -> BackendResult<Vec<Commit>> {
    let mut changes = vec![commit.clone(); entries.len()];
    let mut pending = vec![(commit.clone(), (0..entries.len()).collect::<Vec<_>>())];
    while let Some((current, mut remaining)) = pending.pop() {
        if remaining.is_empty() {
            continue;
        }
        for parent in current.parents().await? {
            let tree = parent.tree();
            let trees = tree.trees().await?;
            let Some(dir) = trees.sub_tree_recursive(path).await? else {
                continue;
            };
            let (same, other): (Vec<_>, Vec<_>) = remaining.into_iter().partition(|&i| {
                let (name, v) = entries[i];
                dir.value(RepoPathComponent::new(name).expect("directory child"))
                    .iter()
                    .copied()
                    .eq(v.iter().map(Option::as_ref))
            });
            if !same.is_empty() {
                pending.push((parent, same));
            }
            remaining = other;
            if remaining.is_empty() {
                break;
            }
        }
        for i in remaining {
            changes[i] = current.clone();
        }
    }
    Ok(changes)
}
