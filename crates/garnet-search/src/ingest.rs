use super::Kind;
use futures::{AsyncReadExt as _, StreamExt as _};
use garnet_repo::Result;
use jj_lib::{
    backend::{CommitId, FileId, TreeValue},
    commit::Commit,
    object_id::ObjectId as _,
    repo_path::RepoPath,
    store::Store,
};
use rusqlite::{Connection, TransactionBehavior, params};
use std::sync::Arc;

pub(super) fn covered(db: &Connection, id: &str, k: Kind) -> Result<bool> {
    Ok(db.query_row(
        match k {
            Kind::Tree => {
                "SELECT EXISTS(SELECT 1 FROM commits JOIN dirs ON tree=dirs.id WHERE commits.id=?)"
            }
            Kind::History => "SELECT EXISTS(SELECT 1 FROM coverage WHERE id=? AND files)",
            Kind::Metadata => "SELECT EXISTS(SELECT 1 FROM coverage WHERE id=? AND metadata)",
        },
        [id],
        |r| r.get(0),
    )?)
}
pub(super) async fn build(
    db: &mut Connection,
    store: Arc<Store>,
    id: CommitId,
    k: Kind,
) -> Result<()> {
    let mut stack = vec![(id, false)];
    while let Some((id, finish)) = stack.pop() {
        let hex = id.hex();
        if covered(db, &hex, k)? {
            continue;
        }
        if finish {
            db.execute("INSERT INTO coverage VALUES(?1,?2,1) ON CONFLICT(id) DO UPDATE SET files=max(files,excluded.files),metadata=1",params![hex,k==Kind::History])?;
            continue;
        }
        let commit = store.get_commit_async(&id).await?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let tree = commit
            .tree_ids()
            .iter()
            .map(|v| v.hex())
            .collect::<Vec<_>>()
            .join("+");
        let a = commit.author();
        if tx.execute(
            "INSERT OR IGNORE INTO commits VALUES(?,?,?,?,?,?)",
            params![
                hex,
                commit.change_id().reverse_hex(),
                tree,
                format!("{} <{}>", a.name, a.email),
                a.timestamp.timestamp.0,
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
        if k != Kind::Metadata {
            directory(&tx, &commit, &tree).await?
        }
        tx.commit()?;
        if k != Kind::Tree {
            stack.push((id, true));
            stack.extend(commit.parent_ids().iter().cloned().map(|p| (p, false)))
        }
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
