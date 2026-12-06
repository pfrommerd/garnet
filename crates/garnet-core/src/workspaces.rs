//! Workspace metadata and head logs are independent of repository objects.
use std::fmt::{Debug, Display};
use std::future::Future;
use std::hash::Hash;
use std::str::FromStr;
use std::sync::Arc;

use futures::stream::BoxStream;
use futures::{StreamExt as _, TryStreamExt as _};

use crate::heads::HeadLog;
use crate::{Result, WorkspaceId};

#[derive(Debug, thiserror::Error)]
#[error("Workspace '{0}' already exists")]
pub struct WorkspaceAlreadyExists(pub String);

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CreateMode {
    New,
    OpenOrCreate,
}

/// What a manager needs of its workspace identifiers.
pub trait WorkspaceKey:
    Copy + Eq + Ord + Hash + Debug + Display + FromStr + Send + Sync + 'static
{
}
impl<T> WorkspaceKey for T where
    T: Copy + Eq + Ord + Hash + Debug + Display + FromStr + Send + Sync + 'static
{
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct WorkspaceInfo<Id = WorkspaceId> {
    pub id: Id,
    pub name: String,
    pub reachable: bool,
}
impl<Id: WorkspaceKey> WorkspaceInfo<Id> {
    /// Resolve a name or abbreviated ID against a catalog snapshot. Exact names
    /// take precedence over prefixes; duplicate names still require an ID.
    pub fn resolve(entries: &[Self], selector: &str) -> Result<Option<Id>> {
        if selector.is_empty() {
            return Ok(None);
        }
        let exact = entries.iter().any(|e| e.name == selector);
        let mut matches = entries.iter().filter(|e| {
            if exact {
                e.name == selector
            } else {
                e.name.starts_with(selector) || e.id.to_string().starts_with(selector)
            }
        });
        let id = matches.next().map(|e| e.id);
        if matches.next().is_some() {
            return Err(format!(
                "Workspace '{selector}' is ambiguous; use an ID from 'gn workspace list'"
            )
            .into());
        }
        Ok(id)
    }
}

/// Selects catalog entries. Managers may answer `Id` and `Name` without
/// listing the whole catalog.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum WorkspaceFilter<Id = WorkspaceId> {
    All,
    Id(Id),
    Name(String),
    /// A prefix of the name or of the displayed ID.
    Prefix(String),
    /// The characters appear in the name in this order, ignoring case.
    Fuzzy(String),
}

impl<Id: WorkspaceKey> WorkspaceFilter<Id> {
    pub fn matches(&self, entry: &WorkspaceInfo<Id>) -> bool {
        match self {
            Self::All => true,
            Self::Id(id) => entry.id == *id,
            Self::Name(name) => entry.name == *name,
            Self::Prefix(prefix) => {
                entry.name.starts_with(prefix) || entry.id.to_string().starts_with(prefix)
            }
            Self::Fuzzy(pattern) => fuzzy_score(pattern, &entry.name).is_some(),
        }
    }

    /// Keep the matching entries in presentation order: best fuzzy match
    /// first, otherwise by name and then ID.
    pub fn apply(&self, entries: Vec<WorkspaceInfo<Id>>) -> Vec<WorkspaceInfo<Id>> {
        let mut entries: Vec<_> = entries.into_iter().filter(|e| self.matches(e)).collect();
        entries.sort_by(|a, b| (&a.name, a.id).cmp(&(&b.name, b.id)));
        if let Self::Fuzzy(pattern) = self {
            // Stable, so equal scores keep the name order.
            entries.sort_by_key(|e| std::cmp::Reverse(fuzzy_score(pattern, &e.name)));
        }
        entries
    }
}

/// `None` unless every character of `pattern` occurs in `name` in order,
/// ignoring case. Higher is better: runs of adjacent characters, matches at
/// the start of a word and short names are preferred.
fn fuzzy_score(pattern: &str, name: &str) -> Option<i32> {
    let mut wanted = pattern.chars().flat_map(char::to_lowercase).peekable();
    let mut score = 0i32;
    let mut run = 0i32;
    let mut boundary = true;
    for (position, c) in name.chars().enumerate() {
        let Some(&next) = wanted.peek() else { break };
        if c.to_lowercase().eq(std::iter::once(next)) {
            wanted.next();
            run += 1;
            score += 8 + 4 * run;
            if boundary {
                score += 12;
            }
            if position == 0 {
                score += 8;
            }
        } else {
            run = 0;
            score -= 1;
        }
        boundary = !c.is_alphanumeric();
    }
    if wanted.peek().is_some() {
        return None;
    }
    Some(score - name.chars().count() as i32)
}

/// Entries arrive in no particular order; see [`WorkspaceFilter::apply`].
pub type WorkspaceStream<'a, Id = WorkspaceId> = BoxStream<'a, Result<WorkspaceInfo<Id>>>;

/// The catalog of workspaces and their head logs.
pub trait WorkspaceManager: Send + Sync + 'static {
    type WorkspaceId: WorkspaceKey;
    type Heads: HeadLog;

    /// The workspace this repository was opened on, if any: the one a mount
    /// serves, or one the caller selected.
    fn current_workspace(&self) -> Option<Self::WorkspaceId> {
        None
    }
    fn list_workspaces(
        &self,
        filter: WorkspaceFilter<Self::WorkspaceId>,
    ) -> WorkspaceStream<'_, Self::WorkspaceId>;
    fn open_workspace(
        &self,
        id: Self::WorkspaceId,
    ) -> impl Future<Output = Result<Arc<Self::Heads>>> + Send;
    fn abandon_workspace(&self, id: Self::WorkspaceId) -> impl Future<Output = Result<()>> + Send;
}

/// Managers that own their catalog can publish a workspace at given heads.
/// A daemon connection cannot: its daemon chooses the base itself.
pub trait WorkspaceCreator: WorkspaceManager {
    fn create_workspace(
        &self,
        name: &str,
        bases: &[<Self::Heads as crate::HeadLog>::OperationId],
        mode: CreateMode,
    ) -> impl Future<Output = Result<WorkspaceInfo<Self::WorkspaceId>>> + Send;
}

/// Conveniences over any manager.
pub trait WorkspaceManagerExt: WorkspaceManager {
    /// Collect a listing in presentation order.
    fn workspaces(
        &self,
        filter: WorkspaceFilter<Self::WorkspaceId>,
    ) -> impl Future<Output = Result<Vec<WorkspaceInfo<Self::WorkspaceId>>>> + Send {
        async move {
            let entries = self.list_workspaces(filter.clone()).try_collect().await?;
            Ok(filter.apply(entries))
        }
    }
    fn workspace_info(
        &self,
        id: Self::WorkspaceId,
    ) -> impl Future<Output = Result<Option<WorkspaceInfo<Self::WorkspaceId>>>> + Send {
        async move {
            self.list_workspaces(WorkspaceFilter::Id(id))
                .try_next()
                .await
        }
    }
    fn require_workspace(
        &self,
        id: Self::WorkspaceId,
    ) -> impl Future<Output = Result<WorkspaceInfo<Self::WorkspaceId>>> + Send {
        async move {
            self.workspace_info(id)
                .await?
                .ok_or_else(|| format!("No workspace with ID {id}").into())
        }
    }
}
impl<T: WorkspaceManager + ?Sized> WorkspaceManagerExt for T {}

impl<T: WorkspaceManager> WorkspaceManager for Arc<T> {
    type WorkspaceId = T::WorkspaceId;
    type Heads = T::Heads;
    fn current_workspace(&self) -> Option<Self::WorkspaceId> {
        (**self).current_workspace()
    }
    fn list_workspaces(
        &self,
        filter: WorkspaceFilter<Self::WorkspaceId>,
    ) -> WorkspaceStream<'_, Self::WorkspaceId> {
        (**self).list_workspaces(filter)
    }
    fn open_workspace(
        &self,
        id: Self::WorkspaceId,
    ) -> impl Future<Output = Result<Arc<Self::Heads>>> + Send {
        (**self).open_workspace(id)
    }
    fn abandon_workspace(&self, id: Self::WorkspaceId) -> impl Future<Output = Result<()>> + Send {
        (**self).abandon_workspace(id)
    }
}
impl<T: WorkspaceCreator> WorkspaceCreator for Arc<T> {
    fn create_workspace(
        &self,
        name: &str,
        bases: &[<Self::Heads as crate::HeadLog>::OperationId],
        mode: CreateMode,
    ) -> impl Future<Output = Result<WorkspaceInfo<Self::WorkspaceId>>> + Send {
        (**self).create_workspace(name, bases, mode)
    }
}

/// Present two managers as one catalog. Names are qualified at this boundary;
/// each manager owns its unqualified names and stable IDs. The repository
/// remains the only source of object data, regardless of who owns the head.
#[derive(Debug, Clone)]
pub struct RoutedWorkspaces<P, S> {
    pub primary: P,
    pub secondary: S,
}

const LOCAL: &str = "local/";

impl<P, S> RoutedWorkspaces<P, S> {
    pub fn new(primary: P, secondary: S) -> Self {
        Self { primary, secondary }
    }
}

fn qualify<Id>(mut entry: WorkspaceInfo<Id>) -> WorkspaceInfo<Id> {
    entry.name.insert_str(0, LOCAL);
    entry
}

impl<P, S> WorkspaceManager for RoutedWorkspaces<P, S>
where
    P: WorkspaceManager,
    S: WorkspaceManager<WorkspaceId = P::WorkspaceId, Heads = P::Heads>,
{
    type WorkspaceId = P::WorkspaceId;
    type Heads = P::Heads;

    fn current_workspace(&self) -> Option<Self::WorkspaceId> {
        self.primary.current_workspace()
    }

    fn list_workspaces(
        &self,
        filter: WorkspaceFilter<Self::WorkspaceId>,
    ) -> WorkspaceStream<'_, Self::WorkspaceId> {
        // The secondary manager knows its entries by their unqualified names.
        let unqualified = match &filter {
            WorkspaceFilter::Id(id) => WorkspaceFilter::Id(*id),
            _ => WorkspaceFilter::All,
        };
        let secondary = self
            .secondary
            .list_workspaces(unqualified)
            .map_ok(qualify)
            .try_filter({
                let filter = filter.clone();
                move |entry| std::future::ready(filter.matches(entry))
            });
        let primary = self.primary.list_workspaces(filter);
        futures::stream::select(primary, secondary).boxed()
    }

    async fn open_workspace(&self, id: Self::WorkspaceId) -> Result<Arc<Self::Heads>> {
        if self.secondary.workspace_info(id).await?.is_some() {
            self.secondary.open_workspace(id).await
        } else {
            self.primary.open_workspace(id).await
        }
    }

    async fn abandon_workspace(&self, id: Self::WorkspaceId) -> Result<()> {
        if self.secondary.workspace_info(id).await?.is_some() {
            self.secondary.abandon_workspace(id).await
        } else {
            self.primary.abandon_workspace(id).await
        }
    }
}

impl<P, S> WorkspaceCreator for RoutedWorkspaces<P, S>
where
    P: WorkspaceCreator,
    S: WorkspaceCreator<WorkspaceId = P::WorkspaceId, Heads = P::Heads>,
{
    async fn create_workspace(
        &self,
        name: &str,
        bases: &[<Self::Heads as crate::HeadLog>::OperationId],
        mode: CreateMode,
    ) -> Result<WorkspaceInfo<Self::WorkspaceId>> {
        if let Some(short) = name.strip_prefix(LOCAL) {
            self.secondary
                .create_workspace(short, bases, mode)
                .await
                .map(qualify)
                .map_err(|error| {
                    if error.is::<WorkspaceAlreadyExists>() {
                        WorkspaceAlreadyExists(name.to_owned()).into()
                    } else {
                        error
                    }
                })
        } else {
            self.primary.create_workspace(name, bases, mode).await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, id: u8) -> WorkspaceInfo {
        WorkspaceInfo {
            id: [id; 16].into(),
            name: name.into(),
            reachable: true,
        }
    }

    #[test]
    fn fuzzy_requires_an_ordered_subsequence() {
        assert!(fuzzy_score("fb", "foo-bar").is_some());
        assert!(fuzzy_score("FB", "foo-bar").is_some());
        assert!(fuzzy_score("bf", "foo-bar").is_none());
        assert!(fuzzy_score("", "anything").is_some());
    }

    #[test]
    fn fuzzy_ranks_word_starts_and_runs_first() {
        let filter = WorkspaceFilter::Fuzzy("fb".into());
        let ranked = filter.apply(vec![
            entry("staff-lobby", 1),
            entry("foo-bar", 2),
            entry("fb", 3),
            entry("unrelated", 4),
        ]);
        let names: Vec<_> = ranked.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["fb", "foo-bar", "staff-lobby"]);
    }

    #[test]
    fn prefix_matches_name_or_id() {
        let e = entry("main", 0);
        let id = e.id.to_string();
        assert!(WorkspaceFilter::Prefix("ma".into()).matches(&e));
        assert!(WorkspaceFilter::Prefix(id[..4].into()).matches(&e));
        assert!(!WorkspaceFilter::Prefix("x".into()).matches(&e));
    }
}
