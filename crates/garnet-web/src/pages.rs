mod issue_history;
mod issue_ui;

use jj_lib::commit::Commit;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo_path::{RepoPath, RepoPathBuf};
use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd, html};
use topcoat::Result;
use topcoat::context::{Cx, app_context};
use topcoat::router::error::{bad_request, not_found};
use topcoat::router::request::uri;
use topcoat::router::{page, path_param};
use topcoat::view::{NodeViewParts, PartsWriter, View, view};
use url::form_urlencoded;

use crate::components::{badge, button};
use crate::repository::{
    self, Content, HISTORY_LENGTH, Revision, Selection, Sources, date, parse_path, short,
};
use topcoat::view::attributes;

async fn selection(cx: &Cx) -> Result<Selection> {
    app_context::<Sources>(cx)
        .select(query(cx, "workspace"))
        .await
}

path_param!(id);

#[page("/")]
pub(crate) async fn home(cx: &Cx) -> Result {
    let scope = selection(cx).await?;
    let source = &scope.source;
    let requested_op = query(cx, "op");
    let requested_ref = query(cx, "ref");
    let op = if let Some(op) = &requested_op {
        op.clone()
    } else {
        let heads = source.heads().await?;
        match heads.as_slice() {
            [] => return shell(cx, &scope, &[], "Code", None, None, view! {
                <section class="panel message"><h2>"No operation head found"</h2>
                    <p>"The repository may be updating. Try reloading this page."</p></section>
            }?).await,
            [head] => head.hex(),
            _ => return shell(cx, &scope, &[], "Code", None, None, view! {
                <section class="panel message"><h2>"Choose an operation head"</h2>
                    <p>"Multiple operation heads are recorded. Browsing does not reconcile them."</p>
                    <ul>
                        for head in heads {
                            <li><a href=(link("/", &[("workspace",&scope.key),("op", &head.hex())]))><code>(head.hex())</code></a></li>
                        }
                    </ul>
                </section>
            }?).await,
        }
    };
    let repo = source.load(&op).await?;
    let mut revisions = source.revisions(&repo);
    if let Some(key) = &requested_ref
        && !revisions.iter().any(|r| r.key == *key)
    {
        let commit = source.commit(key).await?;
        revisions.push(Revision::new(
            key,
            &format!("Commit {}", short(key)),
            commit.id(),
            8,
        ));
    }
    let selected = match &requested_ref {
        Some(key) => Some(
            revisions
                .iter()
                .find(|rev| &rev.key == key)
                .ok_or_else(not_found)?,
        ),
        None => revisions.iter().find(|rev| rev.key == source.default_ref()),
    };
    let Some(selected) = selected else {
        return shell(
            cx,
            &scope,
            &revisions,
            "Code",
            None,
            None,
            view! {
                <section class="panel message">"No resolved default revision (" (source.default_ref()) "). Choose a bookmark to browse."</section>
            }?,
        )
        .await;
    };
    let commit = source.commit(&selected.id.hex()).await?;
    let links = Links {
        workspace: scope.key.clone(),
        reference: query(cx, "ref").unwrap_or_default(),
        id: commit.id().hex(),
        op: repo.op_id().hex(),
    };
    let snapshot = date(repo.operation().metadata().time.end, "%Y-%m-%d %H:%M %:z");
    let content = browse(cx, &commit, RepoPath::root(), &links).await?;
    let body = view! {
        <div class="toolbar">
            <span class="muted">"Recorded " (snapshot)</span>
        </div>
        (content)
    }?;
    let code_url = link(
        "/",
        &[
            ("workspace", &scope.key),
            ("op", requested_op.as_deref().unwrap_or_default()),
            ("ref", requested_ref.as_deref().unwrap_or_default()),
        ],
    );
    shell(
        cx,
        &scope,
        &revisions,
        "Code",
        Some(&links),
        Some(&code_url),
        body,
    )
    .await
}

#[page("/issues")]
pub(crate) async fn issues(cx: &Cx) -> Result {
    let selected = selection(cx).await?;
    let source = &selected.source;
    let heads = source.heads().await?;
    let [op] = heads.as_slice() else {
        return Err(bad_request("issues require a single operation head").into());
    };
    let repo = source.load(&op.hex()).await?;
    let revisions = source.revisions(&repo);
    let reference = query(cx, "ref").unwrap_or_else(|| source.default_ref().into());
    let id = if reference == source.default_ref() {
        match source.workspace.default_commit(repo.view().store_view()) {
            Ok(id) => id.hex(),
            Err(error) => return shell(cx, &selected, &revisions, "Issues", None, None, view! {
                <section class="panel message">(error.to_string()) ". Choose a bookmark to browse issues."</section>
            }?).await,
        }
    } else {
        revisions
            .iter()
            .find(|r| r.key == reference)
            .map_or_else(|| reference.clone(), |r| r.id.hex())
    };
    let commit = source.commit(&id).await?;
    let links = Links {
        workspace: selected.key.clone(),
        reference,
        id,
        op: op.hex(),
    };
    let body = issue_ui::page(cx, &commit, &links).await?;
    if query(cx, "fragment").is_some() {
        return Ok(body);
    }
    shell(
        cx,
        &selected,
        &revisions,
        "Issues",
        Some(&links),
        None,
        body,
    )
    .await
}
#[derive(serde::Deserialize)]
pub(crate) struct IssueForm {
    workspace: String,
    id: String,
    base: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    markdown: String,
    #[serde(default)]
    tags: String,
    #[serde(default)]
    reference: String,
    #[serde(default)]
    action: String,
    comment_index: Option<usize>,
}
use topcoat::router::{Body, content::Form, response::Response, route};
#[route(POST "/issues")]
pub(crate) async fn save_issue(cx: &Cx, Form(form): Form<IssueForm>) -> Result<Response> {
    if !topcoat::router::request::headers(cx).contains_key("origin") {
        return Err(topcoat::router::error::forbidden().into());
    }
    let sources = app_context::<Sources>(cx);
    let scope = sources.select(Some(form.workspace.clone())).await?;
    let create = form.action == "create";
    let delete = form.action == "delete";
    let id = if create {
        garnet_issues::new_id()
    } else {
        form.id
    };
    let path = garnet_issues::path(&id).ok_or_else(|| bad_request("Invalid issue ID"))?;
    let mut doc = if create {
        garnet_issues::IssueDocument::default()
    } else {
        issue_ui::document(&scope.source.commit(&form.base).await?, &id).await?
    };
    let settings = scope.source.loader.settings();
    let author =
        format!("{} <{}>", settings.user_name(), settings.user_email()).replace(['\r', '\n'], " ");
    let now = date(jj_lib::backend::Timestamp::now(), "%Y-%m-%d %H:%M %:z");
    match form.action.as_str() {
        "create" | "edit" => {
            doc.edit(&form.title, &form.markdown, &form.tags)
                .map_err(bad_request)?;
            if create {
                doc.author = author;
                doc.created = now;
            }
        }
        "edit-comment" => doc
            .edit_comment(
                form.comment_index
                    .ok_or_else(|| bad_request("Missing comment"))?,
                form.markdown,
            )
            .map_err(bad_request)?,
        "close" => doc.closed = true,
        "reopen" => doc.closed = false,
        "delete" => {}
        "comment" => doc
            .comment(author, now, form.markdown)
            .map_err(bad_request)?,
        _ => return Err(bad_request("Unknown issue action").into()),
    }
    let reference = if form.reference.is_empty() {
        scope.source.default_ref()
    } else {
        &form.reference
    };
    let saved = sources
        .edit_file(
            repository::workspace_id(&form.workspace)?,
            garnet_repo::file_edit::FileEdit {
                path,
                create,
                base: form.base,
                reference: reference.into(),
                delete,
                content: doc.serialize(),
            },
        )
        .await?;
    let target = if reference == "@" || reference.starts_with("local:") {
        reference
    } else {
        &saved.commit
    };
    Ok(Response::builder()
        .status(303)
        .header(
            "location",
            link(
                "/issues",
                &[
                    ("workspace", &form.workspace),
                    ("ref", target),
                    ("id", if delete { "" } else { &id }),
                ],
            ),
        )
        .body(Body::empty())?)
}

async fn highlighted(cx: &Cx, text: &str, pattern: Option<&regex::Regex>) -> Result {
    let mut chunks = Vec::new();
    let mut end = 0;
    if let Some(pattern) = pattern {
        for m in pattern.find_iter(text).filter(|m| !m.is_empty()) {
            chunks.push((&text[end..m.start()], m.as_str()));
            end = m.end();
        }
    }
    view! {cx => for (before,hit) in chunks {(before)<mark>(hit)</mark>} (&text[end..])}
}
#[page("/search")]
pub(crate) async fn search(cx: &Cx) -> Result {
    use futures::StreamExt as _;
    use garnet_repo::search::*;
    let selected = selection(cx).await?;
    let workspace = app_context::<Sources>(cx).workspace(&selected.key).await?;
    let legacy_mode = query(cx, "mode").unwrap_or_default();
    let text = query(cx, "q").unwrap_or_default();
    let mut parsed = crate::search_input::Query::parse(&text);
    if parsed.get("type").is_empty() {
        if let Some(t) = match legacy_mode.as_str() {
            "files" => Some("file"),
            "issues" => Some("issue"),
            "commits" => Some("commit"),
            _ => None,
        } {
            parsed.filters.push(("type".into(), t.into()));
        }
    }
    let mode = match parsed.get("type") {
        "commit" => "commits",
        "issue" => "issues",
        "file" => "files",
        _ if !parsed.get("status").is_empty()
            || !parsed.tags().is_empty()
            || !parsed.get("author").is_empty() =>
        {
            "issues"
        }
        _ if legacy_mode == "history" => "history",
        _ => "all",
    };
    let path = query(cx, "path").unwrap_or_default();
    let reference = query(cx, "ref").unwrap_or_default();
    let from = match query(cx, "from") {
        Some(value) => (!value.is_empty()).then_some(value),
        None if !reference.is_empty() && reference != selected.source.default_ref() => {
            let revisions = nav_revisions(&selected, "").await?;
            Some(match revisions.iter().find(|r| r.key == reference) {
                Some(r) => r.id.hex(),
                None => selected.source.commit(&reference).await?.id().hex(),
            })
        }
        None => None,
    };
    let regex = query(cx, "regex").is_some();
    let query_pattern = parsed.files(
        FileQuery {
            regex,
            ..Default::default()
        },
        false,
    );
    let pattern = if query_pattern.pattern.is_empty() {
        None
    } else if query_pattern.regex {
        regex::Regex::new(&query_pattern.pattern).ok()
    } else {
        regex::Regex::new(&regex::escape(&query_pattern.pattern)).ok()
    };
    let offset = query(cx, "offset")
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(0);
    let preview = query(cx, "preview").is_some();
    let mut preview_paths = std::collections::HashSet::new();
    let mut rows = vec![];
    let mut pending = false;
    let mut next = None;
    let mut pinned = from.clone();
    let mut error = None;
    if query(cx, "q").is_some() || query(cx, "offset").is_some() || mode == "issues" {
        let mut stream = if mode == "commits" {
            let q = parsed.commits(CommitQuery {
                from: from.clone(),
                offset: 0,
                limit: 51,
                ..Default::default()
            });
            workspace
                .search_commits(q)
                .map(|e| {
                    e.map(|v| match v {
                        Event::Hit(h) => Event::Hit((h.commit, None, None, h.description)),
                        Event::Snapshot { root } => Event::Snapshot { root },
                        Event::Indexing { root } => Event::Indexing { root },
                        Event::Complete { root } => Event::Complete { root },
                    })
                })
                .boxed()
        } else {
            let scope = if mode == "history" {
                Scope::History { from: from.clone() }
            } else {
                from.clone().map_or(Scope::Checkout, Scope::Commit)
            };
            let options = FileQuery {
                scope,
                regex,
                include: (!path.is_empty()).then(|| path.clone()),
                offset: 0,
                limit: 51,
                ..Default::default()
            };
            let q = parsed.files(options, mode == "issues");
            workspace
                .search_files(q)
                .map(|e| {
                    e.map(|v| match v {
                        Event::Hit(h) => Event::Hit((h.commit, Some(h.path), h.line, h.snippet)),
                        Event::Snapshot { root } => Event::Snapshot { root },
                        Event::Indexing { root } => Event::Indexing { root },
                        Event::Complete { root } => Event::Complete { root },
                    })
                })
                .boxed()
        };
        let mut seen = std::collections::HashSet::new();
        let mut skip = offset;
        while let Some(e) = stream.next().await {
            match e {
                Err(err) => {
                    error = Some(err.to_string());
                    break;
                }
                Ok(Event::Snapshot { root }) => pinned = Some(root),
                Ok(Event::Indexing { root }) => {
                    pending = true;
                    pinned = Some(root);
                    break;
                }
                Ok(Event::Complete { .. }) => break,
                Ok(Event::Hit((commit, path, line, snippet))) => {
                    if preview
                        && let Some(p) = &path
                        && !preview_paths.insert(p.clone())
                    {
                        continue;
                    }
                    let mut snippet = snippet;
                    let mut meta = None;
                    let (url, label) = if let Some(p) = path.as_deref()
                        && p.starts_with(".issues/")
                    {
                        let Some(id) = garnet_issues::id_from_path(p) else {
                            continue;
                        };
                        if !seen.insert((commit.clone(), id.to_owned())) {
                            continue;
                        }
                        let doc =
                            issue_ui::document(&selected.source.commit(&commit).await?, id).await?;
                        if !doc.matches(parsed.get("author"), parsed.get("status"), &parsed.tags())
                        {
                            continue;
                        }
                        let (excerpt, comment) = doc.excerpt(line);
                        snippet = excerpt;
                        let mut url = link(
                            "/issues",
                            &[("workspace", &selected.key), ("ref", &commit), ("id", id)],
                        );
                        if let Some(i) = comment {
                            url.push_str(&format!("#comment-{i}"));
                        }
                        meta = Some((doc.closed, doc.author, doc.tags));
                        (url, doc.title)
                    } else if let Some(p) = path {
                        let mut url = link(
                            &format!("/tree/{commit}"),
                            &[("workspace", &selected.key), ("path", &p)],
                        );
                        if let Some(n) = line {
                            url.push_str(&format!("#L{n}"))
                        }
                        (
                            url,
                            if preview {
                                p
                            } else {
                                format!("{p}{}", line.map_or(String::new(), |i| format!(":{i}")))
                            },
                        )
                    } else {
                        (
                            link(
                                &format!("/commit/{commit}"),
                                &[("workspace", &selected.key)],
                            ),
                            commit,
                        )
                    };
                    if skip > 0 {
                        skip -= 1;
                        continue;
                    }
                    if rows.len() == 50 {
                        next = offset.checked_add(50);
                        break;
                    }
                    rows.push((url, label, snippet, meta));
                    if preview && rows.len() == 6 {
                        break;
                    }
                }
            }
        }
    }
    if preview {
        return view! { cx => <div class="preview-results">
            if pending { <span class="indexing">"Indexing this revision…"</span> }
            else if error.is_some() { <span>"Preview unavailable"</span> }
            else if rows.is_empty() { <span>"No matches"</span> }
            for (url,label,snippet,meta) in rows {<a href=(url)>(label) if let Some((closed,author,_))=meta {<small>(if closed{"Closed"}else{"Open"}) " · " (author)</small><small>(snippet)</small>}</a>}
        </div> };
    }
    let page_link = |offset: u32| {
        let offset = offset.to_string();
        let mut pairs = vec![
            ("workspace", selected.key.as_str()),
            ("mode", legacy_mode.as_str()),
            ("ref", reference.as_str()),
            ("q", text.as_str()),
            ("path", path.as_str()),
            ("from", pinned.as_deref().unwrap_or("")),
            ("offset", &offset),
        ];
        if regex {
            pairs.push(("regex", "1"))
        }
        link("/search", &pairs)
    };
    let searched = query(cx, "q").is_some() || mode == "issues" || offset > 0;
    let sidebar = view! {
        <aside class="search-sidebar" aria-label="Search filters">
            <nav class="search-types" aria-label="Result type">
                for (key,label) in [("","All"),("file","Files"),("issue","Issues"),("commit","Commits")] {
                    <a class="button" aria-current=(if parsed.get("type")==key{"true"}else{"false"}) href=(link("/search",&[("workspace",&selected.key),("ref",&reference),("from",from.as_deref().unwrap_or("")),("q",&parsed.with("type",key))]))>(label)</a>
                }
            </nav>
            for (index,(key,value)) in parsed.filters.iter().enumerate().filter(|(_, (key,_))| key != "type") {
                <a class="query-pill" aria-label=(format!("Remove {key}: {value}")) href=(link("/search",&[("workspace",&selected.key),("ref",&reference),("from",from.as_deref().unwrap_or("")),("q",&parsed.without(index))]))>(key) ": " (value) " ×"</a>
            }
        </aside>
    }?;
    let body = view! {
        <section class="search-results"><h2>"Search results"</h2>
            if !searched { <p>"Enter a query to search this repository."</p> }
            if pending { <p>"Indexing this revision. "<a href=(page_link(offset))>"Refresh"</a></p> }
            if searched && !pending && error.is_none() && rows.is_empty() { <p>"No matches."</p> }
            if let Some(err)=error { <p>(err)</p> }
            <ul>for (url,label,text,meta) in rows { <li><a href=(url)>(label)</a> if let Some((closed,author,tags))=meta {<div><span class=(if closed{"issue-state closed"}else{"issue-state"})>(if closed{"Closed"}else{"Open"})</span> " " (author) for tag in tags {" " <a class="badge" href=(link("/search",&[("workspace",&selected.key),("ref",&reference),("from",from.as_deref().unwrap_or("")),("q",&parsed.with("tag",&tag))]))>(tag)</a>}</div><p>(highlighted(cx,&text,pattern.as_ref()).await?)</p>}else{<pre>(highlighted(cx,&text,pattern.as_ref()).await?)</pre>}</li> }</ul>
            if let Some(n)=next { <a class="button" href=(page_link(n))>"Next page"</a> }
        </section>
    }?;
    let links = Links {
        workspace: selected.key.clone(),
        reference: query(cx, "ref").unwrap_or_default(),
        id: pinned.unwrap_or_default(),
        op: String::new(),
    };
    shell_layout(
        cx,
        &selected,
        &nav_revisions(&selected, "").await?,
        "Search",
        Some(&links),
        Some(&if links.id.is_empty() {
            link("/", &[("workspace", &links.workspace)])
        } else {
            links.tree(RepoPath::root())
        }),
        Some(sidebar),
        body,
    )
    .await
}

async fn nav_revisions(scope: &Selection, op: &str) -> Result<Vec<Revision>> {
    let op = if op.is_empty() {
        let heads = scope.source.heads().await?;
        let [head] = heads.as_slice() else {
            return Ok(vec![]);
        };
        head.hex()
    } else {
        op.to_owned()
    };
    let repo = scope.source.load(&op).await?;
    Ok(scope.source.revisions(&repo))
}

#[page("/tree/{id}")]
pub(crate) async fn tree(cx: &Cx) -> Result {
    let scope = selection(cx).await?;
    let commit = scope.source.commit(path_param::<Id>(cx)).await?;
    let links = Links {
        workspace: scope.key.clone(),
        reference: query(cx, "ref").unwrap_or_default(),
        id: commit.id().hex(),
        op: query(cx, "op").unwrap_or_default(),
    };
    let path = parse_path(query(cx, "path").unwrap_or_default())?;
    let body = browse(cx, &commit, &path, &links).await?;
    shell(cx, &scope, &[], "Code", Some(&links), None, body).await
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
    let scope = selection(cx).await?;
    let source = &scope.source;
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
        workspace: scope.key.clone(),
        reference: query(cx, "ref").unwrap_or_default(),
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
    shell(cx, &scope, &revisions, "History", Some(&links), None, body).await
}

#[page("/commit/{id}")]
pub(crate) async fn commit_page(cx: &Cx) -> Result {
    let scope = selection(cx).await?;
    let source = &scope.source;
    let commit = source.commit(path_param::<Id>(cx)).await?;
    let id = commit.id().hex();
    let change_id = commit.change_id().reverse_hex();
    let links = Links {
        workspace: scope.key.clone(),
        reference: id.clone(),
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
            <div class="panel-heading commit-summary"><h2>"Commit " <code>(short(&id))</code></h2><a class="button" href=(links.tree(RepoPath::root()))>"Browse files"</a></div>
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
    shell(cx, &scope, &[], "Commit", Some(&links), None, body).await
}

async fn shell(
    cx: &Cx,
    scope: &Selection,
    revisions: &[Revision],
    page: &str,
    links: Option<&Links>,
    code_override: Option<&str>,
    body: View,
) -> Result {
    shell_layout(cx, scope, revisions, page, links, code_override, None, body).await
}

async fn shell_layout(
    cx: &Cx,
    scope: &Selection,
    revisions: &[Revision],
    page: &str,
    links: Option<&Links>,
    code_override: Option<&str>,
    sidebar: Option<View>,
    body: View,
) -> Result {
    let id = links.map_or("", |l| l.id.as_str());
    let workspace = scope
        .choices
        .iter()
        .find(|(key, _)| key == &scope.key)
        .map_or(scope.key.as_str(), |(_, name)| name.as_str());
    let destination = if page == "Issues" { "/issues" } else { "/" };
    let loaded;
    let revisions = if revisions.is_empty()
        && let Some(links) = links
    {
        loaded = nav_revisions(scope, &links.op).await?;
        loaded.as_slice()
    } else {
        revisions
    };
    let default = scope.source.default_ref();
    let requested = links.map_or("", |l| l.reference.as_str());
    let explicit_commit = page == "Commit"
        || (page == "Code" && uri(cx).path().starts_with("/tree/") && requested.is_empty());
    let selected = (!explicit_commit)
        .then(|| {
            revisions.iter().find(|r| {
                r.key
                    == if requested.is_empty() {
                        default
                    } else {
                        requested
                    }
                    && (id.is_empty() || r.id.hex() == id)
            })
        })
        .flatten();
    let reference = selected.map_or(id, |r| r.key.as_str());
    let label = selected.map_or_else(
        || if id.is_empty() { "Bookmark" } else { short(id) },
        |r| if r.key == "@" { "@" } else { r.label.as_str() },
    );
    let history_id = if id.is_empty() {
        selected.map(|r| r.id.hex())
    } else {
        Some(id.to_owned())
    };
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
                <title>"Garnet · " (page)</title>
                <script src="/theme.js"></script>
                <link rel="stylesheet" href="/styles.css">
                <script src="/navigation.js" defer="defer"></script>
            </head>
            <body>
                <header class="site-header">
                    <div class="header-inner">
                        <details class="switcher"><summary class="button" title=(format!("{workspace} / {label}"))><span>(workspace) " / " (label)</span> " ▾"</summary>
                            <div class="switch-options">
                                <strong>"Workspaces"</strong>
                                for (key, name) in &scope.choices {
                                    <a href=(link(destination, &[("workspace",key)])) aria-current=(if key == &scope.key { "true" } else { "false" })>(name)</a>
                                }
                                <strong>"Bookmarks and commits"</strong>
                                if selected.is_none() && !id.is_empty() {
                                    <a aria-current="true" href=(link(destination, &[("workspace",&scope.key),("ref",id)]))>"Commit " (short(id))</a>
                                }
                                for rev in revisions {
                                    <a aria-current=(if rev.key == reference { "true" } else { "false" }) href=(link(destination, &[("workspace",&scope.key),("ref",&rev.key)]))>(&rev.label)</a>
                                }
                                if revisions.is_empty() && id.is_empty() { <span class="muted">"No revisions"</span> }
                            </div>
                        </details>
                        <div class="header-content"><nav aria-label="Repository">
                            <a href=(link("/issues", &[("workspace",&scope.key),("ref",reference)])) aria-current=(if page == "Issues" { "page" } else { "false" })>"Issues"</a>
                            <a href=(&code_url) aria-current=(if page == "Code" { "page" } else { "false" })>"Code"</a>
                            if let Some(history_id) = history_id {
                                <a href=(link(&format!("/history/{history_id}"), &[("workspace", &scope.key), ("ref", reference), ("op", links.map_or("", |l| l.op.as_str()))])) aria-current=(if matches!(page, "History" | "Commit") { "page" } else { "false" })>"History"</a>
                            }
                        </nav>
                        <form action="/search" role="search" class="quick-search">
                            <input type="hidden" name="workspace" value=(&scope.key)>
                            if !id.is_empty() { <input type="hidden" name="from" value=(id)> }
                            if !reference.is_empty() { <input type="hidden" name="ref" value=(reference)> }
                            <input type="search" name="q" value=(if page=="Search"{query(cx,"q").unwrap_or_default()}else{String::new()}) aria-label="Search repository" placeholder="Search repository…" autocomplete="off" aria-controls="suggestions">
                            <div class="flyout" id="suggestions" hidden="hidden"></div>
                        </form></div>
                        button(attrs: attributes! { class="theme-toggle" type="button" hidden="hidden" aria-label="Dark mode" aria-pressed="false" title="Toggle dark mode" }, "◐")
                    </div>
                </header>
                <div class="page-grid">if let Some(sidebar) = sidebar { (sidebar) }<main>(body)</main></div>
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
    workspace: String,
    reference: String,
    id: String,
    op: String,
}

impl Links {
    fn tree(&self, path: &RepoPath) -> String {
        link(
            &format!("/tree/{}", self.id),
            &[
                ("workspace", &self.workspace),
                ("ref", &self.reference),
                ("op", &self.op),
                ("path", path.as_internal_file_string()),
            ],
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
            &[
                ("workspace", &self.workspace),
                ("ref", &self.reference),
                ("op", &self.op),
                ("offset", &offset),
            ],
        )
    }

    fn commit(&self, id: &str, path: Option<&RepoPath>, parent: Option<&str>) -> String {
        link(
            &format!("/commit/{id}"),
            &[
                ("workspace", &self.workspace),
                ("ref", &self.reference),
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
