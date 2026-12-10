use super::*;

pub(super) fn is_markdown(path: &RepoPath) -> bool {
    path.as_internal_file_string()
        .rsplit_once('.')
        .is_some_and(|(_, ext)| {
            ["md", "markdown", "mdown", "mkd"]
                .iter()
                .any(|s| ext.eq_ignore_ascii_case(s))
        })
}

pub(super) async fn composer(
    cx: &Cx,
    text: &str,
    label: &str,
    rows: usize,
    required: bool,
) -> Result {
    view! {cx => <div class="markdown-composer">
        <div class="composer-header" hidden="hidden"><div class="composer-tabs" role="tablist" aria-label="Editor mode">
            button(attrs: attributes! { type="button" role="tab" aria-selected="true" }, "Write")
            button(attrs: attributes! { type="button" role="tab" aria-selected="false" tabindex="-1" }, "Rendered preview")
        </div></div>
        <textarea name="markdown" aria-label=(label) placeholder=(label) rows=(rows) required=(required)>"\n" (text)</textarea>
        <div class="prose draft-preview" role="tabpanel" hidden="hidden"></div>
    </div>}
}

pub(super) async fn actions(cx: &Cx, links: &Links, path: &RepoPath, kind: &str) -> Result {
    let name = path.as_internal_file_string();
    view! {cx => button(attrs: attributes! { type="button" class="entry-actions flat-tab" popovertarget="file-action-menu" aria-haspopup="menu" aria-label=(format!("Actions for {}",name.rsplit('/').next().unwrap_or(name))) data-path=(name) data-kind=(kind) data-base=(&links.id) data-reference=(links.browsing_ref()) data-workspace=(&links.workspace) }, "⋯")}
}

pub(super) async fn action_menu(cx: &Cx) -> Result {
    use crate::components::{dropdown_menu_content, dropdown_menu_item, text_input};
    view! {cx =>
        dropdown_menu_content(attrs: attributes! { id="file-action-menu" aria-label="File actions" },
            dropdown_menu_item(attrs: attributes! { data-action="rename" }, "Rename")
            dropdown_menu_item(attrs: attributes! { data-action="delete" class="destructive" }, "Delete")
        )
        <div id="file-action-pane" class="panel file-action-pane" popover="auto" role="dialog"></div>
        for (action, label) in [("rename", "Rename"), ("delete", "Delete")] {
            <template id=(format!("file-{action}-editor"))><form class="file-action-form" method="post" action="/files/save">
                <input type="hidden" name="workspace"><input type="hidden" name="reference">
                <input type="hidden" name="base"><input type="hidden" name="path">
                <input type="hidden" name="action" value=(action)>
                if action == "rename" {
                    <label for="rename-filename">"New name"</label>
                    text_input(attrs: attributes! { id="rename-filename" name="filename" required="required" })
                } else {
                    <p id="file-delete-warning"></p>
                }
                <p role="alert" class="save-error" hidden="hidden"></p>
                <div class="file-action-buttons">
                    button(attrs: attributes! { type="button" data-cancel="true" }, "Cancel")
                    button(attrs: attributes! { type="submit" class=(if action == "delete" { "destructive" } else { "primary" }) data-rebase-label=(label) disabled="disabled" }, (label))
                </div>
            </form></template>
        }
    }
}

pub(super) async fn file(
    cx: &Cx,
    path: &RepoPath,
    links: &Links,
    text: &str,
    create: bool,
) -> Result {
    let reference = if links.reference.is_empty() {
        &links.id
    } else {
        &links.reference
    };
    view! {cx => <form id="file-editor" class="file-editor" method="post" action="/files/save" data-rebase-form="true">
        <input type="hidden" name="workspace" value=(&links.workspace)><input type="hidden" name="base" value=(&links.id)>
        <input type="hidden" name="reference" value=(reference)><input type="hidden" name="path" value=(path.as_internal_file_string())>
        if create { <input type="hidden" name="action" value="create"> }
        (composer(cx,text,"File contents",24,false).await?)
        <p role="alert" class="save-error" hidden="hidden"></p>
    </form>}
}

#[route(GET "/edit-impact")]
pub(crate) async fn impact(cx: &Cx) -> Result<Response> {
    let scope = selection(cx).await?;
    let base = query(cx, "base").ok_or_else(|| bad_request("Missing base revision"))?;
    let reference = query(cx, "reference")
        .filter(|r| !r.is_empty())
        .unwrap_or_else(|| base.clone());
    let heads = scope.source.heads().await?;
    let [head] = heads.as_slice() else {
        return Err(bad_request("Resolve the workspace’s operation heads before editing").into());
    };
    let repo = scope.source.load(&head.hex()).await?;
    let count = repository::local_query(move || async move {
        garnet_helpers::file_edit_rebase_count(&repo, &base, &reference)
            .await
            .map_err(|error| bad_request(error.to_string()).into())
    })
    .await?;
    Ok(Response::builder()
        .header("content-type", "text/plain; charset=utf-8")
        .body(Body::from(count.to_string()))?)
}

pub(super) fn rebase_conflict(error: &topcoat::Error) -> bool {
    // The edit may have gone through the daemon, which transports errors as text.
    error
        .to_string()
        .contains(garnet_helpers::REBASE_COUNT_CHANGED)
}

pub(super) fn rebase_conflict_response() -> Result<Response> {
    Ok(Response::builder()
        .status(409)
        .header("content-type", "text/plain; charset=utf-8")
        .body(Body::from(garnet_helpers::REBASE_COUNT_CHANGED))?)
}

#[derive(serde::Deserialize)]
pub(crate) struct FileForm {
    workspace: String,
    reference: String,
    path: String,
    base: String,
    markdown: Option<String>,
    #[serde(default)]
    action: String,
    #[serde(default)]
    filename: Option<String>,
    #[serde(default)]
    expected_descendants: Option<usize>,
}

#[route(POST "/files/save")]
pub(crate) async fn save(cx: &Cx, Form(form): Form<FileForm>) -> Result<Response> {
    if !topcoat::router::request::headers(cx).contains_key("origin") {
        return Err(topcoat::router::error::forbidden().into());
    }
    let sources = app_context::<Sources>(cx);
    let scope = sources.select(Some(form.workspace.clone())).await?;
    let mut path = parse_path(form.path)?;
    let base = scope.source.commit(&form.base).await?;
    let create = form.action == "create";
    let delete = form.action == "delete";
    let rename = form.action == "rename";
    let filename = form.filename.as_deref();
    if !delete
        && (create || rename || filename.is_some())
        && filename
            .is_none_or(|name| name.contains(['/', '\\', '\0']) || matches!(name, "" | "." | ".."))
    {
        return Err(bad_request("Enter a single file name").into());
    }
    let original = match form.action.as_str() {
        "" => match repository::content(&base, &path).await? {
            Content::Text(text) => text,
            _ => return Err(bad_request("Only text files can be edited").into()),
        },
        "create" | "rename" => {
            if create {
                let name = jj_lib::repo_path::RepoPathComponent::new(filename.unwrap())
                    .map_err(|_| bad_request("Invalid file name"))?;
                if repository::directory(&base, &path).await?.is_none() {
                    return Err(bad_request("Directory does not exist").into());
                }
                path = path.join(name);
            }
            String::new()
        }
        "delete" => String::new(),
        _ => return Err(bad_request("Unknown file action").into()),
    };
    // HTML form submission normalizes line endings. Keep CRLF files CRLF.
    let mut content = if delete || rename {
        String::new()
    } else {
        form.markdown
            .ok_or_else(|| bad_request("Missing file contents"))?
            .replace("\r\n", "\n")
    };
    if original.contains("\r\n") && !original.replace("\r\n", "").contains('\n') {
        content = content.replace('\n', "\r\n");
    }
    if content.contains('\0') {
        return Err(bad_request("File contains a NUL character").into());
    }
    let reference = if form.reference.is_empty() {
        form.base.clone()
    } else {
        form.reference
    };
    let saved = match sources
        .edit_file(
            scope.source.workspace.clone(),
            garnet_helpers::FileEdit {
                base: form.base,
                path: path.as_internal_file_string().into(),
                create,
                delete,
                rename: if rename {
                    Some(garnet_helpers::Rename::Move(filename.unwrap().into()))
                } else if !create
                    && !delete
                    && let Some(name) = filename
                    && path.split().map(|(_, n)| n.as_internal_str()) != Some(name)
                {
                    Some(garnet_helpers::Rename::Edit(name.into()))
                } else {
                    None
                },
                related: None,
                content,
                reference: reference.clone(),
                expected_descendants: form.expected_descendants,
            },
        )
        .await
    {
        Ok(saved) => saved,
        Err(error) if rebase_conflict(&error) => return rebase_conflict_response(),
        Err(error) => return Err(error),
    };
    let id = saved.commit;
    let reference = if reference == "@" || reference.starts_with("local:") {
        reference
    } else {
        id.clone()
    };
    let links = Links {
        workspace: scope.key,
        reference,
        id,
        op: saved.operation,
        previous: String::new(),
    };
    let saved_path =
        RepoPathBuf::from_internal_string(saved.path).map_err(|e| bad_request(e.to_string()))?;
    let mut path = &*saved_path;
    if delete || rename {
        path = path.parent().unwrap_or(RepoPath::root());
        if delete {
            let commit = scope.source.commit(&links.id).await?;
            while !path.is_root() && repository::directory(&commit, path).await?.is_none() {
                path = path.parent().unwrap();
            }
        }
    }
    Ok(Response::builder()
        .status(303)
        .header("location", links.tree(path))
        .body(Body::empty())?)
}
