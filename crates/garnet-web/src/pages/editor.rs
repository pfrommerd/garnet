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

pub(super) async fn file(cx: &Cx, path: &RepoPath, links: &Links, text: &str) -> Result {
    let reference = if links.reference.is_empty() {
        &links.id
    } else {
        &links.reference
    };
    view! {cx => <form class="file-editor" method="post" action="/files/save">
        <input type="hidden" name="workspace" value=(&links.workspace)><input type="hidden" name="base" value=(&links.id)>
        <input type="hidden" name="reference" value=(reference)><input type="hidden" name="path" value=(path.as_internal_file_string())>
        <div class="file-edit-heading"><strong>"Edit file"</strong><small class="muted">"Workspace " (&links.workspace) " · " (reference)</small>
            <div class="issue-actions"><a class="button" href=(links.tree(path))>"Cancel"</a>button(attrs: attributes! { class="primary" type="submit" }, "Commit changes")</div></div>
        if is_markdown(path) { (composer(cx,text,"File contents",24,false).await?) }
        else { <div class="markdown-composer"><textarea name="markdown" rows="24" aria-label="File contents" spellcheck="false">"\n" (text)</textarea></div> }
        <p role="alert" class="save-error" hidden="hidden"></p>
    </form>}
}

#[derive(serde::Deserialize)]
pub(crate) struct Draft {
    markdown: String,
}

#[route(POST "/markdown/preview")]
pub(crate) async fn preview(Form(draft): Form<Draft>) -> Result<Response> {
    if draft.markdown.len() > 256 * 1024 {
        return Err(bad_request("Draft exceeds the preview size limit").into());
    }
    Ok(Response::builder()
        .header("content-type", "text/html; charset=utf-8")
        .body(Body::from(markdown(&draft.markdown).0))?)
}

#[derive(serde::Deserialize)]
pub(crate) struct FileForm {
    workspace: String,
    reference: String,
    path: String,
    base: String,
    markdown: String,
}

#[route(POST "/files/save")]
pub(crate) async fn save(cx: &Cx, Form(form): Form<FileForm>) -> Result<Response> {
    if !topcoat::router::request::headers(cx).contains_key("origin") {
        return Err(topcoat::router::error::forbidden().into());
    }
    let sources = app_context::<Sources>(cx);
    let scope = sources.select(Some(form.workspace.clone())).await?;
    let path = parse_path(form.path.clone())?;
    let base = scope.source.commit(&form.base).await?;
    let Content::Text(original) = repository::content(&base, &path).await? else {
        return Err(bad_request("Only text files can be edited").into());
    };
    // HTML form submission normalizes line endings. Keep CRLF files CRLF.
    let mut content = form.markdown.replace("\r\n", "\n");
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
    let saved = sources
        .edit_file(
            scope.source.workspace,
            garnet_repo::file_edit::FileEdit {
                base: form.base,
                path: form.path,
                content,
                reference: reference.clone(),
                ..Default::default()
            },
        )
        .await?;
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
    };
    Ok(Response::builder()
        .status(303)
        .header("location", links.tree(&path))
        .body(Body::empty())?)
}
