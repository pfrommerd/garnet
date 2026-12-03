//! Administrative index capabilities, independent of the physical index implementation.
use serde::{Deserialize, Serialize};
/// jj's per-operation association and the immutable segments it references.
#[derive(Debug, Serialize, Deserialize)]
pub struct Snapshot {
    pub association: Vec<u8>,
    pub segments: Vec<(bool, String, Vec<u8>)>,
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub enum IndexAction {
    Inspect,
    Rebuild,
    ChangedPaths(u32),
}
#[derive(Debug, Serialize, Deserialize)]
pub struct IndexStats {
    pub num_commits: u32,
    pub num_merges: u32,
    pub max_generation_number: u32,
    pub num_heads: u32,
    pub num_changes: u32,
    pub changed_path_commits_range: Option<std::ops::Range<u32>>,
    pub commit_levels: Vec<Level>,
    pub changed_path_levels: Vec<Level>,
}
#[derive(Debug, Serialize, Deserialize)]
pub struct Level {
    pub name: String,
    pub num_commits: u32,
    pub num_changed_paths: u32,
    pub num_paths: u32,
}
impl From<jj_lib::default_index::IndexStats> for IndexStats {
    fn from(s: jj_lib::default_index::IndexStats) -> Self {
        Self {
            num_commits: s.num_commits,
            num_merges: s.num_merges,
            max_generation_number: s.max_generation_number,
            num_heads: s.num_heads,
            num_changes: s.num_changes,
            changed_path_commits_range: s.changed_path_commits_range,
            commit_levels: s
                .commit_levels
                .into_iter()
                .map(|l| Level {
                    name: l.name,
                    num_commits: l.num_commits,
                    num_paths: 0,
                    num_changed_paths: 0,
                })
                .collect(),
            changed_path_levels: s
                .changed_path_levels
                .into_iter()
                .map(|l| Level {
                    name: l.name,
                    num_commits: l.num_commits,
                    num_paths: l.num_paths,
                    num_changed_paths: l.num_changed_paths,
                })
                .collect(),
        }
    }
}
