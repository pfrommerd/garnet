use crate::types::*;
use garnet_core::Result;
use globset::Glob;
use rusqlite::{Connection, params};
use std::time::{Duration, Instant};
const ANCESTORS: &str =
    "reach(id) AS (SELECT ?1 UNION SELECT p.parent FROM parents p JOIN reach ON p.child=reach.id)";
fn phrase(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}
fn language_extensions(name: &str) -> Result<&'static [&'static str]> {
    Ok(match name.to_ascii_lowercase().as_str() {
        "rust" => &["rs"],
        "python" => &["py", "pyi"],
        "javascript" => &["js", "jsx", "mjs", "cjs"],
        "typescript" => &["ts", "tsx", "mts", "cts"],
        "go" => &["go"],
        "c" => &["c", "h"],
        "c++" | "cpp" => &["cpp", "cc", "cxx", "hpp", "hh", "hxx", "h"],
        "java" => &["java"],
        "markdown" | "md" => &["md", "markdown"],
        "json" => &["json"],
        "toml" => &["toml"],
        "yaml" => &["yaml", "yml"],
        "shell" | "bash" => &["sh", "bash"],
        _ => return Err(format!("unknown language: {name}; use a path glob instead").into()),
    })
}
fn limit(n: u16) -> usize {
    if n == 0 { 50 } else { usize::from(n.min(200)) }
}
pub(crate) fn commits(
    db: &Connection,
    root: &str,
    q: CommitQuery,
) -> Result<(Vec<CommitHit>, bool)> {
    let indexed = q.description.chars().count() >= 3;
    let filter = if indexed {
        "AND c.rowid IN (SELECT rowid FROM message_fts WHERE message_fts MATCH ?2)"
    } else {
        "AND instr(c.description,?2)>0"
    };
    let sql = format!(
        "WITH RECURSIVE {ANCESTORS} SELECT c.id,change_id,description,author,time FROM reach JOIN commits c ON c.id=reach.id WHERE substr(c.id,1,length(?3))=?3 AND substr(change_id,1,length(?4))=?4 AND instr(author,?5)>0 AND (?6 IS NULL OR time>=?6) AND (?7 IS NULL OR time<=?7) {filter} ORDER BY time DESC,c.id LIMIT ?8 OFFSET ?9"
    );
    let n = limit(q.limit);
    let mut s = db.prepare(&sql)?;
    let mut rows = s
        .query_map(
            params![
                root,
                if indexed {
                    phrase(&q.description)
                } else {
                    q.description
                },
                q.commit_prefix.map_or_else(String::new, |p| p.to_string()),
                q.change_prefix.map_or_else(String::new, |p| p.to_string()),
                q.author,
                q.since_ms,
                q.until_ms,
                (n + 1) as i64,
                q.offset
            ],
            |r| {
                Ok(CommitHit {
                    commit: search_id(r, 0)?,
                    change: search_id(r, 1)?,
                    description: r.get(2)?,
                    author: r.get(3)?,
                    timestamp_ms: r.get(4)?,
                })
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let more = rows.len() > n;
    rows.truncate(n);
    Ok((rows, more))
}
pub(crate) fn files(db: &Connection, root: &str, q: FileQuery) -> Result<(Vec<FileHit>, bool)> {
    let glob = |s: &Option<String>| {
        s.as_ref()
            .map(|g| Glob::new(g).map(|g| g.compile_matcher()))
            .transpose()
    };
    let inc = glob(&q.include)?;
    let exc = glob(&q.exclude)?;
    let extensions = q.language.as_deref().map(language_extensions).transpose()?;
    let regex = if q.regex {
        Some(regex::Regex::new(&q.pattern)?)
    } else {
        None
    };
    let history = matches!(q.scope, Scope::History { .. });
    let reach = if history {
        ANCESTORS
    } else {
        "reach(id) AS (SELECT ?1)"
    };
    let indexed = !q.regex && q.pattern.chars().count() >= 3;
    let paths = if indexed {
        // Start with matching blobs, then ascend only through directories in scope.
        "dirs_in_scope(id) AS (SELECT tree FROM roots UNION SELECT e.child FROM dirs_in_scope d CROSS JOIN entries e INDEXED BY by_directory ON e.dir=d.id WHERE e.folder=1),
         paths(dir,path,blob) AS (
           SELECT e.dir,e.name,e.child FROM content_fts f CROSS JOIN blobs b ON b.rowid=f.rowid CROSS JOIN entries e ON e.child=b.id AND e.folder=0 WHERE content_fts MATCH ?2
           UNION ALL SELECT e.dir,e.name||'/'||p.path,p.blob FROM paths p CROSS JOIN entries e INDEXED BY by_child ON e.folder=1 AND e.child=p.dir WHERE e.dir IN dirs_in_scope
         ), candidates AS (SELECT path,blob,witness FROM paths JOIN roots ON roots.tree=paths.dir)"
    } else {
        // Without postings, descend from the roots. Prune unrelated subtrees before visiting files.
        "walk(dir,prefix,witness) AS (
           SELECT tree,'',witness FROM roots
           UNION ALL SELECT e.child,w.prefix||e.name||'/',w.witness FROM walk w CROSS JOIN entries e INDEXED BY by_directory ON e.dir=w.dir AND e.folder=1
           WHERE ?3='' OR instr(?3||'/',w.prefix||e.name||'/')=1 OR instr(w.prefix||e.name||'/',?3||'/')=1
         ), candidates AS (SELECT w.prefix||e.name AS path,e.child AS blob,w.witness FROM walk w JOIN entries e ON e.dir=w.dir AND e.folder=0 WHERE ?2 IS NOT NULL)"
    };
    let sql = format!(include_str!("files.sql"), reach = reach, paths = paths);
    // Don't sort or transfer blob text for paths rejected by the glob or language filters.
    let mut contents = db.prepare("SELECT text FROM blobs WHERE id=?")?;
    let mut stmt = db.prepare(&sql)?;
    let mut rows = stmt.query(params![
        root,
        phrase(&q.pattern),
        q.subtree.as_deref().unwrap_or("")
    ])?;
    let mut skip = q.offset;
    let mut hits = Vec::new();
    let cap = limit(q.limit);
    let start = Instant::now();
    while let Some(row) = rows.next()? {
        if start.elapsed() > Duration::from_secs(3) {
            return Err("search deadline exceeded; narrow the query".into());
        }
        let path: String = row.get(0)?;
        if let Some(exts) = extensions
            && !path
                .rsplit_once('.')
                .is_some_and(|(_, ext)| exts.iter().any(|e| ext.eq_ignore_ascii_case(e)))
        {
            continue;
        }
        if inc.as_ref().is_some_and(|g| !g.is_match(&path))
            || exc.as_ref().is_some_and(|g| g.is_match(&path))
        {
            continue;
        }
        if q.exclude_subtree.as_deref().is_some_and(|dir| {
            path.strip_prefix(dir)
                .is_some_and(|tail| tail.starts_with('/'))
        }) {
            continue;
        }
        let commit = search_id(row, 1)?;
        let mut add = |line, s: &str| {
            if skip > 0 {
                skip -= 1;
                false
            } else if hits.len() == cap {
                true
            } else {
                hits.push(FileHit {
                    commit,
                    path: path.clone(),
                    line,
                    snippet: s.chars().take(1000).collect(),
                });
                false
            }
        };
        if q.pattern.is_empty() {
            if add(None, "") {
                return Ok((hits, true));
            }
            continue;
        }
        if let Some(text) = contents.query_row([row.get_ref(2)?.as_str()?], |r| {
            r.get::<_, Option<String>>(0)
        })? {
            let matches = |line: &str| {
                regex
                    .as_ref()
                    .map_or_else(|| line.contains(&q.pattern), |r| r.is_match(line))
            };
            {
                if !q.context {
                    for (i, line) in text.lines().enumerate().filter(|(_, l)| matches(l)) {
                        if add(Some(i + 1), line) {
                            return Ok((hits, true));
                        }
                    }
                    continue;
                }
                let lines: Vec<_> = text.lines().collect();
                for (i, _) in lines.iter().enumerate().filter(|(_, l)| matches(l)) {
                    let start = i.saturating_sub(1);
                    let snippet = lines[start..(i + 2).min(lines.len())]
                        .iter()
                        .enumerate()
                        .map(|(j, l)| {
                            let at = if start + j == i {
                                regex
                                    .as_ref()
                                    .map_or_else(
                                        || l.find(&q.pattern),
                                        |r| r.find(l).map(|m| m.start()),
                                    )
                                    .unwrap_or(0)
                            } else {
                                0
                            };
                            let from = l[..at].char_indices().rev().nth(90).map_or(0, |(n, _)| n);
                            format!(
                                "{}  {}{}",
                                start + j + 1,
                                if from > 0 { "…" } else { "" },
                                l[from..].chars().take(280).collect::<String>()
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    if add(Some(i + 1), &snippet) {
                        return Ok((hits, true));
                    }
                }
            }
        }
    }
    Ok((hits, false))
}

fn search_id<T: std::str::FromStr<Err = garnet_core::Error>>(
    row: &rusqlite::Row<'_>,
    col: usize,
) -> rusqlite::Result<T> {
    let text: String = row.get(col)?;
    text.parse()
        .map_err(|e| rusqlite::Error::FromSqlConversionFailure(col, rusqlite::types::Type::Text, e))
}
