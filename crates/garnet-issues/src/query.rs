//! One URL query for both search fields and every filter shortcut.
use std::borrow::Cow;

use garnet_core::Revset;
use garnet_core::data_index::SearchQuery;
#[derive(Default, Clone, Debug)]
pub struct Query {
    pub filters: Vec<(String, String)>,
    pub text: String,
}
impl Query {
    pub fn parse(raw: &str) -> Self {
        Self::parse_with_scope(raw, false)
    }
    pub fn parse_repository(raw: &str) -> Self {
        Self::parse_with_scope(raw, true)
    }
    fn parse_with_scope(raw: &str, repository: bool) -> Self {
        let mut q = Self::default();
        let mut plain = String::new();
        let mut rest = raw;
        while !rest.is_empty() {
            let trim = rest.trim_start();
            let space = &rest[..rest.len() - trim.len()];
            rest = trim;
            if rest.is_empty() {
                break;
            }
            let mut consumed = false;
            if let Some((key, tail)) = rest.strip_prefix(':').unwrap_or(rest).split_once(':')
                && ([
                    "type", "status", "author", "tag", "path", "-path", "language", "id", "change",
                ]
                .contains(&key)
                    || (repository && key == "in" && rest.starts_with(':')))
            {
                let tail = tail.trim_start();
                let n = token_len(tail);
                let value = &tail[..n];
                let v = if key == "in" {
                    unquote_revset(value)
                } else {
                    Cow::Borrowed(unquote(value))
                };
                if !v.is_empty()
                    && (key != "type" || ["file", "issue", "commit"].contains(&v.as_ref()))
                    && (key != "status" || ["open", "closed"].contains(&v.as_ref()))
                {
                    if key != "tag" {
                        q.filters.retain(|(k, _)| k != key);
                    }
                    if !q.filters.iter().any(|(k, x)| k == key && x == v.as_ref()) {
                        q.filters.push((key.into(), v.into_owned()));
                    }
                    rest = &tail[n..];
                    consumed = true;
                }
            }
            if !consumed {
                let n = token_len(rest);
                plain.push_str(space);
                plain.push_str(&rest[..n]);
                rest = &rest[n..];
            }
        }
        q.text = plain.trim().into();
        q
    }
    pub fn get(&self, key: &str) -> &str {
        self.filters
            .iter()
            .find(|(k, _)| k == key)
            .map_or("", |x| x.1.as_str())
    }
    pub fn tags(&self) -> Vec<String> {
        self.filters
            .iter()
            .filter(|(k, _)| k == "tag")
            .map(|x| x.1.clone())
            .collect()
    }
    pub fn with(&self, key: &str, value: &str) -> String {
        let mut q = self.clone();
        q.filters
            .retain(|(k, v)| k != key || (key == "tag" && v != value));
        if !value.is_empty() {
            q.filters.push((key.into(), value.into()));
        }
        q.render()
    }
    pub fn without(&self, filter_index: usize) -> String {
        let mut q = self.clone();
        q.filters.remove(filter_index);
        q.render()
    }
    pub fn render(&self) -> String {
        self.filters
            .iter()
            .map(|(k, v)| {
                format!(
                    ":{k}: {}",
                    if k == "in" {
                        format!("\"{}\"", v.replace('\\', "\\\\").replace('"', "\\\""))
                    } else if v.contains(char::is_whitespace) {
                        format!("\"{v}\"")
                    } else {
                        v.clone()
                    }
                )
            })
            .chain(std::iter::once(self.text.clone()))
            .collect::<Vec<_>>()
            .join(" ")
            .trim()
            .into()
    }
    /// The text and file filters of this query, over the revisions `q` selects.
    pub fn search<C>(&self, mut q: SearchQuery<C>, issues: bool) -> SearchQuery<C> {
        q.context = true;
        if self.get("type") == "file" {
            q.files.exclude_subtree = Some(".issues".into());
        }
        if issues {
            q.files.subtree = Some(".issues".into());
        }
        for (k, v) in &self.filters {
            match k.as_str() {
                "path" => q.files.include = Some(v.clone()),
                "-path" => q.files.exclude = Some(v.clone()),
                "language" => q.files.language = Some(v.clone()),
                _ => {}
            }
        }
        if let Some(expr) = self
            .text
            .strip_prefix('/')
            .and_then(|s| s.strip_suffix('/'))
        {
            q.regex = true;
            q.text = expr.into()
        } else {
            q.text = unquote(&self.text).into()
        }
        q
    }
    /// `revisions` narrowed by the commit qualifiers: author, commit ID and change ID.
    pub fn commits<C>(&self, mut revisions: Revset<C>) -> Revset<C> {
        let text = |s: &str| Revset::String(s.to_owned());
        let author = self.get("author");
        if !author.is_empty() {
            let pattern = Revset::Pattern {
                kind: "substring".into(),
                value: Box::new(text(author)),
            };
            revisions = revisions.intersection(Revset::function("author", vec![pattern]));
        }
        // An ID nothing has selects nothing; it is not an error.
        for (key, function) in [("id", "commit_id"), ("change", "change_id")] {
            let prefix = self.get(key).to_ascii_lowercase();
            if !prefix.is_empty() {
                let id = Revset::function(function, vec![text(&prefix)]);
                revisions = revisions.intersection(Revset::function("present", vec![id]));
            }
        }
        revisions
    }
}
fn token_len(s: &str) -> usize {
    if let Some(first) = s.chars().next()
        && matches!(first, '"' | '/')
    {
        let mut escaped = false;
        for (i, c) in s.char_indices().skip(1) {
            if !escaped && c == first && s[i + 1..].chars().next().is_none_or(char::is_whitespace) {
                return i + 1;
            }
            escaped = c == '\\' && !escaped;
        }
    }
    s.find(char::is_whitespace).unwrap_or(s.len())
}
fn unquote_revset(s: &str) -> Cow<'_, str> {
    let Some(inner) = s.strip_prefix('"').and_then(|s| s.strip_suffix('"')) else {
        return Cow::Borrowed(s);
    };
    if !inner.contains('\\') {
        return Cow::Borrowed(inner);
    }
    let mut chars = inner.chars().peekable();
    let mut value = String::new();
    while let Some(c) = chars.next() {
        if c == '\\' && matches!(chars.peek(), Some('\\' | '"')) {
            value.push(chars.next().unwrap());
        } else {
            value.push(c);
        }
    }
    Cow::Owned(value)
}

#[cfg(test)]
mod tests {
    use super::Query;

    #[test]
    fn qualifier_spacing_preserves_values_and_surrounding_text() {
        let canonical = Query::parse("bug :status: open :author: closed");
        assert_eq!(canonical.text, "bug");
        assert_eq!(canonical.render(), ":status: open :author: closed bug");
        for gap in ["", " ", "  "] {
            let q = Query::parse(&format!(
                "bug status:{gap}open author:{gap}\"Ada Lovelace\" tag:{gap}\"needs review\""
            ));
            assert_eq!(q.text, "bug");
            assert_eq!(q.get("status"), "open");
            assert_eq!(q.get("author"), "Ada Lovelace");
            assert_eq!(q.get("tag"), "needs review");
        }
    }

    #[test]
    fn repository_revsets_round_trip_with_other_qualifiers() {
        let q = Query::parse_repository(r#"timeout :in: "::@" :type: commit"#);
        assert_eq!(q.text, "timeout");
        assert_eq!(q.get("in"), "::@");
        assert_eq!(q.with("in", ""), ":type: commit timeout");
        assert_eq!(q.with("type", "file"), r#":in: "::@" :type: file timeout"#);
        let expression = r#"::@ & description("hello\nworld")"#;
        let updated = Query::parse_repository(&q.with("in", expression));
        assert_eq!(updated.get("in"), expression);
        assert_eq!(updated.text, "timeout");
        assert_eq!(
            Query::parse_repository(r#"sign in: "hello""#).text,
            r#"sign in: "hello""#
        );
        assert_eq!(Query::parse(r#":in: "::@""#).text, r#":in: "::@""#);
    }
}

fn unquote(s: &str) -> &str {
    s.strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(s)
}
