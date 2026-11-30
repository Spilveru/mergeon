//! Local read-only observer built directly on `mergeon-git-query`.

use std::path::{Path, PathBuf};

use anyhow::anyhow;
use mergeon_git_query::{
    CommitLogOptions, DiffOptions, DiffPayload, FileChange, get_branches, get_commit_diff,
    get_commit_files, get_diff, get_standard_ref_commits, get_status, get_working_tree_stats,
};

use crate::{
    ObserveDiffTarget, ObserveSnapshot, ObserveSource, ObserveSourceKind, WorkingTreeSnapshot,
    build_working_tree_snapshot, now_timestamp_ms,
};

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

    Ok(ObserveSnapshot {
        repo_name,
        repo_path: repo_path.to_string_lossy().to_string(),
        current_branch,
        head_hash,
        branches,
        commits,
        working_tree,
        timestamp_ms: now_timestamp_ms(),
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
            } => get_diff(&self.repo_path, path, *staged, *untracked, options)
                .map_err(|e| anyhow!("{e}")),
            ObserveDiffTarget::CommitFile { commit_hash, path } => {
                get_commit_diff(&self.repo_path, commit_hash, path, options)
                    .map_err(|e| anyhow!("{e}"))
            }
        }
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
                },
                &DiffOptions::default(),
            )
            .unwrap();
        assert!(diff.diff.contains("line 2 edited"));
    }
}
