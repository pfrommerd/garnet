use std::sync::LazyLock;

use arborium::{Highlighter, advanced::html_escape, detect_language};
use arborium_highlight::spans_to_flat_tokens;
use topcoat::context::Cx;
use topcoat::view::{NodeViewParts, PartsWriter};

static HIGHLIGHTER: LazyLock<Highlighter> = LazyLock::new(Highlighter::new);

/// Only constructed from escaped source and Arborium's fixed theme tags.
pub(super) struct CodeLine(String);

impl NodeViewParts for &CodeLine {
    fn into_view_parts(self, _cx: &Cx, parts: &mut PartsWriter<'_>) {
        parts.push_string_unescaped(self.0.clone());
    }
}

pub(super) fn file_lines(path: &str, source: &str) -> Vec<CodeLine> {
    let tokens = detect_language(path)
        .and_then(|lang| HIGHLIGHTER.fork().highlight_spans(lang, source).ok())
        .map(|spans| spans_to_flat_tokens(source, spans))
        .unwrap_or_default();
    let mut tokens = tokens.iter().peekable();
    let mut offset = 0;
    use similar::DiffableStr;
    source
        .tokenize_lines()
        .into_iter()
        .map(|raw| {
            let line = raw.trim_end_matches(['\r', '\n']);
            let end = offset + line.len();
            let mut pos = offset;
            let mut html = String::new();
            while let Some(token) = tokens.peek() {
                if token.end as usize <= pos {
                    tokens.next();
                    continue;
                }
                if token.start as usize >= end {
                    break;
                }
                let start = pos.max(token.start as usize);
                let stop = end.min(token.end as usize);
                html.push_str(&html_escape(&source[pos..start]));
                html.push_str(&format!(
                    "<a-{0}>{1}</a-{0}>",
                    token.tag,
                    html_escape(&source[start..stop])
                ));
                pos = stop;
                if stop == end {
                    break;
                }
            }
            html.push_str(&html_escape(&source[pos..end]));
            offset += raw.len();
            CodeLine(html)
        })
        .collect()
}

pub(super) fn fence(info: &str, source: &str) -> String {
    let label = info.split_whitespace().next().unwrap_or("");
    // Rustdoc fences can include attributes, e.g. ```rust,no_run.
    let label = label.split(',').next().unwrap_or(label);
    let language = detect_language(label).unwrap_or(label);
    let highlighted = HIGHLIGHTER.fork().highlight(language, source);
    // Arborium trims trailing newlines from its HTML; preserve the fenced source.
    let html = match highlighted {
        Ok(mut html) => {
            html.push_str(&source[source.trim_end_matches('\n').len()..]);
            html
        }
        Err(_) => html_escape(source),
    };
    format!("<pre><code>{html}</code></pre>\n")
}
