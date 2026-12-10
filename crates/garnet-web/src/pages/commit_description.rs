use topcoat::router::{StatusCode, response::IntoResponse};

use super::*;

#[derive(serde::Deserialize)]
pub(crate) struct DescriptionForm {
    description: String,
    descendants: usize,
}

pub(super) struct Draft {
    pub description: String,
    pub error: &'static str,
}

#[route(POST "/commit/{id}")]
pub(crate) async fn save(cx: &Cx, Form(form): Form<DescriptionForm>) -> Result<Response> {
    if !topcoat::router::request::headers(cx).contains_key("origin") {
        return Err(topcoat::router::error::forbidden().into());
    }
    let workspace =
        query(cx, "workspace").ok_or_else(|| bad_request("Select a workspace first"))?;
    let scope = app_context::<Sources>(cx).select(Some(workspace)).await?;
    let id = path_param::<Id>(cx);
    let commit = scope.source.commit(id).await?;
    match scope
        .source
        .amend_description(
            commit,
            form.description.replace("\r\n", "\n"),
            form.descendants,
        )
        .await?
    {
        Ok(amended) => {
            topcoat::router::error::see_other(url(cx, &amended, None, false)).into_response(cx)
        }
        Err(error) => {
            let draft = Draft {
                description: form.description,
                error,
            };
            let mut response = commit_detail(cx, id, Some(&draft))
                .await?
                .into_response(cx)?;
            *response.status_mut() = StatusCode::CONFLICT;
            Ok(response)
        }
    }
}

// Retain the diff selection. On success, leave the old operation and viewed commit behind.
pub(super) fn url(cx: &Cx, id: &str, snapshot: Option<&str>, edit: bool) -> String {
    let mut pairs: Vec<_> = ["workspace", "ref", "parent", "path"]
        .into_iter()
        .filter_map(|key| query(cx, key).map(|value| (key, value)))
        .collect();
    if let Some(op) = snapshot {
        pairs.push(("op", op.to_owned()));
        if let Some(viewed) = query(cx, "viewed") {
            pairs.push(("viewed", viewed));
        }
        if let Some(previous) = query(cx, "prev") {
            pairs.push(("prev", previous));
        }
    }
    if edit {
        pairs.push(("edit", "description".into()));
    }
    let pairs: Vec<_> = pairs
        .iter()
        .map(|(key, value)| (*key, value.as_str()))
        .collect();
    link(&format!("/commit/{id}"), &pairs)
}

pub(super) fn evolution_url(cx: &Cx, browsing: &Links, commit: &Commit, evolving: bool) -> String {
    let mut pairs: Vec<_> = ["op", "path", "parent"]
        .into_iter()
        .filter_map(|key| query(cx, key).map(|value| (key, value)))
        .filter(|(key, value)| {
            *key != "parent" || commit.parent_ids().iter().any(|id| id.hex() == *value)
        })
        .collect();
    if evolving {
        pairs.push(("evolution", "1".into()));
    }
    let mut params: Vec<_> = pairs
        .iter()
        .map(|(key, value)| (*key, value.as_str()))
        .collect();
    // Inspecting a version does not change the revision in the header switcher.
    params.extend([
        ("workspace", browsing.workspace.as_str()),
        ("ref", browsing.browsing_ref()),
        ("viewed", browsing.id.as_str()),
        ("prev", browsing.previous.as_str()),
    ]);
    format!(
        "{}#history-clock",
        link(&format!("/commit/{}", commit.id().hex()), &params)
    )
}

pub(super) async fn editor(
    cx: &Cx,
    url: &str,
    description: &str,
    descendants: Option<usize>,
    error: Option<&str>,
) -> Result {
    view! {cx => <form method="post" action=(url) class="commit-description-editor">
        if let Some(error) = error { <p class="commit-description-error" role="alert">(error)</p> }
        <textarea id="commit-description" name="description" aria-label="Commit description" rows="3" autofocus=(error.is_none())>"\n" (description)</textarea>
        <div class="commit-description-actions">
            <a class="button" href=(url)>"Cancel"</a>
            if let Some(count) = descendants {
                <input type="hidden" name="descendants" value=(count)>
                button(attrs: attributes! { class="issue-positive" type="submit" },
                    (match count {
                        0 => "Change Description".to_owned(),
                        1 => "Change and Rebase 1 Commit".to_owned(),
                        n => format!("Change and Rebase {n} Commits"),
                    }))
            }
        </div>
    </form>}
}
