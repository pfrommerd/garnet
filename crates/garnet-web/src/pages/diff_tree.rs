//! The changed paths of a comparison as a tree, in the file browser's style.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;

use jj_lib::repo_path::RepoPath;
use similar::DiffableStr as _;
use topcoat::Result;
use topcoat::context::{Cx, app_context};
use topcoat::view::view;

use super::file_icons;
use crate::highlight::{Html, Service, line_range};
use crate::repository::{Change, PatchRow};

pub(super) async fn prehighlight(
    cx: &Cx,
    changes: &[Change],
    order: &[usize],
    selected: Option<&RepoPath>,
) -> HashMap<usize, Vec<Option<Html>>> {
    let mut batch = app_context::<Service>(cx).batch();
    if !batch.has_room() {
        return HashMap::new();
    }
    let selected = selected.and_then(|path| {
        changes
            .iter()
            .position(|change| change.path.as_ref() == path)
    });
    let mut patches = Vec::new();
    for i in selected
        .into_iter()
        .chain(order.iter().copied().filter(|i| Some(*i) != selected))
    {
        if !batch.has_room() {
            break;
        }
        let change = &changes[i];
        if let Some(Ok(patch)) = &change.patch {
            let path = change.path.as_internal_file_string();
            // Parse only the sides used by the visible rows.
            let old = patch
                .rows
                .iter()
                .any(|row| matches!(row, PatchRow::Deletion(_)));
            let new = patch
                .rows
                .iter()
                .any(|row| matches!(row, PatchRow::Addition(_) | PatchRow::Context(_)));
            let old_key = old.then(|| batch.file(path, &patch.before)).flatten();
            let new_key = new.then(|| batch.file(path, &patch.after)).flatten();
            if (!old || old_key.is_some()) && (!new || new_key.is_some()) && (old || new) {
                patches.push((i, patch, old_key, new_key));
            }
        }
    }
    let mut markup = batch.resolve().await;
    patches
        .into_iter()
        .filter_map(|(i, patch, old_key, new_key)| {
            let lines = markup.attempt(selected == Some(i), |paint| {
                let old = if let Some(key) = old_key {
                    Some((paint.tokens(key)?, patch.before.tokenize_lines()))
                } else {
                    None
                };
                let new = if let Some(key) = new_key {
                    Some((paint.tokens(key)?, patch.after.tokenize_lines()))
                } else {
                    None
                };
                patch
                    .rows
                    .iter()
                    .map(|row| {
                        let (source, index, side) = match row {
                            PatchRow::Deletion(i) => (&patch.before, *i, old.as_ref()?),
                            PatchRow::Addition(i) | PatchRow::Context(i) => {
                                (&patch.after, *i, new.as_ref()?)
                            }
                            _ => return Some(None),
                        };
                        paint.paint(source, line_range(source, side.1[index]), &side.0)
                    })
                    .collect::<Option<Vec<_>>>()
            })?;
            Some((i, lines))
        })
        .collect()
}

#[derive(Debug, PartialEq)]
pub(super) enum Node<'a> {
    /// `name` spans several directories when each holds a single changed child.
    Directory {
        name: String,
        children: Vec<Node<'a>>,
    },
    File {
        name: &'a str,
        index: usize,
    },
}

/// Group paths (in any order) into directories first, then files, merging
/// chains of directories that contain nothing else that changed.
pub(super) fn build<'a>(paths: &[&'a str]) -> Vec<Node<'a>> {
    let mut items: Vec<(Vec<&'a str>, usize)> = paths
        .iter()
        .enumerate()
        .map(|(index, path)| (path.split('/').collect(), index))
        .collect();
    items.sort();
    level(&items, 0)
}

fn level<'a>(items: &[(Vec<&'a str>, usize)], depth: usize) -> Vec<Node<'a>> {
    let (mut directories, mut files) = (Vec::new(), Vec::new());
    let mut rest = items;
    while let Some((parts, index)) = rest.first() {
        let name = parts[depth];
        if parts.len() == depth + 1 {
            files.push(Node::File {
                name,
                index: *index,
            });
            rest = &rest[1..];
            continue;
        }
        let end = rest
            .iter()
            .position(|(p, _)| p.len() == depth + 1 || p[depth] != name)
            .unwrap_or(rest.len());
        let (mut name, mut children) = (name.to_owned(), level(&rest[..end], depth + 1));
        while let [Node::Directory { name: only, .. }] = children.as_slice() {
            name = format!("{name}/{only}");
            let Some(Node::Directory {
                children: inner, ..
            }) = children.pop()
            else {
                unreachable!()
            };
            children = inner;
        }
        directories.push(Node::Directory { name, children });
        rest = &rest[end..];
    }
    directories.extend(files);
    directories
}

/// File indices from top to bottom of the tree, so diffs can be listed in the same order.
pub(super) fn order(nodes: &[Node]) -> Vec<usize> {
    let mut indices = Vec::new();
    let mut pending: Vec<&Node> = nodes.iter().rev().collect();
    while let Some(node) = pending.pop() {
        match node {
            Node::Directory { children, .. } => pending.extend(children.iter().rev()),
            Node::File { index, .. } => indices.push(*index),
        }
    }
    indices
}

/// Every branch starts expanded: the tree holds only what changed.
pub(super) fn branch<'a>(
    cx: &'a Cx,
    nodes: &'a [Node<'a>],
    changes: &'a [Change],
    selected: Option<&'a RepoPath>,
    // The address of the file at this index in `changes`.
    url: &'a (dyn Fn(usize) -> String + Send + Sync),
) -> Pin<Box<dyn Future<Output = Result> + Send + 'a>> {
    Box::pin(async move {
        view! { cx => <ul class="tree-branch">for node in nodes {
            <li>match node {
                Node::Directory { name, children } => {
                    <div class="tree-row">
                        <button type="button" data-branch="" aria-expanded="true" aria-label=(format!("Toggle {name}"))>"▸"</button>
                        <span class="tree-label" title=(name)>(file_icons::named(cx, name, true, false).await?)(name)</span>
                    </div>
                    (branch(cx, children, changes, selected, url).await?)
                }
                Node::File { name, index } => {
                    let change = &changes[*index];
                    <div class="tree-row">
                        <a href=(url(*index)) title=(format!("{name} ({})", change.status.to_lowercase())) aria-current=(if selected == Some(&change.path) {"page"} else {"false"})>
                            <span class=(format!("diff-status {}", change.status.to_lowercase())) aria-hidden="true">(&change.status[..1])</span>
                            (file_icons::named(cx, name, false, false).await?)(*name)
                        </a>
                    </div>
                }
            }</li>
        }</ul> }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn outline(nodes: &[Node], depth: usize, out: &mut Vec<String>) {
        for node in nodes {
            match node {
                Node::Directory { name, children } => {
                    out.push(format!("{}{name}/", "  ".repeat(depth)));
                    outline(children, depth + 1, out);
                }
                Node::File { name, .. } => out.push(format!("{}{name}", "  ".repeat(depth))),
            }
        }
    }

    #[test]
    fn merges_single_child_directories_and_lists_directories_first() {
        let mut lines = Vec::new();
        outline(&build(&["src/foo/bar/baz.rs"]), 0, &mut lines);
        assert_eq!(lines, ["src/foo/bar/", "  baz.rs"]);

        let mut lines = Vec::new();
        let paths = [
            "README.md",
            "src/foo/qux.rs",
            "src/foo/bar/baz.rs",
            "docs/a/b/c.md",
            "docs/a/b/d.md",
            "src-old",
        ];
        let nodes = build(&paths);
        outline(&nodes, 0, &mut lines);
        assert_eq!(
            lines,
            [
                "docs/a/b/",
                "  c.md",
                "  d.md",
                "src/foo/",
                "  bar/",
                "    baz.rs",
                "  qux.rs",
                "README.md",
                "src-old",
            ]
        );
        let ordered: Vec<_> = order(&nodes)
            .into_iter()
            .map(|index| paths[index])
            .collect();
        assert_eq!(
            ordered,
            [
                "docs/a/b/c.md",
                "docs/a/b/d.md",
                "src/foo/bar/baz.rs",
                "src/foo/qux.rs",
                "README.md",
                "src-old",
            ]
        );
        // Leaves point back at the caller's list.
        let Node::File { index, .. } = &nodes[2] else {
            panic!()
        };
        assert_eq!(paths[*index], "README.md");
    }
}
