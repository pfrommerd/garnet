use super::*;
use crate::search_input::Query;
use garnet_issues::IssueDocument;

pub(super) async fn document(commit: &Commit, id: &str) -> Result<IssueDocument> {
    garnet_issues::find_document(commit, id)
        .await
        .map_err(|e| bad_request(e.to_string()))?
        .ok_or_else(|| not_found().into())
}
fn tag_url(links: &Links, q: &Query, tag: &str) -> String {
    links.route("/issues", &[("q", &q.with("tag", tag))])
}
async fn hidden(cx: &Cx, links: &Links, id: &str) -> Result {
    view! {cx => <input type="hidden" name="workspace" value=(&links.workspace)><input type="hidden" name="reference" value=(links.browsing_ref())><input type="hidden" name="base" value=(&links.id)><input type="hidden" name="id" value=(id)><p role="alert" class="save-error" hidden="hidden"></p>}
}

async fn issue_ids(
    cx: &Cx,
    workspace: &str,
    commit: &Commit,
    query: &Query,
) -> Result<std::collections::BTreeSet<String>> {
    app_context::<Sources>(cx)
        .workspace_search(workspace)?
        .matching_issue_ids(commit.id().clone(), query)
        .await
        .map_err(|e| bad_request(e.to_string()).into())
}

pub(super) async fn page(
    cx: &Cx,
    repo: Option<std::sync::Arc<jj_lib::repo::ReadonlyRepo>>,
    commit: &Commit,
    links: &Links,
) -> Result {
    let workspace = &links.workspace;
    let base = links.route("/issues", &[]);
    let (action_path, scoped) = base
        .split_once('?')
        .map_or((base.as_str(), false), |(p, _)| (p, true));
    let url = |id: &str, action: &str| {
        links.route(
            "/issues",
            &[
                ("id", id),
                (action, if action.is_empty() { "" } else { "1" }),
            ],
        )
    };
    let new = query(cx, "new").is_some();
    let id = query(cx, "id").unwrap_or_default();
    if new || !id.is_empty() {
        if repo.is_none() && (new || query(cx, "edit").is_some()) {
            return Err(bad_request("Select a workspace to edit issues").into());
        }
        let doc = if new {
            IssueDocument::default()
        } else {
            document(commit, &id).await?
        };
        if new || query(cx, "edit").is_some() {
            return view! {cx => <div class="toolbar path-bar">(section_path(cx,"Issues",&base,Some(if new {"Create Issue"} else {"Edit issue"})).await?)</div>
            <form method="post" action="/issues" data-rebase-form="true" class="issue-editor issue-compose">(hidden(cx,links,&id).await?)
            <input class="issue-title" name="title" aria-label="Issue title" placeholder="Issue title" maxlength="240" required="required" value=(&doc.title)>
            (editor::composer(cx,&doc.description,"Description",12,false).await?)
            <div><label for="issue-tags">"Tags"</label><input id="issue-tags" name="tags" placeholder="Space-separated tags" value=(garnet_issues::format_tags(&doc.tags))></div>
            <div class="issue-actions"><a href=(url(&id,""))>"Cancel"</a>button(attrs: attributes! { class=(if new {"issue-positive"} else {"primary"}) name="action" value=(if new{"create"}else{"edit"}) data-rebase-label=(if new { "Create issue" } else { "Save" }) disabled="disabled" }, (if new{"Create Issue"}else{"Save changes"}))</div></form>};
        }
        let doc = std::sync::Arc::new(doc);
        let mut batch = app_context::<Service>(cx).batch();
        let description = PreparedMarkdown::new(&doc.description, &mut batch);
        let comments: Vec<_> = doc
            .comments
            .iter()
            .map(|comment| PreparedMarkdown::new(&comment.body, &mut batch))
            .collect();
        let mut markup = batch.resolve().await;
        let description = description.finish(&mut markup);
        let comments = comments
            .into_iter()
            .map(|comment| comment.finish(&mut markup));
        let Some(repo) = repo else {
            return view! {cx => <div class="toolbar path-bar">(section_path(cx,"Issues",&base,Some(&doc.title)).await?)</div>
                <article class="panel"><div class="panel-heading"><span class="issue-state">(if doc.closed {"Closed"} else {"Open"})</span> " " (&doc.author) " " (&doc.created)
                for tag in &doc.tags { " " <a class="badge" href=(tag_url(links,&Query::default(),tag))>(tag)</a> }</div><div class="prose">(description)</div></article>
                for (i,(comment, body)) in doc.comments.iter().zip(comments).enumerate() { <article class="panel" id=(format!("comment-{}",i+1))><div class="panel-heading">(&comment.author) " · " (&comment.created)</div><div class="prose">(body)</div></article> }
            };
        };
        let attribution = repository::local_query({
            let (commit, id, doc) = (commit.clone(), id.clone(), doc.clone());
            move || async move {
                Ok(
                    garnet_issues::history::attribution(&repo, &commit, &id, doc)
                        .await
                        .map_err(|e| bad_request(e.to_string()))?,
                )
            }
        })
        .await?;
        let (state_action, state_label) = if doc.closed {
            ("reopen", "Reopen issue")
        } else {
            ("close", "Close issue")
        };
        return view! {cx => <div class="toolbar path-bar">(section_path(cx,"Issues",&base,Some(&doc.title)).await?)<div class="issue-actions"><a class="button" href=(url(&id,"edit"))>"Edit issue"</a>
            <form id="issue-state-form" method="post" action="/issues" data-rebase-form="true">(hidden(cx,links,&id).await?)button(attrs: attributes! { name="action" value=(state_action) data-rebase-label=(state_label) disabled="disabled" }, (state_label))</form>
        </div></div>
        <article class="panel"><div class="panel-heading"><span class=(if doc.closed{"issue-state closed"}else{"issue-state"})>(if doc.closed{"Closed"}else{"Open"})</span> " " (&doc.author) " " (&doc.created) <small class="muted">(attribution[0].label())</small>
        for tag in &doc.tags {" " <a class="badge" href=(tag_url(links,&Query::default(),tag))>(tag)</a>}</div><div class="prose">(description)</div></article>
        for (i,(comment, body)) in doc.comments.iter().zip(comments).enumerate(){<article class="panel" id=(format!("comment-{}",i+1))>
            <details class="comment-edit"><summary class="panel-heading"><span>(&comment.author) " · " (&comment.created) <small class="muted">(attribution[i+1].label())</small></span><span class="button flat-tab">"Edit comment"</span></summary>
                <form method="post" action="/issues" data-rebase-form="true" class="issue-editor issue-compose">(hidden(cx,links,&id).await?)<input type="hidden" name="comment_index" value=(i)>(editor::composer(cx,&comment.body,"Edit comment",4,true).await?)<div class="issue-actions">button(attrs: attributes! { class="primary" name="action" value="edit-comment" data-rebase-label="Save comment" disabled="disabled" }, "Save comment")</div></form>
            </details><div class="prose">(body)</div></article>}
        <form class="issue-editor issue-compose" method="post" action="/issues" data-rebase-form="true">(hidden(cx,links,&id).await?)(editor::composer(cx,"","Add a comment",4,true).await?)
            <div class="issue-actions">
                button(attrs: attributes! { class=(if doc.closed {""} else {"issue-positive"}) form="issue-state-form" name="action" value=(state_action) data-rebase-label=(state_label) disabled="disabled" }, (state_label))
                button(attrs: attributes! { class="primary" name="action" value="comment" data-rebase-label="Comment" disabled="disabled" }, "Comment")
            </div>
        </form>};
    }
    let text = query(cx, "q").unwrap_or_default();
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
    let matching = if filtered && !workspace.is_empty() {
        Some(issue_ids(cx, workspace, commit, &q).await?)
    } else {
        None
    };
    let ids = garnet_issues::ids(commit)
        .await
        .map_err(|e| bad_request(e.to_string()))?;
    let mut authors = std::collections::BTreeSet::new();
    let mut available_tags = std::collections::BTreeMap::new();
    let mut rows = vec![];
    let mut counts = [0; 2];
    for id in &ids {
        let doc = if filtered && workspace.is_empty() {
            document(commit, id).await?
        } else {
            let Some(doc) = garnet_issues::issue_description(commit, id)
                .await
                .map_err(|e| bad_request(e.to_string()))?
            else {
                continue;
            };
            doc
        };
        if filtered
            && workspace.is_empty()
            && ![&doc.title, &doc.description]
                .into_iter()
                .chain(doc.comments.iter().map(|c| &c.body))
                .any(|s| s.to_lowercase().contains(&q.text.to_lowercase()))
        {
            continue;
        }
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
    let results = view! {cx => <section class="panel" id="issue-results"><div class="panel-heading issue-states">for (key,label,n) in [("","All",counts[0]+counts[1]),("open","Open",counts[0]),("closed","Closed",counts[1])]{<form action=(action_path) data-status=(key)>if scoped { <input type="hidden" name="workspace" value=(workspace)> }<input type="hidden" name="q" value=(q.with("status",key))>button(attrs: attributes! { class="flat-tab" aria-current=(if q.get("status")==key{"page"}else{"false"}) }, (label) " " (n))</form>}
        <div class="issue-filter-menus">for (key,label,values) in menus {
            button(attrs: attributes! { type="button" class="flat-tab" popovertarget=(format!("issue-filter-{key}")) }, (label))
            <div class="switch-options" id=(format!("issue-filter-{key}")) popover="auto" aria-label=(label)>
                if values.is_empty() { <small>"None available"</small> }
                for value in values { <a data-filter=(key) data-value=(&value) href=(links.route("/issues",&[("q",&q.with(key,&value))]))>(&value)</a> }
            </div>
        }</div></div>
    if rows.is_empty(){<p class="message muted">"No matching issues."</p>}<ul class="issue-list">for (id,doc) in rows{<li><span class=(if doc.closed{"issue-state closed"}else{"issue-state"})>(if doc.closed{"Closed"}else{"Open"})</span><div><a href=(url(&id,""))>(doc.title)</a><small class="muted">(doc.author)</small></div>for tag in doc.tags{<a class="badge" href=(tag_url(links,&q,&tag))>(tag)</a>}</li>}</ul></section>}?;
    if fragment {
        return Ok(results);
    }
    view! {cx => <div class="toolbar path-bar">(section_path(cx,"Issues",&base,None).await?)if !workspace.is_empty() { <a class="button issue-positive" href=(url("","new"))>"Create Issue"</a> }</div><form action=(action_path) class="issue-filter">if scoped { <input type="hidden" name="workspace" value=(workspace)> }<input type="search" name="q" value=(&text) placeholder="Filter issues by text, author, tag, or status" aria-label="Search issues">
    </form><small id="issue-search-status" role="status"></small>(results)}
}
