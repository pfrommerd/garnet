use crate::types::*;
use garnet_core::Result;
use globset::Glob;
use rusqlite::{Connection, params};
use std::time::{Duration, Instant};
/// The commits of selection `?1`, which either lists them or lists heads standing for their ancestors.
fn reach(closure: bool) -> &'static str {
    if closure {
        "reach(id) AS (SELECT id FROM selected WHERE sel=?1 UNION SELECT p.parent FROM parents p JOIN reach ON p.child=reach.id)"
    } else {
        "reach(id) AS (SELECT id FROM selected WHERE sel=?1)"
    }
}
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
struct Matcher<'a> {
    text: &'a str,
    regex: Option<regex::Regex>,
    /// Whether trigram postings can narrow the candidates first.
    indexed: bool,
}
impl<'a> Matcher<'a> {
    fn new(q: &'a SearchQuery) -> Result<Self> {
        Ok(Self {
            text: &q.text,
            regex: q.regex.then(|| regex::Regex::new(&q.text)).transpose()?,
            indexed: !q.regex && q.text.chars().count() >= 3,
        })
    }
    fn find(&self, s: &str) -> Option<usize> {
        match &self.regex {
            Some(r) => r.find(s).map(|m| m.start()),
            None => s.find(self.text),
        }
    }
}
/// Hits `offset..` of the query, at most a batch of them, and whether more follow.
/// Commits come first, newest first; then files, those of the newest commits first.
pub(crate) fn search(
    db: &Connection,
    sel: i64,
    closure: bool,
    q: &SearchQuery,
) -> Result<(Vec<SearchHit>, bool)> {
    let matcher = Matcher::new(q)?;
    let deadline = Instant::now() + Duration::from_secs(3);
    let cap = limit(q.limit);
    let mut skip = q.offset as usize;
    let mut hits = Vec::new();
    if q.search_commits {
        let (found, matched, more) = commits(db, sel, closure, &matcher, skip, cap, deadline)?;
        hits.extend(found.into_iter().map(SearchHit::Commit));
        if more {
            return Ok((hits, true));
        }
        skip = skip.saturating_sub(matched);
    }
    let mut more = false;
    if q.search_files {
        let room = cap - hits.len();
        let (found, rest) = files(db, sel, closure, q, &matcher, skip, room, deadline)?;
        hits.extend(found.into_iter().map(SearchHit::File));
        more = rest;
    }
    Ok((hits, more))
}
fn expired(deadline: Instant) -> Result<()> {
    if Instant::now() > deadline {
        return Err("search deadline exceeded; narrow the query".into());
    }
    Ok(())
}
/// Matching commits after the first `skip`, up to `cap`; how many matched if
/// the selection was exhausted; and whether it was not.
fn commits(
    db: &Connection,
    sel: i64,
    closure: bool,
    m: &Matcher,
    skip: usize,
    cap: usize,
    deadline: Instant,
) -> Result<(Vec<CommitHit>, usize, bool)> {
    let filter = if m.indexed {
        "WHERE c.rowid IN (SELECT rowid FROM message_fts WHERE message_fts MATCH ?2)"
    } else {
        "WHERE ?2 IS NOT NULL"
    };
    let sql = format!(
        "WITH RECURSIVE {} SELECT c.id,change_id,description,author,time FROM reach JOIN commits c ON c.id=reach.id {filter} ORDER BY time DESC,c.id",
        reach(closure)
    );
    let mut stmt = db.prepare(&sql)?;
    let mut rows = stmt.query(params![sel, phrase(m.text)])?;
    let mut hits = Vec::new();
    let mut matched = 0;
    while let Some(row) = rows.next()? {
        expired(deadline)?;
        let description = row.get_ref(2)?.as_str()?;
        if m.find(description).is_none() {
            continue;
        }
        matched += 1;
        if matched <= skip {
            continue;
        }
        if hits.len() == cap {
            return Ok((hits, matched, true));
        }
        hits.push(CommitHit {
            commit: search_id(row, 0)?,
            change: search_id(row, 1)?,
            description: description.to_owned(),
            author: row.get(3)?,
            timestamp_ms: row.get(4)?,
        });
    }
    Ok((hits, matched, false))
}
#[allow(clippy::too_many_arguments)]
fn files(
    db: &Connection,
    sel: i64,
    closure: bool,
    q: &SearchQuery,
    m: &Matcher,
    mut skip: usize,
    cap: usize,
    deadline: Instant,
) -> Result<(Vec<FileHit>, bool)> {
    let glob = |s: &Option<String>| {
        s.as_ref()
            .map(|g| Glob::new(g).map(|g| g.compile_matcher()))
            .transpose()
    };
    let filter = &q.files;
    let inc = glob(&filter.include)?;
    let exc = glob(&filter.exclude)?;
    let extensions = (filter.language.as_deref())
        .map(language_extensions)
        .transpose()?;
    let paths = if m.indexed {
        // Start with matching blobs, then ascend only through directories in scope.
        "dirs_in_scope(id) AS (SELECT tree FROM roots UNION SELECT e.child FROM dirs_in_scope d CROSS JOIN entries e INDEXED BY by_directory ON e.dir=d.id WHERE e.folder=1),
         paths(dir,path,blob) AS (
           SELECT e.dir,e.name,e.child FROM content_fts f CROSS JOIN blobs b ON b.rowid=f.rowid CROSS JOIN entries e ON e.child=b.id AND e.folder=0 WHERE content_fts MATCH ?2
           UNION ALL SELECT e.dir,e.name||'/'||p.path,p.blob FROM paths p CROSS JOIN entries e INDEXED BY by_child ON e.folder=1 AND e.child=p.dir WHERE e.dir IN dirs_in_scope
         ), candidates AS (SELECT path,blob,witness,at FROM paths JOIN roots ON roots.tree=paths.dir)"
    } else {
        // Without postings, descend from the roots. Prune unrelated subtrees before visiting files.
        "walk(dir,prefix,witness,at) AS (
           SELECT tree,'',witness,at FROM roots
           UNION ALL SELECT e.child,w.prefix||e.name||'/',w.witness,w.at FROM walk w CROSS JOIN entries e INDEXED BY by_directory ON e.dir=w.dir AND e.folder=1
           WHERE ?3='' OR instr(?3||'/',w.prefix||e.name||'/')=1 OR instr(w.prefix||e.name||'/',?3||'/')=1
         ), candidates AS (SELECT w.prefix||e.name AS path,e.child AS blob,w.witness,w.at FROM walk w JOIN entries e ON e.dir=w.dir AND e.folder=0 WHERE ?2 IS NOT NULL)"
    };
    let sql = format!(
        include_str!("files.sql"),
        reach = reach(closure),
        paths = paths
    );
    // Don't sort or transfer blob text for paths rejected by the glob or language filters.
    let mut contents = db.prepare("SELECT text FROM blobs WHERE id=?")?;
    let mut stmt = db.prepare(&sql)?;
    let mut rows = stmt.query(params![
        sel,
        phrase(m.text),
        filter.subtree.as_deref().unwrap_or("")
    ])?;
    let mut hits = Vec::new();
    while let Some(row) = rows.next()? {
        expired(deadline)?;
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
        if filter.exclude_subtree.as_deref().is_some_and(|dir| {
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
        if m.text.is_empty() {
            if add(None, "") {
                return Ok((hits, true));
            }
            continue;
        }
        let Some(text) = contents.query_row([row.get_ref(2)?.as_str()?], |r| {
            r.get::<_, Option<String>>(0)
        })?
        else {
            continue;
        };
        if !q.context {
            for (i, line) in text.lines().enumerate() {
                if m.find(line).is_some() && add(Some(i + 1), line) {
                    return Ok((hits, true));
                }
            }
            continue;
        }
        let lines: Vec<_> = text.lines().collect();
        for (i, at) in lines
            .iter()
            .enumerate()
            .filter_map(|(i, l)| Some((i, m.find(l)?)))
        {
            let start = i.saturating_sub(1);
            let snippet = lines[start..(i + 2).min(lines.len())]
                .iter()
                .enumerate()
                .map(|(j, l)| {
                    let at = if start + j == i { at } else { 0 };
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
