//! Read-only observation model for local and remote repositories.
//!
//! This crate sits between `mergeon-git-query` / `mergeon-runtime` and
//! visualization consumers (`mergeon-view-canvas`, `mergeon-remote-host`,
//! `mergeon-remote-client`). By design it NEVER depends on `mergeon-git-ops`.

pub mod local;

use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

pub use mergeon_agent::AgentRecord;
use mergeon_git_query::{
    BranchesOverview, Commit, DiffOptions, DiffPayload, FileChange, LineStats, StructuredStatus,
    WorkingTreeStats,
};
pub use mergeon_git_query::{NetBranchDiff, NetBranchFileChange};
use serde::{Deserialize, Serialize};

pub use local::{
    LocalObserveSource, read_local_snapshot, read_local_working_tree, read_observed_worktrees,
};

/// Default commit window fetched for the Canvas graph.
pub const DEFAULT_OBSERVE_COMMIT_LIMIT: u32 = 120;

/// Current wall-clock timestamp in milliseconds since Unix epoch.
pub fn now_timestamp_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Origin of an observed repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum ObserveSourceKind {
    Local,
    Remote { host_id: String, host_label: String },
}

/// Live connection state displayed in the Canvas HUD.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "camelCase")]
pub enum ObserveConnectionState {
    Local,
    Connecting,
    Live { latency_ms: Option<u32> },
    Reconnecting { attempt: u32, error: String },
    Offline { error: String },
}

/// A single modified/added/deleted/untracked file in the working tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkingFileEntry {
    pub path: String,
    /// Compact porcelain-style status (`M`, `A`, `D`, `R`, `?`, `U`).
    pub status: String,
    pub staged: bool,
    pub unstaged: bool,
    pub untracked: bool,
    pub additions: u64,
    pub deletions: u64,
    pub staged_additions: u64,
    pub staged_deletions: u64,
    pub unstaged_additions: u64,
    pub unstaged_deletions: u64,
}

impl WorkingFileEntry {
    pub fn total_changes(&self) -> u64 {
        self.additions.saturating_add(self.deletions)
    }
}

/// Full working-tree summary for the live Canvas hub.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkingTreeSnapshot {
    pub files: Vec<WorkingFileEntry>,
    pub total_additions: u64,
    pub total_deletions: u64,
    pub staged_count: usize,
    pub unstaged_count: usize,
}

impl WorkingTreeSnapshot {
    pub fn is_clean(&self) -> bool {
        self.files.is_empty()
    }
}

/// Kind of live transition observed for a file between two working-tree snapshots.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum FileDeltaKind {
    Added,
    Modified,
    Deleted,
    RemovedFromDirty,
}

/// Per-file animation delta between consecutive working-tree snapshots.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkingFileDelta {
    pub path: String,
    pub kind: FileDeltaKind,
    pub status: String,
    pub additions: u64,
    pub deletions: u64,
    pub delta_additions: i64,
    pub delta_deletions: i64,
}

/// Summary of an active git worktree linked to the observed repository.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ObservedWorktree {
    pub name: String,
    pub path: String,
    pub branch: Option<String>,
    pub head_hash: Option<String>,
    pub is_main: bool,
    pub is_current: bool,
    pub dirty_files: usize,
    pub additions: u64,
    pub deletions: u64,
}

impl ObservedWorktree {
    pub fn is_clean(&self) -> bool {
        self.dirty_files == 0
    }
}

/// Complete read-only snapshot of a repository for the Canvas view.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ObserveSnapshot {
    pub repo_name: String,
    pub repo_path: String,
    pub current_branch: String,
    pub head_hash: Option<String>,
    pub branches: BranchesOverview,
    pub commits: Vec<Commit>,
    pub working_tree: WorkingTreeSnapshot,
    #[serde(default)]
    pub worktrees: Vec<ObservedWorktree>,
    pub timestamp_ms: u64,
    /// Agent sessions (Claude Code, Codex) running in the repository or its
    /// worktrees, as the host's spool reports them (protocol v3). Never the
    /// prompt: only state and a short reason. Older hosts omit it.
    #[serde(default)]
    pub agents: Vec<AgentRecord>,
}

/// Streaming read-only events emitted by local or remote observers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ObserveEvent {
    Snapshot {
        snapshot: ObserveSnapshot,
    },
    WorkingTreeUpdated {
        working_tree: WorkingTreeSnapshot,
        deltas: Vec<WorkingFileDelta>,
        timestamp_ms: u64,
    },
    GraphUpdated {
        current_branch: String,
        head_hash: Option<String>,
        branches: BranchesOverview,
        commits: Vec<Commit>,
        working_tree: WorkingTreeSnapshot,
        #[serde(default)]
        worktrees: Vec<ObservedWorktree>,
        deltas: Vec<WorkingFileDelta>,
        timestamp_ms: u64,
    },
    Heartbeat {
        timestamp_ms: u64,
    },
    /// The agent sessions of the repository changed (protocol v3; v2 clients
    /// drop the frame).
    AgentsUpdated {
        agents: Vec<AgentRecord>,
        timestamp_ms: u64,
    },
}

/// Which file diff to open in the read-only Diff Drawer.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum ObserveDiffTarget {
    WorkingTree {
        path: String,
        staged: bool,
        untracked: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        worktree: Option<String>,
    },
    CommitFile {
        commit_hash: String,
        path: String,
    },
    BranchNetFile {
        base_ref: String,
        path: String,
        #[serde(default)]
        untracked: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        worktree: Option<String>,
    },
}

/// Common read-only observation interface implemented by local and remote backends.
pub trait ObserveSource: Send + Sync {
    fn source_kind(&self) -> ObserveSourceKind;
    fn snapshot(&self, commit_limit: u32) -> anyhow::Result<ObserveSnapshot>;
    fn commit_files(&self, commit_hash: &str) -> anyhow::Result<Vec<FileChange>>;
    fn file_diff(
        &self,
        target: &ObserveDiffTarget,
        options: &DiffOptions,
    ) -> anyhow::Result<DiffPayload>;

    /// Reads the live working tree of a registered linked worktree belonging to
    /// the observed repository.
    fn worktree_working_tree(&self, _worktree: &str) -> anyhow::Result<WorkingTreeSnapshot> {
        anyhow::bail!("Worktree working-tree inspection is not supported by this source")
    }

    /// Reads the consolidated live net diff (`merge-base(base, HEAD)` → working tree)
    /// for the repository checkout or a registered linked worktree.
    fn branch_net_diff(
        &self,
        _base_ref: Option<&str>,
        _worktree: Option<&str>,
    ) -> anyhow::Result<NetBranchDiff> {
        anyhow::bail!("Net branch diff inspection is not supported by this source")
    }
}

/// Builds a compact status symbol from porcelain X/Y columns.
fn compact_file_status(index: &str, working_dir: &str) -> String {
    if index == "?" || working_dir == "?" {
        return "?".to_string();
    }
    if index == "U" || working_dir == "U" {
        return "U".to_string();
    }
    for code in [working_dir, index] {
        let trimmed = code.trim();
        if !trimmed.is_empty() && trimmed != "." {
            return trimmed.to_string();
        }
    }
    "M".to_string()
}

/// Combines `StructuredStatus` + `WorkingTreeStats` into a sorted `WorkingTreeSnapshot`.
pub fn build_working_tree_snapshot(
    status: &StructuredStatus,
    stats: &WorkingTreeStats,
) -> WorkingTreeSnapshot {
    let mut files = Vec::with_capacity(status.files.len());
    let mut total_additions = 0u64;
    let mut total_deletions = 0u64;
    let mut staged_count = 0usize;
    let mut unstaged_count = 0usize;

    for file in &status.files {
        let untracked = file.index == "?" && file.working_dir == "?";
        let staged = !untracked && !file.index.trim().is_empty() && file.index != " ";
        let unstaged =
            untracked || (!file.working_dir.trim().is_empty() && file.working_dir != " ");

        let s_stat: LineStats = stats.staged.get(&file.path).copied().unwrap_or_default();
        let u_stat: LineStats = stats.unstaged.get(&file.path).copied().unwrap_or_default();
        let additions = s_stat.additions.saturating_add(u_stat.additions);
        let deletions = s_stat.deletions.saturating_add(u_stat.deletions);

        total_additions = total_additions.saturating_add(additions);
        total_deletions = total_deletions.saturating_add(deletions);
        if staged {
            staged_count += 1;
        }
        if unstaged {
            unstaged_count += 1;
        }

        files.push(WorkingFileEntry {
            path: file.path.clone(),
            status: compact_file_status(&file.index, &file.working_dir),
            staged,
            unstaged,
            untracked,
            additions,
            deletions,
            staged_additions: s_stat.additions,
            staged_deletions: s_stat.deletions,
            unstaged_additions: u_stat.additions,
            unstaged_deletions: u_stat.deletions,
        });
    }

    // Deterministic order: biggest change volume first, then path.
    files.sort_by(|a, b| {
        b.total_changes()
            .cmp(&a.total_changes())
            .then_with(|| a.path.cmp(&b.path))
    });

    WorkingTreeSnapshot {
        files,
        total_additions,
        total_deletions,
        staged_count,
        unstaged_count,
    }
}

/// Computes per-file animation deltas between two consecutive working-tree snapshots.
pub fn compute_working_tree_deltas(
    previous: &WorkingTreeSnapshot,
    current: &WorkingTreeSnapshot,
) -> Vec<WorkingFileDelta> {
    let prev_map: HashMap<&str, &WorkingFileEntry> = previous
        .files
        .iter()
        .map(|entry| (entry.path.as_str(), entry))
        .collect();
    let curr_map: HashMap<&str, &WorkingFileEntry> = current
        .files
        .iter()
        .map(|entry| (entry.path.as_str(), entry))
        .collect();

    let mut deltas = Vec::new();

    for entry in &current.files {
        match prev_map.get(entry.path.as_str()) {
            None => {
                let kind = if entry.status == "D" {
                    FileDeltaKind::Deleted
                } else if entry.untracked || entry.status == "A" {
                    FileDeltaKind::Added
                } else {
                    FileDeltaKind::Modified
                };
                deltas.push(WorkingFileDelta {
                    path: entry.path.clone(),
                    kind,
                    status: entry.status.clone(),
                    additions: entry.additions,
                    deletions: entry.deletions,
                    delta_additions: entry.additions as i64,
                    delta_deletions: entry.deletions as i64,
                });
            }
            Some(prev) => {
                if prev.additions != entry.additions
                    || prev.deletions != entry.deletions
                    || prev.status != entry.status
                    || prev.staged != entry.staged
                    || prev.unstaged != entry.unstaged
                {
                    let kind = if entry.status == "D" {
                        FileDeltaKind::Deleted
                    } else {
                        FileDeltaKind::Modified
                    };
                    deltas.push(WorkingFileDelta {
                        path: entry.path.clone(),
                        kind,
                        status: entry.status.clone(),
                        additions: entry.additions,
                        deletions: entry.deletions,
                        delta_additions: entry.additions as i64 - prev.additions as i64,
                        delta_deletions: entry.deletions as i64 - prev.deletions as i64,
                    });
                }
            }
        }
    }

    for prev in &previous.files {
        if !curr_map.contains_key(prev.path.as_str()) {
            deltas.push(WorkingFileDelta {
                path: prev.path.clone(),
                kind: FileDeltaKind::RemovedFromDirty,
                status: prev.status.clone(),
                additions: 0,
                deletions: 0,
                delta_additions: -(prev.additions as i64),
                delta_deletions: -(prev.deletions as i64),
            });
        }
    }

    deltas.sort_by(|a, b| a.path.cmp(&b.path));
    deltas
}

#[cfg(test)]
mod tests {
    use super::*;
    use mergeon_git_query::FileStatus;

    fn sample_status(files: Vec<FileStatus>) -> StructuredStatus {
        StructuredStatus {
            files,
            ..Default::default()
        }
    }

    #[test]
    fn builds_working_tree_snapshot_and_computes_deltas() {
        let mut stats1 = WorkingTreeStats::default();
        stats1
            .unstaged
            .insert("src/lib.rs".into(), LineStats::new(10, 2));
        let st1 = sample_status(vec![FileStatus {
            path: "src/lib.rs".into(),
            index: " ".into(),
            working_dir: "M".into(),
            from: None,
        }]);
        let snap1 = build_working_tree_snapshot(&st1, &stats1);
        assert_eq!(snap1.files.len(), 1);
        assert_eq!(snap1.total_additions, 10);
        assert_eq!(snap1.total_deletions, 2);
        assert_eq!(snap1.unstaged_count, 1);
        assert_eq!(snap1.staged_count, 0);

        let mut stats2 = WorkingTreeStats::default();
        stats2
            .unstaged
            .insert("src/lib.rs".into(), LineStats::new(15, 4));
        stats2
            .unstaged
            .insert("src/new.rs".into(), LineStats::new(30, 0));
        let st2 = sample_status(vec![
            FileStatus {
                path: "src/lib.rs".into(),
                index: " ".into(),
                working_dir: "M".into(),
                from: None,
            },
            FileStatus {
                path: "src/new.rs".into(),
                index: "?".into(),
                working_dir: "?".into(),
                from: None,
            },
        ]);
        let snap2 = build_working_tree_snapshot(&st2, &stats2);
        assert_eq!(snap2.total_additions, 45);
        assert_eq!(snap2.total_deletions, 4);

        let deltas = compute_working_tree_deltas(&snap1, &snap2);
        assert_eq!(deltas.len(), 2);
        let lib_delta = deltas.iter().find(|d| d.path == "src/lib.rs").unwrap();
        assert_eq!(lib_delta.kind, FileDeltaKind::Modified);
        assert_eq!(lib_delta.delta_additions, 5);
        assert_eq!(lib_delta.delta_deletions, 2);

        let new_delta = deltas.iter().find(|d| d.path == "src/new.rs").unwrap();
        assert_eq!(new_delta.kind, FileDeltaKind::Added);
        assert_eq!(new_delta.delta_additions, 30);

        let cleared = compute_working_tree_deltas(&snap2, &WorkingTreeSnapshot::default());
        assert_eq!(cleared.len(), 2);
        assert!(
            cleared
                .iter()
                .all(|d| d.kind == FileDeltaKind::RemovedFromDirty)
        );
    }

    /// Protocolo v3 frente a v2: un host v2 no manda `agents` (el cliente v3
    /// lo lee vacío) y un cliente v2 no conoce `agentsUpdated` (su lector de
    /// SSE descarta el sobre que no entiende y sigue con el stream).
    #[test]
    fn agent_status_keeps_v2_peers_working() {
        let mut v2 = serde_json::to_value(ObserveSnapshot::default()).unwrap();
        v2.as_object_mut().unwrap().remove("agents");
        let decoded: ObserveSnapshot = serde_json::from_value(v2).unwrap();
        assert!(decoded.agents.is_empty());

        let record = AgentRecord {
            agent: mergeon_agent::AgentKind::Claude,
            session: "s1".into(),
            state: mergeon_agent::AgentState::NeedsInput,
            reason: Some("Permission: Bash".into()),
            cwd: "/repo".into(),
            terminal: None,
            ts: 1,
        };
        let event = serde_json::to_value(ObserveEvent::AgentsUpdated {
            agents: vec![record.clone()],
            timestamp_ms: 2,
        })
        .unwrap();
        assert_eq!(event["type"], "agentsUpdated");
        assert_eq!(event["agents"][0]["state"], serde_json::json!(record.state));
        assert!(event["agents"][0].get("terminal").is_none());

        // Lo que ve un cliente v2: un tipo que no está entre sus variantes.
        #[derive(Debug, serde::Deserialize)]
        #[serde(tag = "type", rename_all = "camelCase")]
        #[allow(dead_code)]
        enum V2Event {
            Snapshot { snapshot: serde_json::Value },
            Heartbeat { timestamp_ms: u64 },
        }
        assert!(serde_json::from_value::<V2Event>(event).is_err());
    }
}
