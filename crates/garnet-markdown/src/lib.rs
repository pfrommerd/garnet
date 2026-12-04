//! The same Markdown renderer for saved pages and local draft previews.
mod frontmatter;
#[cfg(target_arch = "wasm32")]
mod wasm;

use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd, html};

/// Readable without JavaScript. The browser can enhance labeled blocks later.
pub fn plain_fence(info: &str, code: &str) -> String {
    use pulldown_cmark_escape::escape_html;
    let lang = info.trim().split([' ', '\t', ',']).next().unwrap_or("");
    let mut html = String::from("<pre><code");
    if !lang.is_empty() {
        html.push_str(" data-fence-language=\"");
        escape_html(&mut html, lang).unwrap();
        html.push('"');
    }
    html.push('>');
    escape_html(&mut html, code).unwrap();
    html.push_str("</code></pre>\n");
    html
}

/// `fence` supplies trusted HTML for a fenced code block.
pub fn render(text: &str, mut fence: impl FnMut(&str, &str) -> String) -> String {
    let (mut output, text) = frontmatter::split(text).unwrap_or_else(|| (String::new(), text));
    let mut parser = Parser::new_ext(
        text,
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS,
    )
    .filter_map(|event| match event {
        Event::Html(raw) | Event::InlineHtml(raw) => Some(Event::Text(raw)),
        // Drafts and saved pages cannot embed resources or supply arbitrary hrefs.
        Event::Start(Tag::Image { .. } | Tag::Link { .. })
        | Event::End(TagEnd::Image | TagEnd::Link) => None,
        other => Some(other),
    });
    let rendered = std::iter::from_fn(|| match parser.next()? {
        Event::Start(Tag::CodeBlock(pulldown_cmark::CodeBlockKind::Fenced(info))) => {
            let mut code = String::new();
            for event in parser.by_ref() {
                match event {
                    Event::Text(chunk) => code.push_str(&chunk),
                    Event::End(TagEnd::CodeBlock) => break,
                    _ => (),
                }
            }
            Some(Event::Html(fence(&info, &code).into()))
        }
        other => Some(other),
    });
    html::push_html(&mut output, rendered);
    output
}
