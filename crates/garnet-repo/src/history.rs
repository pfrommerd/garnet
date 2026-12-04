//! Signed path and content origins. Each directory is an immutable history object.
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use bincode::Options as _;
use futures::{FutureExt as _, StreamExt as _, TryStreamExt as _, future::BoxFuture};
use jj_lib::backend::{
    Backend, BackendError, BackendResult, Commit as Data, CommitId, MergedTreeValue as Value,
    MergedTreeValueExt as _, Tree, TreeValue,
};
use jj_lib::commit::Commit;
use jj_lib::merge::{Merge, SameChange};
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo_path::{RepoPath, RepoPathComponent};
use jj_lib::tree::TreeMergeExt as _;
use serde::{Deserialize, Serialize};

use crate::{
    native::{HistoryId, Revision},
    records::{DirectoryIndex, DirectoryQuery, DirectoryRow, NativeObjects},
};
type Id = [u8; 32];

fn err(e: impl std::fmt::Display) -> BackendError {
    BackendError::Other(e.to_string().into())
}
fn id(value: &CommitId) -> BackendResult<Id> {
    value.as_bytes().try_into().map_err(err)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    /// The full entry at this path, including name, type and executable bit.
    Path,
    /// Bytes of the file (or contents of the directory), following exact moves.
    Content,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Owner {
    Here,
    Commit(Id),
}
impl Owner {
    fn bind(self, parent: Owner) -> Owner {
        match self {
            Self::Here => parent,
            other => other,
        }
    }
    fn resolve(self, commit: &CommitId) -> CommitId {
        match self {
            Self::Here => commit.clone(),
            Self::Commit(id) => CommitId::from_bytes(&id),
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryRef {
    pub id: HistoryId,
    owner: Owner,
}
impl HistoryRef {
    fn bind(&self, owner: Owner) -> Self {
        Self {
            owner: self.owner.bind(owner),
            id: self.id,
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Roots {
    pub terms: Vec<HistoryRef>,
    /// Only unresolved snapshots need an additional directory for the logical
    /// result. Side attribution alone cannot date the introduction of a conflict.
    pub merged: Option<HistoryRef>,
    pub root_change: Owner,
}
impl Roots {
    fn view(&self) -> &HistoryRef {
        self.merged.as_ref().unwrap_or(&self.terms[0])
    }
}
#[derive(Clone, Serialize, Deserialize)]
struct Entry {
    path: Owner,
    content: Owner,
    children: Option<HistoryRef>,
}
impl Entry {
    fn bind(&self, context: Owner) -> Self {
        Self {
            path: self.path.bind(context),
            content: self.content.bind(context),
            children: self.children.as_ref().map(|r| r.bind(context)),
        }
    }
    fn origin(&self, kind: Origin) -> Owner {
        match kind {
            Origin::Path => self.path,
            Origin::Content => self.content,
        }
    }
}
type Directory = BTreeMap<String, Entry>;
type Contents = BTreeMap<String, Value>;
type Source = (Value, HistoryRef);
fn decode_entry(bytes: &[u8]) -> BackendResult<Entry> {
    bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .with_limit(bytes.len() as u64)
        .reject_trailing_bytes()
        .deserialize(bytes)
        .map_err(err)
}
async fn lookup(b: &dyn NativeObjects, r: &HistoryRef, name: &str) -> BackendResult<Option<Entry>> {
    let rows = b
        .read_directory(
            DirectoryIndex::History,
            r.id.0,
            DirectoryQuery::Name(name.as_bytes().into()),
        )
        .await
        .map_err(err)?;
    match rows.as_slice() {
        [] => Ok(None),
        [row] if row.name == name.as_bytes() => Ok(Some(decode_entry(&row.value)?)),
        _ => Err(err("invalid history lookup response")),
    }
}
async fn read(b: &dyn NativeObjects, r: &HistoryRef) -> BackendResult<Directory> {
    let mut dir = Directory::new();
    let mut hash = crate::records::DirectoryHasher::new(DirectoryIndex::History);
    let mut start = 0;
    loop {
        let rows = b
            .read_directory(
                DirectoryIndex::History,
                r.id.0,
                DirectoryQuery::Range { start, limit: 1024 },
            )
            .await
            .map_err(err)?;
        let n = rows.len();
        for row in rows {
            hash.update(&row.name, &row.value);
            dir.insert(
                String::from_utf8(row.name).map_err(err)?,
                decode_entry(&row.value)?,
            );
        }
        if n < 1024 {
            break;
        }
        start += n as u64;
    }
    if HistoryId(hash.finish()) != r.id {
        return Err(err("history directory identity mismatch"));
    }
    Ok(dir)
}
async fn write(
    b: &dyn NativeObjects,
    entries: &Directory,
    base: Option<HistoryId>,
) -> BackendResult<HistoryRef> {
    let rows = futures::stream::iter(entries.iter().map(|(name, e)| {
        Ok(DirectoryRow {
            name: name.as_bytes().into(),
            value: bincode::serialize(e).map_err(std::io::Error::other)?,
        })
    }))
    .boxed();
    Ok(HistoryRef {
        id: b.write_history(rows, base).await.map_err(err)?,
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
fn signed_roots(data: &Data) -> BackendResult<Option<Roots>> {
    let Some(sig) = &data.secure_sig else {
        return Ok(None);
    };
    if !Revision::is_native(&sig.data) {
        return Ok(None);
    }
    Ok(Some(Revision::decode(&sig.data).map_err(err)?.history))
}

/// Per-commit cache: the rename pass and the writer inspect the same changed
/// directories. Never enumerate below an unchanged content subtree.
struct Builder<'a> {
    b: &'a dyn Backend,
    objects: Option<&'a dyn NativeObjects>,
    contents: HashMap<Value, Arc<Contents>>,
    histories: HashMap<HistoryId, Arc<Directory>>,
}
impl<'a> Builder<'a> {
    fn new(b: &'a dyn Backend, objects: Option<&'a dyn NativeObjects>) -> Self {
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
    async fn history(&mut self, r: &HistoryRef) -> BackendResult<Arc<Directory>> {
        if let Some(h) = self.histories.get(&r.id) {
            return Ok(h.clone());
        }
        let h = Arc::new(read(self.objects.expect("indexed reader"), r).await?);
        self.histories.insert(r.id, h.clone());
        Ok(h)
    }
    async fn entry(&mut self, mut r: HistoryRef, path: &str) -> BackendResult<Entry> {
        let mut parts = path.split('/').peekable();
        while let Some(name) = parts.next() {
            let e = lookup(self.objects.expect("history reader"), &r, name)
                .await?
                .ok_or_else(|| err("missing history entry"))?
                .bind(r.owner);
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
        moved_dir: Option<HistoryRef>,
    ) -> BoxFuture<'b, BackendResult<HistoryRef>> {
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
                        .bind(*owner);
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
                    .and_then(|(d, o)| d.get(name).map(|e| e.bind(*o)))
                    .or_else(|| moves.get(&full).cloned());
                let content = content_origin
                    .or_else(|| from_move.as_ref().map(|e| e.content))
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
    async fn snapshot(&mut self, tree: Value, parents: Vec<Source>) -> BackendResult<HistoryRef> {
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

type Parent = (Data, Roots);
async fn build(
    objects: &dyn NativeObjects,
    b: &dyn Backend,
    data: &Data,
    known: &HashMap<CommitId, Parent>,
) -> BackendResult<Roots> {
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
            root_change.get_or_insert(h.root_change.bind(owner));
        }
        parents.push((v, h.view().bind(owner)));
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
                        r.bind(Owner::Commit(id(p)?)),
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
pub async fn prepare(
    b: &dyn Backend,
    objects: &dyn NativeObjects,
    data: &Data,
) -> BackendResult<Roots> {
    let mut known = HashMap::new();
    for id in &data.parents {
        if id != b.root_commit_id() {
            let p = b.read_commit(id).await?;
            let roots = signed_roots(&p)?.ok_or_else(|| err("missing parent history"))?;
            known.insert(id.clone(), (p, roots));
        }
    }
    build(objects, b, data, &known).await
}
async fn directory_ref(
    b: &dyn NativeObjects,
    commit: &Commit,
    path: &RepoPath,
    r: &HistoryRef,
) -> BackendResult<Option<HistoryRef>> {
    let mut r = r.bind(Owner::Commit(id(commit.id())?));
    for component in path.components() {
        let Some(child) = lookup(b, &r, component.as_internal_str())
            .await?
            .and_then(|e| e.children)
        else {
            return Ok(None);
        };
        r = child.bind(r.owner);
    }
    Ok(Some(r))
}
async fn origins(
    b: &dyn NativeObjects,
    commit: &Commit,
    path: &RepoPath,
    r: &HistoryRef,
    kind: Origin,
) -> BackendResult<BTreeMap<String, CommitId>> {
    let Some(r) = directory_ref(b, commit, path, r).await? else {
        return Ok(BTreeMap::new());
    };
    let dir = read(b, &r).await?;
    Ok(dir
        .into_iter()
        .map(|(n, e)| (n, e.origin(kind).bind(r.owner).resolve(commit.id())))
        .collect())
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

pub async fn root_change(commit: &Commit) -> BackendResult<Commit> {
    if let Some(h) = signed_roots(commit.store_commit())? {
        return commit
            .store()
            .get_commit_async(&h.root_change.resolve(commit.id()))
            .await;
    }
    let mut current = commit.clone();
    while let Some(p) = current
        .parents()
        .await?
        .into_iter()
        .find(|p| p.tree().tree_ids() == current.tree().tree_ids())
    {
        current = p
    }
    Ok(current)
}
/// None means a commit without native history (such as a non-Garnet backend). An empty indexed directory is Some(empty).
pub async fn indexed_origins(
    objects: Option<&dyn NativeObjects>,
    commit: &Commit,
    path: &RepoPath,
    kind: Origin,
) -> BackendResult<Option<BTreeMap<String, CommitId>>> {
    match signed_roots(commit.store_commit())? {
        Some(h) => Ok(Some(
            origins(
                objects.ok_or_else(|| err("missing history reader"))?,
                commit,
                path,
                h.view(),
                kind,
            )
            .await?,
        )),
        None => Ok(None),
    }
}
/// Fetch a directory once and load only distinct commits. Indexed queries never
/// follow commit parents, including at unresolved merge results.
pub async fn last_changes(
    objects: Option<&dyn NativeObjects>,
    commit: &Commit,
    path: &RepoPath,
    entries: &[(&str, &Value)],
    kind: Origin,
) -> BackendResult<Vec<Commit>> {
    let Some(roots) = signed_roots(commit.store_commit())? else {
        return match kind {
            Origin::Path => legacy_changes(commit, path, entries).await,
            Origin::Content => legacy_content(commit, path, entries).await,
        };
    };
    let objects = objects.ok_or_else(|| err("missing history reader"))?;
    let ids = if entries.len() <= 8 {
        let mut ids = BTreeMap::new();
        if let Some(r) = directory_ref(objects, commit, path, roots.view()).await? {
            for &(name, _) in entries {
                if let Some(e) = lookup(objects, &r, name).await? {
                    ids.insert(
                        name.to_owned(),
                        e.origin(kind).bind(r.owner).resolve(commit.id()),
                    );
                }
            }
        }
        ids
    } else {
        origins(objects, commit, path, roots.view(), kind).await?
    };
    let requested = entries
        .iter()
        .map(|(name, _)| {
            ids.get(*name)
                .ok_or_else(|| err(format!("no indexed origin for {name}")))
        })
        .collect::<BackendResult<Vec<_>>>()?;
    let unique: BTreeSet<_> = requested.iter().map(|id| (*id).clone()).collect();
    let loaded: HashMap<_, _> = futures::stream::iter(unique)
        .map(|id| async move {
            let source = commit.store().get_commit_async(&id).await?;
            Ok::<_, BackendError>((id, source))
        })
        .buffer_unordered(commit.store().concurrency().max(1))
        .try_collect()
        .await?;
    Ok(requested.into_iter().map(|id| loaded[id].clone()).collect())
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
