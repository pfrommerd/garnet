use futures::stream::LocalBoxStream;
use futures::{AsyncReadExt as _, StreamExt as _};
use garnet_core::Result;
use jj_lib::{
    backend::{CommitId, FileId, TreeValue},
    commit::Commit,
    object_id::ObjectId as _,
    repo_path::RepoPath,
    store::Store,
};
use rusqlite::{Connection, OptionalExtension as _, TransactionBehavior, params};
use std::sync::Arc;

/// How much of each selected commit a search needs indexed.
#[derive(Debug, Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub(super) enum Level {
    Metadata = 1,
    Files = 2,
}

/// Where a selection's commits come from.
pub(super) enum Source<'a> {
    Commits(Vec<CommitId>),
    /// These commits and every ancestor.
    Ancestors(Vec<CommitId>),
    Stream(LocalBoxStream<'a, Result<CommitId>>),
}

/// The selection for `key` and how far it is indexed, recorded on first use.
/// `members` are the commits of a selection small enough to list up front.
pub(super) fn select(
    db: &mut Connection,
    key: &str,
    closure: bool,
    members: &[CommitId],
) -> Result<(i64, u8)> {
    const FIND: &str = "SELECT id,level FROM selections WHERE key=?";
    let find = |db: &Connection| db.query_row(FIND, [key], |r| Ok((r.get(0)?, r.get(1)?)));
    if let Some(found) = find(db).optional()? {
        return Ok(found);
    }
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute(
        "INSERT OR IGNORE INTO selections(key,closure,level) VALUES(?,?,0)",
        params![key, closure],
    )?;
    let found = find(&tx)?;
    for id in members {
        tx.execute(
            "INSERT OR IGNORE INTO selected VALUES(?,?)",
            params![found.0, id.hex()],
        )?;
    }
    // Any selection can be resolved again; keep only the recent ones.
    tx.execute("DELETE FROM selected WHERE sel<=?1-64", [found.0])?;
    tx.execute("DELETE FROM selections WHERE id<=?1-64", [found.0])?;
    tx.commit()?;
    Ok(found)
}

fn covered(db: &Connection, id: &str, level: Level) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM coverage WHERE id=?1 AND (files OR NOT ?2))",
        params![id, level == Level::Files],
        |r| r.get(0),
    )?)
}

fn present(db: &Connection, id: &str, level: Level) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM commits c WHERE c.id=?1 AND (NOT ?2 OR EXISTS(SELECT 1 FROM dirs WHERE dirs.id=c.tree)))",
        params![id, level == Level::Files],
        |r| r.get(0),
    )?)
}

/// Index every commit of selection `sel` to `level`, then publish that level.
pub(super) async fn build(
    db: &mut Connection,
    store: &Arc<Store>,
    sel: i64,
    level: Level,
    source: Source<'_>,
) -> Result<()> {
    match source {
        Source::Commits(ids) => batch(db, store, sel, level, &ids).await?,
        Source::Ancestors(heads) => ancestors(db, store, level, heads).await?,
        Source::Stream(mut ids) => {
            // A tree can take long to read; do not hold other writers out for several.
            let size = if level == Level::Files { 1 } else { 256 };
            let mut pending = Vec::with_capacity(size);
            while let Some(id) = ids.next().await {
                pending.push(id?);
                if pending.len() == size {
                    batch(db, store, sel, level, &pending).await?;
                    pending.clear();
                }
            }
            batch(db, store, sel, level, &pending).await?;
        }
    }
    db.execute(
        "UPDATE selections SET level=max(level,?2) WHERE id=?1",
        params![sel, level as u8],
    )?;
    Ok(())
}

async fn batch(
    db: &mut Connection,
    store: &Arc<Store>,
    sel: i64,
    level: Level,
    ids: &[CommitId],
) -> Result<()> {
    let mut missing = vec![];
    for id in ids {
        if !present(db, &id.hex(), level)? {
            missing.push(store.get_commit_async(id).await?);
        }
    }
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    for commit in &missing {
        write(&tx, commit, level).await?;
    }
    for id in ids {
        tx.execute(
            "INSERT OR IGNORE INTO selected VALUES(?,?)",
            params![sel, id.hex()],
        )?;
    }
    Ok(tx.commit()?)
}

/// A coverage marker is written once everything below a commit is indexed,
/// so history shared with an earlier walk is not walked again.
async fn ancestors(
    db: &mut Connection,
    store: &Arc<Store>,
    level: Level,
    heads: Vec<CommitId>,
) -> Result<()> {
    let mut stack: Vec<_> = heads.into_iter().map(|id| (id, false)).collect();
    while let Some((id, finish)) = stack.pop() {
        let hex = id.hex();
        if covered(db, &hex, level)? {
            continue;
        }
        if finish {
            db.execute("INSERT INTO coverage VALUES(?1,?2,1) ON CONFLICT(id) DO UPDATE SET files=max(files,excluded.files)",params![hex,level==Level::Files])?;
            continue;
        }
        let commit = store.get_commit_async(&id).await?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        write(&tx, &commit, level).await?;
        tx.commit()?;
        stack.push((id, true));
        stack.extend(commit.parent_ids().iter().cloned().map(|p| (p, false)))
    }
    Ok(())
}

async fn write(tx: &Connection, commit: &Commit, level: Level) -> Result<()> {
    let hex = commit.id().hex();
    let tree = commit
        .tree_ids()
        .iter()
        .map(|v| v.hex())
        .collect::<Vec<_>>()
        .join("+");
    let a = commit.author();
    if tx.execute(
        "INSERT OR IGNORE INTO commits VALUES(?,?,?,?,?,?,?)",
        params![
            hex,
            commit.change_id().reverse_hex(),
            tree,
            format!("{} <{}>", a.name, a.email),
            a.timestamp.timestamp.0,
            commit.committer().timestamp.timestamp.0,
            commit.description()
        ],
    )? != 0
    {
        tx.execute(
            "INSERT INTO message_fts(rowid,description) VALUES(?,?)",
            params![tx.last_insert_rowid(), commit.description()],
        )?;
        for p in commit.parent_ids() {
            tx.execute("INSERT INTO parents VALUES(?,?)", params![hex, p.hex()])?;
        }
    }
    if level == Level::Files {
        directory(tx, commit, &tree).await?
    }
    Ok(())
}
async fn directory(db: &Connection, c: &Commit, key: &str) -> Result<()> {
    let known = |k: &str| {
        db.query_row("SELECT EXISTS(SELECT 1 FROM dirs WHERE id=?)", [k], |r| {
            r.get::<_, bool>(0)
        })
    };
    if known(key)? {
        return Ok(());
    }
    let store = c.store();
    if let Some(root) = c.tree_ids().as_resolved() {
        let mut stack = vec![(RepoPath::root().to_owned(), root.clone())];
        while let Some((path, id)) = stack.pop() {
            let dir = id.hex();
            if known(&dir)? {
                continue;
            }
            let tree = store.get_tree(path.clone(), &id).await?;
            for e in tree.entries_non_recursive() {
                let p = path.join(e.name());
                let (child, folder) = match e.value() {
                    TreeValue::Tree(t) => {
                        stack.push((p, t.clone()));
                        (t.hex(), true)
                    }
                    TreeValue::File { id, .. } => {
                        blob(db, store, &p, id).await?;
                        (id.hex(), false)
                    }
                    _ => continue,
                };
                db.execute(
                    "INSERT INTO entries VALUES(?,?,?,?)",
                    params![dir, e.name().as_internal_str(), child, folder],
                )?;
            }
            db.execute("INSERT INTO dirs VALUES(?)", [dir])?;
        }
    } else {
        // One synthetic directory for a merged root; only resolved files have searchable contents.
        let mut entries = c.tree().entries();
        while let Some((p, v)) = entries.next().await {
            if let Some(Some(TreeValue::File { id, .. })) = v?.as_resolved() {
                blob(db, store, &p, id).await?;
                db.execute(
                    "INSERT INTO entries VALUES(?,?,?,0)",
                    params![key, p.as_internal_file_string(), id.hex()],
                )?;
            }
        }
        db.execute("INSERT INTO dirs VALUES(?)", [key])?;
    }
    Ok(())
}
async fn blob(db: &Connection, store: &Store, p: &RepoPath, id: &FileId) -> Result<()> {
    let key = id.hex();
    if db.query_row(
        "SELECT EXISTS(SELECT 1 FROM blobs WHERE id=?)",
        [&key],
        |r| r.get::<_, bool>(0),
    )? {
        return Ok(());
    }
    const MAX: u64 = 2 * 1024 * 1024;
    let mut bytes = vec![];
    store
        .read_file(p, id)
        .await?
        .take(MAX + 1)
        .read_to_end(&mut bytes)
        .await?;
    let text = if bytes.len() <= MAX as usize && !bytes.contains(&0) {
        std::str::from_utf8(&bytes).ok()
    } else {
        None
    };
    db.execute("INSERT INTO blobs(id,text) VALUES(?,?)", params![key, text])?;
    if let Some(text) = text {
        db.execute(
            "INSERT INTO content_fts(rowid,text) VALUES(?,?)",
            params![db.last_insert_rowid(), text],
        )?;
    }
    Ok(())
}
