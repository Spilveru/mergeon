//! Diff neto consolidado de una rama/worktree respecto a una rama base
//! (`merge-base(base, HEAD)` → working tree actual, incluyendo commits nuevos,
//! cambios preparados, sin preparar y archivos sin seguimiento).
//!
//! 100% solo lectura: usa `git diff <merge-base>` directamente contra el
//! working tree actual sin tocar el índice ni escribir archivos temporales.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use mergeon_gitcmd::Git;
use serde::{Deserialize, Serialize};

use crate::branches::{BranchesOverview, get_branches};
use crate::diff::{
    DiffOptions, DiffPayload, build_untracked_diff, git_diff_payload, parse_name_status_with_stats,
};
use crate::error::{Inner, QueryResult, read};
use crate::exec;
use crate::paths::normalize_repository_file_path;
use crate::status::get_status;
use crate::text::js_trim;
use crate::worktree_stats::{LineStats, get_working_tree_stats};

const MAX_BRANCH_DIFF_FILES_BYTES: usize = 16 * 1024 * 1024;
const MAX_AVAILABLE_BASES: usize = 16;

/// Un archivo dentro del diff neto de una rama/worktree respecto a su base.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NetBranchFileChange {
    pub path: String,
    /// Código compacto (`M`, `A`, `D`, `R`, `C`, `?`, `U`).
    pub status: String,
    pub additions: u64,
    pub deletions: u64,
    /// `true` si el archivo es nuevo y todavía no está seguido por Git.
    #[serde(default)]
    pub untracked: bool,
    /// `true` si el archivo tiene además cambios sin commitear en el working tree.
    #[serde(default)]
    pub in_working_tree: bool,
}

/// Resumen consolidado del diff neto entre `merge-base(base_ref, HEAD)` y el
/// working tree actual.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NetBranchDiff {
    pub base_ref: String,
    pub merge_base: Option<String>,
    pub current_branch: String,
    pub commits_ahead: usize,
    pub files: Vec<NetBranchFileChange>,
    pub total_additions: u64,
    pub total_deletions: u64,
    #[serde(default)]
    pub available_bases: Vec<String>,
}

fn validate_base_ref(base_ref: &str) -> Inner<String> {
    let trimmed = js_trim(base_ref);
    if trimmed.is_empty()
        || trimmed.len() > 128
        || trimmed.starts_with('-')
        || trimmed.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(format!("Invalid base reference '{base_ref}'.").into());
    }
    Ok(trimmed.to_string())
}

fn truncate_at_last_nul(bytes: &[u8]) -> String {
    let slice = match bytes.iter().rposition(|&byte| byte == 0) {
        Some(pos) => &bytes[..=pos],
        None => bytes,
    };
    String::from_utf8_lossy(slice).into_owned()
}

fn resolve_origin_head(git: &Git) -> Option<String> {
    let out = exec::exec(
        git,
        &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"],
    )
    .ok()?;
    if out.is_task_error() {
        return None;
    }
    let text = out.stdout_text();
    let name = js_trim(&text);
    (!name.is_empty() && !name.starts_with('-')).then(|| name.to_string())
}

fn collect_available_bases(
    git: &Git,
    branches: &BranchesOverview,
    current_branch: &str,
) -> Vec<String> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut candidates: Vec<String> = Vec::new();
    let push = |seen: &mut HashSet<String>, candidates: &mut Vec<String>, name: String| {
        if !name.is_empty() && !name.starts_with('-') && seen.insert(name.clone()) {
            candidates.push(name);
        }
    };

    let local_names: Vec<&str> = branches.branches.iter().map(|b| b.name.as_str()).collect();
    let remote_names: Vec<&str> = branches
        .all
        .iter()
        .filter_map(|name| name.strip_prefix("remotes/"))
        .filter(|name| !name.ends_with("/HEAD"))
        .collect();
    let all_names: HashSet<&str> = local_names
        .iter()
        .copied()
        .chain(remote_names.iter().copied())
        .collect();

    if let Some(origin_head) = resolve_origin_head(git) {
        if let Some(local) = origin_head.strip_prefix("origin/")
            && all_names.contains(local)
        {
            push(&mut seen, &mut candidates, local.to_string());
        }
        push(&mut seen, &mut candidates, origin_head);
    }

    for preferred in [
        "main",
        "master",
        "develop",
        "dev",
        "origin/main",
        "origin/master",
        "origin/develop",
    ] {
        if all_names.contains(preferred) {
            push(&mut seen, &mut candidates, preferred.to_string());
        }
    }

    // Añadir otras ramas locales (y luego remotas) como candidatas útiles.
    for name in &local_names {
        if candidates.len() >= MAX_AVAILABLE_BASES {
            break;
        }
        if *name != current_branch {
            push(&mut seen, &mut candidates, (*name).to_string());
        }
    }
    for name in &remote_names {
        if candidates.len() >= MAX_AVAILABLE_BASES {
            break;
        }
        push(&mut seen, &mut candidates, (*name).to_string());
    }

    if candidates.is_empty() {
        push(&mut seen, &mut candidates, "HEAD".to_string());
    }
    candidates
}

fn pick_default_base(available_bases: &[String], current_branch: &str) -> String {
    if let Some(other) = available_bases
        .iter()
        .find(|b| b.as_str() != current_branch && b.as_str() != "HEAD")
    {
        return other.clone();
    }
    available_bases
        .first()
        .cloned()
        .unwrap_or_else(|| "HEAD".to_string())
}

fn resolve_merge_base(git: &Git, base_ref: &str) -> Inner<Option<String>> {
    let output = exec::exec(git, &["merge-base", "--end-of-options", base_ref, "HEAD"])?;
    let sha = js_trim(&output.stdout_text()).to_string();
    match output.exit_code {
        Some(0) if !sha.is_empty() => Ok(Some(sha)),
        Some(1) | Some(128) => Ok(None),
        _ => Err(mergeon_gitcmd::GitError::from_output(&output).into()),
    }
}

fn count_commits_ahead(git: &Git, merge_base: &str) -> usize {
    let range = format!("{merge_base}..HEAD");
    exec::raw(git, &["rev-list", "--count", "--end-of-options", &range])
        .ok()
        .and_then(|out| js_trim(&out).parse::<usize>().ok())
        .unwrap_or(0)
}

fn diff_rename_source(git: &Git, merge_base: &str, path: &str) -> Inner<Option<String>> {
    let output = exec::raw(
        git,
        &[
            "diff",
            "--name-status",
            "-z",
            "-M",
            "--end-of-options",
            merge_base,
        ],
    )?;
    let mut fields = output.split('\0');
    while let Some(code) = fields.next() {
        let code = code.trim();
        if code.is_empty() {
            continue;
        }
        if code.starts_with('R') || code.starts_with('C') {
            let (Some(source), Some(destination)) = (fields.next(), fields.next()) else {
                break;
            };
            if destination == path {
                return Ok(Some(source.to_string()));
            }
        } else {
            fields.next();
        }
    }
    Ok(None)
}

/// Calcula el diff neto consolidado entre `merge-base(base_ref, HEAD)` y el
/// working tree actual (incluyendo staged, unstaged y archivos sin seguimiento).
pub fn get_net_branch_diff(repo_path: &Path, base_ref: Option<&str>) -> QueryResult<NetBranchDiff> {
    read("Failed to compute net branch diff", || {
        let git = exec::open(repo_path)?;
        let status = get_status(repo_path).map_err(|e| crate::error::Cause(e.to_string()))?;
        let stats = get_working_tree_stats(repo_path, &status.not_added)
            .map_err(|e| crate::error::Cause(e.to_string()))?;
        let branches = get_branches(repo_path).unwrap_or_default();

        let current_branch = status
            .current
            .clone()
            .filter(|s| !s.is_empty())
            .or_else(|| (!branches.current.is_empty()).then(|| branches.current.clone()))
            .unwrap_or_else(|| "HEAD".to_string());

        let available_bases = collect_available_bases(&git, &branches, &current_branch);
        let resolved_base_ref = match base_ref {
            Some(explicit) => validate_base_ref(explicit)?,
            None => pick_default_base(&available_bases, &current_branch),
        };

        let working_tree_paths: HashSet<&str> =
            status.files.iter().map(|f| f.path.as_str()).collect();
        let untracked_set: HashSet<&str> = status.not_added.iter().map(String::as_str).collect();

        let merge_base = resolve_merge_base(&git, &resolved_base_ref)?;
        let mut commits_ahead = 0usize;
        let mut by_path: HashMap<String, NetBranchFileChange> = HashMap::new();

        if let Some(mb) = merge_base.as_deref() {
            commits_ahead = count_commits_ahead(&git, mb);

            let capped_status = git.exec_capped(
                ["diff", "--name-status", "-z", "-M", "--end-of-options", mb],
                MAX_BRANCH_DIFF_FILES_BYTES,
            )?;
            if !capped_status.exceeded && capped_status.output.is_task_error() {
                return Err(mergeon_gitcmd::GitError::from_output(&capped_status.output).into());
            }
            let status_output = if capped_status.exceeded {
                truncate_at_last_nul(&capped_status.output.stdout)
            } else {
                capped_status.output.stdout_text()
            };

            let capped_stats = git.exec_capped(
                ["diff", "--numstat", "-z", "-M", "--end-of-options", mb],
                MAX_BRANCH_DIFF_FILES_BYTES,
            )?;
            if !capped_stats.exceeded && capped_stats.output.is_task_error() {
                return Err(mergeon_gitcmd::GitError::from_output(&capped_stats.output).into());
            }
            let stats_output = if capped_stats.exceeded {
                truncate_at_last_nul(&capped_stats.output.stdout)
            } else {
                capped_stats.output.stdout_text()
            };

            for change in parse_name_status_with_stats(&status_output, &stats_output) {
                let in_working_tree = working_tree_paths.contains(change.path.as_str());
                let untracked = untracked_set.contains(change.path.as_str());
                by_path.insert(
                    change.path.clone(),
                    NetBranchFileChange {
                        path: change.path,
                        status: change.status,
                        additions: change.additions,
                        deletions: change.deletions,
                        untracked,
                        in_working_tree,
                    },
                );
            }
        } else {
            // Sin ancestro común (p. ej. repo recién inicializado sin commits):
            // mostrar los cambios del working tree para no dejar la vista vacía.
            for file in &status.files {
                let untracked = file.index == "?" && file.working_dir == "?";
                let s_stat: LineStats = stats.staged.get(&file.path).copied().unwrap_or_default();
                let u_stat: LineStats = stats.unstaged.get(&file.path).copied().unwrap_or_default();
                let code = if untracked {
                    "?".to_string()
                } else if !file.working_dir.trim().is_empty() {
                    file.working_dir.trim().to_string()
                } else if !file.index.trim().is_empty() {
                    file.index.trim().to_string()
                } else {
                    "M".to_string()
                };
                by_path.insert(
                    file.path.clone(),
                    NetBranchFileChange {
                        path: file.path.clone(),
                        status: code,
                        additions: s_stat.additions.saturating_add(u_stat.additions),
                        deletions: s_stat.deletions.saturating_add(u_stat.deletions),
                        untracked,
                        in_working_tree: true,
                    },
                );
            }
        }

        // Añadir archivos untracked del working tree que `git diff <merge-base>` no incluye.
        for path in &status.not_added {
            if by_path.contains_key(path) {
                continue;
            }
            let u_stat: LineStats = stats.unstaged.get(path).copied().unwrap_or_default();
            by_path.insert(
                path.clone(),
                NetBranchFileChange {
                    path: path.clone(),
                    status: "?".to_string(),
                    additions: u_stat.additions,
                    deletions: 0,
                    untracked: true,
                    in_working_tree: true,
                },
            );
        }

        let mut files: Vec<NetBranchFileChange> = by_path.into_values().collect();
        files.sort_by(|a, b| a.path.cmp(&b.path));

        let total_additions = files
            .iter()
            .fold(0u64, |acc, f| acc.saturating_add(f.additions));
        let total_deletions = files
            .iter()
            .fold(0u64, |acc, f| acc.saturating_add(f.deletions));

        Ok(NetBranchDiff {
            base_ref: resolved_base_ref,
            merge_base,
            current_branch,
            commits_ahead,
            files,
            total_additions,
            total_deletions,
            available_bases,
        })
    })
}

/// Obtiene el parche neto de un archivo concreto entre `merge-base(base_ref, HEAD)`
/// y el working tree actual.
pub fn get_net_branch_file_diff(
    repo_path: &Path,
    base_ref: &str,
    file_path: &str,
    is_untracked: bool,
    options: &DiffOptions,
) -> QueryResult<DiffPayload> {
    read("Failed to get net branch file diff", || {
        let base_ref = validate_base_ref(base_ref)?;
        let git = exec::open(repo_path)?;
        let normalized_path = normalize_repository_file_path(repo_path, file_path)?;

        if is_untracked {
            return build_untracked_diff(repo_path, &normalized_path);
        }

        let target_base = resolve_merge_base(&git, &base_ref)?.unwrap_or(base_ref);
        let mut args = vec!["diff", "-M"];
        options.push_args(&mut args);
        args.extend([
            "--end-of-options",
            target_base.as_str(),
            "--",
            &normalized_path,
        ]);
        let payload = git_diff_payload(&git, &args)?;

        if !payload.diff.contains("\nnew file mode ") {
            return Ok(payload);
        }
        let Some(source) = diff_rename_source(&git, &target_base, &normalized_path)? else {
            return Ok(payload);
        };
        args.push(&source);
        git_diff_payload(&git, &args)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TestRepo;

    #[test]
    fn net_branch_diff_combines_commits_working_tree_and_untracked_and_cancels_reverts() {
        let repo = TestRepo::new();
        repo.commit_file("keep.txt", "line 1\nline 2\n", "init keep");
        repo.commit_file("revert_me.txt", "original\n", "init revert_me");

        repo.git(&["checkout", "-b", "feature/agent-work"]);
        // Commit 1: edita ambos archivos.
        repo.commit_file("keep.txt", "line 1\nline 2\ncommit 1\n", "step 1");
        repo.commit_file("revert_me.txt", "temporary change\n", "temp edit");
        // Commit 2: revierte `revert_me.txt` al estado exacto de main y añade otro archivo.
        repo.commit_file("revert_me.txt", "original\n", "revert temp edit");
        repo.commit_file("added.txt", "brand new\n", "add file");

        // Cambio sin commitear en working tree + archivo untracked.
        std::fs::write(
            repo.path.join("keep.txt"),
            "line 1\nline 2\ncommit 1\nlive edit\n",
        )
        .unwrap();
        std::fs::write(repo.path.join("untracked.txt"), "hello\nworld\n").unwrap();

        let summary = get_net_branch_diff(&repo.path, None).unwrap();
        assert_eq!(summary.base_ref, "main");
        assert_eq!(summary.current_branch, "feature/agent-work");
        assert_eq!(summary.commits_ahead, 4);
        assert!(summary.merge_base.is_some());

        let paths: Vec<&str> = summary.files.iter().map(|f| f.path.as_str()).collect();
        // `revert_me.txt` fue revertido → desaparece del diff neto!
        assert_eq!(paths, vec!["added.txt", "keep.txt", "untracked.txt"]);

        let added = summary
            .files
            .iter()
            .find(|f| f.path == "added.txt")
            .unwrap();
        assert_eq!(added.status, "A");
        assert!(!added.in_working_tree);
        assert!(!added.untracked);

        let keep = summary.files.iter().find(|f| f.path == "keep.txt").unwrap();
        assert_eq!(keep.status, "M");
        assert_eq!(keep.additions, 2);
        assert!(keep.in_working_tree);
        assert!(!keep.untracked);

        let untracked = summary
            .files
            .iter()
            .find(|f| f.path == "untracked.txt")
            .unwrap();
        assert_eq!(untracked.status, "?");
        assert_eq!(untracked.additions, 2);
        assert!(untracked.in_working_tree);
        assert!(untracked.untracked);

        // Diff individual de `keep.txt` contiene tanto la línea de commit 1 como el live edit.
        let keep_diff = get_net_branch_file_diff(
            &repo.path,
            "main",
            "keep.txt",
            false,
            &DiffOptions::default(),
        )
        .unwrap();
        assert!(keep_diff.diff.contains("+commit 1"), "{}", keep_diff.diff);
        assert!(keep_diff.diff.contains("+live edit"), "{}", keep_diff.diff);

        // Diff de untracked.
        let unt_diff = get_net_branch_file_diff(
            &repo.path,
            "main",
            "untracked.txt",
            true,
            &DiffOptions::default(),
        )
        .unwrap();
        assert!(unt_diff.diff.contains("+hello"), "{}", unt_diff.diff);
    }

    #[test]
    fn net_branch_diff_rejects_option_like_base_ref_and_path_traversal() {
        let repo = TestRepo::new();
        repo.commit_file("a.txt", "one\n", "init");

        assert!(get_net_branch_diff(&repo.path, Some("--exec=id")).is_err());
        assert!(
            get_net_branch_file_diff(
                &repo.path,
                "--no-index",
                "a.txt",
                false,
                &DiffOptions::default()
            )
            .is_err()
        );
        assert!(
            get_net_branch_file_diff(
                &repo.path,
                "main",
                "../outside.txt",
                false,
                &DiffOptions::default()
            )
            .is_err()
        );
    }
}
