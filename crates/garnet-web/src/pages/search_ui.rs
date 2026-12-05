//! File search results as source excerpts: each match with its neighbouring lines.

use topcoat::Result;
use topcoat::context::Cx;
use topcoat::view::view;

/// Lines shown above and below each match.
const CONTEXT: usize = 2;
/// The highlighter needs the file from its first line to colour an excerpt
/// correctly; past this size the excerpt is highlighted on its own instead.
const PREFIX_LIMIT: usize = 48 * 1024;

/// The matches in one file at one commit.
pub(super) struct FileHits {
    pub commit: String,
    pub path: String,
    /// Address of the file's code view, without a line fragment.
    pub url: String,
    /// One-based; empty when only the path matched.
    pub lines: Vec<usize>,
    /// `None` if the file can't be shown as text.
    pub text: Option<String>,
}

/// Inclusive, one-based line ranges covering every match and its context.
/// Ranges that touch or overlap are merged.
fn ranges(matches: &[usize], line_count: usize) -> Vec<(usize, usize)> {
    let mut matches: Vec<_> = matches
        .iter()
        .copied()
        .filter(|line| (1..=line_count).contains(line))
        .collect();
    matches.sort_unstable();
    let mut out: Vec<(usize, usize)> = Vec::new();
    for line in matches {
        let (start, end) = (
            line.saturating_sub(CONTEXT).max(1),
            (line + CONTEXT).min(line_count),
        );
        match out.last_mut() {
            Some(last) if start <= last.1 + 1 => last.1 = last.1.max(end),
            _ => out.push((start, end)),
        }
    }
    out
}

/// Match positions for the client to mark, as `skip:take` pairs of UTF-16 units.
pub(super) fn runs(text: &str, pattern: Option<&regex::Regex>) -> String {
    let mut runs = Vec::new();
    let mut end = 0;
    if let Some(pattern) = pattern {
        for m in pattern.find_iter(text).filter(|m| !m.is_empty()) {
            runs.push(format!(
                "{}:{}",
                text[end..m.start()].encode_utf16().count(),
                m.as_str().encode_utf16().count()
            ));
            end = m.end();
        }
    }
    runs.join(",")
}

pub(super) async fn file_card(
    cx: &Cx,
    hits: &FileHits,
    pattern: Option<&regex::Regex>,
    show_commit: bool,
) -> Result {
    let lines: Vec<&str> = hits
        .text
        .as_deref()
        .map_or(Vec::new(), |text| text.lines().collect());
    let shown = ranges(&hits.lines, lines.len());
    // Everything up to the last excerpt, so multi-line syntax is coloured in context.
    let prefix = shown
        .last()
        .map(|(_, end)| lines[..*end].join("\n"))
        .filter(|text| text.len() <= PREFIX_LIMIT);
    let first = hits
        .lines
        .iter()
        .min()
        .map_or_else(|| hits.url.clone(), |line| format!("{}#L{line}", hits.url));
    view! {cx =>
        <li class="panel search-hit">
            <div class="panel-heading search-hit-heading">
                <span><a class="mono" href=(&first)>(&hits.path)</a>
                    if show_commit { " " <span class="mono muted" title=(&hits.commit)>(crate::repository::short(&hits.commit))</span> }</span>
                if !hits.lines.is_empty() { <span class="muted">(hits.lines.len()) (if hits.lines.len() == 1 { " match" } else { " matches" })</span> }
            </div>
            if !shown.is_empty() {
                <div class="source" data-source-path=(&hits.path) tabindex="0" aria-label=(format!("Matches in {}", hits.path))>
                    if let Some(prefix) = &prefix { <template data-version="new">(prefix)</template> }
                    <ol>
                        for (i, (start, end)) in shown.iter().enumerate() {
                            if i != 0 { <li class="gap" aria-hidden="true"><span class="line-number">"⋮"</span></li> }
                            for number in *start..=*end {
                                let line = lines[number - 1].trim_end_matches('\r');
                                let hit = hits.lines.contains(&number);
                                <li class=(if hit {"match"} else {""})>
                                    <a class="line-number" href=(format!("{}#L{number}", hits.url))>(number)</a>
                                    if prefix.is_some() {
                                        <code data-new=(number - 1) data-search-runs=(if hit { runs(line, pattern) } else { String::new() })>(line)</code>
                                    } else {
                                        <code data-search-runs=(if hit { runs(line, pattern) } else { String::new() })>(line)</code>
                                    }
                                </li>
                            }
                        }
                    </ol>
                </div>
            } else if !hits.lines.is_empty() {
                <p class="message muted">"No text preview available."</p>
            }
        </li>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn excerpts_keep_two_lines_of_context_and_merge_when_they_meet() {
        assert_eq!(ranges(&[10], 100), [(8, 12)]);
        // Clamped at both ends of the file.
        assert_eq!(ranges(&[1, 100], 100), [(1, 3), (98, 100)]);
        // Overlapping and adjacent excerpts join; a one-line gap does not.
        assert_eq!(ranges(&[20, 10, 12, 15], 100), [(8, 22)]);
        assert_eq!(ranges(&[10, 16], 100), [(8, 12), (14, 18)]);
        // Stale line numbers past the end of the file are ignored.
        assert_eq!(ranges(&[3, 9], 4), [(1, 4)]);
        assert!(ranges(&[], 10).is_empty());
    }

    #[test]
    fn runs_count_utf16_units_between_matches() {
        let pattern = regex::Regex::new("needle").unwrap();
        assert_eq!(runs("a needle, é needle", Some(&pattern)), "2:6,4:6");
        assert_eq!(runs("needle", None), "");
    }
}
