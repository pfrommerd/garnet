use crate::{
    cli_util::{CommandHelper, RevisionArg},
    command_error::{CommandError, user_error},
    ui::Ui,
};
use garnet_issues::{Action, IssueDocument, query::Query};
use jj_lib::{object_id::ObjectId as _, ref_name::RefName, repo::Repo as _};
use std::{io::Write as _, sync::Arc};

/// Browse and edit revision-scoped issues
#[derive(clap::Args, Clone, Debug)]
pub(crate) struct IssueArgs {
    /// Workspace checkout, bookmark, or revision to use
    #[arg(short = 'r', long, global = true)]
    revision: Option<RevisionArg>,
    #[command(subcommand)]
    command: IssueCommand,
}
#[derive(clap::Args, Clone, Debug)]
struct Fields {
    #[arg(short, long)]
    title: Option<String>,
    #[arg(short, long)]
    body: Option<String>,
    /// Replace tags (repeat for multiple tags; use an empty tag to clear)
    #[arg(long = "tag")]
    tags: Vec<String>,
}
#[derive(clap::Subcommand, Clone, Debug)]
enum IssueCommand {
    /// List issues matching text or status:, author:, and tag: qualifiers
    #[command(visible_alias = "ls")]
    List { query: Vec<String> },
    /// Show the issue and its numbered comment thread
    #[command(visible_alias = "s")]
    Show { id: String },
    /// Create an issue (opens the configured editor if no fields are given)
    #[command(visible_alias = "n")]
    New(Fields),
    /// Edit the title, description or tags
    #[command(visible_alias = "e")]
    Edit {
        id: String,
        #[command(flatten)]
        fields: Fields,
    },
    /// Append a Markdown comment
    Comment {
        id: String,
        #[arg(short, long)]
        body: Option<String>,
    },
    /// Edit a numbered comment, preserving its author
    EditComment {
        id: String,
        number: usize,
        #[arg(short, long)]
        body: Option<String>,
    },
    /// Close an issue
    Close { id: String },
    /// Reopen an issue
    Reopen { id: String },
    /// Delete an issue and its thread
    Delete {
        id: String,
        #[arg(long, short = 'y')]
        yes: bool,
    },
}
fn editor(command: &CommandHelper, initial: &str) -> Result<String, CommandError> {
    Ok(command
        .text_editor()?
        .edit_str(initial, Some(".md"), 1.try_into().unwrap())
        .map_err(|e| e.with_name("issue"))?)
}
fn fields(
    command: &CommandHelper,
    f: &Fields,
    doc: &IssueDocument,
) -> Result<(String, String, String), CommandError> {
    let (title, body) = if f.title.is_none() && f.body.is_none() && f.tags.is_empty() {
        let draft = editor(command, &format!("{}\n\n{}", doc.title, doc.description))?;
        let (title, body) = draft.split_once('\n').unwrap_or((&draft, ""));
        (
            title.trim().to_string(),
            body.strip_prefix('\n').unwrap_or(body).to_string(),
        )
    } else {
        (
            f.title.clone().unwrap_or_else(|| doc.title.clone()),
            f.body.clone().unwrap_or_else(|| doc.description.clone()),
        )
    };
    let tags = if f.tags.is_empty() {
        &doc.tags
    } else {
        &f.tags
    };
    if f.tags.iter().any(|t| t.contains('"')) {
        return Err(user_error("Tags cannot contain quotation marks"));
    }
    Ok((title, body, garnet_issues::format_tags(tags)))
}
pub(crate) async fn run(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &IssueArgs,
) -> Result<(), CommandError> {
    use IssueCommand::*;
    let session = command.workspace_loader()?;
    let catalog = session.repository();
    let ws = session
        .selected()
        .ok_or_else(|| user_error("Select a workspace to work with issues"))?;
    let read = matches!(args.command, List { .. } | Show { .. });
    if !read
        && (command.global_args().no_integrate_operation
            || (!session.detached() && command.global_args().ignore_working_copy))
    {
        return Err(user_error(
            "Issue writes cannot use --no-integrate-operation or --ignore-working-copy",
        ));
    }
    if !read && command.global_args().at_operation.is_some() {
        return Err(user_error("Cannot edit issues at a historical operation"));
    }
    let wc = command.workspace_helper_no_snapshot(ui).await?;
    let rev = args
        .revision
        .as_ref()
        .map(AsRef::<str>::as_ref)
        .unwrap_or("@");
    let (commit, reference) = if rev == "@" {
        let repo = wc.repo();
        let id = ws
            .default_commit(repo.view().store_view())
            .map_err(user_error)?;
        (repo.store().get_commit_async(id).await?, "@".into())
    } else {
        let commit = wc
            .resolve_single_rev(ui, args.revision.as_ref().unwrap())
            .await?;
        let reference = if wc
            .repo()
            .view()
            .get_local_bookmark(RefName::new(rev))
            .as_normal()
            == Some(commit.id())
        {
            format!("local:{rev}")
        } else {
            commit.id().hex()
        };
        (commit, reference)
    };
    if let List { query } = &args.command {
        let query = Query::parse(&query.join(" "));
        let ids = if query.text.is_empty()
            && ["path", "-path", "language"]
                .iter()
                .all(|key| query.get(key).is_empty())
        {
            garnet_issues::ids(&commit).await.map_err(user_error)?
        } else {
            let engine = catalog.workspace(ws.into()).await.map_err(user_error)?;
            let revision = commit.id().hex();
            // The CLI executor doesn't provide Tokio's timer for index readiness.
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            rt.block_on(garnet_issues::matching_ids(
                engine.as_ref(),
                &revision,
                &query,
            ))
            .map_err(user_error)?
        };
        let tags = query.tags();
        for id in ids {
            let Some(d) = garnet_issues::issue_description(&commit, &id)
                .await
                .map_err(user_error)?
            else {
                continue;
            };
            if d.matches(query.get("author"), query.get("status"), &tags) {
                writeln!(
                    ui.stdout(),
                    "{id}  {:6}  {}",
                    if d.closed { "closed" } else { "open" },
                    d.title
                )?;
            }
        }
        return Ok(());
    }
    let id = match &args.command {
        New(_) => String::new(),
        Show { id }
        | Edit { id, .. }
        | Comment { id, .. }
        | EditComment { id, .. }
        | Close { id }
        | Reopen { id }
        | Delete { id, .. } => garnet_issues::resolve_id(&commit, id)
            .await
            .map_err(user_error)?,
        List { .. } => unreachable!(),
    };
    let action = match &args.command {
        Show { .. } => {
            let d = Arc::new(
                garnet_issues::document(&commit, &id)
                    .await
                    .map_err(user_error)?,
            );
            let history = garnet_issues::history::attribution(wc.repo(), &commit, &id, d.clone())
                .await
                .map_err(user_error)?;
            let mut out = ui.stdout();
            writeln!(
                out,
                "{} [{}]\n{id}\n{} {}{}\nTags: {}\n\n{}",
                d.title,
                if d.closed { "closed" } else { "open" },
                d.author,
                d.created,
                history[0].label(),
                d.tags.join(", "),
                d.description
            )?;
            for (i, comment) in d.comments.iter().enumerate() {
                writeln!(
                    out,
                    "\nComment {} · {} · {}{}\n{}",
                    i + 1,
                    comment.author,
                    comment.created,
                    history[i + 1].label(),
                    comment.body
                )?;
            }
            return Ok(());
        }
        New(f) => {
            let (title, body, tags) = fields(command, f, &IssueDocument::default())?;
            Action::Create { title, body, tags }
        }
        Edit { fields: f, .. } => {
            let d = garnet_issues::document(&commit, &id)
                .await
                .map_err(user_error)?;
            let (title, body, tags) = fields(command, f, &d)?;
            Action::Edit { title, body, tags }
        }
        Comment { body, .. } => Action::Comment(match body {
            Some(s) => s.clone(),
            None => editor(command, "")?,
        }),
        EditComment { number, body, .. } => {
            let index = number
                .checked_sub(1)
                .ok_or_else(|| user_error("Comment numbers start at 1"))?;
            let text = match body {
                Some(s) => s.clone(),
                None => {
                    let d = garnet_issues::document(&commit, &id)
                        .await
                        .map_err(user_error)?;
                    editor(
                        command,
                        &d.comments
                            .get(index)
                            .ok_or_else(|| user_error("Unknown comment"))?
                            .body,
                    )?
                }
            };
            Action::EditComment(index, text)
        }
        Close { .. } => Action::SetClosed(true),
        Reopen { .. } => Action::SetClosed(false),
        Delete { yes, .. } => {
            if !yes
                && !ui
                    .prompt_yes_no(&format!("Delete issue {id} and its comments?"), Some(false))?
            {
                return Ok(());
            }
            Action::Delete
        }
        List { .. } => unreachable!(),
    };
    let prepared = garnet_issues::prepare(&commit, &reference, &id, command.settings(), action)
        .await
        .map_err(user_error)?;
    let saved = catalog
        .edit_file(ws, prepared.edit)
        .await
        .map_err(user_error)?;
    writeln!(ui.stdout(), "{}  {}", prepared.id, saved.commit)?;
    Ok(())
}
