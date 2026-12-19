//! Local read-only observer built directly on `mergeon-git-query`.

use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail};
use mergeon_git_query::{
    CommitLogOptions, DiffOptions, DiffPayload, FileChange, NetBranchDiff, comparable_path,
    get_branches, get_commit_diff, get_commit_files, get_diff, get_net_branch_diff,
    get_net_branch_file_diff, get_standard_ref_commits, get_status, get_working_tree_stats,
    get_worktrees, worktree_has_changes,
};

use crate::{
    ObserveDiffTarget, ObserveSnapshot, ObserveSource, ObserveSourceKind, ObservedWorktree,
    WorkingTreeSnapshot, build_working_tree_snapshot, now_timestamp_ms,
};

/// Maximum number of active linked worktrees inspected per snapshot to keep reads fast.
const MAX_OBSERVED_WORKTREES: usize = 8;

pub fn read_observed_worktrees(
    repo_path: &Path,
    current_working_tree: &WorkingTreeSnapshot,
) -> Vec<ObservedWorktree> {
    let Ok(list) = get_worktrees(repo_path) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for wt in list
        .into_iter()
        .filter(|w| !w.bare && !w.prunable)
        .take(MAX_OBSERVED_WORKTREES)
    {
        let name = wt.name().to_string();
        let (dirty_files, additions, deletions) = if wt.is_current {
            (
                current_working_tree.files.len(),
                current_working_tree.total_additions,
                current_working_tree.total_deletions,
            )
        } else {
            let wt_path = Path::new(&wt.path);
            if wt_path.exists() && worktree_has_changes(wt_path).unwrap_or(false) {
                match read_local_working_tree(wt_path) {
                    Ok(snap) => (snap.files.len(), snap.total_additions, snap.total_deletions),
                    Err(_) => (1, 0, 0),
                }
            } else {
                (0, 0, 0)
            }
        };
        out.push(ObservedWorktree {
            name,
            path: wt.path,
            branch: wt.branch,
            head_hash: wt.head,
            is_main: wt.is_main,
            is_current: wt.is_current,
            dirty_files,
            additions,
            deletions,
        });
    }
    out
}

/// Reads the current working-tree files and line stats for a local repository.
pub fn read_local_working_tree(repo_path: &Path) -> anyhow::Result<WorkingTreeSnapshot> {
    let status = get_status(repo_path).map_err(|e| anyhow!("{e}"))?;
    let stats = get_working_tree_stats(repo_path, &status.not_added).map_err(|e| anyhow!("{e}"))?;
    Ok(build_working_tree_snapshot(&status, &stats))
}

/// Reads a full read-only `ObserveSnapshot` from a local git repository.
pub fn read_local_snapshot(repo_path: &Path, commit_limit: u32) -> anyhow::Result<ObserveSnapshot> {
    let status = get_status(repo_path).map_err(|e| anyhow!("{e}"))?;
    let stats = get_working_tree_stats(repo_path, &status.not_added).map_err(|e| anyhow!("{e}"))?;
    let working_tree = build_working_tree_snapshot(&status, &stats);
    let branches = get_branches(repo_path).unwrap_or_default();
    let commits = get_standard_ref_commits(
        repo_path,
        &CommitLogOptions {
            max_count: Some(commit_limit),
            skip: None,
        },
    )
    .unwrap_or_default();

    let repo_name = repo_path
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("repository")
        .to_string();

    let current_branch = status
        .current
        .clone()
        .filter(|s| !s.is_empty())
        .or_else(|| (!branches.current.is_empty()).then(|| branches.current.clone()))
        .unwrap_or_else(|| "HEAD".to_string());

    let head_hash = commits
        .iter()
        .find(|c| {
            c.refs
                .split(',')
                .any(|r| r.trim() == "HEAD" || r.trim().starts_with("HEAD ->"))
        })
        .map(|c| c.full_hash.clone())
        .or_else(|| status.head_short_hash.clone());

    let worktrees = read_observed_worktrees(repo_path, &working_tree);

    Ok(ObserveSnapshot {
        repo_name,
        repo_path: repo_path.to_string_lossy().to_string(),
        current_branch,
        head_hash,
        branches,
        commits,
        working_tree,
        worktrees,
        timestamp_ms: now_timestamp_ms(),
        // El host los agrega desde su spool.
        agents: Vec::new(),
    })
}

/// Read-only `ObserveSource` backed by a local git repository on disk.
#[derive(Debug, Clone)]
pub struct LocalObserveSource {
    repo_path: PathBuf,
}

impl LocalObserveSource {
    pub fn new(repo_path: impl Into<PathBuf>) -> Self {
        Self {
            repo_path: repo_path.into(),
        }
    }

    pub fn path(&self) -> &Path {
        &self.repo_path
    }

    /// Resolves an optional worktree identifier strictly against the repository's
    /// registered `git worktree list` entries so callers can never read arbitrary
    /// filesystem paths outside the authorized repository's worktrees.
    pub fn resolve_worktree_path(&self, worktree: Option<&str>) -> anyhow::Result<PathBuf> {
        let Some(requested) = worktree.map(str::trim).filter(|s| !s.is_empty()) else {
            return Ok(self.repo_path.clone());
        };
        let requested_key = comparable_path(Path::new(requested));
        let list = get_worktrees(&self.repo_path).map_err(|e| anyhow!("{e}"))?;
        for wt in list.into_iter().filter(|w| !w.bare && !w.prunable) {
            if wt.path == requested || comparable_path(Path::new(&wt.path)) == requested_key {
                let candidate = PathBuf::from(&wt.path);
                if candidate.exists() {
                    return Ok(candidate);
                }
            }
        }
        bail!("Unknown or unavailable worktree '{requested}'");
    }
}

impl ObserveSource for LocalObserveSource {
    fn source_kind(&self) -> ObserveSourceKind {
        ObserveSourceKind::Local
    }

    fn snapshot(&self, commit_limit: u32) -> anyhow::Result<ObserveSnapshot> {
        read_local_snapshot(&self.repo_path, commit_limit)
    }

    fn commit_files(&self, commit_hash: &str) -> anyhow::Result<Vec<FileChange>> {
        get_commit_files(&self.repo_path, commit_hash).map_err(|e| anyhow!("{e}"))
    }

    fn file_diff(
        &self,
        target: &ObserveDiffTarget,
        options: &DiffOptions,
    ) -> anyhow::Result<DiffPayload> {
        match target {
            ObserveDiffTarget::WorkingTree {
                path,
                staged,
                untracked,
                worktree,
            } => {
                let target_root = self.resolve_worktree_path(worktree.as_deref())?;
                get_diff(&target_root, path, *staged, *untracked, options)
                    .map_err(|e| anyhow!("{e}"))
            }
            ObserveDiffTarget::CommitFile { commit_hash, path } => {
                get_commit_diff(&self.repo_path, commit_hash, path, options)
                    .map_err(|e| anyhow!("{e}"))
            }
            ObserveDiffTarget::BranchNetFile {
                base_ref,
                path,
                untracked,
                worktree,
            } => {
                let target_root = self.resolve_worktree_path(worktree.as_deref())?;
                get_net_branch_file_diff(&target_root, base_ref, path, *untracked, options)
                    .map_err(|e| anyhow!("{e}"))
            }
        }
    }

    fn worktree_working_tree(&self, worktree: &str) -> anyhow::Result<WorkingTreeSnapshot> {
        let target_root = self.resolve_worktree_path(Some(worktree))?;
        read_local_working_tree(&target_root)
    }

    fn branch_net_diff(
        &self,
        base_ref: Option<&str>,
        worktree: Option<&str>,
    ) -> anyhow::Result<NetBranchDiff> {
        let target_root = self.resolve_worktree_path(worktree)?;
        get_net_branch_diff(&target_root, base_ref).map_err(|e| anyhow!("{e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn git(dir: &Path, args: &[&str]) {
        let status = Command::new("git")
            .current_dir(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .status()
            .expect("git command should run");
        assert!(status.success(), "git {args:?} failed");
    }

    #[test]
    fn local_observer_reads_snapshot_files_and_diffs() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        git(root, &["init", "-b", "main"]);
        std::fs::write(root.join("hello.txt"), "line 1\nline 2\n").unwrap();
        git(root, &["add", "."]);
        git(
            root,
            &["commit", "-m", "Initial commit\n\nFull description body."],
        );
        std::fs::write(root.join("hello.txt"), "line 1\nline 2 edited\nline 3\n").unwrap();

        let source = LocalObserveSource::new(root);
        let snap = source.snapshot(20).unwrap();
        assert_eq!(snap.current_branch, "main");
        assert_eq!(snap.commits.len(), 1);
        assert_eq!(snap.commits[0].message, "Initial commit");
        assert!(snap.commits[0].body.contains("Full description body."));
        assert_eq!(snap.working_tree.files.len(), 1);
        assert_eq!(snap.working_tree.files[0].path, "hello.txt");
        assert_eq!(snap.working_tree.total_additions, 2);
        assert_eq!(snap.working_tree.total_deletions, 1);

        let files = source.commit_files(&snap.commits[0].full_hash).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, "hello.txt");

        let diff = source
            .file_diff(
                &ObserveDiffTarget::WorkingTree {
                    path: "hello.txt".into(),
                    staged: false,
                    untracked: false,
                    worktree: None,
                },
                &DiffOptions::default(),
            )
            .unwrap();
        assert!(diff.diff.contains("line 2 edited"));
    }

    #[test]
    fn local_observer_captures_linked_worktrees_and_dirty_counts() {
        let dir = tempfile::tempdir().unwrap();
        let main_dir = dir.path().join("repo-main");
        let wt_dir = dir.path().join("repo-feat-wt");
        std::fs::create_dir_all(&main_dir).unwrap();
        git(&main_dir, &["init", "-b", "main"]);
        std::fs::write(main_dir.join("a.txt"), "base\n").unwrap();
        git(&main_dir, &["add", "."]);
        git(&main_dir, &["commit", "-m", "init"]);
        git(
            &main_dir,
            &[
                "worktree",
                "add",
                "-b",
                "feature/wt",
                wt_dir.to_str().unwrap(),
            ],
        );
        std::fs::write(wt_dir.join("a.txt"), "base\nadded line 1\nadded line 2\n").unwrap();

        let snap = read_local_snapshot(&main_dir, 20).unwrap();
        assert_eq!(snap.worktrees.len(), 2);
        let linked = snap
            .worktrees
            .iter()
            .find(|w| !w.is_current)
            .expect("linked worktree should be present");
        assert_eq!(linked.name, "repo-feat-wt");
        assert_eq!(linked.branch.as_deref(), Some("feature/wt"));
        assert_eq!(linked.dirty_files, 1);
        assert_eq!(linked.additions, 2);

        // Inspect linked worktree working tree, diffs, and net branch diff from main source.
        std::fs::write(wt_dir.join("committed.txt"), "from commit\n").unwrap();
        git(&wt_dir, &["add", "committed.txt"]);
        git(&wt_dir, &["commit", "-m", "agent commit in worktree"]);

        let source = LocalObserveSource::new(&main_dir);
        let wt_tree = source.worktree_working_tree(&linked.path).unwrap();
        assert_eq!(wt_tree.files.len(), 1);
        assert_eq!(wt_tree.files[0].path, "a.txt");

        let wt_diff = source
            .file_diff(
                &ObserveDiffTarget::WorkingTree {
                    path: "a.txt".into(),
                    staged: false,
                    untracked: false,
                    worktree: Some(linked.path.clone()),
                },
                &DiffOptions::default(),
            )
            .unwrap();
        assert!(wt_diff.diff.contains("+added line 1"));

        let net = source.branch_net_diff(None, Some(&linked.path)).unwrap();
        assert_eq!(net.base_ref, "main");
        assert_eq!(net.commits_ahead, 1);
        let net_paths: Vec<&str> = net.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(net_paths, vec!["a.txt", "committed.txt"]);

        let net_file_diff = source
            .file_diff(
                &ObserveDiffTarget::BranchNetFile {
                    base_ref: "main".into(),
                    path: "committed.txt".into(),
                    untracked: false,
                    worktree: Some(linked.path.clone()),
                },
                &DiffOptions::default(),
            )
            .unwrap();
        assert!(net_file_diff.diff.contains("+from commit"));

        // Unregistered path outside `git worktree list` MUST be rejected.
        let outside = dir.path().join("not-a-worktree");
        std::fs::create_dir_all(&outside).unwrap();
        assert!(
            source
                .worktree_working_tree(outside.to_str().unwrap())
                .is_err()
        );
        assert!(
            source
                .branch_net_diff(None, Some(outside.to_str().unwrap()))
                .is_err()
        );
    }
}
