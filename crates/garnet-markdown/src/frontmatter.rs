//! Render a fenced YAML mapping at the start of a Markdown document.
use pulldown_cmark_escape::escape_html;
use serde_yaml_ng::Value;

pub(super) fn split(text: &str) -> Option<(String, &str)> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut lines = text.split_inclusive('\n');
    let open = lines.next()?;
    if open.trim_end() != "---" {
        return None;
    }
    let mut offset = open.len();
    for line in lines {
        if matches!(line.trim_end(), "---" | "...") {
            let fields: serde_yaml_ng::Mapping =
                serde_yaml_ng::from_str(&text[open.len()..offset]).ok()?;
            if fields.is_empty() {
                return None;
            }
            let mut table =
                String::from("<table class=\"frontmatter\" aria-label=\"Frontmatter\"><thead><tr>");
            let mut row = String::from("</tr></thead><tbody><tr>");
            for (key, value) in fields {
                table.push_str("<th scope=\"col\">");
                render(&key, &mut table);
                table.push_str("</th>");
                row.push_str("<td>");
                render(&value, &mut row);
                row.push_str("</td>");
            }
            table.push_str(&row);
            table.push_str("</tr></tbody></table>");
            return Some((table, &text[offset + line.len()..]));
        }
        offset += line.len();
    }
    None
}

fn render(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::String(s) => escape_html(&mut *out, s).unwrap(),
        Value::Tagged(tag) => render(&tag.value, out),
        Value::Sequence(items) => {
            out.push_str("<ul>");
            for item in items {
                out.push_str("<li>");
                render(item, out);
                out.push_str("</li>");
            }
            out.push_str("</ul>");
        }
        Value::Mapping(fields) => {
            out.push_str("<dl>");
            for (k, v) in fields {
                out.push_str("<dt>");
                render(k, out);
                out.push_str("</dt><dd>");
                render(v, out);
                out.push_str("</dd>");
            }
            out.push_str("</dl>");
        }
    }
}

#[cfg(test)]
mod tests {
    fn markdown(text: &str) -> String {
        crate::render(text, |_, _| unreachable!())
    }

    #[test]
    fn metadata_precedes_body_and_escapes_nested_values() {
        let html = markdown(
            "---\r\ntitle: 'Notes: today'\r\nlabels: [docs, bug]\r\nauthor:\r\n  name: '<img src=x>'\r\n---\r\n# Body\n\n---\n",
        );
        assert!(html.contains("<th scope=\"col\">title</th>"));
        assert!(html.contains("<td>Notes: today</td>"));
        assert!(html.contains("<li>docs</li><li>bug</li>"));
        assert!(html.contains("&lt;img src=x&gt;") && !html.contains("<img"));
        assert!(html.find("</table>").unwrap() < html.find("<h1>Body</h1>").unwrap());
        assert!(html.contains("<hr"));
    }

    #[test]
    fn thematic_breaks_and_invalid_headers_remain_markdown() {
        for text in [
            "---\nparagraph\n---\nbody",
            "---\ntags: [broken\n---\nbody",
            "---\ntitle: unfinished",
            "intro\n\n---\nkey: value\n---",
        ] {
            assert!(!markdown(text).contains("class=\"frontmatter\""));
        }
    }
}
