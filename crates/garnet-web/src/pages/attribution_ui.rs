use garnet_agents::{Attribution, Person, Roster};
use jj_lib::commit::Commit;
use topcoat::Result;
use topcoat::context::Cx;
use topcoat::view::view;

use super::{date, relative_time, repository, segment};

pub(super) const PLACEHOLDER_URL: &str = "/agent/placeholder.png";

pub(super) fn icon_url(revision: &str, username: &str) -> String {
    format!("/agent/{revision}/{}/icon", segment(username))
}

pub(super) async fn roster(commit: &Commit) -> Result<Roster> {
    garnet_agents::list(commit)
        .await
        .map(Roster::new)
        .map_err(|e| repository::read_error(std::io::Error::other(e)))
}

pub(super) async fn resolve(
    roster: &Roster,
    sources: &repository::Sources,
    commit: &Commit,
) -> Result<Attribution> {
    sources.attribute(roster, commit).await
}

pub(super) async fn history_line(
    cx: &Cx,
    attribution: &Attribution,
    commit: &Commit,
    revision: &str,
    now: i64,
) -> Result {
    let authored = commit.author().timestamp;
    let committed = commit.committer().timestamp;
    let show_commit_time = authored.timestamp.0.abs_diff(committed.timestamp.0) >= 60 * 60 * 1000;
    let committer = attribution
        .committer
        .as_ref()
        .or_else(|| show_commit_time.then(|| &attribution.authors[0]));
    view! {cx =>
        <div class="commit-attribution">
            (author_list(cx, &attribution.authors, revision, false).await?)
            if let Some(committer) = committer {
                <span>(time(cx, authored, now).await?) ","</span> " "
                <span>"committed by"</span> " " (person(cx, committer, revision, false).await?)
                if show_commit_time { " " (time(cx, committed, now).await?) }
            } else { (time(cx, authored, now).await?) }
        </div>
    }
}

pub(super) async fn version_line(
    cx: &Cx,
    attribution: &Attribution,
    commit: &Commit,
    revision: &str,
    now: i64,
) -> Result {
    let authors = &attribution.authors;
    let committer = attribution.committer.as_ref().unwrap_or(&authors[0]);
    view! {cx =>
        <div class="commit-attribution">
            (author_list(cx, authors, revision, true).await?)
            <span>"committed by"</span> " " (person(cx, committer, revision, false).await?)
            " " (time(cx, commit.committer().timestamp, now).await?)
        </div>
    }
}

async fn author_list(cx: &Cx, authors: &[Person], revision: &str, trailing_comma: bool) -> Result {
    let shown = if authors.len() > 2 { 1 } else { authors.len() };
    view! {cx =>
        for (i, author) in authors.iter().take(shown).enumerate() {
            (person(cx, author, revision, trailing_comma || i + 1 < authors.len()).await?) " "
        }
        if authors.len() > 2 { <span>"others" if trailing_comma { "," }</span> " " }
    }
}

/// Every author and the committer on their own rows, for a single commit.
pub(super) async fn detail(
    cx: &Cx,
    attribution: &Attribution,
    commit: &Commit,
    revision: &str,
    now: i64,
) -> Result {
    let authors = &attribution.authors;
    let committer = attribution.committer.as_ref().unwrap_or(&authors[0]);
    view! {cx =>
        <div class="commit-credits">
            <div class="commit-attribution">
                <span class="credit-role">"Authored by"</span> " "
                for (i, author) in authors.iter().enumerate() {
                    (person(cx, author, revision, i + 1 != authors.len()).await?) " "
                }
                (time(cx, commit.author().timestamp, now).await?)
            </div>
            <div class="commit-attribution">
                <span class="credit-role">"Committed by"</span> " "
                (person(cx, committer, revision, false).await?) " "
                (time(cx, commit.committer().timestamp, now).await?)
            </div>
        </div>
    }
}

pub(super) async fn time(cx: &Cx, timestamp: jj_lib::backend::Timestamp, now: i64) -> Result {
    let relative = relative_time(now, timestamp.timestamp.0);
    let label = match relative.as_str() {
        "1 week ago" => "last week",
        "1 day ago" => "yesterday",
        value => value,
    };
    view! {cx => <time datetime=(date(timestamp, "%Y-%m-%dT%H:%M:%S%:z")) title=(date(timestamp, "%Y-%m-%d %H:%M %:z"))>(label)</time>}
}

/// Everyone involved in a commit as overlapping avatars and a short label,
/// without distinguishing authors from the committer.
pub(super) async fn compact(cx: &Cx, attribution: &Attribution, revision: &str) -> Result {
    let mut people: Vec<&Person> = Vec::new();
    for person in attribution.authors.iter().chain(&attribution.committer) {
        if !people.contains(&person) {
            people.push(person);
        }
    }
    let handle = |person: &Person| {
        person
            .username
            .clone()
            .unwrap_or_else(|| person.name.clone())
    };
    let title = people
        .iter()
        .map(|p| p.name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    view! {cx =>
        <div class="commit-attribution commit-people" title=(&title)>
            <span class="avatar-stack">
                for person in people.iter().take(3) {
                    <img class="agent-icon" alt="" width="20" height="20" loading="lazy" src=(icon(person, revision))>
                }
            </span>
            " " <span class="commit-person">(handle(people[0]))</span>
            if people.len() == 2 { " " <span>"and"</span> " " <span class="commit-person">(handle(people[1]))</span> }
            if people.len() > 2 { " " <span>"and others"</span> }
        </div>
    }
}

fn icon(person: &Person, revision: &str) -> String {
    person.username.as_deref().map_or_else(
        || PLACEHOLDER_URL.to_owned(),
        |username| icon_url(revision, username),
    )
}

// The comma stays inside the name so the flex gap doesn't detach it.
async fn person(cx: &Cx, person: &Person, revision: &str, comma: bool) -> Result {
    let url = icon(person, revision);
    let handle = person.username.as_deref().unwrap_or(&person.name);
    view! {cx =>
        <span class="commit-person" title=(&person.name)>
            <img class="agent-icon" alt="" width="20" height="20" loading="lazy" src=(&url)>
            <span>(handle) if comma { "," }</span>
        </span>
    }
}
