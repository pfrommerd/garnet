use jj_lib::commit::Commit;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo_path::{RepoPath, RepoPathBuf};
use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd, html};
use topcoat::Result;
use topcoat::context::{Cx, app_context};
use topcoat::router::error::{bad_request, not_found};
use topcoat::router::request::uri;
use topcoat::router::{page, path_param};
use topcoat::view::{NodeViewParts, PartsWriter, View, attributes, view};
use url::form_urlencoded;

use crate::components::{badge, button};
use crate::repository::{
    self, Content, HISTORY_LENGTH, Repository, Revision, date, parse_path, short,
};

pub(crate) struct Title(pub String);

path_param!(id);

#[page("/")]
pub(crate) async fn home(cx: &Cx) -> Result {
    let source = app_context::<Repository>(cx);
    let requested_op = query(cx, "op");
    let requested_ref = query(cx, "ref");
    let op = if let Some(op) = &requested_op {
        op.clone()
    } else {
        let heads = source.heads().await?;
        match heads.as_slice() {
            [] => return shell(cx, "Code", None, None, view! {
                <section class="panel message"><h2>"No operation head found"</h2>
                    <p>"The repository may be updating. Try reloading this page."</p></section>
            }?).await,
            [head] => head.hex(),
            _ => return shell(cx, "Code", None, None, view! {
                <section class="panel message"><h2>"Choose an operation head"</h2>
                    <p>"Multiple operation heads are recorded. Browsing does not reconcile them."</p>
                    <ul>
                        for head in heads {
                            <li><a href=(link("/", &[("op", &head.hex())]))><code>(head.hex())</code></a></li>
                        }
                    </ul>
                </section>
            }?).await,
        }
    };
    let repo = source.load(&op).await?;
    let revisions = source.revisions(&repo);
    let selected = match &requested_ref {
        Some(key) => Some(
            revisions
                .iter()
                .find(|rev| &rev.key == key)
                .ok_or_else(not_found)?,
        ),
        None => revisions.first(),
    };
    let Some(selected) = selected else {
        return shell(
            cx,
            "Code",
            None,
            None,
            view! {
                <section class="panel message">"No revisions to browse."</section>
            }?,
        )
        .await;
    };
    let commit = source.commit(&selected.id.hex()).await?;
    let links = Links {
        id: commit.id().hex(),
        op: repo.op_id().hex(),
    };
    let snapshot = date(repo.operation().metadata().time.end, "%Y-%m-%d %H:%M %:z");
    let content = browse(cx, &commit, RepoPath::root(), &links).await?;
    let selector = revision_picker(cx, &revisions, selected, requested_op.as_deref()).await?;
    let body = view! {
        <div class="toolbar">
            (selector)
            <span class="muted">"Recorded " (snapshot)</span>
        </div>
        (content)
    }?;
    let code_url = link(
        "/",
        &[
            ("op", requested_op.as_deref().unwrap_or_default()),
            ("ref", requested_ref.as_deref().unwrap_or_default()),
        ],
    );
    shell(cx, "Code", Some(&links), Some(&code_url), body).await
}

async fn revision_picker(
    cx: &Cx,
    revisions: &[Revision],
    selected: &Revision,
    op: Option<&str>,
) -> Result {
    view! { cx =>
        <form method="get" action="/" class="revision-picker">
            if let Some(op) = op { <input type="hidden" name="op" value=(op)> }
            <label for="revision">"Revision"</label>
            <select id="revision" name="ref">
                for revision in revisions {
                    <option value=(&revision.key) selected=(revision.key == selected.key)>(&revision.label)</option>
                }
            </select>
            button(attrs: attributes! { cx => type="submit" }, "Browse")
        </form>
    }
}

#[page("/tree/{id}")]
pub(crate) async fn tree(cx: &Cx) -> Result {
    let commit = app_context::<Repository>(cx)
        .commit(path_param::<Id>(cx))
        .await?;
    let links = Links {
        id: commit.id().hex(),
        op: query(cx, "op").unwrap_or_default(),
    };
    let path = parse_path(query(cx, "path").unwrap_or_default())?;
    let body = browse(cx, &commit, &path, &links).await?;
    shell(cx, "Code", Some(&links), None, body).await
}

async fn browse(cx: &Cx, commit: &Commit, path: &RepoPath, links: &Links) -> Result {
    let crumbs = breadcrumbs(cx, links, path).await?;
    let content = match repository::content(commit, path).await? {
        Content::Directory(entries) => {
            let mut readme = None;
            if let Some(entry) = entries
                .iter()
                .find(|entry| entry.name.eq_ignore_ascii_case("readme.md"))
                .or_else(|| {
                    entries.iter().find(|entry| {
                        entry.name.eq_ignore_ascii_case("readme")
                            || entry.name.eq_ignore_ascii_case("readme.txt")
                    })
                })
                && entry.kind == "File"
                && let Content::Text(text) = repository::content(commit, &entry.path).await?
            {
                readme = Some((
                    &entry.name,
                    if entry.name.eq_ignore_ascii_case("readme.md") {
                        let safe_html = markdown(&text);
                        view! { cx => (safe_html) }?
                    } else {
                        view! { cx => <pre>(text)</pre> }?
                    },
                ));
            }
            view! { cx =>
                <section class="panel" aria-label="Directory contents">
                    <div class="panel-heading commit-summary">
                        <a href=(links.commit(&links.id, None, None))>(summary(commit))</a>
                        <a class="mono muted" href=(links.commit(&links.id, None, None))>(short(&links.id))</a>
                    </div>
                    if entries.is_empty() { <p class="message muted">"This directory is empty."</p> }
                    <ul class="file-list">
                        if let Some(parent) = path.parent() {
                            <li><a href=(links.tree(parent)) aria-label="Parent directory">".."</a></li>
                        }
                        for entry in &entries {
                            <li>
                                <a href=(links.tree(&entry.path))>
                                    <span class=(if entry.directory { "file-icon folder" } else { "file-icon" }) aria-hidden="true"></span>
                                    (&entry.name)
                                </a>
                                <span class="muted">(entry.kind)</span>
                            </li>
                        }
                    </ul>
                </section>
                if let Some((name, rendered)) = readme {
                    <section class="panel readme"><h2 class="panel-heading">(name)</h2>
                        <div class="prose">(rendered)</div>
                    </section>
                }
            }?
        }
        Content::Text(text) => {
            const LINE_LIMIT: usize = 10_000;
            let line_count = text.lines().count();
            view! { cx =>
                <section class="panel">
                    <div class="panel-heading">"Source · " (line_count) " lines"</div>
                    <div class="source" tabindex="0" aria-label="Source code">
                        <ol>
                            for (index, line) in text.lines().take(LINE_LIMIT).enumerate() {
                                let anchor = format!("L{}", index + 1);
                                <li id=(&anchor)><a class="line-number" href=(format!("#{anchor}"))>(index + 1)</a><code>(line)</code></li>
                            }
                        </ol>
                    </div>
                    if line_count > LINE_LIMIT {
                        <p class="message muted">"Showing the first " (LINE_LIMIT) " lines."</p>
                    }
                </section>
            }?
        }
        Content::Symlink(target) => {
            view! { cx => <div class="panel message">"Symlink → " <code>(target)</code></div> }?
        }
        Content::Submodule(id) => {
            view! { cx => <div class="panel message">"Submodule commit " <code>(id)</code></div> }?
        }
        Content::Unavailable(message) => {
            view! { cx => <div class="panel message">(message)</div> }?
        }
    };
    view! { cx => (crumbs) (content) }
}

#[page("/history/{id}")]
pub(crate) async fn history(cx: &Cx) -> Result {
    let source = app_context::<Repository>(cx);
    let start = source.commit(path_param::<Id>(cx)).await?;
    let op = query(cx, "op");
    let repo = match op {
        Some(op) if !op.is_empty() => source.load(&op).await?,
        _ => {
            let heads = source.heads().await?;
            match heads.as_slice() {
                [head] => source.load(&head.hex()).await?,
                _ => return Err(bad_request("Select an operation on the Code page first").into()),
            }
        }
    };
    let offset = query(cx, "offset")
        .map_or(Ok(0), |offset| offset.parse::<usize>())
        .ok()
        .filter(|offset| *offset <= 10_000)
        .ok_or_else(|| bad_request("Invalid history offset"))?;
    let mut commits = repository::history(&repo, start.id(), offset).await?;
    let more = commits.len() > HISTORY_LENGTH && offset + HISTORY_LENGTH <= 10_000;
    commits.truncate(HISTORY_LENGTH);
    let links = Links {
        id: start.id().hex(),
        op: repo.op_id().hex(),
    };
    let revisions = source.revisions(&repo);
    let body = view! {
        <h2>"Commit history"</h2>
        <section class="panel">
            <ul class="history-list">
                for commit in &commits {
                    let id = commit.id().hex();
                    let change_id = commit.change_id().reverse_hex();
                    <li>
                        <div class="history-detail">
                            <a class="summary" href=(links.commit(&id, None, None))>(summary(commit))</a>
                            for rev in revisions.iter().filter(|rev| rev.id == *commit.id()) {
                                badge((&rev.label))
                            }
                            <div class="muted">(&commit.author().name) " · " (date(commit.author().timestamp, "%Y-%m-%d"))</div>
                        </div>
                        <div class="ids mono">
                            <a href=(links.commit(&id, None, None)) title=(&id)>(short(&id))</a>
                            <span class="muted" title=(&change_id)>"change " (short(&change_id))</span>
                        </div>
                    </li>
                }
            </ul>
            if commits.is_empty() { <p class="message muted">"No more commits."</p> }
        </section>
        <div class="pagination">
            if offset > 0 { <a class="button" href=(links.history(offset.saturating_sub(HISTORY_LENGTH)))>"Newer"</a> }
            if more { <a class="button" href=(links.history(offset + HISTORY_LENGTH))>"Older"</a> }
        </div>
    }?;
    shell(cx, "History", Some(&links), None, body).await
}

#[page("/commit/{id}")]
pub(crate) async fn commit_page(cx: &Cx) -> Result {
    let source = app_context::<Repository>(cx);
    let commit = source.commit(path_param::<Id>(cx)).await?;
    let id = commit.id().hex();
    let change_id = commit.change_id().reverse_hex();
    let links = Links {
        id: id.clone(),
        op: query(cx, "op").unwrap_or_default(),
    };
    let parents = commit.parent_ids();
    let parent = match query(cx, "parent") {
        Some(parent) => Some(
            parents
                .iter()
                .find(|id| id.hex() == parent)
                .ok_or_else(not_found)?
                .hex(),
        ),
        None => parents.first().map(|id| id.hex()),
    };
    let base = match &parent {
        Some(parent) => Some(source.commit(parent).await?),
        None => None,
    };
    let selected = query(cx, "path").map(parse_path).transpose()?;
    let changes = repository::changes(&commit, base.as_ref(), selected.as_deref()).await?;
    let body = view! {
        <section class="panel commit-detail">
            <div class="panel-heading"><h2>"Commit " <code>(short(&id))</code></h2></div>
            <pre>(if commit.description().is_empty() { "(No description)" } else { commit.description() })</pre>
            <div class="commit-meta">
                <div><strong>(&commit.author().name)</strong> " · " (date(commit.author().timestamp, "%Y-%m-%d %H:%M %:z"))</div>
                <div class="mono muted" title=(&id)>"commit " (short(&id)) " · " <span title=(&change_id)>"change " (short(&change_id))</span></div>
            </div>
        </section>
        <div class="toolbar changes-heading">
            <h2>"Changed files"</h2>
            if let Some(parent) = &parent {
                <span class="muted">"Comparing against parent " <a class="mono" href=(links.commit(parent, None, None))>(short(parent))</a></span>
            }
        </div>
        if parents.len() > 1 {
            <div class="toolbar parent-picker"><span class="muted">"Choose parent:"</span>
                for parent_id in parents {
                    let hex = parent_id.hex();
                    <a class="button mono" aria-current=(if parent.as_ref() == Some(&hex) { "true" } else { "false" })
                        href=(links.commit(&id, None, Some(&hex)))>(short(&hex))</a>
                }
            </div>
        }
        <section class="panel">
            if changes.files.is_empty() { <p class="message muted">"No file changes."</p> }
            <ul class="file-list">
                for change in &changes.files {
                    let active = changes.patch.as_ref().is_some_and(|(path, _)| *path == change.path);
                    <li class=(if active { "selected" } else { "" })>
                        <a class="mono" href=(links.commit(&id, Some(&change.path), parent.as_deref()))>(change.path.as_internal_file_string())</a>
                        badge((change.status))
                    </li>
                }
            </ul>
            if changes.truncated { <p class="message muted">"Only the first 250 changed files are shown."</p> }
        </section>
        if let Some((path, patch)) = &changes.patch {
            <section class="panel patch">
                <h3 class="panel-heading mono">(path.as_internal_file_string())</h3>
                match patch {
                    Ok(patch) => {
                        <div class="patch-lines mono" tabindex="0" aria-label="Unified diff">
                            for line in patch.lines() {
                                <div class=(patch_class(line))>(line)</div>
                            }
                        </div>
                    }
                    Err(message) => { <p class="message muted">(*message)</p> }
                }
            </section>
        }
    }?;
    shell(cx, "Commit", Some(&links), None, body).await
}

async fn shell(
    cx: &Cx,
    page: &str,
    links: Option<&Links>,
    code_override: Option<&str>,
    body: View,
) -> Result {
    let title = &app_context::<Title>(cx).0;
    let workspace = app_context::<Repository>(cx).workspace.is_some();
    let code_url = code_override
        .map(str::to_owned)
        .or_else(|| links.map(|links| links.tree(RepoPath::root())))
        .unwrap_or_else(|| "/".to_owned());
    view! { cx =>
        <!DOCTYPE html>
        <html lang="en">
            <head>
                <meta charset="utf-8">
                <meta name="viewport" content="width=device-width, initial-scale=1">
                <title>(title) " · " (page)</title>
                <link rel="stylesheet" href="/styles.css">
            </head>
            <body>
                <header class="site-header">
                    <div class="header-inner">
                        <div class="repo-heading">
                            <a href="/" class="repo-name">(title)</a>
                            badge((if workspace { "Workspace" } else { "Repository" }))
                            <span class="muted read-only">"Read-only"</span>
                        </div>
                        <nav aria-label="Repository">
                            <a href=(&code_url) aria-current=(if page == "Code" { "page" } else { "false" })>"Code"</a>
                            if let Some(links) = links {
                                <a href=(links.history(0)) aria-current=(if page == "History" { "page" } else { "false" })>"History"</a>
                                if page == "Commit" { <a href=(links.commit(&links.id, None, None)) aria-current="page">"Commit"</a> }
                            }
                        </nav>
                    </div>
                </header>
                <main>(body)</main>
            </body>
        </html>
    }
}

async fn breadcrumbs(cx: &Cx, links: &Links, path: &RepoPath) -> Result {
    let mut parts = Vec::new();
    let mut current = RepoPathBuf::root();
    for component in path.components() {
        current = current.join(component);
        parts.push((component.as_internal_str(), links.tree(&current)));
    }
    view! { cx =>
        <div class="toolbar path-bar">
            <div aria-label="Repository path">
                <a href=(links.tree(RepoPath::root()))>"Files"</a>
                for (name, url) in &parts {
                    <span class="muted">" / "</span><a href=(url)>(name)</a>
                }
            </div>
            <a class="mono muted" title=(&links.id) href=(links.commit(&links.id, None, None))>(short(&links.id))</a>
        </div>
    }
}

struct Links {
    id: String,
    op: String,
}

impl Links {
    fn tree(&self, path: &RepoPath) -> String {
        link(
            &format!("/tree/{}", self.id),
            &[("op", &self.op), ("path", path.as_internal_file_string())],
        )
    }

    fn history(&self, offset: usize) -> String {
        let offset = if offset == 0 {
            String::new()
        } else {
            offset.to_string()
        };
        link(
            &format!("/history/{}", self.id),
            &[("op", &self.op), ("offset", &offset)],
        )
    }

    fn commit(&self, id: &str, path: Option<&RepoPath>, parent: Option<&str>) -> String {
        link(
            &format!("/commit/{id}"),
            &[
                ("op", &self.op),
                ("path", path.map_or("", RepoPath::as_internal_file_string)),
                ("parent", parent.unwrap_or_default()),
            ],
        )
    }
}

fn link(path: &str, pairs: &[(&str, &str)]) -> String {
    let query = form_urlencoded::Serializer::new(String::new())
        .extend_pairs(pairs.iter().copied().filter(|(_, value)| !value.is_empty()))
        .finish();
    if query.is_empty() {
        path.to_owned()
    } else {
        format!("{path}?{query}")
    }
}

fn query(cx: &Cx, name: &str) -> Option<String> {
    form_urlencoded::parse(uri(cx).query()?.as_bytes())
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
}

fn summary(commit: &Commit) -> &str {
    commit
        .description()
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("(No description)")
}

fn patch_class(line: &str) -> &'static str {
    match line.as_bytes().first() {
        Some(b'+') => "addition",
        Some(b'-') => "deletion",
        Some(b'@') => "hunk",
        _ => "context",
    }
}

struct SafeMarkdown(String);

impl NodeViewParts for SafeMarkdown {
    fn into_view_parts(self, _cx: &Cx, parts: &mut PartsWriter<'_>) {
        parts.push_string_unescaped(self.0);
    }
}

fn markdown(text: &str) -> SafeMarkdown {
    let parser = Parser::new_ext(text, Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH)
        .filter_map(|event| match event {
            Event::Html(raw) | Event::InlineHtml(raw) => Some(Event::Text(raw)),
            // README content cannot embed resources or supply arbitrary hrefs.
            Event::Start(Tag::Image { .. } | Tag::Link { .. })
            | Event::End(TagEnd::Image | TagEnd::Link) => None,
            other => Some(other),
        });
    let mut output = String::new();
    html::push_html(&mut output, parser);
    SafeMarkdown(output)
}
