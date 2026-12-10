//! Best-effort native highlighting. Repository reads and the plain response do not
//! depend on the cache or on a parser finishing.
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::ops::Range;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use arborium::Highlighter;
use arborium_highlight::{FlatToken, spans_to_flat_tokens};
use pulldown_cmark_escape::escape_html;
use tokio::sync::Semaphore;
use topcoat::context::Cx;
use topcoat::view::{NodeViewParts, PartsWriter};

const WAIT: Duration = Duration::from_millis(5);
// This is checked between parses; Arborium's high-level API cannot cancel a parse.
const WORK: Duration = Duration::from_millis(25);
const INPUT_LIMIT: usize = 128 * 1024;
const BATCH_BYTES: usize = 256 * 1024;
const BATCH_ITEMS: usize = 32;
const CACHE_BYTES: usize = 8 * 1024 * 1024;
// Bound DOM growth as well as transfer size: every theme tag pair adds a node.
const EXTRA_HTML: usize = 16 * 1024;
const SMALL_BLOCK_HTML: usize = 8 * 1024;
const ATTEMPT_HTML: usize = 2 * EXTRA_HTML;

static HIGHLIGHTER: LazyLock<Highlighter> = LazyLock::new(Highlighter::new);

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) struct Key(&'static str, blake3::Hash);

type Tokens = Arc<[FlatToken]>;

#[derive(Default)]
struct Cache {
    // Remember unsuccessful parses too, so a hot page doesn't keep retrying them.
    entries: HashMap<Key, Option<Tokens>>,
    order: VecDeque<(Key, usize)>,
    pending: HashSet<Key>,
    bytes: usize,
}

impl Cache {
    fn insert(&mut self, key: Key, tokens: Option<Tokens>) {
        // Account for the key/index and allocation as well as the flat token data.
        let bytes = 192 + tokens.as_ref().map_or(0, |tokens| size_of_val(&**tokens));
        while self.bytes + bytes > CACHE_BYTES {
            let Some((key, bytes)) = self.order.pop_front() else {
                return;
            };
            self.entries.remove(&key);
            self.bytes -= bytes;
        }
        self.entries.insert(key, tokens);
        self.order.push_back((key, bytes));
        self.bytes += bytes;
    }
}

struct State {
    workers: Arc<Semaphore>,
    cache: Mutex<Cache>,
}

/// Also clears a claim if a parser panics instead of returning an error.
struct Claim<'a>(&'a State, Key);

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        self.0.cache.lock().unwrap().pending.remove(&self.1);
    }
}

pub(crate) struct Service(Option<Arc<State>>);

impl Service {
    pub(crate) fn new(enabled: bool) -> Self {
        Self(enabled.then(|| {
            Arc::new(State {
                workers: Arc::new(Semaphore::new(
                    std::thread::available_parallelism()
                        .map_or(1, |cpus| (cpus.get() / 2).clamp(1, 2)),
                )),
                cache: Mutex::default(),
            })
        }))
    }

    pub(crate) fn batch(&self) -> Batch<'_> {
        Batch {
            state: self.0.as_ref(),
            sources: Vec::new(),
            keys: HashSet::new(),
            items: 0,
            bytes: 0,
        }
    }
}

pub(crate) struct Batch<'a> {
    state: Option<&'a Arc<State>>,
    sources: Vec<(Key, String)>,
    keys: HashSet<Key>,
    items: usize,
    bytes: usize,
}

impl Batch<'_> {
    pub(crate) fn has_room(&self) -> bool {
        self.state.is_some() && self.items < BATCH_ITEMS && self.bytes < BATCH_BYTES
    }

    fn fits(&self, source: &str) -> bool {
        self.has_room() && source.len() <= INPUT_LIMIT && self.bytes + source.len() <= BATCH_BYTES
    }

    pub(crate) fn file(&mut self, path: &str, source: &str) -> Option<Key> {
        if !self.fits(source) {
            return None;
        }
        let name = path.rsplit('/').next()?.to_ascii_lowercase();
        let language = match name.as_str() {
            "cargo.lock" => "toml",
            ".bashrc" | ".bash_profile" | ".profile" => "bash",
            name => match name.rsplit_once('.')?.1 {
                "mdown" | "mkd" => "markdown",
                "tsx" => "typescript", // Same grammar as the browser worker.
                ext => arborium::detect_language(ext)?,
            },
        };
        self.add(language, source)
    }

    pub(crate) fn fence(&mut self, info: &str, source: &str) -> Option<Key> {
        if !self.fits(source) {
            return None;
        }
        let label = info
            .trim()
            .split(|c: char| c.is_whitespace() || c == ',')
            .next()?;
        if label.len() > 32 {
            return None;
        }
        self.add(
            match label.to_ascii_lowercase().as_str() {
                "mdown" | "mkd" => "markdown",
                "tsx" => "typescript",
                "shellscript" => "bash",
                label => arborium::detect_language(label)?,
            },
            source,
        )
    }

    fn add(&mut self, language: &'static str, source: &str) -> Option<Key> {
        // Match the shipped grammars. Never ask the native renderer to load an
        // arbitrary language named by a path or Markdown info string.
        if !matches!(
            language,
            "bash"
                | "css"
                | "html"
                | "javascript"
                | "json"
                | "markdown"
                | "python"
                | "rust"
                | "sql"
                | "toml"
                | "typescript"
                | "yaml"
        ) {
            return None;
        }
        self.items += 1;
        self.bytes += source.len();
        let key = Key(language, blake3::hash(source.as_bytes()));
        if self.keys.insert(key) {
            let cache = self.state?.cache.lock().unwrap();
            if !cache.entries.contains_key(&key) && !cache.pending.contains(&key) {
                drop(cache);
                self.sources.push((key, source.to_owned()));
            }
        }
        Some(key)
    }

    pub(crate) async fn resolve(self) -> Markup {
        let Some(state) = self.state else {
            return Markup::default();
        };
        if !self.sources.is_empty()
            && let Ok(permit) = state.workers.clone().try_acquire_owned()
        {
            let state = state.clone();
            let deadline = Instant::now() + WORK;
            let job = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                let mut highlighter = None;
                for (key, source) in self.sources {
                    if Instant::now() >= deadline {
                        break;
                    }
                    {
                        let mut cache = state.cache.lock().unwrap();
                        if cache.entries.contains_key(&key) || !cache.pending.insert(key) {
                            continue;
                        }
                    }
                    let _claim = Claim(&state, key);
                    let tokens = highlighter
                        .get_or_insert_with(|| HIGHLIGHTER.fork())
                        .highlight_spans(key.0, &source)
                        .ok()
                        .map(|spans| Tokens::from(spans_to_flat_tokens(&source, spans)));
                    state.cache.lock().unwrap().insert(key, tokens);
                }
            });
            // Detach on timeout. The in-flight work stays bounded by the permit.
            let _ = tokio::time::timeout(WAIT, job).await;
        }
        let cache = state.cache.lock().unwrap();
        let tokens = self
            .keys
            .into_iter()
            .filter_map(|key| Some((key, cache.entries.get(&key)?.as_ref()?.clone())))
            .collect();
        Markup {
            tokens,
            ..Markup::default()
        }
    }
}

pub(crate) struct Markup {
    tokens: HashMap<Key, Tokens>,
    remaining: usize,
    effort: usize,
}

impl Default for Markup {
    fn default() -> Self {
        Self {
            tokens: HashMap::new(),
            remaining: EXTRA_HTML,
            effort: ATTEMPT_HTML,
        }
    }
}

impl Markup {
    /// A file/fence/patch is committed as a unit: either the server or the worker
    /// owns it, so the response never needs a mixture of both versions of a row.
    /// On pages with many blocks, only the selected input gets the full allowance.
    pub(crate) fn attempt<T>(
        &mut self,
        priority: bool,
        paint: impl FnOnce(&mut Paint<'_>) -> Option<T>,
    ) -> Option<T> {
        let limit = if priority {
            EXTRA_HTML
        } else {
            SMALL_BLOCK_HTML
        };
        let budget = self.remaining.min(self.effort).min(limit);
        if budget == 0 {
            return None;
        }
        let mut painter = Paint {
            tokens: &self.tokens,
            remaining: budget,
        };
        let output = paint(&mut painter);
        let used = budget - painter.remaining;
        // A block that didn't fit can leave room for later small blocks, but
        // even discarded markup counts toward how much work we attempt.
        self.effort -= used;
        if output.is_some() {
            self.remaining -= used;
        }
        output
    }
}

pub(crate) struct Paint<'a> {
    tokens: &'a HashMap<Key, Tokens>,
    remaining: usize,
}

impl Paint<'_> {
    pub(crate) fn tokens(&self, key: Key) -> Option<Tokens> {
        self.tokens.get(&key).cloned()
    }

    pub(crate) fn paint(
        &mut self,
        source: &str,
        range: Range<usize>,
        tokens: &[FlatToken],
    ) -> Option<Option<Html>> {
        if range.is_empty() {
            return Some(None);
        }
        let tokens = &tokens[tokens.partition_point(|token| token.end as usize <= range.start)..];
        let tokens = &tokens[..tokens.partition_point(|token| (token.start as usize) < range.end)];
        if tokens.is_empty() {
            return Some(None);
        }
        let mut pos = range.start;
        let mut out = String::new();
        for token in tokens {
            // Only Arborium's fixed theme tags are used, never grammar labels or source.
            let Some(remaining) = self.remaining.checked_sub(9 + 2 * token.tag.len()) else {
                self.remaining = 0;
                return None;
            };
            self.remaining = remaining;
            let start = range.start.max(token.start as usize);
            let end = range.end.min(token.end as usize);
            escape_html(&mut out, source.get(pos..start)?).unwrap();
            write!(out, "<a-{}>", token.tag).unwrap();
            escape_html(&mut out, source.get(start..end)?).unwrap();
            write!(out, "</a-{}>", token.tag).unwrap();
            pos = end;
        }
        escape_html(&mut out, source.get(pos..range.end)?).unwrap();
        Some(Some(Html(out)))
    }
}

/// The raw-HTML path is only reachable through `paint`, which escapes the source.
pub(crate) struct Html(String);

impl Html {
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

pub(crate) fn code<'a>(plain: &'a str, colored: Option<&'a Html>) -> impl NodeViewParts + 'a {
    struct Code<'a>(&'a str, Option<&'a Html>);
    impl NodeViewParts for Code<'_> {
        fn into_view_parts(self, cx: &Cx, parts: &mut PartsWriter<'_>) {
            if let Some(highlighted) = self.1 {
                parts.push_string_unescaped(highlighted.0.clone());
            } else {
                self.0.into_view_parts(cx, parts);
            }
        }
    }
    Code(plain, colored)
}

// `line` is a slice returned by similar's tokenizer for this exact source.
pub(crate) fn line_range(source: &str, line: &str) -> Range<usize> {
    let start = line.as_ptr().addr() - source.as_ptr().addr();
    start..start + line.trim_end_matches(['\r', '\n']).len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn saturated_pool_still_serves_cache_hits_and_skips_cold_inputs() {
        let service = Service::new(true);
        let state = service.0.as_ref().unwrap();
        let _permit = state
            .workers
            .try_acquire_many(state.workers.available_permits() as u32)
            .unwrap();
        let source = "fn main() {}";
        let mut batch = service.batch();
        let cached = batch.file("some/path.rs", source).unwrap();
        assert_eq!(batch.fence("rs,no_run", source), Some(cached));
        assert_ne!(batch.file("some/path.py", source), Some(cached));
        state
            .cache
            .lock()
            .unwrap()
            .insert(cached, Some(Arc::from([])));

        let mut batch = service.batch();
        assert_eq!(batch.file("another/path.rs", source), Some(cached));
        let cold = batch.file("another/path.rs", "const N: u8 = 3;").unwrap();
        assert_eq!(batch.sources.len(), 1);
        let markup = batch.resolve().await;
        assert!(markup.tokens.contains_key(&cached));
        assert!(!markup.tokens.contains_key(&cold));
        assert!(state.cache.lock().unwrap().pending.is_empty());
    }

    #[test]
    fn admission_bounds_even_repeated_content() {
        let service = Service::new(true);
        let mut batch = service.batch();
        assert!(
            batch
                .file("large.rs", &" ".repeat(INPUT_LIMIT + 1))
                .is_none()
        );
        for _ in 0..BATCH_ITEMS {
            assert!(batch.fence("rust", "fn main() {}").is_some());
        }
        assert!(batch.fence("rust", "fn main() {}").is_none());
        assert_eq!(batch.sources.len(), 1);

        let mut batch = service.batch();
        let source = " ".repeat(INPUT_LIMIT);
        assert!(batch.file("a.rs", &source).is_some());
        assert!(batch.file("b.rs", &source).is_some());
        assert!(batch.file("c.rs", "fn main() {}").is_none());
    }

    #[test]
    fn paint_balances_tokens_per_row_and_enforces_markup_budget() {
        use similar::DiffableStr as _;

        let source = "/* \r\n<&é> */";
        let tokens = [FlatToken {
            start: 0,
            end: source.len() as u32,
            tag: "c",
        }];
        let lines = source.tokenize_lines();
        let mut markup = Markup::default();
        let html = markup
            .attempt(true, |paint| {
                paint.paint(source, line_range(source, lines[1]), &tokens)?
            })
            .unwrap();
        assert_eq!(html.as_str(), "<a-c>&lt;&amp;é&gt; */</a-c>");

        markup.remaining = 11; // One token fits, a second one does not.
        let effort = markup.effort;
        assert!(
            markup
                .attempt(true, |paint| {
                    for line in lines {
                        paint.paint(source, line_range(source, line), &tokens)?;
                    }
                    Some(())
                })
                .is_none()
        );
        assert_eq!(markup.remaining, 11);
        assert_eq!(markup.effort, effort - 11);
    }
}
