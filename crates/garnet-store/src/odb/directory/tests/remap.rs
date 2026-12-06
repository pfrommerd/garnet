//! Compare with the flat-format control after the directory ID change. Re-key
//! child directories and provenance owners by logical content and Git commit
//! alias, respectively. Do not use the streaming writer to generate expectations.
use super::*;
type Owner = crate::history::Owner<[u8; 32]>;
use std::collections::BTreeMap;

#[derive(serde::Deserialize, serde::Serialize)]
struct HistoryEntry {
    path: Owner,
    content: Owner,
    children: Option<(Oid, Owner)>,
}

pub(super) async fn commit_map(old: &Remote, new: &Remote) -> HashMap<Oid, Oid> {
    let prefix = "refs/git-jj-v1/sha1";
    let mut map = HashMap::from([([0; 32], [0; 32])]);
    for name in old.list(prefix).await.unwrap() {
        let key = format!("{prefix}/{name}");
        let a = old.get(&key).await.unwrap().unwrap();
        let b = new.get(&key).await.unwrap().unwrap();
        map.insert(a[..].try_into().unwrap(), b[..].try_into().unwrap());
    }
    map
}

pub(super) async fn expectations(
    old: &Remote,
    kind: Kind,
    commits: &HashMap<Oid, Oid>,
) -> Vec<(Oid, Vec<Row>, u64)> {
    let mut flat = HashMap::new();
    for name in old.list(&format!("content/{}", kind.name())).await.unwrap() {
        let id = gitfmt::parse_hex_oid(name.replace('/', "").as_bytes()).unwrap();
        let b = old.get(&kind.key(&id)).await.unwrap().unwrap();
        let (tag, size) = header(&id, &b).unwrap();
        assert_eq!(tag, RAW);
        let rows = if kind == Kind::Tree {
            let data = archive::aligned(b.slice(HEADER..));
            TreeRecord::checked(&data)
                .unwrap()
                .entries
                .iter()
                .map(|e| {
                    let mut value = e.mode.to_native().to_le_bytes().to_vec();
                    value.extend(e.oid);
                    if let Some(n) = e.size.as_ref() {
                        value.extend(n.to_native().to_le_bytes());
                    }
                    Row {
                        name: e.name.to_vec(),
                        value,
                    }
                })
                .collect()
        } else {
            let dir: BTreeMap<String, HistoryEntry> = bincode::deserialize(&b[HEADER..]).unwrap();
            dir.into_iter()
                .map(|(name, e)| Row {
                    name: name.into_bytes(),
                    value: bincode::serialize(&e).unwrap(),
                })
                .collect()
        };
        flat.insert(id, (rows, size));
    }
    fn convert(
        id: Oid,
        kind: Kind,
        flat: &mut HashMap<Oid, (Vec<Row>, u64)>,
        commits: &HashMap<Oid, Oid>,
        ids: &mut HashMap<Oid, Oid>,
        out: &mut Vec<(Oid, Vec<Row>, u64)>,
    ) -> Oid {
        if let Some(done) = ids.get(&id) {
            return *done;
        }
        let (mut rows, size) = flat.remove(&id).unwrap();
        let mut hash = blake3::Hasher::new();
        hash.update(match kind {
            Kind::Tree => b"Garnet:directory:content:2\0" as &[u8],
            Kind::History => b"Garnet:directory:history:2\0",
            _ => unreachable!(),
        });
        for r in &mut rows {
            if kind == Kind::History {
                let mut e: HistoryEntry = bincode::deserialize(&r.value).unwrap();
                let owner = |o: &mut Owner| {
                    if let Owner::Commit(id) = o {
                        *id = commits[id]
                    }
                };
                owner(&mut e.path);
                owner(&mut e.content);
                if let Some((child, o)) = &mut e.children {
                    *child = convert(*child, kind, flat, commits, ids, out);
                    owner(o);
                }
                r.value = bincode::serialize(&e).unwrap();
            } else if r.value[..4] == gitfmt::MODE_TREE.to_le_bytes() {
                let child = convert(
                    r.value[4..36].try_into().unwrap(),
                    kind,
                    flat,
                    commits,
                    ids,
                    out,
                );
                r.value[4..36].copy_from_slice(&child);
            }
            for f in [&r.name, &r.value] {
                hash.update(&(f.len() as u64).to_le_bytes());
                hash.update(f);
            }
        }
        hash.update(&(rows.len() as u64).to_le_bytes());
        let new = hash.finalize().into();
        ids.insert(id, new);
        out.push((new, rows, size));
        new
    }
    let keys = flat.keys().copied().collect::<Vec<_>>();
    let mut out = vec![];
    let mut ids = HashMap::new();
    if kind == Kind::Tree {
        ids.insert(digest(b"garnet:tree\0\x01"), TreeRecord::empty().id());
    }
    for id in keys {
        convert(id, kind, &mut flat, commits, &mut ids, &mut out);
    }
    out
}
