use super::*;
use crate::search_input::Query;
use garnet_issues::IssueDocument;

pub(super) async fn document(commit: &Commit, id: &str) -> Result<IssueDocument> {
    let name = garnet_issues::path(id).ok_or_else(|| bad_request("Invalid issue ID"))?;
    let path = parse_path(name)?;
    match repository::content(commit, &path).await? {
        Content::Text(text) => Ok(IssueDocument::parse(&text)),
        _ => Err(not_found().into()),
    }
}
fn tag_url(workspace: &str, reference: &str, q: &Query, tag: &str) -> String {
    link(
        "/issues",
        &[
            ("workspace", workspace),
            ("ref", reference),
            ("q", &q.with("tag", tag)),
        ],
    )
}
async fn hidden(cx: &Cx, links: &Links, id: &str) -> Result {
    view! {cx => <input type="hidden" name="workspace" value=(&links.workspace)><input type="hidden" name="reference" value=(&links.reference)><input type="hidden" name="base" value=(&links.id)><input type="hidden" name="id" value=(id)>}
}

async fn issue_ids(
    cx: &Cx,
    links: &Links,
    query: &Query,
) -> Result<std::collections::BTreeSet<String>> {
    use futures::StreamExt as _;
    use garnet_repo::search::*;
    let engine = app_context::<Sources>(cx)
        .workspace(&links.workspace)
        .await?;
    let mut stream = engine.search_files(query.files(
        FileQuery {
            scope: Scope::Commit(links.id.clone()),
            ..Default::default()
        },
        true,
    ));
    let mut ids = std::collections::BTreeSet::new();
    while let Some(event) = stream.next().await {
        if let Event::Hit(hit) = event.map_err(|e| bad_request(e.to_string()))?
            && let Some(id) = garnet_issues::id_from_path(&hit.path)
        {
            ids.insert(id.to_owned());
        }
    }
    Ok(ids)
}

pub(super) async fn page(cx: &Cx, commit: &Commit, links: &Links) -> Result {
    let workspace = &links.workspace;
    let reference = &links.reference;
    let url = |id: &str, action: &str| {
        link(
            "/issues",
            &[
                ("workspace", workspace),
                ("ref", reference),
                ("id", id),
                (action, if action.is_empty() { "" } else { "1" }),
            ],
        )
    };
    let new = query(cx, "new").is_some();
    let id = query(cx, "id").unwrap_or_default();
    if new || !id.is_empty() {
        let doc = if new {
            IssueDocument::default()
        } else {
            document(commit, &id).await?
        };
        if new || query(cx, "edit").is_some() {
            return view! {cx => <a href=(url("",""))>"Issues"</a>
            <form method="post" action="/issues" class="issue-editor issue-compose">(hidden(cx,links,&id).await?)
            <input class="issue-title" name="title" aria-label="Issue title" placeholder="Issue title" maxlength="240" required="required" value=(&doc.title)>
            <textarea name="markdown" aria-label="Description" placeholder="Add a description…" rows="12">(&doc.description)</textarea>
            <div><label for="issue-tags">"Tags"</label><input id="issue-tags" name="tags" placeholder="Space-separated tags" value=(doc.tags.iter().map(|tag| if tag.contains(char::is_whitespace) { format!("\"{tag}\"") } else { tag.clone() }).collect::<Vec<_>>().join(" "))></div>
            <div class="issue-actions"><a href=(url(&id,""))>"Cancel"</a>button(attrs: attributes! { class="primary" name="action" value=(if new{"create"}else{"edit"}) }, (if new{"Create issue"}else{"Save changes"}))</div></form>};
        }
        let doc = std::sync::Arc::new(doc);
        let attribution = issue_history::attribution(commit, &id, doc.clone()).await?;
        return view! {cx => <a href=(url("",""))>"Issues"</a><div class="issue-heading"><h1>(&doc.title)</h1><div class="issue-actions"><a class="button" href=(url(&id,"edit"))>"Edit issue"</a></div></div>
        <article class="panel"><div class="panel-heading"><span class=(if doc.closed{"issue-state closed"}else{"issue-state"})>(if doc.closed{"Closed"}else{"Open"})</span> " " (&doc.author) " " (&doc.created) <small class="muted">(attribution[0].label())</small>
        for tag in &doc.tags {" " <a class="badge" href=(tag_url(workspace,reference,&Query::default(),tag))>(tag)</a>}</div><div class="prose">(markdown(&doc.description))</div></article>
        for (i,(author,date,body)) in doc.comments.iter().enumerate(){<article class="panel" id=(format!("comment-{}",i+1))><div class="panel-heading">(author) " · " (date) <small class="muted">(attribution[i+1].label())</small></div><div class="prose">(markdown(body))</div>
            <details class="comment-edit"><summary>"Edit comment"</summary><form method="post" action="/issues" class="issue-editor">(hidden(cx,links,&id).await?)<input type="hidden" name="comment_index" value=(i)><label>"Comment"<textarea name="markdown" rows="4" required="required">(body)</textarea></label><div class="issue-actions">button(attrs: attributes! { name="action" value="edit-comment" }, "Save comment")</div></form></details></article>}
        <form id="issue-state-form" method="post" action="/issues">(hidden(cx,links,&id).await?)</form>
        <form class="panel issue-editor" method="post" action="/issues">(hidden(cx,links,&id).await?)<label>"Add a comment"<textarea name="markdown" rows="3" required="required"></textarea></label>
            <div class="issue-actions">
                button(attrs: attributes! { form="issue-state-form" name="action" value=(if doc.closed{"reopen"}else{"close"}) }, (if doc.closed{"Reopen issue"}else{"Close issue"}))
                button(attrs: attributes! { class="primary" name="action" value="comment" }, "Comment")
            </div>
        </form>
        <div class="issue-actions"><details><summary>"Delete issue"</summary><form method="post" action="/issues">(hidden(cx,links,&id).await?)<p>"Delete this issue and its comments?"</p>button(attrs: attributes! { name="action" value="delete" }, "Confirm deletion")</form></details></div>};
    }
    let text = query(cx, "q")
        .unwrap_or_else(|| query(cx, "state").map_or(String::new(), |s| format!("status:{s}")));
    let text = match query(cx, "tag").filter(|tag| !tag.is_empty()) {
        Some(tag) => Query::parse(&text).with("tag", &tag),
        None => text,
    };
    let q = Query::parse(&text);
    let fragment = query(cx, "fragment").is_some();
    let filtered = !q.text.is_empty()
        || ["path", "-path", "language"]
            .iter()
            .any(|key| !q.get(key).is_empty());
    let matching = if filtered {
        Some(issue_ids(cx, links, &q).await?)
    } else {
        None
    };
    // Build the picker from the whole revision once. Live results only need matching IDs.
    let all_ids;
    let ids = match &matching {
        Some(ids) if fragment => ids,
        _ => {
            all_ids = match issue_ids(cx, links, &Query::default()).await {
                Ok(ids) => ids,
                // A plain jj repository may have no workspace search service.
                Err(_) => {
                    let path = parse_path(".issues".into())?;
                    let mut ids = std::collections::BTreeSet::new();
                    if !commit
                        .tree()
                        .path_value(&path)
                        .await
                        .map_err(|e| bad_request(e.to_string()))?
                        .is_absent()
                        && let Content::Directory(entries) =
                            repository::content(commit, &path).await?
                    {
                        ids.extend(entries.iter().filter_map(|e| {
                            garnet_issues::id_from_path(e.path.as_internal_file_string())
                                .map(str::to_owned)
                        }));
                    }
                    ids
                }
            };
            &all_ids
        }
    };
    let mut available_tags = std::collections::BTreeMap::new();
    let mut rows = vec![];
    let mut counts = [0; 2];
    for id in ids {
        let doc = document(commit, id).await?;
        if !fragment {
            for tag in &doc.tags {
                available_tags
                    .entry(tag.to_ascii_lowercase())
                    .or_insert_with(|| tag.clone());
            }
            if matching.as_ref().is_some_and(|ids| !ids.contains(id)) {
                continue;
            }
        }
        if doc.matches(q.get("author"), "", &q.tags()) {
            counts[usize::from(doc.closed)] += 1;
            if doc.matches("", q.get("status"), &[]) {
                rows.push((id, doc));
            }
        }
    }
    rows.sort_by(|a, b| a.1.title.cmp(&b.1.title));
    let results = view! {cx => <section class="panel" id="issue-results"><div class="panel-heading issue-states">for (key,label,n) in [("","All",counts[0]+counts[1]),("open","Open",counts[0]),("closed","Closed",counts[1])]{<a aria-current=(if q.get("status")==key{"page"}else{"false"}) data-status=(key) href=(link("/issues",&[("workspace",workspace),("ref",reference),("q",&q.with("status",key))]))>(label) " " (n)</a>}</div>
    if rows.is_empty(){<p class="message muted">"No matching issues."</p>}<ul class="issue-list">for (id,doc) in rows{<li><span class=(if doc.closed{"issue-state closed"}else{"issue-state"})>(if doc.closed{"Closed"}else{"Open"})</span><div><a href=(url(&id,""))>(doc.title)</a><small class="muted">(doc.author)</small></div>for tag in doc.tags{<a class="badge" href=(tag_url(workspace,reference,&q,&tag))>(tag)</a>}</li>}</ul></section>}?;
    if fragment {
        return Ok(results);
    }
    view! {cx => <div class="issue-heading"><h1>"Issues"</h1><a class="button primary" href=(url("","new"))>"New issue"</a></div><form action="/issues" class="issue-filter"><input type="hidden" name="workspace" value=(workspace)><input type="hidden" name="ref" value=(reference)><input type="search" name="q" value=(&text) placeholder="Filter issues by text, author, tag, or status" aria-label="Search issues">
    <select name="tag" aria-label="Add a tag filter" disabled=(available_tags.is_empty())><option value="">(if available_tags.is_empty(){"No tags"}else{"Tags"})</option>
        for tag in available_tags.values() { <option value=(tag)>(tag)</option> }
    </select>button("Filter")</form><small id="issue-search-status" role="status"></small>(results)}
}
