use topcoat::Result;
use topcoat::context::Cx;
use topcoat::view::view;

use crate::repository::Entry;

// Classification uses directory metadata only, including for lazy tree fragments.
pub(super) async fn icon(cx: &Cx, entry: &Entry) -> Result {
    named(cx, &entry.name, entry.directory, entry.kind == "Symlink").await
}

pub(super) async fn named(cx: &Cx, name: &str, directory: bool, symlink: bool) -> Result {
    let name = name.to_ascii_lowercase();
    let ext = name.rsplit_once('.').map_or("", |(_, ext)| ext);
    let (tone, glyph, label) = if directory {
        ("folder", "M2 5h6l2 2h8v9H2z", "")
    } else if symlink {
        ("code", "M3 15v-3a4 4 0 0 1 4-4h9m-5-5 5 5-5 5", "")
    } else if name.starts_with("readme") || matches!(ext, "md" | "mdx" | "rst") {
        (
            "docs",
            "M2 4q4-1 8 1 4-2 8-1v12q-4-1-8 1-4-2-8-1z M10 5v12",
            "",
        )
    } else if name.starts_with("dockerfile")
        || matches!(
            name.as_str(),
            "makefile" | "justfile" | ".gitignore" | ".gitattributes" | ".editorconfig"
        )
        || matches!(ext, "toml" | "yaml" | "yml" | "ini" | "conf" | "cfg")
    {
        (
            "config",
            "M2 6h4m4 0h8M2 14h9m4 0h3 M6 3v6h4V3z M11 11v6h4v-6z",
            "",
        )
    } else {
        match ext {
            "rs" => ("rust", "", "Rs"),
            "js" | "jsx" | "mjs" | "cjs" => ("js", "", "JS"),
            "ts" | "tsx" | "mts" | "cts" => ("code", "", "TS"),
            "py" | "pyi" => ("code", "", "Py"),
            "go" => ("teal", "", "Go"),
            "css" | "scss" | "sass" | "less" => {
                ("config", "M7 3 5 17m9-14-2 14M3 8h14M2 13h14", "")
            }
            "json" | "jsonc" | "jsonl" => (
                "js",
                "M8 3H7q-2 0-2 3v2q0 2-2 2 2 0 2 2v2q0 3 2 3h1 M12 3h1q2 0 2 3v2q0 2 2 2-2 0-2 2v2q0 3-2 3h-1",
                "",
            ),
            "sh" | "bash" | "zsh" | "fish" | "ps1" => ("teal", "M3 5l5 5-5 5m7 0h7", ""),
            "png" | "jpg" | "jpeg" | "gif" | "webp" | "svg" | "ico" | "avif" => {
                ("config", "M2 3h16v14H2z M3 15l5-6 4 4 2-2 4 4 M14 6h.1", "")
            }
            "lock" => ("plain", "M4 8h12v9H4z M7 8V6a3 3 0 0 1 6 0v2 M10 12v2", ""),
            "html" | "htm" | "xml" | "vue" | "svelte" | "c" | "h" | "cpp" | "hpp" | "java"
            | "rb" | "kt" | "swift" | "nix" => ("code", "M6 5l-5 5 5 5m8-10 5 5-5 5M12 3 8 17", ""),
            _ => ("plain", "M4 2h8l4 4v12H4z M12 2v5h4", ""),
        }
    };
    view! { cx => <svg class=(format!("file-icon icon-{tone}")) viewBox="0 0 20 20" aria-hidden="true" focusable="false">
        if label.is_empty() { <path d=(glyph)></path> } else {
            <rect x="1" y="2" width="18" height="16" rx="3"></rect><text x="10" y="13.5" text-anchor="middle">(label)</text>
        }
    </svg> }
}
