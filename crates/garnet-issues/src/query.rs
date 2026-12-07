//! One URL query for both search fields and every filter shortcut.
use garnet_core::RevsetQuery;
use garnet_core::data_index::SearchQuery;
#[derive(Default, Clone, Debug)]
pub struct Query {
    pub filters: Vec<(String, String)>,
    pub text: String,
}
impl Query {
    pub fn parse(raw: &str) -> Self {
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
                && [
                    "type", "status", "author", "tag", "path", "-path", "language", "id", "change",
                ]
                .contains(&key)
            {
                let tail = tail.trim_start();
                let n = token_len(tail);
                let v = unquote(&tail[..n]);
                if !v.is_empty()
                    && (key != "type" || ["file", "issue", "commit"].contains(&v))
                    && (key != "status" || ["open", "closed"].contains(&v))
                {
                    if key != "tag" {
                        q.filters.retain(|(k, _)| k != key);
                    }
                    if !q.filters.iter().any(|(k, x)| k == key && x == v) {
                        q.filters.push((key.into(), v.into()));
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
                    if v.contains(char::is_whitespace) {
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
    pub fn commits<C>(&self, mut revisions: RevsetQuery<C>) -> RevsetQuery<C> {
        let text = |s: &str| RevsetQuery::String(s.to_owned());
        let author = self.get("author");
        if !author.is_empty() {
            let pattern = RevsetQuery::Pattern {
                kind: "substring".into(),
                value: Box::new(text(author)),
            };
            revisions = revisions.intersection(RevsetQuery::function("author", vec![pattern]));
        }
        // An ID nothing has selects nothing; it is not an error.
        for (key, function) in [("id", "commit_id"), ("change", "change_id")] {
            let prefix = self.get(key).to_ascii_lowercase();
            if !prefix.is_empty() {
                let id = RevsetQuery::function(function, vec![text(&prefix)]);
                revisions = revisions.intersection(RevsetQuery::function("present", vec![id]));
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
}

fn unquote(s: &str) -> &str {
    s.strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(s)
}
