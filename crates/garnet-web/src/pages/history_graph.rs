use std::collections::{BTreeSet, HashMap};

use jj_lib::backend::{ChangeId, CommitId};

use super::*;
use repository::HistoryNode;

pub(super) struct Trace {
    pub path: String,
    pub dotted: bool,
}

pub(super) struct Band {
    nodes: Vec<(usize, Lane)>,
    rails: [Vec<Trace>; 2],
    wrap_rails: [Vec<Trace>; 2],
    bridge: Option<Bridge>,
}

#[derive(Default)]
struct Bridge {
    rails: [Vec<Trace>; 2],
    across: Vec<Trace>,
}

pub(super) struct Graph {
    widths: [usize; 2],
    pub bands: Vec<Band>,
    leading: Vec<Lane>,
    trailing: Vec<Lane>,
}

pub(super) fn x(lane: usize) -> usize {
    9 + lane * 16
}

type Lane = (bool, usize); // (side branch, index within that group)

/// Route the ancestry and side branches in separate groups of gutter lanes.
/// A band can pair independent commits from opposite columns, but never an
/// ancestor with its child. Edges leaving the window end in dotted stubs.
pub(super) fn layout(
    nodes: &[HistoryNode],
    lineage: &BTreeSet<CommitId>,
    incoming: &BTreeSet<CommitId>,
    more: bool,
) -> Graph {
    let indices: HashMap<_, _> = nodes
        .iter()
        .enumerate()
        .map(|(i, (c, _))| (c.id(), i))
        .collect();
    let side = |id: &CommitId| !lineage.contains(id);
    let mut leading = Vec::new();
    let mut sizes = [0, 0];
    let mut active: HashMap<_, _> = nodes
        .iter()
        .filter(|(commit, _)| incoming.contains(commit.id()))
        .map(|(commit, _)| {
            let is_side = side(commit.id());
            let size = &mut sizes[usize::from(is_side)];
            let lane = (is_side, *size);
            *size += 1;
            leading.push(lane);
            (commit.id(), (lane, true))
        })
        .collect();
    let mut trailing = Vec::new();
    let mut bands = Vec::new();
    let mut first = 0;
    while first < nodes.len() {
        let (commit, parents) = &nodes[first];
        let pair = nodes.get(first + 1).is_some_and(|(next, _)| {
            side(commit.id()) != side(next.id())
                && !parents.iter().any(|p| &p.target == next.id())
                && !next.parent_ids().contains(commit.id())
                && (!active.is_empty()
                    || parents
                        .iter()
                        .any(|p| next.parent_ids().contains(&p.target)))
        });
        let end = first + if pair { 2 } else { 1 };
        let mut band_nodes = Vec::new();
        let mut segments = Vec::new();
        let mut occupied: BTreeSet<_> = active.values().map(|(lane, _)| *lane).collect();
        let mut draw = |from: Lane, to: Lane, top, bottom, dotted| {
            segments.push((from, to, top, bottom, dotted))
        };
        for (i, (commit, _)) in nodes.iter().enumerate().take(end).skip(first) {
            let lane = if let Some((lane, dotted)) = active.remove(commit.id()) {
                draw(lane, lane, 0, 50, dotted);
                lane
            } else {
                let lane = free(&occupied, side(commit.id()));
                occupied.insert(lane);
                lane
            };
            band_nodes.push((i, lane));
        }
        for &(lane, dotted) in active.values() {
            draw(lane, lane, 0, 100, dotted);
        }
        for &(i, lane) in &band_nodes {
            occupied.remove(&lane);
            let mut missing = false;
            for edge in &nodes[i].1 {
                if edge.is_missing() || indices.get(&edge.target).is_none_or(|&j| j < end) {
                    missing = true;
                    continue;
                }
                let dotted = !edge.is_direct();
                let (parent_lane, continuing) = active.entry(&edge.target).or_insert_with(|| {
                    let side = side(&edge.target);
                    let parent_lane = if side != lane.0 || occupied.contains(&lane) {
                        free(&occupied, side)
                    } else {
                        lane
                    };
                    occupied.insert(parent_lane);
                    (parent_lane, dotted)
                });
                let parent_lane = *parent_lane;
                *continuing &= dotted;
                // Existing and new tracks meet at the next band's boundary.
                draw(lane, parent_lane, 50, 100, dotted);
            }
            if missing {
                let continues = more && end == nodes.len();
                if continues {
                    trailing.push(lane);
                }
                draw(lane, lane, 50, if continues { 100 } else { 88 }, true);
            }
        }
        for lane in band_nodes
            .iter()
            .map(|&(_, lane)| lane)
            .chain(segments.iter().flat_map(|&(from, to, ..)| [from, to]))
        {
            let size = &mut sizes[usize::from(lane.0)];
            *size = (*size).max(lane.1 + 1);
        }
        band_nodes.sort_by_key(|(_, lane)| *lane);
        bands.push((band_nodes, segments));
        first = end;
    }
    let widths = [
        sizes[0].max(1) * 16 + 2,
        if sizes[1] > 0 { sizes[1] * 16 + 2 } else { 0 },
    ];
    let last = bands.len().saturating_sub(1);
    Graph {
        widths,
        bands: bands
            .into_iter()
            .enumerate()
            .map(|(band, (nodes, segments))| {
                let paired = nodes.len() == 2;
                let mut row = Band {
                    nodes,
                    rails: Default::default(),
                    wrap_rails: Default::default(),
                    bridge: (band < last).then(Bridge::default),
                };
                let crossings = segments
                    .iter()
                    .filter(|(from, to, ..)| from.0 != to.0)
                    .count();
                for (from, to, top, bottom, dotted) in segments {
                    let rail = usize::from(from.0);
                    // When stacked, the right gutter passes the main card
                    // before reaching its own card, and the left passes the
                    // side card before reaching the next bridge.
                    if paired && ((from.0 && top == 0) || (!from.0 && bottom == 100)) {
                        let lane = x(from.1);
                        row.wrap_rails[rail].push(Trace {
                            path: format!("M{lane} 0 V100"),
                            dotted,
                        });
                    }
                    if let Some(bridge) = &mut row.bridge
                        && bottom == 100
                    {
                        row.rails[rail].push(trace(x(from.1), x(from.1), top, bottom, dotted));
                        if from.0 == to.0 {
                            bridge.rails[rail].push(trace(x(from.1), x(to.1), 0, 100, dotted));
                        } else {
                            let height = 10 + 80 * (bridge.across.len() + 1) / (crossings + 1);
                            bridge.cross(from, to, widths, height, dotted);
                        }
                    } else {
                        row.rails[rail].push(trace(x(from.1), x(to.1), top, bottom, dotted));
                    }
                }
                row
            })
            .collect(),
        leading,
        trailing,
    }
}

fn trace(from: usize, to: usize, top: usize, bottom: usize, dotted: bool) -> Trace {
    let y = (top + bottom) / 2;
    Trace {
        path: format!("M{from} {top} C{from} {y} {to} {y} {to} {bottom}"),
        dotted,
    }
}

impl Bridge {
    fn cross(&mut self, from: Lane, to: Lane, widths: [usize; 2], y: usize, dotted: bool) {
        let (from_side, to_side) = (usize::from(from.0), usize::from(to.0));
        let (from_x, to_x) = (x(from.1), x(to.1));
        let from_edge = if from.0 { 0 } else { widths[from_side] };
        let to_edge = if to.0 { 0 } else { widths[to_side] };
        let toward = |lane: usize, edge: usize| if edge > lane { lane + 5 } else { lane - 5 };
        let exit = toward(from_x, from_edge);
        let entry = toward(to_x, to_edge);
        // Each elbow ends exactly on a grid column boundary. The center
        // segment stretches with the cards without changing either rail.
        self.rails[from_side].push(Trace {
            path: format!(
                "M{from_x} 0 V{} Q{from_x} {y} {exit} {y} H{from_edge}",
                y - 10
            ),
            dotted,
        });
        self.rails[to_side].push(Trace {
            path: format!("M{to_edge} {y} H{entry} Q{to_x} {y} {to_x} {} V100", y + 10),
            dotted,
        });
        self.across.push(Trace {
            path: format!("M0 {y} H100"),
            dotted,
        });
    }
}

fn free(occupied: &BTreeSet<Lane>, side: bool) -> Lane {
    (0..)
        .map(|i| (side, i))
        .find(|lane| !occupied.contains(lane))
        .unwrap()
}

#[cfg(test)]
mod tests {
    use jj_lib::config::StackedConfig;
    use jj_lib::graph::GraphEdge;
    use jj_lib::ref_name::WorkspaceName;
    use jj_lib::repo::Repo as _;
    use jj_lib::settings::UserSettings;
    use jj_lib::workspace::Workspace;

    use super::*;

    #[tokio::test]
    async fn a_trailing_edge_stays_in_the_commit_lane() {
        let dir = tempfile::tempdir().unwrap();
        let settings =
            UserSettings::from_config_and_home_dir(StackedConfig::with_defaults(), None).unwrap();
        let (_, repo) = Workspace::init_simple(&settings, dir.path(), WorkspaceName::DEFAULT)
            .await
            .unwrap();
        let root = repo.store().root_commit();
        let mut tx = repo.start_transaction();
        let left = tx
            .repo_mut()
            .new_commit(vec![root.id().clone()], root.tree())
            .set_description("left")
            .write()
            .await
            .unwrap();
        let right = tx
            .repo_mut()
            .new_commit(vec![root.id().clone()], root.tree())
            .set_description("right")
            .write()
            .await
            .unwrap();
        let tip = tx
            .repo_mut()
            .new_commit(vec![left.id().clone(), right.id().clone()], root.tree())
            .write()
            .await
            .unwrap();
        let nodes = [
            (
                tip.clone(),
                vec![
                    GraphEdge::direct(left.id().clone()),
                    GraphEdge::direct(right.id().clone()),
                ],
            ),
            (left, vec![]),
            (right, vec![GraphEdge::missing(root.id().clone())]),
        ];
        let lineage = BTreeSet::from([nodes[0].0.id().clone(), nodes[1].0.id().clone()]);
        let graph = layout(&nodes, &lineage, &BTreeSet::from([tip.id().clone()]), true);
        assert_eq!(graph.widths, [18, 18]);
        assert_eq!(graph.leading, [(false, 0)]);
        assert_eq!(graph.trailing, [(true, 0)]);
        assert_eq!(graph.bands[1].nodes, [(1, (false, 0)), (2, (true, 0))]);
        let [left_wrap, right_wrap] = &graph.bands[1].wrap_rails;
        assert!(left_wrap.is_empty()); // The left lane terminates at its card.
        assert_eq!(right_wrap.len(), 1);
        assert_eq!(right_wrap[0].path, "M9 0 V100");
        assert!(!right_wrap[0].dotted);
        let bridge = graph.bands[0].bridge.as_ref().unwrap();
        assert_eq!(bridge.across[0].path, "M0 50 H100");
        assert!(
            bridge.rails[0]
                .iter()
                .any(|trace| trace.path == "M9 0 V40 Q9 50 14 50 H18")
        );
        assert!(
            bridge.rails[1]
                .iter()
                .any(|trace| trace.path == "M0 50 H4 Q9 50 9 60 V100")
        );
        assert!(
            graph.bands.last().unwrap().rails[1]
                .iter()
                .any(|trace| trace.dotted && trace.path == "M9 50 C9 75 9 75 9 100")
        );
    }
}

const MAX_HISTORY_COUNT: usize = 10_000 + HISTORY_LENGTH;

fn count_param(count: usize) -> String {
    if count == HISTORY_LENGTH {
        String::new()
    } else {
        count.to_string()
    }
}

fn evolution_url(
    browsing: &Links,
    id: &str,
    path: &RepoPath,
    offset: Option<usize>,
    count: usize,
) -> String {
    let offset = offset.map(|value| value.to_string()).unwrap_or_default();
    let url = link(
        &format!("/history/{id}"),
        &[
            ("workspace", &browsing.workspace),
            ("ref", browsing.browsing_ref()),
            ("viewed", &browsing.id),
            ("op", &browsing.op),
            ("prev", &browsing.previous),
            ("evolution", "1"),
            ("path", path.as_internal_file_string()),
            ("offset", &offset),
            ("count", &count_param(count)),
        ],
    );
    format!("{url}#history-clock")
}

pub(super) async fn clock(
    cx: &Cx,
    url: &str,
    pressed: bool,
    selected: bool,
    disabled: bool,
) -> Result {
    let title = if disabled {
        "Save or cancel to view change evolution"
    } else if pressed {
        "Hide change evolution"
    } else {
        "Show change evolution"
    };
    let icon = view! {cx => <svg aria-hidden="true" width="16" height="16" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.5"><circle cx="8" cy="8" r="6"></circle><path d="M8 4v4l3 2"></path></svg>}?;
    view! {cx => toggle_form(url: url, pressed: pressed,
    form_attrs: attributes! { class="history-clock" id=(selected.then_some("history-clock")) },
    attrs: attributes! { type="submit" aria-label="Change evolution" title=(title) disabled=(disabled) }, (icon))}
}

pub(super) async fn outdated(cx: &Cx) -> Result {
    view! {cx => badge(attrs: attributes! { class="outdated-badge" }, "Outdated")}
}

struct Evolution {
    older: Option<String>,
    newer: Option<String>,
    position: usize,
    total: usize,
}

/// The graph center controls which commits we fetch. It does not select a row.
struct HistorySelection<'a> {
    browsing_commit: Option<CommitId>,
    browsing_change: Option<ChangeId>,
    evolution_commit: Option<&'a CommitId>,
}

#[derive(Clone, Copy)]
struct CardState {
    current: bool,
    browsing_change: bool,
    evolving: bool,
}

impl HistorySelection<'_> {
    fn card(&self, commit: &Commit) -> CardState {
        CardState {
            current: self.evolution_commit.or(self.browsing_commit.as_ref()) == Some(commit.id()),
            browsing_change: self.browsing_change.as_ref() == Some(commit.change_id()),
            evolving: self.evolution_commit == Some(commit.id()),
        }
    }
}

struct CardContext<'a> {
    links: &'a Links,
    revisions: &'a [Revision],
    roster_id: &'a str,
    path: &'a RepoPath,
    now: i64,
    toggle_off: &'a str,
    count: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CardPlacement {
    Inline,
    Floating,
}

async fn historical_operation(
    source: &repository::Repository,
    version: &repository::ChangeVersion,
) -> Result<Option<std::sync::Arc<jj_lib::repo::ReadonlyRepo>>> {
    for op in [&version.before_rewrite, &version.recorded]
        .into_iter()
        .flatten()
    {
        match source.load(&op.hex()).await {
            Ok(repo) => return Ok(Some(repo)),
            Err(error)
                if error
                    .downcast_ref::<topcoat::router::error::NotFoundError>()
                    .is_some() => {}
            Err(error) => return Err(error),
        }
    }
    Ok(None)
}

pub(super) async fn arrow(cx: &Cx, url: Option<&str>, older: bool) -> Result {
    let label = if older {
        "Older version"
    } else {
        "Newer version"
    };
    let glyph = if older { "←" } else { "→" };
    view! {cx => if let Some(url) = url {
        <a class="button evolution-arrow" href=(url) data-evolution=(if older { "older" } else { "newer" }) aria-label=(label) title=(label)>(glyph)</a>
    } else {
        button(attrs: attributes! { class="evolution-arrow" type="button" disabled="disabled" data-evolution-edge=(if older { "older" } else { "newer" }) aria-label=(label) }, (glyph))
    }}
}

pub(super) async fn page(cx: &Cx) -> Result {
    use futures::{StreamExt as _, TryStreamExt as _};

    let target = resolve_target(cx, false).await?;
    let anchor = &target.commit;
    let links = &target.links;
    let path = parse_path(query(cx, "path").unwrap_or_default())?;
    let requested_offset = query(cx, "offset")
        .map(|offset| offset.parse::<usize>())
        .transpose()
        .map_err(|_| bad_request("Invalid history offset"))?;
    let count = query(cx, "count")
        .map_or(Ok(HISTORY_LENGTH), |count| count.parse::<usize>())
        .ok()
        .filter(|count| (1..=MAX_HISTORY_COUNT).contains(count))
        .ok_or_else(|| bad_request("Invalid history count"))?;
    if requested_offset.is_some_and(|offset| offset.checked_add(count + 1).is_none()) {
        return Err(bad_request("Invalid history offset").into());
    }
    let evolving = target.scope.is_some()
        && !is_root(anchor)
        && query(cx, "evolution").as_deref() == Some("1");
    let mut evolution = None;
    let mut current = None;
    let mut snapshot = None;
    let mut browsing_snapshot = None;
    let mut context = links.clone();
    let mut picker_revisions = vec![];
    let mut historical_revisions = None;
    let has_context = query(cx, "ref").is_some() || query(cx, "viewed").is_some();
    if let Some(scope) = &target.scope {
        let viewed = match &target.snapshot {
            Some(repo) => repo.clone(),
            None => history_snapshot(cx, &scope.source).await?,
        };
        current = current_history_snapshot(cx, &scope.source, &viewed).await?;
        browsing_snapshot = Some(viewed.clone());
        snapshot = Some(viewed.clone());
        if has_context || (evolving && links.reference.is_empty()) {
            (context, picker_revisions) = inspection_context(cx, scope, &viewed).await?;
        } else {
            context.op = viewed.op_id().hex();
            context.previous = query(cx, "prev").unwrap_or_default();
            picker_revisions = scope.source.revisions(&viewed).await?;
        }
        if evolving {
            let base = current.as_ref().unwrap_or(&viewed);
            let versions =
                repository::change_versions(base.clone(), &anchor.change_id().reverse_hex())
                    .await?;
            if let Some(index) = versions.iter().position(|v| v.commit.id() == anchor.id()) {
                let url = |version: usize| {
                    evolution_url(
                        &context,
                        &versions[version].commit.id().hex(),
                        &path,
                        requested_offset,
                        count,
                    )
                };
                evolution = Some(Evolution {
                    older: (index + 1 < versions.len()).then(|| url(index + 1)),
                    newer: index.checked_sub(1).map(url),
                    position: versions.len() - index,
                    total: versions.len(),
                });
                let version = &versions[index];
                snapshot = if version.current {
                    Some(base.clone())
                } else {
                    historical_operation(&scope.source, version).await?
                };
            } else {
                snapshot = None;
            }
        }
        match &snapshot {
            Some(snapshot) if snapshot.op_id() != viewed.op_id() => {
                historical_revisions = Some(scope.source.revisions(snapshot).await?);
            }
            None => historical_revisions = Some(vec![]),
            _ => {}
        }
    } else {
        context = detached_inspection_context(cx, context).await?;
    }
    let revisions = historical_revisions.as_deref().unwrap_or(&picker_revisions);
    let browsing_commit = if context.id.is_empty() {
        None
    } else if context.id == anchor.id().hex() {
        Some(anchor.clone())
    } else if let Some(scope) = &target.scope {
        Some(scope.source.commit(&context.id).await?)
    } else {
        Some(
            app_context::<Sources>(cx)
                .detached_commit(&context.id)
                .await?,
        )
    };
    let selection = HistorySelection {
        browsing_commit: CommitId::try_from_hex(&context.id),
        browsing_change: browsing_commit
            .as_ref()
            .map(|commit| commit.change_id().clone()),
        evolution_commit: evolving.then_some(anchor.id()),
    };
    let window = repository::history_graph(
        snapshot.as_ref(),
        anchor,
        &path,
        requested_offset,
        count + 1,
    )
    .await?;
    let offset = window.offset;
    let mut nodes = window.nodes;
    let more = nodes.len() > count && count < MAX_HISTORY_COUNT;
    nodes.truncate(count);
    let lineage = if let (Some(repo), Some(commit)) = (&browsing_snapshot, &browsing_commit)
        && commit.id() != anchor.id()
    {
        repository::history_lineage(
            repo,
            commit.id(),
            nodes
                .iter()
                .map(|(commit, _)| commit.id().clone())
                .collect(),
        )
        .await?
        .unwrap_or(window.lineage)
    } else {
        window.lineage
    };
    let cards: Vec<_> = nodes
        .iter()
        .map(|(commit, _)| selection.card(commit))
        .collect();
    let anchor_index = nodes
        .iter()
        .position(|(commit, _)| commit.id() == anchor.id());
    let shown = || {
        nodes
            .iter()
            .map(|(commit, _)| commit)
            .chain((evolving && anchor_index.is_none()).then_some(anchor))
    };
    let outdated_ids = repository::outdated_commits(current.as_ref(), shown()).await?;
    let roster_commit = browsing_commit.as_ref().unwrap_or(anchor);
    let roster = attribution_ui::roster(roster_commit).await?;
    let roster_id = roster_commit.id().hex();
    let commits: Vec<_> = shown().cloned().collect();
    let credits: Vec<_> = futures::stream::iter(commits.into_iter().map(|commit| {
        let roster = &roster;
        async move {
            if is_root(&commit) {
                Ok(None)
            } else {
                attribution_ui::resolve(roster, app_context::<Sources>(cx), &commit)
                    .await
                    .map(Some)
            }
        }
    }))
    .buffered(8)
    .try_collect()
    .await?;
    let now = jj_lib::backend::Timestamp::now().timestamp.0;
    let graph = layout(&nodes, &lineage, &window.incoming, more);
    let preserve_context = has_context || evolving;
    let window_url = |offset: Option<usize>, count: usize, evolving: bool| {
        let offset = offset.map(|value| value.to_string()).unwrap_or_default();
        links.route(
            "/history",
            &[
                ("op", &context.op),
                (
                    "ref",
                    if preserve_context {
                        context.browsing_ref()
                    } else {
                        ""
                    },
                ),
                ("viewed", if preserve_context { &context.id } else { "" }),
                ("prev", &context.previous),
                ("offset", &offset),
                ("count", &count_param(count)),
                ("evolution", if evolving { "1" } else { "" }),
                ("path", path.as_internal_file_string()),
            ],
        )
    };
    let toggle_off = format!("{}#history-clock", window_url(Some(offset), count, false));
    let card_context = CardContext {
        links: &context,
        revisions,
        roster_id: &roster_id,
        path: &path,
        now,
        toggle_off: &toggle_off,
        count,
    };
    let newer = offset.saturating_sub(HISTORY_LENGTH.min(MAX_HISTORY_COUNT - count));
    let body = view! {cx =>
        <div class="toolbar path-bar">(section_path(cx, "History", &window_url(None, HISTORY_LENGTH, false), None).await?)
            if !path.is_root() {
                if window.indexed { <span class="muted">"Changes in " <code>(path.as_internal_file_string())</code></span> }
                else { <span class="muted">"Path filtering requires an indexed workspace revision."</span> }
            }
        </div>
        if evolving {
            if let Some(evolution) = &evolution {
                <p class="history-evolution-status">"Version " (evolution.position) " of " (evolution.total) " · " <a href=(if anchor_index.is_some() { "#history-inline-version" } else { "#history-clock" })>"Jump to selected version"</a></p>
            } else { <p class="panel message muted">"No recorded evolution for this commit."</p> }
            if !window.indexed { <p class="panel message muted">"No indexed operation is available for this version. Showing its ancestry only."</p> }
        }
        if evolving {
            <section class="history-evolution-pinned" aria-label="Pinned evolution version">
                <div class="history-graph-entry" data-history-commit=(anchor.id().hex())>
                    if let Some(version) = &evolution { (arrow(cx, version.older.as_deref(), true).await?) }
                    (card(cx, &card_context, anchor, &credits[anchor_index.unwrap_or(nodes.len())], selection.card(anchor), outdated_ids.contains(anchor.id()), CardPlacement::Floating).await?)
                    if let Some(version) = &evolution { (arrow(cx, version.newer.as_deref(), false).await?) }
                </div>
            </section>
        }
        <div class="history-graph" aria-label="Commit history graph">
            if newer < offset {
                (pagination(cx, &graph, true, &window_url(Some(newer), count + (offset - newer), evolving)).await?)
            }
            for band in &graph.bands {
                <div class="history-band" data-pair=(if band.nodes.len() == 2 { "true" } else { "false" })>
                    for side in [0, 1] {
                        let markers: Vec<_> = band.nodes.iter().filter(|(_, lane)| usize::from(lane.0) == side)
                            .map(|&(index, lane)| (x(lane.1), cards[index].current)).collect();
                        (rail(cx, side, graph.widths[side], &band.rails[side], &markers).await?)
                        if !band.wrap_rails[side].is_empty() {
                            <div class="history-wrap-rail" data-wrap-rail=(if side == 0 { "left" } else { "right" }) aria-hidden="true">
                                (rail_tracks(cx, graph.widths[side], &band.wrap_rails[side]).await?)
                            </div>
                        }
                    }
                        for &(index,_) in &band.nodes {
                            let commit = &nodes[index].0;
                            let state = cards[index];
                            let version = evolution.as_ref().filter(|_| state.evolving);
                            <div class="history-graph-entry" id=(state.evolving.then_some("history-inline-version")) data-history-commit=(commit.id().hex()) data-history-column=(if lineage.contains(commit.id()) { "main" } else { "side" })>
                                if let Some(version) = version { (arrow(cx, version.older.as_deref(), true).await?) }
                                (card(cx, &card_context, commit, &credits[index], state, outdated_ids.contains(commit.id()), CardPlacement::Inline).await?)
                                if let Some(version) = version { (arrow(cx, version.newer.as_deref(), false).await?) }
                            </div>
                        }
                </div>
                if let Some(bridge) = &band.bridge {
                    <div class="history-bridge" data-crossing=((!bridge.across.is_empty()).then_some("true")) aria-hidden="true">
                        for side in [0, 1] { (rail(cx, side, graph.widths[side], &bridge.rails[side], &[]).await?) }
                        if !bridge.across.is_empty() {
                            <div class="history-crossing">
                                <svg class="history-tracks" viewBox="0 0 100 100" preserveAspectRatio="none">
                                    (strokes(cx, &bridge.across).await?)
                                </svg>
                            </div>
                        }
                    </div>
                }
            }
            if nodes.is_empty() { <p class="history-empty message muted">"No other commits in this part of history."</p> }
            if more {
                (pagination(cx, &graph, false, &window_url(Some(offset), (count + HISTORY_LENGTH).min(MAX_HISTORY_COUNT), evolving)).await?)
            }
        </div>
    }?;
    if query(cx, "fragment").as_deref() == Some("evolution") {
        return view! {cx => <div data-evolution-fragment="history">(body)</div>};
    }
    shell_layout(
        cx,
        target.browser(),
        &picker_revisions,
        "History",
        Some(&context),
        None,
        None,
        body,
    )
    .await
}

async fn pagination(cx: &Cx, graph: &Graph, newer: bool, href: &str) -> Result {
    let lanes = if newer {
        &graph.leading
    } else {
        &graph.trailing
    };
    let (top, bottom) = if newer { (48, 100) } else { (0, 52) };
    view! {cx => <div class="history-pagination">
        for side in [0, 1] {
            let traces: Vec<_> = lanes.iter().filter(|lane| usize::from(lane.0) == side).map(|lane| Trace {
                path: format!("M{} {top} V{bottom}", x(lane.1)), dotted: true,
            }).collect();
            (rail(cx, side, graph.widths[side], &traces, &[]).await?)
        }
        <div class="pagination"><a class="button" data-history-more=(if newer { "newer" } else { "older" }) href=(href)>(if newer { "Newer" } else { "Older" })</a></div>
    </div>}
}

async fn rail(
    cx: &Cx,
    side: usize,
    width: usize,
    traces: &[Trace],
    markers: &[(usize, bool)],
) -> Result {
    view! {cx => <div class="history-rail" data-history-rail=(if side == 0 { "left" } else { "right" }) aria-hidden="true">
        <svg class="history-rail-size" width=(width) height="0"></svg>
        if width > 0 {
            (rail_tracks(cx, width, traces).await?)
            if !markers.is_empty() {
                <svg class="history-markers">
                    for &(x, current) in markers {
                        <svg x=(format!("{}%", 100.0 * x as f64 / width as f64)) y="50%" width="1" height="1" overflow="visible">
                            <circle r="4" class=(if current { "selected" } else { "" })></circle>
                        </svg>
                    }
                </svg>
            }
        }
    </div>}
}

async fn rail_tracks(cx: &Cx, width: usize, traces: &[Trace]) -> Result {
    view! {cx => <svg class="history-tracks" viewBox=(format!("0 0 {width} 100")) preserveAspectRatio="none">
        (strokes(cx, traces).await?)
    </svg>}
}

async fn strokes(cx: &Cx, traces: &[Trace]) -> Result {
    view! {cx => for trace in traces { <path d=(&trace.path) class=(if trace.dotted { "indirect" } else { "direct" }) vector-effect="non-scaling-stroke"></path> }}
}

async fn card(
    cx: &Cx,
    context: &CardContext<'_>,
    commit: &Commit,
    authors: &Option<garnet_agents::Attribution>,
    state: CardState,
    is_outdated: bool,
    placement: CardPlacement,
) -> Result {
    let CardContext {
        links,
        revisions,
        roster_id,
        path,
        now,
        toggle_off,
        count,
    } = *context;
    let id = commit.id().hex();
    let change_id = commit.change_id().reverse_hex();
    let commit_url = links.commit(&id, (!path.is_root()).then_some(path), None);
    let clock_anchor = placement == CardPlacement::Floating || (state.current && !state.evolving);
    view! {cx => <article class="panel history-card" data-current-commit=(state.current.then_some("true")) data-browsing-change=(state.browsing_change.then_some("true")) data-evolution-selected=(state.evolving.then_some("true"))>
        <div class="history-detail">
            <a class="summary" href=(&commit_url)>(summary(commit))</a>
            if is_outdated { (outdated(cx).await?) }
            for rev in revisions.iter().filter(|rev| rev.id == *commit.id()) { badge((&rev.label)) }
            if let Some(authors) = authors { (attribution_ui::line(cx, authors, commit, roster_id, now, false).await?) }
        </div>
        <div class="history-revision">
            <div class="history-ids mono">
                (copyable_id(cx, "change", &change_id, &commit_url).await?)
                (copyable_id(cx, "commit", &id, &commit_url).await?)
            </div>
            <div class="history-card-actions">
                if !links.workspace.is_empty() && !is_root(commit) {
                    let url = if state.evolving { toggle_off.to_owned() } else { evolution_url(links, &id, path, None, count) };
                    (clock(cx, &url, state.evolving, clock_anchor, false).await?)
                }
                (select_commit(cx, links, &id, SelectionPage::History).await?)
            </div>
        </div>
    </article>}
}
