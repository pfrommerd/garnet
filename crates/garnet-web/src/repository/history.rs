use std::collections::HashMap;

use jj_lib::fileset::FilesetExpression;
use jj_lib::graph::{GraphEdge, GraphNode};
use jj_lib::revset::RevsetFilterPredicate;

use super::*;

pub(crate) type HistoryNode = GraphNode<Commit, CommitId>;

pub(crate) struct HistoryWindow {
    pub nodes: Vec<HistoryNode>,
    pub indexed: bool,
    pub offset: usize,
    pub incoming: BTreeSet<CommitId>,
    pub lineage: BTreeSet<CommitId>,
}

impl Repository {
    /// A single live view for status checks, separate from the page's pinned view.
    pub async fn current_snapshot(
        &self,
        viewed: &Arc<ReadonlyRepo>,
    ) -> Result<Option<Arc<ReadonlyRepo>>> {
        let heads = self.heads().await?;
        match heads.as_slice() {
            [head] if head == viewed.op_id() => Ok(Some(viewed.clone())),
            [head] => self.load(&head.hex()).await.map(Some),
            _ => Ok(None),
        }
    }
}

pub(crate) async fn outdated_commits<'a>(
    current: Option<&Arc<ReadonlyRepo>>,
    commits: impl IntoIterator<Item = &'a Commit>,
) -> Result<BTreeSet<CommitId>> {
    let Some(repo) = current.cloned() else {
        return Ok(BTreeSet::new());
    };
    let mut changes: HashMap<ChangeId, Vec<CommitId>> = HashMap::new();
    for commit in commits {
        if commit.id() != commit.store().root_commit_id() {
            changes
                .entry(commit.change_id().clone())
                .or_default()
                .push(commit.id().clone());
        }
    }
    local_query(move || async move {
        futures::stream::iter(changes.into_iter().map(|(change, shown)| {
            let repo = &repo;
            async move {
                let visible = repo.resolve_change_id(&change).await.map_err(read_error)?;
                let ids: BTreeSet<_> = visible
                    .iter()
                    .flat_map(|target| target.visible_with_offsets().map(|(_, id)| id))
                    .collect();
                Ok(shown
                    .into_iter()
                    .filter(|id| !ids.is_empty() && !ids.contains(id))
                    .collect::<Vec<_>>())
            }
        }))
        .buffer_unordered(8)
        .try_fold(BTreeSet::new(), |mut outdated, ids| async move {
            outdated.extend(ids);
            Ok(outdated)
        })
        .await
    })
    .await
}

/// Classify the displayed commits relative to the browsing selection, which
/// can differ from the graph anchor. Explicit descendant tips also work for
/// historical commits that are indexed but no longer visible at the head.
pub(crate) async fn history_lineage(
    repo: &Arc<ReadonlyRepo>,
    selected: &CommitId,
    shown: Vec<CommitId>,
) -> Result<Option<BTreeSet<CommitId>>> {
    let repo = repo.clone();
    let selected = selected.clone();
    local_query(move || async move {
        let index = repo.index();
        if !index.has_id(&selected).await.map_err(read_error)? {
            return Ok(None);
        }
        let known = futures::stream::iter(shown.into_iter().map(|id| async move {
            index
                .has_id(&id)
                .await
                .map_err(read_error)
                .map(|known| known.then_some(id))
        }))
        .buffered(8)
        .try_filter_map(|id| async { Ok(id) })
        .try_collect::<Vec<_>>()
        .await?;
        let shown = ResolvedRevsetExpression::commits(known);
        let selected = ResolvedRevsetExpression::commit(selected);
        let lineage = selected
            .ancestors()
            .union(&selected.dag_range_to(&shown))
            .intersection(&shown);
        let commits = lineage
            .evaluate(repo.as_ref())
            .map_err(read_error)?
            .stream()
            .try_collect()
            .await
            .map_err(read_error)?;
        Ok(Some(commits))
    })
    .await
}

pub(crate) async fn history_graph(
    repo: Option<&Arc<ReadonlyRepo>>,
    anchor: &Commit,
    path: &RepoPath,
    offset: Option<usize>,
    limit: usize,
) -> Result<HistoryWindow> {
    if let Some(repo) = repo {
        let repo = repo.clone();
        let id = anchor.id().clone();
        let path = path.to_owned();
        let indexed = local_query(move || async move {
            if !repo.index().has_id(&id).await.map_err(read_error)? {
                return Ok(None);
            }
            let center = ResolvedRevsetExpression::commit(id.clone());
            let ancestors = center.ancestors();
            // Show short side branches off the whole ancestor spine, not just
            // the anchor's parents. Exclude the synthetic root as a fork base.
            let root = ResolvedRevsetExpression::commit(repo.store().root_commit_id().clone());
            let forks = ancestors.minus(&root).descendants_range(1..5);
            let filter = (!path.is_root()).then(|| {
                ResolvedRevsetExpression::filter(RevsetFilterPredicate::File(
                    FilesetExpression::prefix_path(path),
                ))
            });
            let lineage = ancestors.union(&center.descendants());
            let mut expression = lineage.union(&forks);
            if let Some(filter) = filter {
                expression = expression.intersection(&filter).union(&center);
            }
            let evaluated = expression.evaluate(repo.as_ref()).map_err(read_error)?;
            let offset = if let Some(offset) = offset {
                offset
            } else {
                // The graph is children-first. Leave a little newer context but
                // keep the anchor in the initial window, however old it is.
                let mut before = 0usize;
                let mut commits = evaluated.stream();
                while let Some(commit) = commits.try_next().await.map_err(read_error)? {
                    if commit == id {
                        break;
                    }
                    before += 1;
                }
                before.saturating_sub(12.min(limit.saturating_sub(2)))
            };
            // Skip IDs before computing edges, so opening a very old commit
            // doesn't build the graph for every newer row before its window.
            let ids = evaluated
                .stream()
                .skip(offset)
                .take(limit)
                .try_collect::<Vec<_>>()
                .await
                .map_err(read_error)?;
            let window = ResolvedRevsetExpression::commits(ids);
            let lineage = window
                .intersection(&lineage)
                .evaluate(repo.as_ref())
                .map_err(read_error)?
                .stream()
                .try_collect()
                .await
                .map_err(read_error)?;
            let incoming = if offset == 0 {
                BTreeSet::new()
            } else {
                // An omitted newer commit may reach the window through a row
                // filtered out by the path scope. Find the window-side parents
                // of that boundary without rendering every omitted graph row.
                let prefix = evaluated
                    .stream()
                    .take(offset)
                    .try_collect::<Vec<_>>()
                    .await
                    .map_err(read_error)?;
                window
                    .children()
                    .minus(&window)
                    .intersection(&ResolvedRevsetExpression::commits(prefix).ancestors())
                    .parents()
                    .intersection(&window)
                    .evaluate(repo.as_ref())
                    .map_err(read_error)?
                    .stream()
                    .try_collect()
                    .await
                    .map_err(read_error)?
            };
            let window = window.evaluate(repo.as_ref()).map_err(read_error)?;
            let graph = window.stream_graph();
            let store = repo.store();
            let nodes = graph
                .map_err(read_error)
                .map_ok(|(id, edges)| async move {
                    Ok((
                        store.get_commit_async(&id).await.map_err(read_error)?,
                        edges,
                    ))
                })
                .try_buffered(8)
                .try_collect()
                .await?;
            Ok(Some(HistoryWindow {
                nodes,
                offset,
                indexed: true,
                incoming,
                lineage,
            }))
        })
        .await?;
        if let Some(window) = indexed {
            return Ok(window);
        }
    }
    // Detached or unindexed historical commits can only show verifiable ancestry.
    let offset = offset.unwrap_or_default();
    let (ancestors, incoming) = object_history(anchor, offset, limit).await?;
    let lineage = ancestors.iter().map(|commit| commit.id().clone()).collect();
    let nodes = ancestors
        .into_iter()
        .map(|commit| {
            let edges = commit
                .parent_ids()
                .iter()
                .cloned()
                .map(GraphEdge::direct)
                .collect();
            (commit, edges)
        })
        .collect();
    Ok(HistoryWindow {
        nodes,
        indexed: false,
        offset,
        incoming,
        lineage,
    })
}
