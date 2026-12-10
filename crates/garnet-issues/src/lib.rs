//! Issues and their comments are separate Markdown files with leading frontmatter.
//! Each thread lives in `.issues/<issue-id>/`, with its description in `info.md`.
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

#[derive(Default)]
struct CommentType;
impl type_safe_id::StaticType for CommentType {
    const TYPE: &'static str = "comment";
}
type CommentId = type_safe_id::TypeSafeId<CommentType>;

const INFO_FILE: &str = "info.md";

pub fn path(id: &str) -> Option<String> {
    id.parse::<IssueId>().ok()?;
    Some(format!(".issues/{id}/{INFO_FILE}"))
}
pub fn id_from_path(p: &str) -> Option<&str> {
    let (id, name) = p.strip_prefix(".issues/")?.split_once('/')?;
    id.parse::<IssueId>().ok()?;
    if name != INFO_FILE {
        name.strip_suffix(".md")?.parse::<CommentId>().ok()?;
    }
    Some(id)
}

/// Split only a complete, leading frontmatter block. Everything else is literal Markdown.
fn frontmatter(text: &str) -> (&str, &str) {
    let mut lines = text.split_inclusive('\n');
    if let Some(open) = lines.next().filter(|l| l.trim_end() == "---") {
        let mut pos = open.len();
        for line in lines {
            if line.trim_end() == "---" {
                let body = &text[pos + line.len()..];
                return (
                    &text[open.len()..pos],
                    body.strip_prefix("\r\n")
                        .or_else(|| body.strip_prefix('\n'))
                        .unwrap_or(body),
                );
            }
            pos += line.len();
        }
    }
    ("", text)
}

#[derive(Debug)]
pub struct Comment {
    pub id: String,
    pub author: String,
    pub created: String,
    pub body: String,
    header: String,
}
impl Comment {
    fn parse(id: String, text: &str) -> Self {
        let (header, body) = frontmatter(text);
        let field = |key: &str| {
            header
                .lines()
                .filter_map(|line| line.split_once(':'))
                .find(|(k, _)| *k == key)
                .map_or("", |(_, v)| v.trim())
                .to_owned()
        };
        Self {
            id,
            author: field("author"),
            created: field("created"),
            body: body.into(),
            header: text[..text.len() - body.len()].into(),
        }
    }
    fn serialize(&self) -> String {
        format!("{}{}", self.header, self.body)
    }
}
#[derive(Default, Debug)]
pub struct IssueDocument {
    pub title: String,
    pub closed: bool,
    pub author: String,
    pub created: String,
    pub tags: Vec<String>,
    pub description: String,
    pub comments: Vec<Comment>,
    extra: Vec<String>,
    body_start: usize,
}
impl IssueDocument {
    pub fn parse(text: &str) -> Self {
        let mut doc = Self::default();
        let (header, body) = frontmatter(text);
        for field in header.lines() {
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
                _ => doc.extra.push(field.into()),
            }
        }
        doc.body_start = text[..text.len() - body.len()]
            .bytes()
            .filter(|b| *b == b'\n')
            .count()
            + 1;
        doc.description = body.into();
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
    pub fn excerpt(&self, path: &str, line: Option<usize>) -> (String, Option<usize>) {
        let comment = self.comments.iter().enumerate().find(|(_, c)| {
            path.rsplit('/').next().and_then(|n| n.strip_suffix(".md")) == Some(c.id.as_str())
        });
        let (body, start, index) = match comment {
            Some((i, c)) => (
                &c.body,
                c.header.bytes().filter(|b| *b == b'\n').count() + 1,
                Some(i + 1),
            ),
            None => (&self.description, self.body_start, None),
        };
        let lines: Vec<_> = body.lines().collect();
        let snippet = if let Some(at) = line
            .and_then(|n| n.checked_sub(start))
            .filter(|n| *n < lines.len())
        {
            lines[at.saturating_sub(1)..(at + 2).min(lines.len())]
                .join("\n")
                .chars()
                .take(600)
                .collect()
        } else {
            body.chars().take(240).collect()
        };
        (snippet, index)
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
        out.push_str("---\n\n");
        out.push_str(&self.description);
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
        let info = format!(".issues/{id}/info.md");
        assert_eq!(path(&id).as_deref(), Some(info.as_str()));
        assert_eq!(id_from_path(&info), Some(id.as_str()));
        assert!(id_from_path(&format!(".issues/{id}.md")).is_none());
        assert!(id_from_path(&format!(".issues/{id}/nested/info.md")).is_none());
        assert!(id_from_path(&format!(".issues/{id}/notes.md")).is_none());
        for invalid in [
            "kkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkk",
            "user_01h5fskfskefp8qwnsyz5hj55t",
            "issue_01H5FSKFSKEFP8QWNSYZ5HJ55T",
            "issue_81h5fskfskefp8qwnsyz5hj55t",
        ] {
            assert!(path(invalid).is_none());
            assert!(id_from_path(&format!(".issues/{invalid}/info.md")).is_none());
        }
    }

    #[test]
    fn editing_preserves_custom_fields_and_arbitrary_comment_markdown() {
        let mut doc = IssueDocument::parse(
            "---\r\ntitle: 'Original'\r\npriority: high\r\n---\r\n\r\nOriginal body",
        );
        let body =
            "Example:\n---\ntype: comment\nauthor: sample\ncreated: today\n---\n\nLiteral text";
        doc.edit("It's fixed", body, r#"Backend "needs review" backend"#)
            .unwrap();
        let serialized = doc.serialize();
        assert!(serialized.contains("priority: high"));
        let parsed = IssueDocument::parse(&serialized);
        assert_eq!(parsed.description, body);
        assert!(parsed.comments.is_empty());
        assert_eq!(parsed.tags, ["Backend", "needs review"]);
        let id = CommentId::new().to_string();
        let issue = new_id();
        assert_eq!(
            id_from_path(&format!(".issues/{issue}/{id}.md")),
            Some(issue.as_str())
        );
        let text = format!("---\nauthor: Ada\ncustom: field\n---\n\n{body}");
        let comment = Comment::parse(id, &text);
        assert_eq!(comment.body, body);
        assert_eq!(comment.serialize(), text);
    }
}
