use super::*;
use crate::search_input::Query;
use garnet_issues::IssueDocument;

pub(super) async fn document(commit: &Commit, id: &str) -> Result<IssueDocument> {
    garnet_issues::find_document(commit, id)
        .await
        .map_err(|e| bad_request(e.to_string()))?
        .ok_or_else(|| not_found().into())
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
    let engine = app_context::<Sources>(cx)
        .workspace(&links.workspace)
        .await?;
    garnet_issues::matching_ids(engine.as_ref(), &links.id, query)
        .await
        .map_err(|e| bad_request(e.to_string()).into())
}

pub(super) async fn page(cx: &Cx, repo: std::sync::Arc<jj_lib::repo::ReadonlyRepo>, commit: &Commit, links: &Links) -> Result {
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
            (editor::composer(cx,&doc.description,"Description",12,false).await?)
            <div><label for="issue-tags">"Tags"</label><input id="issue-tags" name="tags" placeholder="Space-separated tags" value=(garnet_issues::format_tags(&doc.tags))></div>
            <div class="issue-actions"><a href=(url(&id,""))>"Cancel"</a>button(attrs: attributes! { class="primary" name="action" value=(if new{"create"}else{"edit"}) }, (if new{"Create issue"}else{"Save changes"}))</div></form>};
        }
        let doc = std::sync::Arc::new(doc);
        let attribution = repository::local_query({
            let (commit, id, doc) = (commit.clone(), id.clone(), doc.clone());
            move || async move {
                Ok(garnet_issues::history::attribution(&repo, &commit, &id, doc).await
                    .map_err(|e| bad_request(e.to_string()))?)
            }
        }).await?;
        let (state_action, state_label) = if doc.closed { ("reopen", "Reopen issue") } else { ("close", "Close issue") };
        return view! {cx => <a href=(url("",""))>"Issues"</a><div class="issue-heading"><h1>(&doc.title)</h1><div class="issue-actions"><a class="button" href=(url(&id,"edit"))>"Edit issue"</a>
            <form id="issue-state-form" method="post" action="/issues">(hidden(cx,links,&id).await?)button(attrs: attributes! { name="action" value=(state_action) }, (state_label))</form>
        </div></div>
        <article class="panel"><div class="panel-heading"><span class=(if doc.closed{"issue-state closed"}else{"issue-state"})>(if doc.closed{"Closed"}else{"Open"})</span> " " (&doc.author) " " (&doc.created) <small class="muted">(attribution[0].label())</small>
        for tag in &doc.tags {" " <a class="badge" href=(tag_url(workspace,reference,&Query::default(),tag))>(tag)</a>}</div><div class="prose">(markdown(&doc.description))</div></article>
        for (i,(author,date,body)) in doc.comments.iter().enumerate(){<article class="panel" id=(format!("comment-{}",i+1))>
            <details class="comment-edit"><summary class="panel-heading"><span>(author) " · " (date) <small class="muted">(attribution[i+1].label())</small></span><span class="button flat-tab">"Edit comment"</span></summary>
                <form method="post" action="/issues" class="issue-editor issue-compose">(hidden(cx,links,&id).await?)<input type="hidden" name="comment_index" value=(i)>(editor::composer(cx,body,"Edit comment",4,true).await?)<div class="issue-actions">button(attrs: attributes! { class="primary" name="action" value="edit-comment" }, "Save comment")</div></form>
            </details><div class="prose">(markdown(body))</div></article>}
        <form class="issue-editor issue-compose" method="post" action="/issues">(hidden(cx,links,&id).await?)(editor::composer(cx,"","Add a comment",4,true).await?)
            <div class="issue-actions">
                button(attrs: attributes! { form="issue-state-form" name="action" value=(state_action) }, (state_label))
                button(attrs: attributes! { class="primary" name="action" value="comment" }, "Comment")
            </div>
        </form>
        <div class="issue-actions"><details><summary>"Delete issue"</summary><form method="post" action="/issues">(hidden(cx,links,&id).await?)<p>"Delete this issue and its comments?"</p>button(attrs: attributes! { name="action" value="delete" }, "Confirm deletion")</form></details></div>};
    }
    let text = query(cx, "q")
        .unwrap_or_else(|| query(cx, "state").map_or(String::new(), |s| format!(":status: {s}")));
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
    let ids = match issue_ids(cx, links, &Query::default()).await {
        Ok(ids) => ids,
        // A plain jj repository may have no workspace search service.
        Err(_) => garnet_issues::ids(commit)
            .await
            .map_err(|e| bad_request(e.to_string()))?,
    };
    let mut authors = std::collections::BTreeSet::new();
    let mut available_tags = std::collections::BTreeMap::new();
    let mut rows = vec![];
    let mut counts = [0; 2];
    for id in &ids {
        let doc = document(commit, id).await?;
        if !doc.author.is_empty() {
            authors.insert(doc.author.clone());
        }
        for tag in &doc.tags {
            available_tags
                .entry(tag.to_ascii_lowercase())
                .or_insert_with(|| tag.clone());
        }
        if matching.as_ref().is_some_and(|ids| !ids.contains(id)) {
            continue;
        }
        if doc.matches(q.get("author"), "", &q.tags()) {
            counts[usize::from(doc.closed)] += 1;
            if doc.matches("", q.get("status"), &[]) {
                rows.push((id, doc));
            }
        }
    }
    rows.sort_by(|a, b| a.1.title.cmp(&b.1.title));
    let menus = [
        (
            "tag",
            "Tags",
            available_tags.into_values().collect::<Vec<_>>(),
        ),
        ("author", "Author", authors.into_iter().collect()),
    ];
    let results = view! {cx => <section class="panel" id="issue-results"><div class="panel-heading issue-states">for (key,label,n) in [("","All",counts[0]+counts[1]),("open","Open",counts[0]),("closed","Closed",counts[1])]{<form action="/issues" data-status=(key)><input type="hidden" name="workspace" value=(workspace)><input type="hidden" name="ref" value=(reference)><input type="hidden" name="q" value=(q.with("status",key))>button(attrs: attributes! { class="flat-tab" aria-current=(if q.get("status")==key{"page"}else{"false"}) }, (label) " " (n))</form>}
        <div class="issue-filter-menus">for (key,label,values) in menus {
            button(attrs: attributes! { type="button" class="flat-tab" popovertarget=(format!("issue-filter-{key}")) }, (label))
            <div class="switch-options" id=(format!("issue-filter-{key}")) popover="auto" aria-label=(label)>
                if values.is_empty() { <small>"None available"</small> }
                for value in values { <a data-filter=(key) data-value=(&value) href=(link("/issues",&[("workspace",workspace),("ref",reference),("q",&q.with(key,&value))]))>(&value)</a> }
            </div>
        }</div></div>
    if rows.is_empty(){<p class="message muted">"No matching issues."</p>}<ul class="issue-list">for (id,doc) in rows{<li><span class=(if doc.closed{"issue-state closed"}else{"issue-state"})>(if doc.closed{"Closed"}else{"Open"})</span><div><a href=(url(&id,""))>(doc.title)</a><small class="muted">(doc.author)</small></div>for tag in doc.tags{<a class="badge" href=(tag_url(workspace,reference,&q,&tag))>(tag)</a>}</li>}</ul></section>}?;
    if fragment {
        return Ok(results);
    }
    view! {cx => <div class="issue-heading"><h1>"Issues"</h1><a class="button primary" href=(url("","new"))>"New issue"</a></div><form action="/issues" class="issue-filter"><input type="hidden" name="workspace" value=(workspace)><input type="hidden" name="ref" value=(reference)><input type="search" name="q" value=(&text) placeholder="Filter issues by text, author, tag, or status" aria-label="Search issues">
    </form><small id="issue-search-status" role="status"></small>(results)}
}
