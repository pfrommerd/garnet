mod attribution_ui;
pub(crate) mod commit_description;
mod diff_tree;
pub(crate) mod editor;
mod file_icons;
mod history_graph;
mod issue_ui;
mod search_ui;
use similar::DiffableStr as _;

use repository::PatchRow;

use jj_lib::commit::Commit;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo_path::{RepoPath, RepoPathBuf};
use topcoat::Result;
use topcoat::context::{Cx, app_context};
use topcoat::router::error::{bad_request, not_found};
use topcoat::router::request::uri;
use topcoat::router::{page, path_param};
use topcoat::view::{NodeViewParts, PartsWriter, View, view};
use url::form_urlencoded;

use crate::components::{badge, button, text_input, toggle, toggle_form};
use crate::highlight::{self, Batch, Key, Markup, Service};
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
    let scope = match app_context::<Sources>(cx)
        .browse(query(cx, "workspace"))
        .await?
    {
        repository::BrowserSelection::Selected(scope) => scope,
        repository::BrowserSelection::Empty(choices) => {
            return empty_page(cx, &choices, "Browse").await;
        }
    };
    let source = &scope.source;
    let requested_op = query(cx, "op");
    let requested_ref = query(cx, "ref");
    let op = if let Some(op) = &requested_op {
        op.clone()
    } else {
        let heads = source.heads().await?;
        match heads.as_slice() {
            [] => return shell(cx, &scope, &[], "Browse", None, None, view! {
                <section class="panel message"><h2>"No operation head found"</h2>
                    <p>"The repository may be updating. Try reloading this page."</p></section>
            }?).await,
            [head] => head.hex(),
            _ => return shell(cx, &scope, &[], "Browse", None, None, view! {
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
    let mut revisions = source.revisions(&repo).await?;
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
            "Browse",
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
        reference: selected.key.clone(),
        id: commit.id().hex(),
        op: requested_op.clone().unwrap_or_default(),
        previous: String::new(),
    };
    let (sidebar, body) = browse(cx, Some(&scope), &commit, RepoPath::root(), &links).await?;
    let code_url = links.tree(RepoPath::root());
    shell_layout(
        cx,
        BrowserScope::Workspace(&scope),
        &revisions,
        "Browse",
        Some(&links),
        Some(&code_url),
        sidebar,
        body,
    )
    .await
}

#[page("/issues")]
pub(crate) async fn issues(cx: &Cx) -> Result {
    let selected = match app_context::<Sources>(cx)
        .browse(query(cx, "workspace"))
        .await?
    {
        repository::BrowserSelection::Selected(scope) => scope,
        repository::BrowserSelection::Empty(choices) => {
            return empty_page(cx, &choices, "Issues").await;
        }
    };
    let source = &selected.source;
    let heads = source.heads().await?;
    let [op] = heads.as_slice() else {
        return Err(bad_request("issues require a single operation head").into());
    };
    let repo = source.load(&op.hex()).await?;
    let revisions = source.revisions(&repo).await?;
    let reference = query(cx, "ref").unwrap_or_else(|| source.default_ref().into());
    let id = if reference == source.default_ref() {
        match repository::working_copy_commit(repo.view().store_view())
            .ok_or("Workspace has no working-copy commit (@)")
        {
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
        previous: String::new(),
    };
    let body = issue_ui::page(cx, Some(repo), &commit, &links).await?;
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
    #[serde(default)]
    expected_descendants: Option<usize>,
}
use topcoat::router::{Body, content::Form, response::Response, route};
#[derive(serde::Deserialize)]
pub(crate) struct SelectorForm {
    action: String,
    name: String,
    workspace: String,
    target: String,
    destination: String,
}

#[route(POST "/selector")]
pub(crate) async fn save_selector(cx: &Cx, Form(form): Form<SelectorForm>) -> Result<Response> {
    if !topcoat::router::request::headers(cx).contains_key("origin") {
        return Err(topcoat::router::error::forbidden().into());
    }
    let sources = app_context::<Sources>(cx);
    let name = form.name.trim();
    if name.is_empty() || name.len() > 255 {
        return Err(bad_request("Enter a name of 1–255 bytes").into());
    }
    let (workspace, reference) = match form.action.as_str() {
        "create" | "fork" => {
            let from = if form.action == "fork" {
                Some(sources.workspace_id(&form.workspace)?)
            } else {
                None
            };
            (
                sources
                    .create_workspace(name.to_owned(), from)
                    .await?
                    .to_string(),
                String::new(),
            )
        }
        "bookmark" => {
            let scope = sources.select(Some(form.workspace)).await?;
            (
                scope.key,
                scope.source.create_bookmark(name, &form.target).await?,
            )
        }
        _ => return Err(bad_request("Unknown selector action").into()),
    };
    let path = match form.destination.as_str() {
        "/agents" => "/agents",
        "/issues" => "/issues",
        "/history" => "/history",
        _ => "/",
    };
    Ok(Response::builder()
        .status(303)
        .header(
            "location",
            picker_url(
                path,
                &workspace,
                if reference.is_empty() {
                    "@"
                } else {
                    &reference
                },
                "",
                "",
            ),
        )
        .body(Body::empty())?)
}

async fn workspace_option(
    cx: &Cx,
    key: &str,
    name: &str,
    destination: &str,
    current: bool,
    pinned: &str,
    path: &str,
) -> Result {
    view! {cx => <div class=(if current {"workspace-option current-workspace"} else {"workspace-option"}) data-key=(key)>
        <a href=(picker_url(destination,key,"@","","")) aria-current=(if current {"true"} else {"false"})>(name)</a>
        (selector_action(cx,"fork",&format!("Fork workspace {name}"),key,"",destination).await?)
        <a class="expand-revisions" aria-label=(format!("Browse revisions of {name}")) aria-expanded="false" aria-controls="revision-pane" href=(link("/workspace-revisions",&[("workspace",key),("destination",destination),("selected",pinned),("file",path)]))>"›"</a>
    </div>}
}

async fn selector_action(
    cx: &Cx,
    action: &str,
    label: &str,
    workspace: &str,
    target: &str,
    destination: &str,
) -> Result {
    view! {cx => <div class=(if action == "fork" {"fork-action"} else {"create-option"})>
        if action != "fork" { <span class="create-label">(label)</span> }
        <details class="selector-action" data-action=(action) name="selector-action"><summary aria-label=(label) title=(label)>
            if action == "fork" {
                <svg aria-hidden="true" width="16" height="16" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.5"><circle cx="4" cy="3" r="1.5"></circle><circle cx="12" cy="3" r="1.5"></circle><circle cx="8" cy="13" r="1.5"></circle><path d="M4 4.5v1a3 3 0 0 0 3 3h2a3 3 0 0 0 3-3v-1M8 8.5v3"></path></svg>
            } else { <span aria-hidden="true">"+"</span> }
        </summary>
        <form method="post" action="/selector"><input type="hidden" name="action" value=(action)><input type="hidden" name="workspace" value=(workspace)><input type="hidden" name="target" value=(target)><input type="hidden" name="destination" value=(destination)>
        <div class="selector-entry">
            if action == "fork" { <span class="fork-elbow" aria-hidden="true">"└─"</span> }
            <input name="name" aria-label=(label) title=(if action == "bookmark" {format!("Create bookmark at {}", short(target))} else {label.to_owned()}) placeholder=(match action { "bookmark" => "Create bookmark", "fork" => "Fork workspace", _ => "Create workspace" }) required="required" maxlength="255" autocomplete="off">
            button(attrs: attributes! { class="selector-send" type="submit" aria-label=(label) title=(label) }, <span aria-hidden="true">"+"</span><svg aria-hidden="true" width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="m3 3 19 9-19 9 3-9-3-9Z M6 12h16"></path></svg>)
        </div><small role="alert"></small></form>
    </details></div>}
}

#[route(POST "/issues")]
pub(crate) async fn save_issue(cx: &Cx, Form(form): Form<IssueForm>) -> Result<Response> {
    if !topcoat::router::request::headers(cx).contains_key("origin") {
        return Err(topcoat::router::error::forbidden().into());
    }
    let sources = app_context::<Sources>(cx);
    let scope = sources.select(Some(form.workspace.clone())).await?;
    use garnet_issues::Action;
    let action = match form.action.as_str() {
        "create" => Action::Create {
            title: form.title,
            body: form.markdown,
            tags: form.tags,
        },
        "edit" => Action::Edit {
            title: form.title,
            body: form.markdown,
            tags: form.tags,
        },
        "edit-comment" => Action::EditComment(
            form.comment_index
                .ok_or_else(|| bad_request("Missing comment"))?,
            form.markdown,
        ),
        "comment" => Action::Comment(form.markdown),
        "close" => Action::SetClosed(true),
        "reopen" => Action::SetClosed(false),
        "delete" => Action::Delete,
        _ => return Err(bad_request("Unknown issue action").into()),
    };
    let reference = if form.reference.is_empty() {
        scope.source.default_ref()
    } else {
        &form.reference
    };
    let mut prepared = garnet_issues::prepare(
        &scope.source.commit(&form.base).await?,
        reference,
        &form.id,
        scope.source.loader.settings(),
        action,
    )
    .await
    .map_err(|e| bad_request(e.to_string()))?;
    let delete = prepared.edit.delete;
    let id = prepared.id;
    prepared.edit.expected_descendants = form.expected_descendants;
    let saved = match sources
        .edit_file(sources.workspace_id(&form.workspace)?, prepared.edit)
        .await
    {
        Ok(saved) => saved,
        Err(error) if editor::rebase_conflict(&error) => return editor::rebase_conflict_response(),
        Err(error) => return Err(error),
    };
    let target = if reference == "@" || reference.starts_with("local:") {
        reference
    } else {
        &saved.commit
    };
    Ok(Response::builder()
        .status(303)
        .header(
            "location",
            revision_url(
                "/issues",
                &form.workspace,
                target,
                &saved.commit,
                "",
                &[("id", if delete { "" } else { &id })],
            ),
        )
        .body(Body::empty())?)
}

async fn search_excerpt(cx: &Cx, text: &str, pattern: Option<&regex::Regex>) -> Result {
    // Preserve the search engine's regex semantics; the client paints the hits.
    view! {cx => <span data-search-runs=(search_ui::runs(text, pattern))>(text)</span>}
}
#[page("/search")]
pub(crate) async fn search(cx: &Cx) -> Result {
    use futures::StreamExt as _;
    use garnet_core::Revset;
    use garnet_core::data_index::{Event, FileFilter, SearchHit, SearchQuery};
    let search_history = query(cx, "mode").as_deref() == Some("history");
    let text = query(cx, "q").unwrap_or_default();
    let parsed = crate::search_input::Query::parse_repository(&text);
    // The sidebar submits a raw revset; keep just one canonical filter in the query.
    if let Some(value) = query(cx, "revset") {
        let params = form_urlencoded::Serializer::new(String::new())
            .extend_pairs(
                form_urlencoded::parse(uri(cx).query().unwrap_or_default().as_bytes())
                    .filter(|(key, _)| key != "revset" && key != "q"),
            )
            .append_pair("q", &parsed.with("in", value.trim()))
            .finish();
        return Err(topcoat::router::error::redirect(format!("/search?{params}")).into());
    }
    let selected = selection(cx).await?;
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
        _ if search_history => "history",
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
    let query_pattern = parsed.search::<jj_lib::backend::CommitId>(
        SearchQuery {
            regex,
            ..Default::default()
        },
        false,
    );
    let pattern = if query_pattern.text.is_empty() {
        None
    } else if query_pattern.regex {
        regex::Regex::new(&query_pattern.text).ok()
    } else {
        regex::Regex::new(&regex::escape(&query_pattern.text)).ok()
    };
    let offset = query(cx, "offset")
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(0);
    let preview = query(cx, "preview").is_some();
    let mut preview_paths = std::collections::HashSet::new();
    let mut rows = vec![];
    let mut pending = false;
    let mut next = None;
    let from_id = from
        .as_deref()
        .map(|id| {
            selected
                .source
                .parse_commit_id(id)
                .ok_or_else(|| bad_request("invalid search commit ID"))
        })
        .transpose()?;
    // Later pages resolve the revset in the view the first page did.
    let mut pinned = query(cx, "op")
        .filter(|op| !op.is_empty())
        .map(|op| {
            selected
                .source
                .parse_operation_id(&op)
                .ok_or_else(|| bad_request("invalid search operation ID"))
        })
        .transpose()?;
    // A revset of the reader's own replaces the scope the page would choose.
    let revset = parsed.get("in").trim();
    let across_revisions = mode == "history" || !revset.is_empty();
    let revisions = if revset.is_empty() {
        let start = from_id.map_or(Revset::AtCurrentWorkspace, Revset::Commit);
        Ok(if matches!(mode, "commits" | "history") {
            start.ancestors()
        } else {
            start
        })
    } else {
        Revset::parse(revset)
    };
    let mut error = revisions.as_ref().err().map(ToString::to_string);
    let searched = query(cx, "q").is_some() || query(cx, "offset").is_some() || mode == "issues";
    if let Ok(revisions) = revisions
        && searched
    {
        let workspace = app_context::<Sources>(cx).workspace_search(&selected.key)?;
        let options = SearchQuery {
            revisions,
            regex,
            search_files: mode != "commits",
            // A revision alone is not a result for itself; a chosen set of them is.
            search_commits: mode == "commits" || (mode == "all" && !revset.is_empty()),
            files: FileFilter {
                include: (!path.is_empty()).then(|| path.clone()),
                ..Default::default()
            },
            offset: 0,
            limit: 51,
            ..Default::default()
        };
        let mut q = parsed.search(options, mode == "issues");
        if mode == "commits" {
            q.revisions = parsed.commits(q.revisions);
        }
        let mut stream = workspace.search(pinned.clone(), q);
        let mut seen = std::collections::HashSet::new();
        let mut skip = offset;
        while let Some(e) = stream.next().await {
            match e {
                Err(err) => {
                    error = Some(err.to_string());
                    break;
                }
                Ok(Event::Snapshot { operation }) => pinned = Some(operation),
                Ok(Event::Indexing { operation }) => {
                    pending = true;
                    pinned = Some(operation);
                    break;
                }
                Ok(Event::Complete { .. }) => break,
                Ok(Event::Hit(hit)) => {
                    let (commit, path, line, snippet) = match hit {
                        SearchHit::File(h) => (h.commit, Some(h.path), h.line, h.snippet),
                        SearchHit::Commit(h) => (h.commit, None, None, h.description),
                    };
                    let commit = commit.hex();
                    if preview
                        && let Some(p) = &path
                        && !preview_paths.insert(p.clone())
                    {
                        continue;
                    }
                    let mut snippet = snippet;
                    let mut meta = None;
                    let mut file = None;
                    let (url, label) = if let Some(p) = path.as_deref()
                        && p.starts_with(".issues/")
                    {
                        let Some(id) = garnet_issues::id_from_path(p) else {
                            continue;
                        };
                        if !seen.insert((commit.clone(), id.to_owned())) {
                            continue;
                        }
                        let Some(doc) = garnet_issues::find_document(
                            &selected.source.commit(&commit).await?,
                            id,
                        )
                        .await
                        .map_err(|e| bad_request(e.to_string()))?
                        else {
                            continue;
                        };
                        if !doc.matches(parsed.get("author"), parsed.get("status"), &parsed.tags())
                        {
                            continue;
                        }
                        let (excerpt, comment) = doc.excerpt(p, line);
                        snippet = excerpt;
                        let mut url =
                            revision_url("/issues", &selected.key, "", &commit, "", &[("id", id)]);
                        if let Some(i) = comment {
                            url.push_str(&format!("#comment-{i}"));
                        }
                        meta = Some((doc.closed, doc.author, doc.tags));
                        (url, doc.title)
                    } else if let Some(p) = path {
                        file = Some((commit.clone(), p.clone(), line));
                        let mut url = tree_url(
                            &selected.key,
                            "",
                            &commit,
                            &p,
                            if line.is_some() { "code" } else { "" },
                            "",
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
                                &[
                                    ("workspace", &selected.key),
                                    ("ref", &reference),
                                    ("viewed", from.as_deref().unwrap_or("")),
                                ],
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
                    rows.push((url, label, snippet, meta, file));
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
            for (url,label,snippet,meta,_) in rows {<a href=(url)>(label) if let Some((closed,author,_))=meta {<small>(if closed{"Closed"}else{"Open"}) " · " (author)</small><small>(snippet)</small>}</a>}
        </div> };
    }
    let op = pinned.map(|id| id.hex()).unwrap_or_default();
    let scope = [
        ("workspace", selected.key.as_str()),
        ("ref", reference.as_str()),
        ("from", from.as_deref().unwrap_or("")),
        ("path", path.as_str()),
        ("mode", if search_history { "history" } else { "" }),
        ("regex", if regex { "1" } else { "" }),
    ];
    let filter_link = |q: &str| {
        let mut pairs = scope.to_vec();
        pairs.push(("q", q));
        link("/search", &pairs)
    };
    let page_link = |offset: u32| {
        let offset = offset.to_string();
        let mut pairs = scope.to_vec();
        pairs.extend([
            ("q", text.as_str()),
            ("op", op.as_str()),
            ("offset", &offset),
        ]);
        link("/search", &pairs)
    };
    let sidebar = view! {
        <aside class="search-sidebar" aria-label="Search filters">
            <nav class="search-types" aria-label="Result type">
                for (key,label) in [("","All"),("file","Files"),("issue","Issues"),("commit","Commits")] {
                    <a class="button" aria-current=(if parsed.get("type")==key{"true"}else{"false"}) href=(filter_link(&parsed.with("type",key)))>(label)</a>
                }
            </nav>
            <form action="/search" class="search-revisions">
                for (name,value) in scope.into_iter().filter(|(_, value)| !value.is_empty()) { <input type="hidden" name=(name) value=(value)> }
                <input type="hidden" name="q" value=(&text)>
                <label for="search-revset">"Revisions"</label>
                text_input(attrs: attributes! { id="search-revset" name="revset" value=(revset) placeholder=(if matches!(mode, "commits" | "history") { "::@" } else { "@" }) autocomplete="off" spellcheck="false" })
                button(attrs: attributes! { type="submit" }, "Apply")
            </form>
            for (index,(key,value)) in parsed.filters.iter().enumerate().filter(|(_, (key,_))| key != "type") {
                <a class="query-pill" aria-label=(format!("Remove {key}: {value}")) href=(filter_link(&parsed.without(index)))>(key) ": " (value) " ×"</a>
            }
        </aside>
    }?;
    // Matches in the same file share one card, read once from that revision.
    let mut cards = Vec::new();
    for (url, label, text, meta, file) in rows {
        let Some((commit, path, line)) = file else {
            cards.push((None, url, label, text, meta));
            continue;
        };
        if let Some((Some(last), ..)) = cards.last_mut() {
            let last: &mut search_ui::FileHits = last;
            if last.commit == commit && last.path == path {
                last.lines.extend(line);
                continue;
            }
        }
        let contents = match repository::content(
            &selected.source.commit(&commit).await?,
            &parse_path(path.clone())?,
        )
        .await?
        {
            Content::Text(text) => Some(text),
            _ => None,
        };
        let hits = search_ui::FileHits {
            url: tree_url(&selected.key, "", &commit, &path, "code", ""),
            lines: line.into_iter().collect(),
            text: contents,
            commit,
            path,
        };
        cards.push((Some(hits), url, label, text, meta));
    }
    let body = view! {
        <section class="search-results"><h2>"Search results"</h2>
            if !searched { <p>"Enter a query to search this repository."</p> }
            if pending { <p>"Indexing this revision. "<a href=(page_link(offset))>"Refresh"</a></p> }
            if searched && !pending && error.is_none() && cards.is_empty() { <p>"No matches."</p> }
            if let Some(err)=error { <p>(err)</p> }
            <ul>for (file,url,label,text,meta) in cards { if let Some(file) = &file { (search_ui::file_card(cx, file, pattern.as_ref(), across_revisions).await?) } else { <li><a href=(url)>(label)</a> if let Some((closed,author,tags))=meta {<div><span class=(if closed{"issue-state closed"}else{"issue-state"})>(if closed{"Closed"}else{"Open"})</span> " " (author) for tag in tags {" " <a class="badge" href=(filter_link(&parsed.with("tag",&tag)))>(tag)</a>}</div><p>(search_excerpt(cx,&text,pattern.as_ref()).await?)</p>}else{<pre>(search_excerpt(cx,&text,pattern.as_ref()).await?)</pre>}</li> } }</ul>
            if let Some(n)=next { <a class="button" href=(page_link(n))>"Next page"</a> }
        </section>
    }?;
    let links = Links {
        workspace: selected.key.clone(),
        reference: query(cx, "ref").unwrap_or_default(),
        id: from.clone().unwrap_or_default(),
        op: String::new(),
        previous: String::new(),
    };
    shell_layout(
        cx,
        BrowserScope::Workspace(&selected),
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
    scope.source.revisions(&repo).await
}

#[derive(Default)]
struct PickerPage {
    filter: String,
    offset: usize,
    limit: Option<usize>,
}

impl PickerPage {
    fn request(cx: &Cx) -> Self {
        Self {
            filter: query(cx, "filter")
                .unwrap_or_default()
                .trim()
                .to_lowercase(),
            offset: query(cx, "offset")
                .and_then(|s| s.parse().ok())
                .unwrap_or(0),
            limit: query(cx, "limit").and_then(|s| s.parse().ok()),
        }
    }
    fn slice<T>(&self, rows: impl Iterator<Item = T>) -> (Vec<T>, bool) {
        let mut rows = rows.skip(self.offset);
        let page = rows
            .by_ref()
            .take(self.limit.unwrap_or(18).clamp(1, 18))
            .collect();
        (page, rows.next().is_some())
    }
}

async fn workspace_options(
    cx: &Cx,
    choices: &[(String, String)],
    key: &str,
    destination: &str,
    pinned: &str,
    path: &str,
    page: PickerPage,
) -> Result {
    let url = link(
        "/workspace-options",
        &[
            ("current", key),
            ("destination", destination),
            ("selected", pinned),
            ("file", path),
        ],
    );
    let (rows, more) = page.slice(
        choices.iter().filter(|(k, _)| k == key).chain(
            choices
                .iter()
                .filter(|(k, name)| k != key && name.to_lowercase().contains(&page.filter)),
        ),
    );
    view! {cx => <div class="picker-results" data-url=(url) data-more=(more.to_string())>for (k,name) in rows {
        (workspace_option(cx,k,name,destination,k == key,pinned,path).await?)
    }</div>}
}

fn picker_destination(cx: &Cx) -> &'static str {
    match query(cx, "destination").as_deref() {
        Some("/agents") => "/agents",
        Some("/issues") => "/issues",
        Some("/history") => "/history",
        _ => "/",
    }
}

#[page("/workspace-options")]
pub(crate) async fn workspace_options_page(cx: &Cx) -> Result {
    let choices = match app_context::<Sources>(cx).browse(None).await? {
        repository::BrowserSelection::Selected(scope) => scope.choices,
        repository::BrowserSelection::Empty(choices) => choices,
    };
    workspace_options(
        cx,
        &choices,
        &query(cx, "current").unwrap_or_default(),
        picker_destination(cx),
        &query(cx, "selected").unwrap_or_default(),
        &query(cx, "file").unwrap_or_default(),
        PickerPage::request(cx),
    )
    .await
}

async fn revision_options(
    cx: &Cx,
    destination: &str,
    key: &str,
    revisions: &[Revision],
    reference: &str,
    target: Option<&str>,
    path: &str,
    op: &str,
    page: PickerPage,
) -> Result {
    let url = link(
        "/workspace-revisions",
        &[
            ("workspace", key),
            ("destination", destination),
            ("selected", target.unwrap_or("")),
            ("file", path),
            ("ref", reference),
            ("op", op),
        ],
    );
    // Keep the working copy, selected commit and active bookmark within keyboard reach.
    let regular = revisions.iter().filter(|r| {
        r.key != "@"
            && Some(r.key.as_str()) != target
            && (r.label.to_lowercase().contains(&page.filter)
                || r.change
                    .as_deref()
                    .is_some_and(|c| short(c).contains(&page.filter)))
    });
    let (rows, more) = page.slice(
        revisions
            .iter()
            .find(|r| r.key == "@")
            .into_iter()
            .map(Some)
            .chain(target.map(|_| None))
            .chain(
                regular
                    .clone()
                    .filter(|r| r.key == reference)
                    .chain(regular.filter(|r| r.key != reference))
                    .map(Some),
            ),
    );
    view! {cx => <div class="revision-options"><div class="picker-results" data-url=(url) data-more=(more.to_string())>for row in rows {
        if let Some(rev) = row {
            if rev.key == "@" {
                <a class="working-copy" aria-current=(if reference == "@" {"true"} else {"false"}) href=(picker_url(destination,key,"@","",""))><span class="revision-label">(&rev.label)</span><small class="revision-meta">"@"</small></a>
            } else {
                <a aria-current=(if rev.key == reference {"true"} else {"false"}) href=(picker_url(destination,key,&rev.key,&rev.id.hex(),""))><span class="revision-label">(&rev.label)</span>
                    if let Some(change) = &rev.change { <small class="revision-meta" title=(change)>(short(change))</small> }
                </a>
            }
        } else if let Some(id) = target {
            <a class="viewing-commit" aria-current=(if reference == id {"true"} else {"false"}) href=(picker_url(destination,key,id,id,path))><span class="revision-label">"Selected commit"</span><small class="revision-meta" title=(id)>(short(id))</small></a>
        }
    }</div></div>}
}

#[page("/workspace-revisions")]
pub(crate) async fn workspace_revisions(cx: &Cx) -> Result {
    let scope = selection(cx).await?;
    // Continue paging the same view even if the workspace advances mid-scroll.
    let op = match query(cx, "op") {
        Some(op) => op,
        None => match scope.source.heads().await?.as_slice() {
            [head] => head.hex(),
            _ => String::new(),
        },
    };
    let revisions = if op.is_empty() {
        vec![]
    } else {
        nav_revisions(&scope, &op).await?
    };
    let file = parse_path(query(cx, "file").unwrap_or_default())?;
    revision_options(
        cx,
        picker_destination(cx),
        &scope.key,
        &revisions,
        &query(cx, "ref").unwrap_or_default(),
        query(cx, "selected").as_deref().filter(|s| !s.is_empty()),
        file.as_internal_file_string(),
        &op,
        PickerPage::request(cx),
    )
    .await
}

path_param!(*entries);

struct Target {
    scope: Option<Selection>,
    snapshot: Option<std::sync::Arc<jj_lib::repo::ReadonlyRepo>>,
    choices: Vec<(String, String)>,
    commit: Commit,
    links: Links,
    path: RepoPathBuf,
}
impl Target {
    fn browser(&self) -> BrowserScope<'_> {
        self.scope.as_ref().map_or(
            BrowserScope::Catalog(&self.choices),
            BrowserScope::Workspace,
        )
    }
}
async fn resolve_target(cx: &Cx, files: bool) -> Result<Target> {
    let mut segments = path_param::<Entries>(cx);
    let target = segments.next().ok_or_else(not_found)?;
    let sources = app_context::<Sources>(cx);
    let moving = sources.workspace_id(target).is_ok();
    let requested = query(cx, "workspace");
    let mut reference = String::new();
    let scope = if moving {
        if requested.as_deref().is_some_and(|ws| ws != target) {
            return Err(bad_request("Conflicting workspace").into());
        }
        reference = match segments.next() {
            None | Some("@") => "@".into(),
            Some(name) => format!("local:{name}"),
        };
        Some(sources.select(Some(target.to_owned())).await?)
    } else if let Some(ws) = requested {
        Some(sources.select(Some(ws)).await?)
    } else {
        None
    };
    let parts = segments.collect::<Vec<_>>();
    if parts.iter().any(|p| p.contains('/')) {
        return Err(bad_request("Invalid path segment").into());
    }
    if !files && !parts.is_empty() {
        return Err(not_found().into());
    }
    let path = parse_path(if files && parts.is_empty() {
        query(cx, "path").unwrap_or_default()
    } else {
        parts.join("/")
    })?;
    let op = query(cx, "op").unwrap_or_default();
    let mut snapshot = None;
    let (commit, choices) = match &scope {
        Some(scope) if moving => {
            let repo = history_snapshot(cx, &scope.source).await?;
            let view = repo.view();
            let id = if let Some(name) = reference.strip_prefix("local:") {
                view.get_local_bookmark(jj_lib::ref_name::RefName::new(name))
                    .as_normal()
            } else {
                repository::working_copy_commit(view.store_view())
            }
            .ok_or_else(not_found)?;
            let commit = scope.source.commit(&id.hex()).await?;
            snapshot = Some(repo);
            (commit, Vec::new())
        }
        Some(scope) => (scope.source.commit(target).await?, Vec::new()),
        None => sources.detached(target).await?,
    };
    let links = Links {
        workspace: scope.as_ref().map_or(String::new(), |s| s.key.clone()),
        reference,
        id: commit.id().hex(),
        op,
        previous: String::new(),
    };
    Ok(Target {
        scope,
        snapshot,
        choices,
        commit,
        links,
        path,
    })
}

#[page("/tree/{*entries}")]
pub(crate) async fn tree(cx: &Cx) -> Result {
    let target = resolve_target(cx, true).await?;
    let Target {
        scope,
        commit,
        links,
        path,
        ..
    } = &target;
    if query(cx, "view").as_deref() == Some("branch") {
        let entries = repository::directory(commit, path)
            .await?
            .ok_or_else(not_found)?;
        return branch(cx, links, &entries, None, None).await;
    }
    let (sidebar, body) = browse(cx, scope.as_ref(), commit, path, links).await?;
    shell_layout(
        cx,
        target.browser(),
        &[],
        "Browse",
        Some(links),
        None,
        sidebar,
        body,
    )
    .await
}

#[page("/issues/{*entries}")]
pub(crate) async fn targeted_issues(cx: &Cx) -> Result {
    let target = resolve_target(cx, false).await?;
    let repo = match &target.scope {
        Some(scope) => Some(history_snapshot(cx, &scope.source).await?),
        None => None,
    };
    let revisions = if let (Some(scope), Some(repo)) = (&target.scope, &repo) {
        scope.source.revisions(repo).await?
    } else {
        vec![]
    };
    let body = issue_ui::page(cx, repo, &target.commit, &target.links).await?;
    if query(cx, "fragment").is_some() {
        return Ok(body);
    }
    shell_layout(
        cx,
        target.browser(),
        &revisions,
        "Issues",
        Some(&target.links),
        None,
        None,
        body,
    )
    .await
}

#[page("/agents")]
pub(crate) async fn agents(cx: &Cx) -> Result {
    let scope = match app_context::<Sources>(cx)
        .browse(query(cx, "workspace"))
        .await?
    {
        repository::BrowserSelection::Selected(scope) => scope,
        repository::BrowserSelection::Empty(choices) => {
            return empty_page(cx, &choices, "Agents").await;
        }
    };
    let repo = history_snapshot(cx, &scope.source).await?;
    let (links, revisions) = inspection_context(cx, &scope, &repo).await?;
    let body = if links.id.is_empty() {
        view! {cx => <p class="panel message">"Choose a revision to browse agents."</p>}?
    } else {
        let commit = scope.source.commit(&links.id).await?;
        agents_roster(cx, &commit, &links).await?
    };
    shell(cx, &scope, &revisions, "Agents", Some(&links), None, body).await
}

#[page("/agents/{*entries}")]
pub(crate) async fn targeted_agents(cx: &Cx) -> Result {
    let target = resolve_target(cx, false).await?;
    let body = agents_roster(cx, &target.commit, &target.links).await?;
    shell_layout(
        cx,
        target.browser(),
        &[],
        "Agents",
        Some(&target.links),
        None,
        None,
        body,
    )
    .await
}

async fn agents_roster(cx: &Cx, commit: &Commit, links: &Links) -> Result {
    let url = links.route("/agents", &[("op", &links.op)]);
    let can_create = !links.workspace.is_empty() && !is_root(commit);
    if query(cx, "new").is_some() {
        if !can_create {
            return Err(bad_request("Select a workspace revision to create an agent").into());
        }
        use crate::components::{field, radio_group, radio_group_item, text_input};
        return view! {cx =>
            <div class="toolbar path-bar">(section_path(cx, "Agents", &url, Some("Create Agent")).await?)</div>
            <section class="agent-create" aria-labelledby="agent-create-title">
                <header class="agent-create-heading">
                    <h1 id="agent-create-title">"Create Agent"</h1>
                    <p>"Add a profile for a person or machine at this repository revision."</p>
                </header>
                <form method="post" action="/agents" class="agent-form" autocomplete="off">
                    <input type="hidden" name="workspace" value=(&links.workspace)>
                    <input type="hidden" name="base" value=(&links.id)>
                    <input type="hidden" name="reference" value=(links.browsing_ref())>
                    <div class="agent-form-fields">
                        <p class="field-description">"Fields marked with an asterisk (*) are required."</p>
                        field(id: "agent-username", label: "Username", required: true,
                            description: "This becomes the profile’s directory name under .agents/.",
                            text_input(attrs: attributes! { id="agent-username" name="username" required="required" aria-describedby="agent-username-description" autocapitalize="none" spellcheck="false" }))
                        <div class="agent-form-row">
                            field(id: "agent-name", label: "Display name", required: true,
                                description: "The name shown in the Agents tab.",
                                text_input(attrs: attributes! { id="agent-name" name="name" required="required" aria-describedby="agent-name-description" }))
                            field(id: "agent-email", label: "Email", required: true,
                                description: "Visible to anyone who can browse this revision.",
                                text_input(input_type: Some("email"), attrs: attributes! { id="agent-email" name="email" required="required" aria-describedby="agent-email-description" }))
                        </div>
                        <div class="field">
                            <span class="field-label" id="profile-type-label">"Profile type"</span>
                            radio_group(attrs: attributes! { aria-labelledby="profile-type-label" },
                                radio_group_item(label: "Machine", attrs: attributes! { name="kind" value="machine" checked="checked" })
                                radio_group_item(label: "Human", attrs: attributes! { name="kind" value="human" }))
                        </div>
                    </div>
                    <footer class="agent-form-actions">
                        <a class="button" href=(&url)>"Cancel"</a>
                        button(attrs: attributes! { class="primary" type="submit" }, "Create Agent")
                    </footer>
                </form>
            </section>
        };
    }
    let profiles = garnet_agents::list(commit)
        .await
        .map_err(|e| repository::read_error(std::io::Error::other(e)))?;
    view! {cx =>
        <div class="toolbar path-bar">(section_path(cx, "Agents", &url, None).await?)
            if can_create {
                <a class="button issue-positive" href=(links.route("/agents", &[("op", &links.op), ("new", "1")]))>"Create Agent"</a>
            } else { button(attrs: attributes! { disabled="disabled" }, "Create Agent") }
        </div>
        <section class="panel">
            if profiles.is_empty() {
                <p class="message muted">"No agents in this revision."</p>
            } else {
                <ul class="agents-list">for agent in &profiles {
                    <li>
                        <img class="agent-icon" alt="" width="40" height="40" loading="lazy"
                            src=(attribution_ui::icon_url(&links.id, &agent.username))>
                        <div>
                            <strong>(&agent.name)</strong> " " <span class="muted">"@" (&agent.username)</span>
                            if let Some(kind) = agent.kind { " " badge((kind.as_str())) }
                            <div class="muted">(&agent.email)</div>
                        </div>
                    </li>
                }</ul>
            }
        </section>
    }
}

#[derive(serde::Deserialize)]
pub(crate) struct CreateAgentForm {
    workspace: String,
    base: String,
    reference: String,
    username: String,
    name: String,
    email: String,
    kind: String,
}

#[route(POST "/agents")]
pub(crate) async fn create_agent(cx: &Cx, Form(form): Form<CreateAgentForm>) -> Result<Response> {
    if !topcoat::router::request::headers(cx).contains_key("origin") {
        return Err(topcoat::router::error::forbidden().into());
    }
    let sources = app_context::<Sources>(cx);
    let scope = sources.select(Some(form.workspace.clone())).await?;
    let commit = scope.source.commit(&form.base).await?;
    let edit = garnet_agents::prepare_create(
        &commit,
        &form.reference,
        &form.username,
        &form.name,
        &form.email,
        &form.kind,
    )
    .map_err(|e| bad_request(e.to_string()))?;
    let saved = sources
        .edit_file(scope.source.workspace.clone(), edit)
        .await?;
    Ok(Response::builder()
        .status(303)
        .header(
            "location",
            revision_url(
                "/agents",
                &form.workspace,
                &form.reference,
                &saved.commit,
                "",
                &[],
            ),
        )
        .body(Body::empty())?)
}

path_param!(username);

#[route(GET "/agent/{id}/{username}/icon")]
pub(crate) async fn agent_icon(cx: &Cx) -> Result<Response> {
    let commit = app_context::<Sources>(cx)
        .detached_commit(path_param::<Id>(cx))
        .await?;
    let bytes = garnet_agents::icon(&commit, path_param::<Username>(cx))
        .await
        .map_err(|e| repository::read_error(std::io::Error::other(e)))?
        .ok_or_else(not_found)?;
    let body = match bytes {
        std::borrow::Cow::Borrowed(bytes) => Body::from(bytes),
        std::borrow::Cow::Owned(bytes) => Body::from(bytes),
    };
    agent_icon_response(body)
}

#[route(GET "/agent/placeholder.png")]
pub(crate) async fn placeholder_icon() -> Result<Response> {
    agent_icon_response(Body::from(garnet_agents::PLACEHOLDER_ICON))
}

fn agent_icon_response(body: Body) -> Result<Response> {
    Ok(Response::builder()
        .header("content-type", "image/png")
        .header("cache-control", "private, max-age=3600")
        .body(body)?)
}

// Only the ancestor chain of the current path has children inline.
async fn branch(
    cx: &Cx,
    links: &Links,
    entries: &[repository::Entry],
    current: Option<&RepoPath>,
    mut expanded: Option<(&RepoPath, View)>,
) -> Result {
    view! { cx => <ul class="tree-branch">for entry in entries {
        let open = expanded.as_ref().is_some_and(|(path, _)| **path == *entry.path);
        <li><div class="tree-row">
            if entry.directory {
                <button type="button" data-branch=(links.file_view(&entry.path,"branch")) aria-expanded=(if open {"true"} else {"false"}) aria-label=(format!("Toggle {}", entry.name))>"▸"</button>
            }
            <a href=(links.tree(&entry.path)) title=(&entry.name) aria-current=(if current == Some(&entry.path) {"page"} else {"false"})>(file_icons::icon(cx, entry).await?)(&entry.name)</a>
        </div>if open { if let Some((_, children)) = expanded.take() { (children) } }</li>
    }</ul> }
}

async fn revision_identity(cx: &Cx, links: &Links, change: &str, id: &str) -> Result {
    view! {cx => <a class="revision-identity mono" href=(links.commit(id,None,None))><span title=(change)>(short(change))</span> " · " <span title=(id)>(short(id))</span></a>}
}

async fn copyable_id(cx: &Cx, kind: &str, id: &str, url: &str) -> Result {
    let label = format!("Copy {kind} ID");
    view! {cx => <div>
        <a href=(url) title=(id)><span class="muted">(kind)</span> " " (short(id))</a>
        <button type="button" class="copy-id" data-copy=(id) aria-label=(&label) title=(&label)>
            <svg class="copy-icon" aria-hidden="true" width="14" height="14" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linejoin="round"><rect x="5.5" y="5.5" width="8" height="8" rx="1.5"></rect><path d="M10.5 5.5v-2a1 1 0 0 0-1-1h-6a1 1 0 0 0-1 1v6a1 1 0 0 0 1 1h2"></path></svg>
            <svg class="copied-icon" aria-hidden="true" width="14" height="14" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="m3 8.5 3.5 3.5L13 4.5"></path></svg>
        </button>
    </div>}
}

async fn elapsed(cx: &Cx, now: i64, timestamp: jj_lib::backend::Timestamp) -> Result {
    view! {cx => <time datetime=(date(timestamp, "%Y-%m-%dT%H:%M:%S%:z")) title=(date(timestamp, "%Y-%m-%d %H:%M %:z"))>(relative_time(now, timestamp.timestamp.0))</time>}
}

async fn browse(
    cx: &Cx,
    scope: Option<&Selection>,
    commit: &Commit,
    path: &RepoPath,
    links: &Links,
) -> Result<(Option<View>, View)> {
    let checkout = if let Some(scope) = scope {
        match scope.source.heads().await?.as_slice() {
            [head] => repository::working_copy_commit(
                scope.source.load(&head.hex()).await?.view().store_view(),
            )
            .map(|id| id.hex()),
            _ => None,
        }
    } else {
        None
    };
    let workspace = scope.map_or("", |scope| {
        scope
            .choices
            .iter()
            .find(|(key, _)| key == &scope.key)
            .map_or(scope.key.as_str(), |(_, name)| name.as_str())
    });
    let identity =
        revision_identity(cx, links, &commit.change_id().reverse_hex(), &links.id).await?;
    let item = repository::content(commit, path).await?;
    let editing = match (&item, query(cx, "view").as_deref()) {
        (Content::Directory(_), Some("new")) if scope.is_some() && !is_root(commit) => {
            Some(FileMode::New)
        }
        (Content::Text(_), Some("edit")) if scope.is_some() => Some(FileMode::Edit),
        _ => None,
    };
    let crumbs = breadcrumbs(cx, links, path, workspace, checkout.as_deref(), editing).await?;
    let mut expanded = None;
    if path.parent().is_some() {
        if let Content::Directory(entries) = &item {
            expanded = Some((path, branch(cx, links, entries, Some(path), None).await?));
        }
        let mut parent = path.parent();
        while let Some(dir) = parent {
            let entries = repository::directory(commit, dir)
                .await?
                .ok_or_else(not_found)?;
            expanded = Some((
                dir,
                branch(cx, links, &entries, Some(path), expanded).await?,
            ));
            parent = dir.parent();
        }
    }
    let content = match item {
        Content::Directory(_) if editing.is_some() => {
            editor::file(cx, path, links, "", true).await?
        }
        Content::Directory(entries) => {
            let writable = scope.is_some() && !is_root(commit);
            let create = view! {cx => <a class="entry-name create-file" href=(links.file_view(path,"new"))><span>"Create new file"</span></a>}?;
            let changes =
                repository::last_changes(app_context::<Sources>(cx), commit, path, &entries)
                    .await?;
            let now = jj_lib::backend::Timestamp::now().timestamp.0;
            let attribution = if is_root(commit) {
                None
            } else {
                let roster = attribution_ui::roster(commit).await?;
                let authors =
                    attribution_ui::resolve(&roster, app_context::<Sources>(cx), commit).await?;
                Some(attribution_ui::compact(cx, &authors, &links.id).await?)
            };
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
                        let safe_html = markdown(cx, &text).await;
                        view! { cx => (safe_html) }?
                    } else {
                        view! { cx => <pre>(text)</pre> }?
                    },
                ));
            }
            let header = view! { cx =>
                    <div class="panel-heading commit-summary">
                        if let Some(attribution) = attribution { (attribution) }
                        <a class="summary" href=(links.commit(&links.id, None, None))>(summary(commit))</a>
                        (identity)
                        (attribution_ui::time(cx, commit.committer().timestamp, now).await?)
                        <a class="button directory-history" href=(links.history(path))><svg aria-hidden="true" width="16" height="16" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.5"><circle cx="8" cy="8" r="6"></circle><path d="M8 4v4l3 2"></path></svg>"History"</a>
                    </div>
            }?;
            let listing = view! { cx =>
                <table class="directory-table" aria-label="Files and directories">
                    if !path.is_root() {
                        <thead><tr><th scope="col">"Name"</th><th scope="col">"Last commit message"</th><th scope="col" class="modified-column">"Last modified"</th>if writable { <th scope="col" class="actions-column" aria-label="Actions"></th> }</tr></thead>
                    }
                    <tbody>
                        if let Some(parent) = path.parent() { <tr><td class="row-link" colspan=(if writable {"4"} else {"3"})><a href=(links.tree(parent)) aria-label="Parent directory">"↰　.."</a></td></tr> }
                        for (entry, changed) in entries.iter().zip(&changes) {
                            let timestamp = app_context::<Sources>(cx).change_time(changed);
                            <tr>
                                <td><a class="entry-name" href=(links.tree(&entry.path)) title=(&entry.name)><span class="entry-icon">(file_icons::icon(cx, entry).await?)</span><span>(&entry.name)</span></a></td>
                                <td><a href=(links.commit(&changed.id().hex(),None,None)) title=(summary(changed))>(summary(changed))</a></td>
                                <td class="modified-column">(elapsed(cx, now, timestamp).await?)</td>
                                if writable { <td class="actions-column">(editor::actions(cx,links,&entry.path,entry.kind).await?)</td> }
                            </tr>
                        }
                        if entries.is_empty() { <tr><td colspan=(if writable {"4"} else {"3"})><span class="muted">"This directory is empty."</span></td></tr> }
                        if writable { <tr><td class="row-link" colspan="4">(create)</td></tr> }
                    </tbody>
                </table>
            }?;
            view! { cx =>
                if path.is_root() {
                    <section class="panel" aria-label="Directory contents">(header)(listing)</section>
                } else {
                    <div class="directory-commit">(header)</div>
                    <section class="panel" aria-label="Directory contents">(listing)</section>
                }
                if writable && !entries.is_empty() { (editor::action_menu(cx).await?) }
                if let Some((name, rendered)) = readme {
                    <section class="panel readme"><h2 class="panel-heading">(name)</h2>
                        <div class="prose">(rendered)</div>
                    </section>
                }
            }?
        }
        Content::Text(text) if editing.is_some() => {
            editor::file(cx, path, links, &text, false).await?
        }
        Content::Text(text) => {
            const LINE_LIMIT: usize = 10_000;
            let is_md = editor::is_markdown(path);
            let render = is_md && query(cx, "view").as_deref() != Some("code");
            let line_count = text.lines().count();
            let (preview, lines, colored) = if render {
                (Some(markdown(cx, &text).await), Vec::new(), None)
            } else {
                let lines = text.tokenize_lines();
                let mut batch = app_context::<Service>(cx).batch();
                let key = batch.file(path.as_internal_file_string(), &text);
                let colored = if let Some(key) = key {
                    batch.resolve().await.attempt(true, |paint| {
                        let tokens = paint.tokens(key)?;
                        lines
                            .iter()
                            .take(LINE_LIMIT)
                            .map(|line| {
                                paint.paint(&text, highlight::line_range(&text, line), &tokens)
                            })
                            .collect::<Option<Vec<_>>>()
                    })
                } else {
                    None
                };
                (None, lines, colored)
            };
            view! { cx =>
                <section class="panel">
                    <div class="panel-heading blob-toolbar">
                        if is_md { <nav class="blob-modes" aria-label="File view"><a href=(links.tree(path)) aria-current=(if render {"page"}else{"false"})>"Preview"</a><a href=(links.file_view(path,"code")) aria-current=(if !render {"page"}else{"false"})>"Code"</a></nav> }
                        <small class="muted">(line_count) " lines · " (text.len()) " bytes"</small>
                        (identity)
                        if scope.is_some() { <a class="button edit-pencil" aria-label="Edit file" title="Edit file" href=(links.file_view(path,"edit"))><svg aria-hidden="true" width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><path d="m15 5 4 4 M3 21l5-1L21 7a2.8 2.8 0 0 0-4-4L4 16z"></path></svg></a> }
                    </div>
                    if let Some(preview) = preview { <div class="prose">(preview)</div> } else {
                    <div class="source" data-source-path=(path.as_internal_file_string()) data-prehighlighted=(colored.is_some().then_some("true")) tabindex="0" aria-label="Source code">
                        <ol>
                            for (index, line) in lines.into_iter().take(LINE_LIMIT).enumerate() {
                                let anchor = format!("L{}", index + 1);
                                let code = highlight::code(line.trim_end_matches(['\r','\n']), colored.as_ref().and_then(|lines| lines[index].as_ref()));
                                <li id=(&anchor)><a class="line-number" href=(format!("#{anchor}"))>(index + 1)</a><code>(code)</code></li>
                            }
                        </ol>
                    </div>
                    if line_count > LINE_LIMIT {
                        <p class="message muted">"Showing the first " (LINE_LIMIT) " lines."</p>
                    } }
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
    let sidebar = if let Some((_, children)) = expanded {
        Some(
            view! { cx => <nav id="file-tree" class="file-tree" aria-label="File tree">(children)<div class="tree-divider" role="separator" tabindex="0" aria-label="File tree width" aria-controls="file-tree" aria-orientation="vertical" aria-valuenow="21"></div></nav> }?,
        )
    } else {
        None
    };
    Ok((sidebar, view! { cx => (crumbs)(content) }?))
}

fn relative_time(now: i64, modified: i64) -> String {
    let seconds = now.abs_diff(modified) / 1000;
    for (unit, scale) in [
        ("year", 365 * 86400),
        ("month", 30 * 86400),
        ("week", 7 * 86400),
        ("day", 86400),
        ("hour", 3600),
        ("minute", 60),
    ] {
        if seconds >= scale {
            let count = seconds / scale;
            let label = format!("{count} {unit}{}", if count == 1 { "" } else { "s" });
            return if modified > now {
                format!("in {label}")
            } else {
                format!("{label} ago")
            };
        }
    }
    "just now".to_owned()
}

#[page("/history/{*entries}")]
pub(crate) async fn history(cx: &Cx) -> Result {
    history_graph::page(cx).await
}

async fn history_snapshot(
    cx: &Cx,
    source: &repository::Repository,
) -> Result<std::sync::Arc<jj_lib::repo::ReadonlyRepo>> {
    if let Some(op) = query(cx, "op").filter(|op| !op.is_empty()) {
        return source.load(&op).await;
    }
    match source.heads().await?.as_slice() {
        [head] => source.load(&head.hex()).await,
        _ => Err(bad_request("Select an operation on the Code page first").into()),
    }
}

async fn current_history_snapshot(
    cx: &Cx,
    source: &repository::Repository,
    viewed: &std::sync::Arc<jj_lib::repo::ReadonlyRepo>,
) -> Result<Option<std::sync::Arc<jj_lib::repo::ReadonlyRepo>>> {
    if query(cx, "op").is_some_and(|op| !op.is_empty()) {
        source.current_snapshot(viewed).await
    } else {
        Ok(Some(viewed.clone()))
    }
}

// Inspecting an object does not change the revision used by the header.
async fn inspection_context(
    cx: &Cx,
    scope: &Selection,
    repo: &jj_lib::repo::ReadonlyRepo,
) -> Result<(Links, Vec<Revision>)> {
    let revisions = scope.source.revisions(repo).await?;
    let viewed = query(cx, "viewed").filter(|id| !id.is_empty());
    let reference = query(cx, "ref")
        .filter(|reference| !reference.is_empty())
        .or_else(|| viewed.clone())
        .unwrap_or_else(|| scope.source.default_ref().to_owned());
    let id = if let Some(viewed) = viewed {
        scope.source.commit(&viewed).await?.id().hex()
    } else if let Some(rev) = revisions.iter().find(|r| r.key == reference) {
        rev.id.hex()
    } else if reference == scope.source.default_ref() {
        String::new()
    } else {
        scope.source.commit(&reference).await?.id().hex()
    };
    Ok((
        Links {
            workspace: scope.key.clone(),
            reference,
            id,
            op: repo.op_id().hex(),
            previous: query(cx, "prev").unwrap_or_default(),
        },
        revisions,
    ))
}

async fn detached_inspection_context(cx: &Cx, mut links: Links) -> Result<Links> {
    if let Some(id) = query(cx, "viewed").filter(|id| !id.is_empty()) {
        let commit = app_context::<Sources>(cx).detached_commit(&id).await?;
        links.id = commit.id().hex();
    }
    links.previous = query(cx, "prev").unwrap_or_default();
    Ok(links)
}

#[derive(Clone, Copy)]
enum SelectionPage {
    Commit,
    History,
}

async fn select_commit(cx: &Cx, links: &Links, id: &str, page: SelectionPage) -> Result {
    // A detached commit detail can start without an active revision at all.
    const NO_REVISION: &str = "-";
    let pressed = links.id == id;
    let disabled = pressed && links.previous.is_empty();
    let (reference, viewed, previous) = if pressed {
        if links.workspace.is_empty() {
            (
                "",
                if links.previous == NO_REVISION {
                    ""
                } else {
                    &links.previous
                },
                "",
            )
        } else {
            (links.previous.as_str(), "", "")
        }
    } else {
        let previous = links.browsing_ref();
        (
            "",
            id,
            if previous.is_empty() {
                NO_REVISION
            } else {
                previous
            },
        )
    };
    let (action, workspace, reference, viewed, keys) = match page {
        SelectionPage::History => {
            let target = [viewed, reference, id]
                .into_iter()
                .find(|s| !s.is_empty())
                .unwrap();
            let (action, moving) =
                revision_path("/history", &links.workspace, reference, target, "");
            (
                action,
                if moving { "" } else { &links.workspace },
                "",
                "",
                &["path"][..],
            )
        }
        SelectionPage::Commit => (
            uri(cx).path().to_owned(),
            links.workspace.as_str(),
            reference,
            viewed,
            &["path", "evolution", "parent", "edit"][..],
        ),
    };
    let params = keys
        .iter()
        .filter_map(|&key| {
            query(cx, key)
                .filter(|value| !value.is_empty())
                .map(|value| (key, value))
        })
        .collect::<Vec<_>>();
    view! {cx => <form method="get" action=(action) class="revision-selection">
        for (key, value) in [("workspace", workspace), ("op", links.op.as_str()), ("ref", reference), ("viewed", viewed), ("prev", previous)] {
            if !value.is_empty() { <input type="hidden" name=(key) value=(value)> }
        }
        for (key, value) in &params { <input type="hidden" name=(*key) value=(value)> }
        toggle(pressed: pressed, attrs: attributes! {
            type="submit" class="revision-select" aria-label="Select this commit"
            title=(if disabled { "Already selected" } else if pressed { "Restore the previous revision" } else { "Select this commit" })
            disabled=(disabled) data-disabled=(disabled)
        },
            <svg aria-hidden="true" width="16" height="16" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"><path d="m5.5 4.5-3.5 3.5 3.5 3.5M10.5 4.5l3.5 3.5-3.5 3.5"></path></svg>
        )
    </form>}
}

// Attribution uses the roster of the revision being browsed, so a commit reads
// the same here as in History. Falls back to the roster in the commit itself.
async fn attribution_roster(
    sources: &Sources,
    scope: Option<&Selection>,
    browsing: &str,
    commit: &Commit,
) -> Result<(garnet_agents::Roster, String)> {
    let own = commit.id().hex();
    let selected = if browsing.is_empty() || browsing == own {
        None
    } else {
        match scope {
            Some(scope) => scope.source.commit(browsing).await.ok(),
            None => sources.detached_commit(browsing).await.ok(),
        }
    };
    let source = selected.as_ref().unwrap_or(commit);
    Ok((attribution_ui::roster(source).await?, source.id().hex()))
}

#[page("/revisions/{id}")]
pub(crate) async fn change_page(cx: &Cx) -> Result {
    let scope = selection(cx).await?;
    let change = path_param::<Id>(cx);
    let repo = history_snapshot(cx, &scope.source).await?;
    let versions = repository::change_versions(repo.clone(), change).await?;
    if versions.is_empty() {
        return Err(not_found().into());
    }
    let (links, revisions) = inspection_context(cx, &scope, &repo).await?;
    let sources = app_context::<Sources>(cx);
    let current = current_history_snapshot(cx, &scope.source, &repo).await?;
    let outdated =
        repository::outdated_commits(current.as_ref(), versions.iter().map(|v| &v.commit)).await?;
    let (roster, roster_id) =
        attribution_roster(sources, Some(&scope), &links.id, &versions[0].commit).await?;
    let now = jj_lib::backend::Timestamp::now().timestamp.0;
    let mut credits = Vec::new();
    for version in &versions {
        let commit = &version.commit;
        credits.push(if is_root(commit) {
            None
        } else {
            Some(attribution_ui::resolve(&roster, app_context::<Sources>(cx), commit).await?)
        });
    }
    let body = view! {cx =>
        <h2>"Versions of change " <code title=(change)>(short(change))</code></h2>
        <section class="panel"><ul class="history-list">
            for (version, credit) in versions.iter().zip(&credits) {
                let commit = &version.commit;
                let id = commit.id().hex();
                <li><div class="history-detail">
                    <a class="summary" href=(links.commit(&id, None, None))>(summary(commit))</a>
                    if outdated.contains(commit.id()) { (history_graph::outdated(cx).await?) }
                    else if version.current { badge("Current") }
                    if let Some(credit) = credit { (attribution_ui::version_line(cx, credit, commit, &roster_id, now).await?) }
                </div><a class="mono" title=(&id) href=(links.commit(&id, None, None))>(short(&id))</a></li>
            }
        </ul></section>
    }?;
    shell(cx, &scope, &revisions, "Change", Some(&links), None, body).await
}

#[page("/commit/{id}")]
pub(crate) async fn commit_page(cx: &Cx) -> Result {
    commit_detail(cx, path_param::<Id>(cx), None).await
}

async fn commit_detail(cx: &Cx, hex: &str, draft: Option<&commit_description::Draft>) -> Result {
    let sources = app_context::<Sources>(cx);
    let key = query(cx, "workspace");
    let scope = if key.is_some() {
        Some(sources.select(key).await?)
    } else {
        None
    };
    let (commit, choices) = match &scope {
        Some(s) => (s.source.commit(hex).await?, vec![]),
        None => sources.detached(hex).await?,
    };
    let id = commit.id().hex();
    let change_id = commit.change_id().reverse_hex();
    let (links, revisions, repo) = if let Some(scope) = &scope {
        let repo = history_snapshot(cx, &scope.source).await?;
        let (links, revisions) = inspection_context(cx, scope, &repo).await?;
        (links, revisions, Some(repo))
    } else {
        (
            detached_inspection_context(cx, Links::default()).await?,
            vec![],
            None,
        )
    };
    let wants_editor = draft.is_some() || query(cx, "edit").as_deref() == Some("description");
    let can_show_evolution = scope.is_some() && !is_root(&commit);
    let current = match (&scope, &repo) {
        (Some(scope), Some(repo)) => current_history_snapshot(cx, &scope.source, repo).await?,
        _ => None,
    };
    let (edit, outdated) = match &scope {
        Some(scope) => {
            scope
                .source
                .description_edit(current.as_ref(), &commit, wants_editor)
                .await?
        }
        _ => (Err("Select a workspace to edit this description."), false),
    };
    let editing = (wants_editor && edit.is_ok()) || draft.is_some();
    let evolving = can_show_evolution && !editing && query(cx, "evolution").as_deref() == Some("1");
    let (older, newer) = if evolving && let Some(base) = current.as_ref().or(repo.as_ref()) {
        let versions = repository::change_versions(base.clone(), &change_id).await?;
        if let Some(index) = versions
            .iter()
            .position(|version| version.commit.id() == commit.id())
        {
            let url = |version: &repository::ChangeVersion| {
                commit_description::evolution_url(cx, &links, &version.commit, true)
            };
            (
                versions.get(index + 1).map(url),
                index.checked_sub(1).map(|i| url(&versions[i])),
            )
        } else {
            (None, None)
        }
    } else {
        (None, None)
    };
    let snapshot = repo.map(|repo| repo.op_id().hex());
    let edit_url = commit_description::url(cx, &id, snapshot.as_deref(), true);
    let detail_url = commit_description::url(cx, &id, snapshot.as_deref(), false);
    let pencil = view! {cx => <svg aria-hidden="true" width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><path d="m15 5 4 4 M3 21l5-1L21 7a2.8 2.8 0 0 0-4-4L4 16z"></path></svg>}?;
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
        Some(parent) => Some(repository::read_commit(commit.store(), parent).await?),
        None => None,
    };
    let selected = query(cx, "path").map(parse_path).transpose()?;
    let evolution_url = commit_description::evolution_url(cx, &links, &commit, !evolving);
    let changes = repository::changes(&commit, base.as_ref(), selected.as_deref()).await?;
    let credit = if is_root(&commit) {
        None
    } else {
        let (roster, roster_id) =
            attribution_roster(sources, scope.as_ref(), &links.id, &commit).await?;
        let credit = attribution_ui::resolve(&roster, sources, &commit).await?;
        let now = jj_lib::backend::Timestamp::now().timestamp.0;
        Some(attribution_ui::detail(cx, &credit, &commit, &roster_id, now).await?)
    };
    let paths: Vec<&str> = changes
        .files
        .iter()
        .map(|change| change.path.as_internal_file_string())
        .collect();
    let changed_tree = diff_tree::build(&paths);
    let order = diff_tree::order(&changed_tree);
    let highlighted =
        diff_tree::prehighlight(cx, &changes.files, &order, selected.as_deref()).await;
    let file_url = |index: usize| format!("#diff-{index}");
    let body = view! {cx =>
        <div class="commit-evolution-row">
        if evolving { (history_graph::arrow(cx, older.as_deref(), true).await?) }
        <section class="panel commit-detail">
            <div class="panel-heading commit-summary"><h2>"Change " <code title=(&change_id)>(short(&change_id))</code> if outdated { " " (history_graph::outdated(cx).await?) }</h2>
                <div class="commit-summary-actions">
                    if can_show_evolution { (history_graph::clock(cx, &evolution_url, evolving, true, editing).await?) }
                    if let Err(reason) = edit {
                        toggle(pressed: false, attrs: attributes! { type="button" disabled="disabled" data-disabled="" title=(reason) aria-label=(format!("Edit description unavailable: {reason}")) }, (pencil))
                    } else if editing {
                        toggle(pressed: true, attrs: attributes! { type="button" disabled="disabled" data-disabled="" title="Editing description" aria-label="Edit description" }, (pencil))
                    } else {
                        toggle_form(url: &edit_url, pressed: false, form_attrs: attributes! { class="commit-edit" }, attrs: attributes! { type="submit" aria-label="Edit description" title="Edit description" }, (pencil))
                    }
                    (select_commit(cx, &links, &id, SelectionPage::Commit).await?)
                </div>
            </div>
            if editing {
                (commit_description::editor(cx, &detail_url, draft.map_or(commit.description(), |draft| &draft.description), edit.ok(), draft.map(|draft| draft.error)).await?)
            } else {
                <pre>(if is_root(&commit) || commit.description().is_empty() { summary(&commit) } else { commit.description() })</pre>
                if wants_editor && let Err(reason) = edit { <p class="commit-description-error" role="alert">(reason)</p> }
            }
            <div class="commit-meta">
                if let Some(credit) = credit { (credit) }
                <div><span class="mono muted" title=(&id)>"commit " (short(&id))</span> if scope.is_some() { " · " <a href=(links.change(&change_id))>"View all versions"</a> }</div>
            </div>
            <div class="commit-stats">
                <span><strong>(changes.total)</strong> (if changes.total == 1 { " file changed" } else { " files changed" })
                    if let Some(parent) = &parent { <span class="muted">" from parent " <a class="mono" href=(links.commit(parent, None, None))>(short(parent))</a></span> }
                </span>
                <span class="diff-totals mono" title=(if changes.partial { "Some files were too large or too many to count" } else { "Lines added and removed" })>
                    <span class="additions">"+" (changes.added)</span> " " <span class="deletions">"−" (changes.removed)</span>
                    if changes.partial { " " <span class="muted">"(partial)"</span> }
                </span>
            </div>
        </section>
        if evolving { (history_graph::arrow(cx, newer.as_deref(), false).await?) }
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
        <hr class="diff-rule">
        if changes.files.is_empty() { <p class="panel message muted commit-empty-diff">"No file changes."</p> }
        else { <div class="diff-viewer" id="changes">
        <nav id="file-tree" class="diff-tree" aria-label="Changed files">
            <div class="diff-tree-scroll">
                (diff_tree::branch(cx, &changed_tree, &changes.files, selected.as_deref(), &file_url).await?)
                if changes.truncated { <p class="muted">"Only the first 1000 changed files are listed."</p> }
            </div>
            <div class="tree-divider" role="separator" tabindex="0" aria-label="File tree width" aria-controls="file-tree" aria-orientation="vertical" aria-valuenow="21"></div>
        </nav>
        <div class="diff-files">
        for index in order {
            let change = &changes.files[index];
            let path = &change.path;
            <section class="panel patch" id=(format!("diff-{index}")) data-path=(path.as_internal_file_string())>
                <h3 class="panel-heading mono"><span>(path.as_internal_file_string())</span> badge((change.status))</h3>
                match &change.patch {
                    None => { <p class="message muted">"Too many changes to show at once. " <a href=(format!("{}#diff-{index}", links.commit(&id, Some(path), parent.as_deref())))>"Load this diff"</a></p> }
                    Some(patch) => { match patch {
                    Ok(patch) => {
                        let old = patch.before.tokenize_lines();
                        let new = patch.after.tokenize_lines();
                        let colored = highlighted.get(&index);
                        <div class="patch-lines mono" data-source-path=(path.as_internal_file_string()) data-prehighlighted=(colored.is_some().then_some("true")) tabindex="0" aria-label="Unified diff">
                            if colored.is_none() { <template data-version="old">(&patch.before)</template><template data-version="new">(&patch.after)</template> }
                            for (index, row) in patch.rows.iter().enumerate() {
                                let colored = colored.and_then(|lines| lines[index].as_ref());
                                match row {
                                    PatchRow::Hunk(header) => { <div class="hunk">(header)</div> }
                                    PatchRow::Addition(i) => { <div class="addition">"+"<span data-new=(i)>(highlight::code(new[*i].trim_end_matches(['\r','\n']), colored))</span></div> }
                                    PatchRow::Deletion(i) => { <div class="deletion">"-"<span data-old=(i)>(highlight::code(old[*i].trim_end_matches(['\r','\n']), colored))</span></div> }
                                    PatchRow::Context(i) => { <div class="context">" "<span data-new=(i)>(highlight::code(new[*i].trim_end_matches(['\r','\n']), colored))</span></div> }
                                    PatchRow::MissingNewline => { <div class="context">"\\ No newline at end of file"</div> }
                                }
                            }
                        </div>
                    }
                    Err(message) => { <p class="message muted">(*message)</p> }
                    } }
                }
            </section>
        }
        </div>
        </div> }
    }?;
    if draft.is_none() && query(cx, "fragment").as_deref() == Some("evolution") {
        return view! {cx => <div data-evolution-fragment="commit">(body)</div>};
    }
    shell_layout(
        cx,
        scope
            .as_ref()
            .map_or(BrowserScope::Catalog(&choices), BrowserScope::Workspace),
        &revisions,
        "Commit",
        Some(&links),
        None,
        None,
        body,
    )
    .await
}

async fn nav_tab(cx: &Cx, destination: &str, label: &str, current: bool) -> Result {
    view! {cx => <a class="repo-tab" href=(destination) aria-current=(if current {"page"} else {"false"})><span>(label)</span></a>}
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
    shell_layout(
        cx,
        BrowserScope::Workspace(scope),
        revisions,
        page,
        links,
        code_override,
        None,
        body,
    )
    .await
}

enum BrowserScope<'a> {
    Workspace(&'a Selection),
    Catalog(&'a [(String, String)]),
}

async fn empty_page(cx: &Cx, choices: &[(String, String)], page: &str) -> Result {
    let body = view! {cx => if page == "Issues" { <div class="toolbar path-bar">(section_path(cx, "Issues", "/issues", None).await?)button(attrs: attributes! { disabled="disabled" }, "Create Issue")</div><p class="panel message">"Select a workspace to browse issues."</p> }
        if page == "Agents" { <div class="toolbar path-bar">(section_path(cx, "Agents", "/agents", None).await?)button(attrs: attributes! { disabled="disabled" }, "Create Agent")</div><p class="panel message">"Select a workspace to browse agents."</p> }
    }?;
    shell_layout(
        cx,
        BrowserScope::Catalog(choices),
        &[],
        page,
        None,
        None,
        None,
        body,
    )
    .await
}

async fn shell_layout(
    cx: &Cx,
    scope: BrowserScope<'_>,
    revisions: &[Revision],
    page: &str,
    links: Option<&Links>,
    code_override: Option<&str>,
    sidebar: Option<View>,
    body: View,
) -> Result {
    let (destination, revision_subject) = match page {
        "Agents" => ("/agents", Some("agents")),
        "Issues" => ("/issues", Some("issues")),
        "History" => ("/history", None),
        _ => ("/", None),
    };
    let loaded;
    let revisions = if revisions.is_empty()
        && let Some(links) = links
        && let BrowserScope::Workspace(scope) = scope
    {
        loaded = nav_revisions(scope, &links.op).await?;
        loaded.as_slice()
    } else {
        revisions
    };
    let (key, choices, default) = match scope {
        BrowserScope::Workspace(scope) => (
            scope.key.as_str(),
            scope.choices.as_slice(),
            scope.source.default_ref(),
        ),
        BrowserScope::Catalog(choices) => ("", choices, ""),
    };
    let id = links.map_or("", |l| l.id.as_str());
    let revision_notice = if let (Some(subject), BrowserScope::Workspace(scope)) =
        (revision_subject, scope)
        && !id.is_empty()
    {
        let working_copy = if query(cx, "op").is_some_and(|op| !op.is_empty()) {
            // A pinned operation may have a different @ from the live workspace.
            match scope.source.heads().await?.as_slice() {
                [head] => {
                    let current = scope.source.load(&head.hex()).await?;
                    repository::working_copy_commit(current.view().store_view()).map(|id| id.hex())
                }
                _ => None,
            }
        } else {
            revisions.iter().find(|r| r.key == "@").map(|r| r.id.hex())
        };
        working_copy
            .is_some_and(|working_copy| working_copy != id)
            .then(|| (subject, picker_url(destination, key, "@", "", "")))
    } else {
        None
    };
    let workspace = choices
        .iter()
        .find(|(k, _)| k == key)
        .map_or(key, |(_, name)| name.as_str());
    let requested = links.map_or("", |l| l.reference.as_str());
    let explicit_commit =
        page == "Browse" && uri(cx).path().starts_with("/tree/") && requested.is_empty();
    let selected_path = if explicit_commit {
        path_param::<Entries>(cx)
            .skip(1)
            .collect::<Vec<_>>()
            .join("/")
    } else {
        String::new()
    };
    let pinned = if !id.is_empty() && (requested.is_empty() || requested == id) {
        id
    } else {
        ""
    };
    let selected = pinned
        .is_empty()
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
        .or_else(|| {
            links
                .filter(|links| !links.id.is_empty())
                .map(|links| links.tree(RepoPath::root()))
        })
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
                if page == "History" || page == "Commit" { <link rel="stylesheet" href="/history-transitions.css"> }
                <script src="/navigation.js" defer="defer"></script>
            </head>
            <body>
                <header class="site-header">
                    <div class="header-inner">
                        <details class="switcher" id="workspace-selector"><summary class="button" aria-label="Select workspace and revision" aria-keyshortcuts="/" title="Select workspace and revision (/)"><span>if !key.is_empty() { (workspace) " / " (label) } else if !id.is_empty() { "Commit " (short(id)) } else { "Select workspace" }</span> " ▾"</summary>
                            <div class="switch-options workspace-options">
                                <input class="picker-filter" type="search" aria-label="Filter workspaces" placeholder="Filter workspaces…" autocomplete="off">
                                (workspace_options(cx,choices,key,destination,pinned,&selected_path,PickerPage::default()).await?)
                                (selector_action(cx,"create","Create empty workspace…",key,"",destination).await?)
                            </div>
                            <div class="switch-options revision-pane" id="revision-pane" hidden="hidden" aria-label="Workspace revisions">
                                <div class="revision-filter-row"><button type="button" class="revision-back" aria-label="Back to workspaces">"‹"</button><input class="picker-filter" type="search" aria-label="Filter bookmarks" placeholder="Filter bookmarks" autocomplete="off"></div><div class="revision-body" data-current=(key)>
                                    if !key.is_empty() { (revision_options(cx,destination,key,revisions,reference,Some(pinned).filter(|s| !s.is_empty()),&selected_path,links.map_or("", |l| l.op.as_str()),PickerPage::default()).await?) }
                                </div>
                            </div>
                        </details>
                        <div class="header-content"><nav aria-label="Repository">
                            (nav_tab(cx, &code_url, "Browse", page == "Browse").await?)
                            if let Some(history_id) = history_id {
                                (nav_tab(cx, &picker_url("/history",key,reference,&history_id,""), "History", page == "History").await?)
                            } else { <span class="repo-tab" role="link" aria-disabled="true" title="Select a revision to view history"><span>"History"</span></span> }
                            (nav_tab(cx, &if id.is_empty() { "/issues".into() } else { picker_url("/issues",key,reference,id,"") }, "Issues", page == "Issues").await?)
                            (nav_tab(cx, &if id.is_empty() { link("/agents", &[("workspace", key)]) } else { revision_url("/agents", key, reference, id, "", &[("op", links.map_or("", |l| l.op.as_str()))]) }, "Agents", page == "Agents").await?)
                        </nav>
                        <form action="/search" role="search" class="quick-search">
                            <input type="hidden" name="workspace" value=(key)>
                            if !id.is_empty() { <input type="hidden" name="from" value=(id)> }
                            if !reference.is_empty() { <input type="hidden" name="ref" value=(reference)> }
                            <input type="search" name="q" value=(if page=="Search"{query(cx,"q").unwrap_or_default()}else{String::new()}) disabled=(key.is_empty()) aria-label="Search repository" aria-keyshortcuts="?" title="Search repository (?)" placeholder="Search repository…" autocomplete="off" aria-controls="suggestions">
                            <div class="flyout" id="suggestions" hidden="hidden"></div>
                        </form></div>
                        toggle(pressed: false, attrs: attributes! { class="theme-toggle" type="button" hidden="hidden" aria-label="Dark mode" title="Toggle dark mode" }, "◐")
                    </div>
                </header>
                <div class="page-grid" tabindex="-1">if let Some(sidebar) = sidebar { (sidebar) }<main>
                    if let Some((subject, url)) = revision_notice {
                        <aside class="panel revision-notice">
                            <span>"You’re viewing " (subject) " from a different revision than this workspace’s working copy."</span>
                            <a class="button" href=(url)>"Go to working copy"</a>
                        </aside>
                    }
                    (body)
                </main></div>
            </body>
        </html>
    }
}

#[derive(serde::Deserialize)]
pub(crate) struct CheckoutForm {
    workspace: String,
    target: String,
    expected: String,
    action: garnet_helpers::CheckoutAction,
}

#[route(POST "/working-copy")]
pub(crate) async fn update_checkout(cx: &Cx, Form(form): Form<CheckoutForm>) -> Result<Response> {
    if !topcoat::router::request::headers(cx).contains_key("origin") {
        return Err(topcoat::router::error::forbidden().into());
    }
    let sources = app_context::<Sources>(cx);
    sources
        .edit_checkout(
            sources.workspace_id(&form.workspace)?,
            garnet_helpers::CheckoutEdit {
                action: form.action,
                expected: form.expected,
                target: form.target,
            },
        )
        .await?;
    Ok(Response::builder()
        .status(303)
        .header("location", picker_url("/", &form.workspace, "@", "", ""))
        .body(Body::empty())?)
}

async fn section_path(cx: &Cx, root: &str, url: &str, current: Option<&str>) -> Result {
    view! { cx => <nav class="breadcrumb" aria-label="Breadcrumb">
        <a href=(url) aria-current=(if current.is_none() { "page" } else { "false" })>(root)</a>
        if let Some(title) = current { <span class="muted">" / "</span><h1 class="path-title" aria-current="page">(title)</h1> }
    </nav> }
}

#[derive(Copy, Clone, PartialEq)]
enum FileMode {
    New,
    Edit,
}

async fn breadcrumbs(
    cx: &Cx,
    links: &Links,
    path: &RepoPath,
    workspace: &str,
    checkout: Option<&str>,
    editing: Option<FileMode>,
) -> Result {
    let mut parts = Vec::new();
    let mut current = RepoPathBuf::root();
    for component in path.components() {
        current = current.join(component);
        parts.push((component.as_internal_str(), links.tree(&current)));
    }
    let filename = if editing == Some(FileMode::Edit) {
        parts.pop().map_or("", |(name, _)| name)
    } else {
        ""
    };
    let is_working_copy = checkout == Some(links.id.as_str());
    view! { cx =>
        <div class="toolbar path-bar">
            <nav class="breadcrumb" aria-label="Repository path">
                <a href=(links.tree(RepoPath::root()))>"Files"</a>
                for (index, (name, url)) in parts.iter().enumerate() {
                    <span class="muted">" / "</span>if editing.is_none() && index + 1 == parts.len() {
                        <h1 class="path-title" aria-current="page">(name)</h1>
                    } else { <a href=(url)>(name)</a> }
                }
                if editing.is_some() {
                    <span class="muted">" / "</span>
                    text_input(attrs: attributes! { form="file-editor" name="filename" class="breadcrumb-filename" required="required" aria-label="File name" placeholder="File name" value=(filename) })
                }
            </nav>
            if editing.is_some() { <div class="file-commit-actions"><a class="button" href=(links.tree(path))>"Cancel"</a>
                button(attrs: attributes! { form="file-editor" name="commit" class="primary" type="submit" data-rebase-label="Save" disabled="disabled" }, "Save Changes")</div> }
            if let Some(expected) = checkout {
                button(attrs: attributes! { class="wc-control" type="button" popovertarget="wc-actions" }, (if is_working_copy { "Working Copy ▾" } else { "Make Working Copy ▾" }))
                <div popover="auto" id="wc-actions" class="switch-options"><small>(workspace) " · " <code title=(&links.id)>(short(&links.id))</code></small>
                    <form method="post" action="/working-copy"><input type="hidden" name="workspace" value=(&links.workspace)><input type="hidden" name="target" value=(&links.id)><input type="hidden" name="expected" value=(expected)>
                        if !is_working_copy {
                            button(attrs: attributes! { name="action" value="switch" }, "Switch"<small>"Make this the working copy"</small>)
                        }
                        button(attrs: attributes! { name="action" value="new" }, "Start a fresh commit here"<small>"Create an empty child commit"</small>)
                        if !is_working_copy {
                            button(attrs: attributes! { name="action" value="rebase" }, "Rebase"<small>"Rebase on top of this commit"</small>)
                        }
                    </form>
                </div>
            } else if links.workspace.is_empty() {
                button(attrs: attributes! { class="wc-control flat-tab" type="button" aria-controls="workspace-selector" }, "Select Workspace")
            }
        </div>
    }
}

#[derive(Clone, Default)]
struct Links {
    workspace: String,
    reference: String,
    id: String,
    op: String,
    previous: String,
}

impl Links {
    fn browsing_ref(&self) -> &str {
        if self.reference.is_empty() {
            &self.id
        } else {
            &self.reference
        }
    }

    fn change(&self, id: &str) -> String {
        link(
            &format!("/revisions/{id}"),
            &[
                ("workspace", &self.workspace),
                ("ref", self.browsing_ref()),
                ("viewed", &self.id),
                ("op", &self.op),
                ("prev", &self.previous),
            ],
        )
    }

    fn tree(&self, path: &RepoPath) -> String {
        self.file_view(path, "")
    }

    fn file_view(&self, path: &RepoPath, mode: &str) -> String {
        tree_url(
            &self.workspace,
            &self.reference,
            &self.id,
            path.as_internal_file_string(),
            mode,
            &self.op,
        )
    }

    fn history(&self, path: &RepoPath) -> String {
        self.route(
            "/history",
            &[("op", &self.op), ("path", path.as_internal_file_string())],
        )
    }

    fn route(&self, page: &str, params: &[(&str, &str)]) -> String {
        revision_url(page, &self.workspace, &self.reference, &self.id, "", params)
    }

    fn commit(&self, id: &str, path: Option<&RepoPath>, parent: Option<&str>) -> String {
        link(
            &format!("/commit/{id}"),
            &[
                ("workspace", &self.workspace),
                ("ref", self.browsing_ref()),
                ("viewed", &self.id),
                ("op", &self.op),
                ("prev", &self.previous),
                ("path", path.map_or("", RepoPath::as_internal_file_string)),
                ("parent", parent.unwrap_or_default()),
            ],
        )
    }
}

fn segment(value: &str) -> String {
    form_urlencoded::byte_serialize(value.as_bytes())
        .collect::<String>()
        .replace('+', "%20")
}

fn tree_url(
    workspace: &str,
    reference: &str,
    id: &str,
    path: &str,
    mode: &str,
    op: &str,
) -> String {
    revision_url(
        "/tree",
        workspace,
        reference,
        id,
        path,
        &[("op", op), ("view", mode)],
    )
}

fn revision_url(
    page: &str,
    workspace: &str,
    reference: &str,
    id: &str,
    path: &str,
    params: &[(&str, &str)],
) -> String {
    let (url, moving) = revision_path(page, workspace, reference, id, path);
    let mut pairs = vec![("workspace", if moving { "" } else { workspace })];
    pairs.extend_from_slice(params);
    link(&url, &pairs)
}

fn revision_path(
    page: &str,
    workspace: &str,
    reference: &str,
    id: &str,
    path: &str,
) -> (String, bool) {
    let moving = !workspace.is_empty() && (reference == "@" || reference.starts_with("local:"));
    let mut url = format!("{page}/{}", segment(if moving { workspace } else { id }));
    if moving {
        if let Some(name) = reference.strip_prefix("local:") {
            url.push('/');
            url.push_str(&segment(name));
        } else if !path.is_empty() {
            url.push_str("/@");
        }
    }
    for part in path.split('/').filter(|s| !s.is_empty()) {
        url.push('/');
        url.push_str(&segment(part));
    }
    (url, moving)
}

fn picker_url(destination: &str, workspace: &str, reference: &str, id: &str, path: &str) -> String {
    if destination == "/" {
        tree_url(workspace, reference, id, path, "", "")
    } else {
        revision_url(destination, workspace, reference, id, "", &[])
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

pub(super) fn query(cx: &Cx, name: &str) -> Option<String> {
    form_urlencoded::parse(uri(cx).query()?.as_bytes())
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
}

fn is_root(commit: &Commit) -> bool {
    commit.id() == commit.store().root_commit_id()
}

fn summary(commit: &Commit) -> &str {
    if is_root(commit) {
        return "Beginning of history";
    }
    commit
        .description()
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("(No description)")
}

struct SafeMarkdown(String);

impl NodeViewParts for SafeMarkdown {
    fn into_view_parts(self, _cx: &Cx, parts: &mut PartsWriter<'_>) {
        parts.push_string_unescaped(self.0);
    }
}

async fn markdown(cx: &Cx, text: &str) -> SafeMarkdown {
    let mut batch = app_context::<Service>(cx).batch();
    let document = PreparedMarkdown::new(text, &mut batch);
    document.finish(&mut batch.resolve().await)
}

// The Markdown renderer always escapes user HTML (including frontmatter), so
// only this fence callback can place this literal comment in its output.
const NATIVE_FENCE: &str = "<!--garnet-native-fence-->";

struct PreparedMarkdown {
    html: String,
    fences: Vec<(Key, String, String)>,
}

impl PreparedMarkdown {
    fn new(text: &str, batch: &mut Batch<'_>) -> Self {
        let mut fences = Vec::new();
        let html = garnet_markdown::render(text, |info, source| {
            let plain = garnet_markdown::plain_fence(info, source);
            let Some(key) = batch.fence(info, source) else {
                return plain;
            };
            fences.push((key, source.to_owned(), plain));
            NATIVE_FENCE.to_owned()
        });
        Self { html, fences }
    }

    fn finish(self, markup: &mut Markup) -> SafeMarkdown {
        if self.fences.is_empty() {
            return SafeMarkdown(self.html);
        }
        let mut html = String::with_capacity(self.html.len());
        let mut pieces = self.html.split(NATIVE_FENCE);
        html.push_str(pieces.next().unwrap());
        for (key, source, plain) in self.fences {
            let highlighted = markup.attempt(false, |paint| {
                let tokens = paint.tokens(key)?;
                paint.paint(&source, 0..source.len(), &tokens)?
            });
            if let Some(code) = highlighted {
                html.push_str("<pre><code data-prehighlighted=\"true\">");
                html.push_str(code.as_str());
                html.push_str("</code></pre>\n");
            } else {
                html.push_str(&plain);
            }
            html.push_str(pieces.next().unwrap());
        }
        SafeMarkdown(html)
    }
}
