//! An issue is a Markdown description followed by chronological comment blocks.
//! Each comment begins with fenced metadata; ordinary Markdown rules (`---`) are text.
pub mod history;
pub mod query;
mod service;
pub use service::*;

/// Text accepted by the tag field in an issue edit.
pub fn format_tags(tags: &[String]) -> String {
    tags.iter()
        .map(|tag| {
            if tag.contains(char::is_whitespace) {
                format!("\"{tag}\"")
            } else {
                tag.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[derive(Default)]
struct Issue;
impl type_safe_id::StaticType for Issue {
    const TYPE: &'static str = "issue";
}
type IssueId = type_safe_id::TypeSafeId<Issue>;

pub fn new_id() -> String {
    IssueId::new().to_string()
}

fn new_comment_id() -> String {
    rand::random::<[u8; 16]>()
        .into_iter()
        .flat_map(|b| [b >> 4, b & 15])
        .map(|n| char::from(b'z' - n))
        .collect()
}
pub fn path(id: &str) -> Option<String> {
    id.parse::<IssueId>().ok()?;
    Some(format!(".issues/{id}.md"))
}
pub fn id_from_path(p: &str) -> Option<&str> {
    let id = p.strip_prefix(".issues/")?.strip_suffix(".md")?;
    path(id)?;
    Some(id)
}
#[derive(Default, Debug)]
pub struct IssueDocument {
    pub title: String,
    pub closed: bool,
    pub author: String,
    pub created: String,
    pub tags: Vec<String>,
    pub description: String,
    pub comments: Vec<(String, String, String)>,
    extra: Vec<String>,
    body_start: usize,
    comment_starts: Vec<usize>,
    comment_ids: Vec<Option<String>>,
}
impl IssueDocument {
    pub fn parse(text: &str) -> Self {
        let mut doc = Self::default();
        let mut body = text;
        let mut comments = vec![];
        let mut lines = text.split_inclusive('\n');
        if lines.next().is_some_and(|s| s.trim_end() == "---") {
            let mut header = vec![];
            let mut pos = text.find('\n').map_or(text.len(), |n| n + 1);
            for line in lines {
                pos += line.len();
                if line.trim_end() == "---" {
                    body = &text[pos..];
                    body = body
                        .strip_prefix("\r\n")
                        .or_else(|| body.strip_prefix('\n'))
                        .unwrap_or(body);
                    for field in header {
                        let (key, value) = str::split_once(field, ':').unwrap_or(("", ""));
                        let value = value.trim();
                        match key {
                            "title" => {
                                doc.title = value
                                    .strip_prefix('\'')
                                    .and_then(|v| v.strip_suffix('\''))
                                    .map_or_else(|| value.to_owned(), |s| s.replace("''", "'"))
                            }
                            "status" => doc.closed = value.eq_ignore_ascii_case("closed"),
                            "author" => doc.author = value.into(),
                            "created" => doc.created = value.into(),
                            "tags" => {
                                doc.tags = value
                                    .split(',')
                                    .map(str::trim)
                                    .filter(|v| !v.is_empty())
                                    .map(str::to_owned)
                                    .collect()
                            }
                            "comment" => comments.push(value),
                            _ => doc.extra.push(field.into()),
                        }
                    }
                    break;
                }
                header.push(line.trim_end_matches(['\r', '\n']));
            }
        }
        doc.body_start = text[..text.len() - body.len()]
            .bytes()
            .filter(|b| *b == b'\n')
            .count()
            + 1;
        let legacy = !comments.is_empty();
        // Read the earlier byte-count format; the next save emits fenced blocks.
        for record in comments.into_iter().rev() {
            let Some((size, who)) = record.split_once(' ') else {
                continue;
            };
            let Some((date, author)) = who.split_once(" | ") else {
                continue;
            };
            let Some(at) = size
                .parse::<usize>()
                .ok()
                .and_then(|n| body.len().checked_sub(n))
            else {
                continue;
            };
            if let Some((before, comment)) = body.split_at_checked(at)
                && let Some(before) = before.strip_suffix("\n\n")
            {
                doc.comments
                    .push((author.into(), date.into(), comment.into()));
                body = before;
            }
        }
        if legacy {
            doc.comments.reverse();
            doc.description = body.into();
            let mut start = doc.body_start;
            for part in std::iter::once(&doc.description)
                .chain(doc.comments.iter().map(|c| &c.2))
                .take(doc.comments.len())
            {
                start += part.bytes().filter(|b| *b == b'\n').count() + 2;
                doc.comment_starts.push(start);
            }
        } else {
            doc.read_sections(body);
        }
        if doc.title.is_empty() {
            doc.title = body
                .lines()
                .find(|s| !s.trim().is_empty())
                .unwrap_or("Untitled issue")
                .trim_start_matches('#')
                .trim()
                .chars()
                .take(160)
                .collect();
        }
        doc
    }
    fn read_sections(&mut self, body: &str) {
        let normalized = body.replace("\r\n", "\n");
        let mut lines = normalized.split_inclusive('\n').peekable();
        let mut current = String::new();
        let mut line = self.body_start;
        let mut comment: Option<(String, String)> = None;
        while let Some(raw) = lines.next() {
            line += 1;
            let mut header = lines.clone();
            if raw.trim_end_matches('\n') == "---"
                && header
                    .next()
                    .is_some_and(|s| s.trim_end() == "type: comment")
                && let Some(author) = header.next().and_then(|s| s.strip_prefix("author:"))
                && let Some(date) = header.next().and_then(|s| s.strip_prefix("created:"))
                && let id = header
                    .next_if(|s| s.starts_with("id: "))
                    .map(|s| s[4..].trim().to_owned())
                && header.next().is_some_and(|s| s.trim_end() == "---")
            {
                if current.ends_with("\n\n") {
                    current.truncate(current.len() - 2);
                }
                let part = std::mem::take(&mut current);
                if let Some((a, d)) = comment.take() {
                    self.comments.push((a, d, part));
                } else {
                    self.description = part;
                }
                comment = Some((author.trim().into(), date.trim().into()));
                lines = header;
                line += 4 + usize::from(id.is_some());
                self.comment_ids.push(id);
                if lines.next_if_eq(&"\n").is_some() {
                    line += 1;
                }
                self.comment_starts.push(line);
            } else {
                // A literal copy of the reserved marker in user Markdown is escaped on write.
                let raw = if (current == "---\n" || current.ends_with("\n---\n"))
                    && raw.trim_start_matches('\\').trim_end_matches('\n') == "type: comment"
                {
                    raw.strip_prefix('\\').unwrap_or(raw)
                } else {
                    raw
                };
                current.push_str(raw);
            }
        }
        if let Some((a, d)) = comment {
            self.comments.push((a, d, current));
        } else {
            self.description = current;
        }
    }
    pub fn excerpt(&self, line: Option<usize>) -> (String, Option<usize>) {
        let line = line.unwrap_or(0);
        let mut start = self.body_start;
        for (i, body) in std::iter::once(&self.description)
            .chain(self.comments.iter().map(|c| &c.2))
            .enumerate()
        {
            let lines: Vec<_> = body.lines().collect();
            if let Some(at) = line.checked_sub(start)
                && at < lines.len()
            {
                return (
                    lines[at.saturating_sub(1)..(at + 2).min(lines.len())]
                        .join("\n")
                        .chars()
                        .take(600)
                        .collect(),
                    (i > 0).then_some(i),
                );
            }
            start = self.comment_starts.get(i).copied().unwrap_or(usize::MAX);
        }
        (self.description.chars().take(240).collect(), None)
    }
    pub fn edit(&mut self, title: &str, description: &str, tags: &str) -> Result<(), &'static str> {
        let title = title.trim();
        if title.is_empty() || title.chars().count() > 240 || title.chars().any(char::is_control) {
            return Err("Enter a single-line title of 1–240 characters");
        }
        let mut labels = Vec::new();
        // Quotes preserve multi-word labels in the space-separated editor.
        if tags.matches('"').count() % 2 != 0 {
            return Err("Unclosed quote in tags");
        }
        let mut values = Vec::new();
        for (index, part) in tags.split('"').enumerate() {
            if index % 2 == 0 {
                values.extend(part.split_whitespace());
            } else if !part.trim().is_empty() {
                values.push(part.trim());
            }
        }
        for value in values {
            if value.chars().count() > 64 || value.chars().any(|c| c.is_control() || c == ',') {
                return Err("Invalid tag");
            }
            if !labels
                .iter()
                .any(|v: &String| v.eq_ignore_ascii_case(value))
            {
                labels.push(value.into());
            }
        }
        self.title = title.into();
        self.description = description.into();
        self.tags = labels;
        Ok(())
    }
    pub fn comment(
        &mut self,
        author: String,
        date: String,
        body: String,
    ) -> Result<(), &'static str> {
        if body.trim().is_empty() {
            return Err("Enter a comment");
        }
        self.comment_ids.resize(self.comments.len(), None);
        self.comment_ids.push(Some(new_comment_id()));
        self.comments.push((author, date, body));
        Ok(())
    }
    pub fn edit_comment(&mut self, index: usize, body: String) -> Result<(), &'static str> {
        if body.trim().is_empty() {
            return Err("Enter a comment");
        }
        self.comments.get_mut(index).ok_or("Unknown comment")?.2 = body;
        Ok(())
    }
    /// Identify the same section in an ancestor, including documents predating IDs.
    pub fn prior_comment(&self, index: usize, prior: &Self) -> Option<usize> {
        if let Some(Some(id)) = self.comment_ids.get(index) {
            return prior
                .comment_ids
                .iter()
                .position(|v| v.as_ref() == Some(id));
        }
        let c = self.comments.get(index)?;
        let same = |p: &(String, String, String)| p.0 == c.0 && p.1 == c.1;
        if prior.comments.get(index) == Some(c) {
            return Some(index);
        }
        prior
            .comments
            .iter()
            .position(|p| p == c)
            .or_else(|| prior.comments.get(index).filter(|p| same(p)).map(|_| index))
    }
    pub fn serialize(&self) -> String {
        use std::fmt::Write as _;
        let mut out = format!(
            "---\ntitle: '{}'\nstatus: {}\n",
            self.title.replace('\'', "''"),
            if self.closed { "closed" } else { "open" }
        );
        for (k, v) in [
            ("author", &self.author),
            ("created", &self.created),
            ("tags", &self.tags.join(", ")),
        ] {
            if !v.is_empty() {
                let _ = writeln!(out, "{k}: {v}");
            }
        }
        for field in &self.extra {
            let _ = writeln!(out, "{field}");
        }
        fn append_body(out: &mut String, body: &str) {
            let mut fence = false;
            for line in body.split_inclusive('\n') {
                if fence
                    && line.trim_start_matches('\\').trim_end_matches(['\r', '\n'])
                        == "type: comment"
                {
                    out.push('\\');
                }
                out.push_str(line);
                fence = line.trim_end_matches(['\r', '\n']) == "---";
            }
        }
        out.push_str("---\n\n");
        append_body(&mut out, &self.description);
        for (i, (author, date, body)) in self.comments.iter().enumerate() {
            let _ = write!(
                out,
                "\n\n---\ntype: comment\nauthor: {author}\ncreated: {date}\n"
            );
            if let Some(Some(id)) = self.comment_ids.get(i) {
                let _ = writeln!(out, "id: {id}");
            }
            out.push_str("---\n\n");
            append_body(&mut out, body);
        }
        out
    }
    pub fn matches(&self, author: &str, status: &str, tags: &[String]) -> bool {
        self.author.to_lowercase().contains(&author.to_lowercase())
            && (status.is_empty() || status == if self.closed { "closed" } else { "open" })
            && tags
                .iter()
                .all(|tag| self.tags.iter().any(|v| v.eq_ignore_ascii_case(tag)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn issue_paths_require_issue_typeids() {
        let id = new_id();
        assert!(id.starts_with("issue_"));
        assert_eq!(id.parse::<IssueId>().unwrap().uuid().get_version_num(), 7);
        assert_eq!(id_from_path(&path(&id).unwrap()), Some(id.as_str()));
        for invalid in [
            "kkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkk",
            "user_01h5fskfskefp8qwnsyz5hj55t",
            "issue_01H5FSKFSKEFP8QWNSYZ5HJ55T",
            "issue_81h5fskfskefp8qwnsyz5hj55t",
        ] {
            assert!(id_from_path(&format!(".issues/{invalid}.md")).is_none());
        }
    }

    #[test]
    fn editing_preserves_custom_fields_and_arbitrary_comment_markdown() {
        let mut doc = IssueDocument::parse(
            "---\r\ntitle: 'Original'\r\npriority: high\r\n---\r\n\r\nOriginal body",
        );
        doc.comment(
            "Ada".into(),
            "2026-01-02".into(),
            "\n---\nstatus: open\nUnicode: α\n".into(),
        )
        .unwrap();
        doc.edit(
            "It's fixed",
            "Replacement\n",
            r#"Backend "needs review" backend"#,
        )
        .unwrap();
        doc.comment(
            "Sam".into(),
            "2026-01-03".into(),
            "An example:\n---\ntype: comment\nauthor: sample\ncreated: sample\n---\n\nEnd".into(),
        )
        .unwrap();
        doc.closed = true;
        let serialized = doc.serialize();
        let parsed = IssueDocument::parse(&serialized);
        assert!(serialized.contains("priority: high"));
        assert!(serialized.contains("---\ntype: comment\nauthor: Ada\ncreated: 2026-01-02\nid: "));
        let changed = IssueDocument::parse(
            &serialized.replace("Unicode: α", "A much longer hand-edited comment"),
        );
        assert_eq!(changed.comments.len(), 2);
        assert!(changed.comments[0].2.contains("hand-edited"));
        assert_eq!(changed.comments[1], doc.comments[1]);
        assert_eq!(parsed.title, "It's fixed");
        assert_eq!(parsed.comments, doc.comments);
        assert_eq!(parsed.description, doc.description);
        assert_eq!(parsed.tags, ["Backend", "needs review"]);
        assert!(parsed.matches("", "closed", &["backend".into()]));
        let line = serialized
            .lines()
            .position(|l| l.contains("Unicode"))
            .unwrap()
            + 1;
        assert_eq!(parsed.excerpt(Some(line)).1, Some(1));
    }
}
