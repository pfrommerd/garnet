//! Versioned operation records, independent of jj's in-memory representation.

use jj_lib::backend::{CommitId, MillisSinceEpoch, Timestamp};
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::{
    Operation, OperationId, OperationMetadata, RefTarget, RemoteRef, RemoteRefState, RemoteView,
    TimestampRange, View, ViewId,
};
use rkyv::{Archive, Deserialize, Serialize};

use crate::archive::record;

pub const OPERATION_ID_LENGTH: usize = 64;
pub const VIEW_ID_LENGTH: usize = 64;

type Commit = Vec<u8>;
type Target = Vec<Option<Commit>>;

#[derive(Archive, Serialize, Deserialize)]
pub struct StoredOpHead {
    pub id: [u8; OPERATION_ID_LENGTH],
}
record!(StoredOpHead, ArchivedStoredOpHead, b"GNHD");

#[serde_with::serde_as]
#[derive(Archive, Serialize, Deserialize, serde::Serialize, serde::Deserialize)]
pub struct StoredOperation {
    #[serde_as(as = "[_; VIEW_ID_LENGTH]")]
    pub view: [u8; VIEW_ID_LENGTH],
    #[serde_as(as = "Vec<[_; OPERATION_ID_LENGTH]>")]
    pub parents: Vec<[u8; OPERATION_ID_LENGTH]>,
    start: (i64, i32),
    end: (i64, i32),
    description: String,
    hostname: String,
    username: String,
    snapshot: bool,
    workspace: Option<String>,
    attributes: Vec<(String, String)>,
    predecessors: Option<Vec<(Commit, Vec<Commit>)>>,
}
record!(StoredOperation, ArchivedStoredOperation, b"GNOP");

impl From<&Operation> for StoredOperation {
    fn from(op: &Operation) -> Self {
        let meta = &op.metadata;
        let time = |t: &Timestamp| (t.timestamp.0, t.tz_offset);
        let mut attributes: Vec<_> = meta
            .attributes
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        attributes.sort_unstable();
        Self {
            view: op.view_id.as_bytes().try_into().expect("Garnet view id"),
            parents: op
                .parents
                .iter()
                .map(|id| id.as_bytes().try_into().expect("Garnet operation id"))
                .collect(),
            start: time(&meta.time.start),
            end: time(&meta.time.end),
            description: meta.description.clone(),
            hostname: meta.hostname.clone(),
            username: meta.username.clone(),
            snapshot: meta.is_snapshot,
            workspace: meta.workspace_name.as_ref().map(Into::into),
            attributes,
            predecessors: op.commit_predecessors.as_ref().map(|map| {
                map.iter()
                    .map(|(id, parents)| {
                        (
                            id.to_bytes(),
                            parents.iter().map(CommitId::to_bytes).collect(),
                        )
                    })
                    .collect()
            }),
        }
    }
}

impl From<StoredOperation> for Operation {
    fn from(op: StoredOperation) -> Self {
        let time = |(ms, tz_offset)| Timestamp {
            timestamp: MillisSinceEpoch(ms),
            tz_offset,
        };
        Self {
            view_id: ViewId::from_bytes(&op.view),
            parents: op
                .parents
                .iter()
                .map(|id| OperationId::from_bytes(id))
                .collect(),
            metadata: OperationMetadata {
                time: TimestampRange {
                    start: time(op.start),
                    end: time(op.end),
                },
                description: op.description,
                hostname: op.hostname,
                username: op.username,
                is_snapshot: op.snapshot,
                workspace_name: op.workspace.map(Into::into),
                attributes: op.attributes.into_iter().collect(),
            },
            commit_predecessors: op.predecessors.map(|entries| {
                entries
                    .into_iter()
                    .map(|(id, parents)| {
                        (
                            CommitId::new(id),
                            parents.into_iter().map(CommitId::new).collect(),
                        )
                    })
                    .collect()
            }),
        }
    }
}

#[derive(Archive, Serialize, Deserialize, serde::Serialize, serde::Deserialize)]
struct StoredRemoteRef {
    name: String,
    target: Target,
    tracked: bool,
}

#[derive(Archive, Serialize, Deserialize, serde::Serialize, serde::Deserialize)]
struct StoredRemoteView {
    name: String,
    bookmarks: Vec<StoredRemoteRef>,
    tags: Vec<StoredRemoteRef>,
}

#[derive(Archive, Serialize, Deserialize, serde::Serialize, serde::Deserialize)]
pub struct StoredView {
    pub heads: Vec<Commit>,
    pub working_copies: Vec<(String, Commit)>,
    bookmarks: Vec<(String, Target)>,
    tags: Vec<(String, Target)>,
    git_refs: Vec<(String, Target)>,
    git_heads: Vec<(String, Target)>,
    remotes: Vec<StoredRemoteView>,
}
record!(StoredView, ArchivedStoredView, b"GNVW");

fn store_target(target: &RefTarget) -> Target {
    target
        .iter()
        .map(|term| term.as_ref().map(CommitId::to_bytes))
        .collect()
}

fn load_target(target: Target) -> std::io::Result<RefTarget> {
    if target.len().is_multiple_of(2) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "invalid ref target term count",
        ));
    }
    Ok(RefTarget::from_vec(
        target
            .into_iter()
            .map(|term| term.map(CommitId::new))
            .collect::<Vec<_>>(),
    ))
}

impl From<&View> for StoredView {
    fn from(view: &View) -> Self {
        macro_rules! refs {
            ($map:expr) => {
                $map.iter()
                    .map(|(name, target)| (name.into(), store_target(target)))
                    .collect()
            };
        }
        let mut heads: Vec<_> = view.head_ids.iter().map(CommitId::to_bytes).collect();
        heads.sort_unstable();
        let remote_refs =
            |refs: &std::collections::BTreeMap<jj_lib::ref_name::RefNameBuf, RemoteRef>| {
                refs.iter()
                    .map(|(name, r)| StoredRemoteRef {
                        name: name.into(),
                        target: store_target(&r.target),
                        tracked: r.state == RemoteRefState::Tracked,
                    })
                    .collect()
            };
        Self {
            heads,
            working_copies: view
                .wc_commit_ids
                .iter()
                .map(|(name, id)| (name.into(), id.to_bytes()))
                .collect(),
            bookmarks: refs!(view.local_bookmarks),
            tags: refs!(view.local_tags),
            git_refs: refs!(view.git_refs),
            git_heads: refs!(view.git_heads),
            remotes: view
                .remote_views
                .iter()
                .map(|(name, view)| StoredRemoteView {
                    name: name.into(),
                    bookmarks: remote_refs(&view.bookmarks),
                    tags: remote_refs(&view.tags),
                })
                .collect(),
        }
    }
}

impl TryFrom<StoredView> for View {
    type Error = std::io::Error;
    fn try_from(view: StoredView) -> Result<Self, Self::Error> {
        macro_rules! refs {
            ($entries:expr) => {
                $entries
                    .into_iter()
                    .map(|(name, target)| {
                        Ok::<_, std::io::Error>((name.into(), load_target(target)?))
                    })
                    .collect::<std::io::Result<_>>()?
            };
        }
        let remote_refs = |refs: Vec<StoredRemoteRef>| {
            refs.into_iter()
                .map(|r| {
                    Ok::<_, std::io::Error>((
                        r.name.into(),
                        RemoteRef {
                            target: load_target(r.target)?,
                            state: if r.tracked {
                                RemoteRefState::Tracked
                            } else {
                                RemoteRefState::New
                            },
                        },
                    ))
                })
                .collect::<std::io::Result<_>>()
        };
        Ok(Self {
            head_ids: view.heads.into_iter().map(CommitId::new).collect(),
            wc_commit_ids: view
                .working_copies
                .into_iter()
                .map(|(name, id)| (name.into(), CommitId::new(id)))
                .collect(),
            local_bookmarks: refs!(view.bookmarks),
            local_tags: refs!(view.tags),
            git_refs: refs!(view.git_refs),
            git_heads: refs!(view.git_heads),
            remote_views: view
                .remotes
                .into_iter()
                .map(|r| {
                    Ok::<_, std::io::Error>((
                        r.name.into(),
                        RemoteView {
                            bookmarks: remote_refs(r.bookmarks)?,
                            tags: remote_refs(r.tags)?,
                        },
                    ))
                })
                .collect::<std::io::Result<_>>()?,
        })
    }
}

impl From<View> for StoredView {
    fn from(view: View) -> Self {
        Self::from(&view)
    }
}
impl TryFrom<Operation> for StoredOperation {
    type Error = std::io::Error;
    fn try_from(op: Operation) -> Result<Self, Self::Error> {
        if op.view_id.as_bytes().len() != VIEW_ID_LENGTH
            || op
                .parents
                .iter()
                .any(|id| id.as_bytes().len() != OPERATION_ID_LENGTH)
        {
            return Err(std::io::Error::other("invalid operation or view ID length"));
        }
        Ok(Self::from(&op))
    }
}
