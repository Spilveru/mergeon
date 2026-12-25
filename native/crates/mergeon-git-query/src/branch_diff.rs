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
    DiffOptions, DiffPayload, MAX_DIFF_BYTES, UntrackedFileRead, build_untracked_diff,
    git_diff_payload, is_git_untracked_file, parse_name_status_with_stats,
    read_verified_untracked_file,
};
use crate::error::{Inner, QueryResult, read};
use crate::exec;
use crate::paths::{literal_pathspec, normalize_repository_file_path};
use crate::status::get_status;
use crate::text::{js_trim, parse_count};
use crate::worktree_stats::{LineStats, get_working_tree_stats};

const MAX_BRANCH_DIFF_FILES_BYTES: usize = 16 * 1024 * 1024;
const MAX_AVAILABLE_BASES: usize = 16;
const EMPTY_TREE_SHA1: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
const EMPTY_TREE_SHA256: &str = "6ef19b41225c5369f1c104d45d8d85efa9b057b53b14b4b4b939dd74decc5321";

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
        || trimmed.contains("..")
        || trimmed.contains("@{")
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
        if all_names.contains(origin_head.as_str()) {
            push(&mut seen, &mut candidates, origin_head);
        }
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

enum MergeBaseResolution {
    CommonAncestor(String),
    UnbornHead,
}

fn commit_rev_exists(git: &Git, rev: &str) -> Inner<bool> {
    let spec = format!("{rev}^{{commit}}");
    let output = exec::exec(
        git,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &spec,
        ],
    )?;
    Ok(output.exit_code == Some(0))
}

fn empty_tree_hash(git: &Git) -> &'static str {
    let is_sha256 = exec::exec(git, &["rev-parse", "--show-object-format"])
        .ok()
        .is_some_and(|out| out.exit_code == Some(0) && js_trim(&out.stdout_text()) == "sha256");
    if is_sha256 {
        EMPTY_TREE_SHA256
    } else {
        EMPTY_TREE_SHA1
    }
}

fn resolve_merge_base(git: &Git, base_ref: &str) -> Inner<MergeBaseResolution> {
    if !commit_rev_exists(git, "HEAD")? {
        if base_ref != "HEAD" && !commit_rev_exists(git, base_ref)? {
            return Err(format!("Unknown base reference '{base_ref}'.").into());
        }
        return Ok(MergeBaseResolution::UnbornHead);
    }

    if !commit_rev_exists(git, base_ref)? {
        return Err(format!("Unknown base reference '{base_ref}'.").into());
    }

    let output = exec::exec(git, &["merge-base", "--end-of-options", base_ref, "HEAD"])?;
    let sha = js_trim(&output.stdout_text()).to_string();
    match output.exit_code {
        Some(0) if !sha.is_empty() => Ok(MergeBaseResolution::CommonAncestor(sha)),
        Some(1) => Err(format!("No common ancestor between '{base_ref}' and HEAD.").into()),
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
    let capped = git.exec_capped(
        [
            "diff",
            "--name-status",
            "-z",
            "-M",
            "--end-of-options",
            merge_base,
        ],
        MAX_BRANCH_DIFF_FILES_BYTES,
    )?;
    if !capped.exceeded && capped.output.is_task_error() {
        return Err(mergeon_gitcmd::GitError::from_output(&capped.output).into());
    }
    let output = if capped.exceeded {
        truncate_at_last_nul(&capped.output.stdout)
    } else {
        capped.output.stdout_text()
    };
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

fn parse_rename_pairs(name_status_z: &str) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
    let mut fields = name_status_z.split('\0');
    while let Some(code) = fields.next() {
        let code = code.trim();
        if code.is_empty() {
            continue;
        }
        if code.starts_with('R') {
            let (Some(source), Some(destination)) = (fields.next(), fields.next()) else {
                break;
            };
            pairs.push((source.to_string(), destination.to_string()));
        } else if code.starts_with('C') {
            let _ = fields.next();
            let _ = fields.next();
        } else {
            let _ = fields.next();
        }
    }
    pairs
}

enum BaseBlobRead {
    Missing,
    Bytes {
        bytes: Vec<u8>,
        mode: Option<String>,
    },
    TooLarge,
}

fn read_base_blob_mode(git: &Git, merge_base: &str, path: &str) -> Option<String> {
    let literal_spec = literal_pathspec(path);
    let out = exec::exec(git, &["ls-tree", "-z", merge_base, "--", &literal_spec]).ok()?;
    if out.exit_code != Some(0) {
        return None;
    }
    let text = out.stdout_text();
    let first = text.split('\0').next()?;
    let mode = first.split(' ').next()?;
    (mode.len() == 6 && mode.bytes().all(|b| b.is_ascii_digit())).then(|| mode.to_string())
}

fn read_base_blob(git: &Git, merge_base: &str, path: &str) -> Inner<BaseBlobRead> {
    let spec = format!("{merge_base}:{path}");
    let capped = git.exec_capped(["cat-file", "blob", &spec], MAX_DIFF_BYTES as usize + 1)?;
    if capped.exceeded {
        return Ok(BaseBlobRead::TooLarge);
    }
    if capped.output.exit_code == Some(0) {
        let mode = read_base_blob_mode(git, merge_base, path);
        return Ok(BaseBlobRead::Bytes {
            bytes: capped.output.stdout,
            mode,
        });
    }
    Ok(BaseBlobRead::Missing)
}

fn mode_changed(base_mode: Option<&str>, executable: bool) -> Option<(&str, &'static str)> {
    if !cfg!(unix) {
        return None;
    }
    let base = base_mode?;
    if base != "100644" && base != "100755" {
        return None;
    }
    let current = if executable { "100755" } else { "100644" };
    (base != current).then_some((base, current))
}

fn rewrite_no_index_diff_header(
    diff: &str,
    file_path: &str,
    mode_transition: Option<(&str, &str)>,
) -> String {
    let mut lines = Vec::new();
    let mut in_header = true;
    for line in diff.lines() {
        if in_header && line.starts_with("@@ ") {
            in_header = false;
        }
        if in_header && line.starts_with("diff --git ") {
            lines.push(format!("diff --git a/{file_path} b/{file_path}"));
            if let Some((old_mode, new_mode)) = mode_transition {
                lines.push(format!("old mode {old_mode}"));
                lines.push(format!("new mode {new_mode}"));
            }
        } else if in_header && line.starts_with("--- ") {
            lines.push(format!("--- a/{file_path}"));
        } else if in_header && line.starts_with("+++ ") {
            lines.push(format!("+++ b/{file_path}"));
        } else {
            lines.push(line.to_string());
        }
    }
    let mut out = lines.join("\n");
    if diff.ends_with('\n') && !out.is_empty() {
        out.push('\n');
    }
    out
}

enum RecreatedUntrackedSummary {
    Identical,
    Modified(LineStats),
}

fn compare_recreated_untracked_summary(
    git: &Git,
    repo_path: &Path,
    merge_base: &str,
    path: &str,
) -> Inner<Option<RecreatedUntrackedSummary>> {
    let base_blob = read_base_blob(git, merge_base, path)?;
    let (base_bytes, base_mode) = match base_blob {
        BaseBlobRead::Missing => return Ok(None),
        BaseBlobRead::TooLarge => {
            return Ok(Some(RecreatedUntrackedSummary::Modified(
                LineStats::default(),
            )));
        }
        BaseBlobRead::Bytes { bytes, mode } => (bytes, mode),
    };

    let (untracked_bytes, executable) =
        match read_verified_untracked_file(git, repo_path, path, MAX_DIFF_BYTES) {
            Ok(UntrackedFileRead::Bytes {
                bytes, executable, ..
            }) => (bytes, executable),
            Ok(UntrackedFileRead::TooLarge { .. }) => {
                return Ok(Some(RecreatedUntrackedSummary::Modified(
                    LineStats::default(),
                )));
            }
            Err(_) => return Ok(None),
        };

    if base_bytes == untracked_bytes {
        if mode_changed(base_mode.as_deref(), executable).is_some() {
            return Ok(Some(RecreatedUntrackedSummary::Modified(
                LineStats::default(),
            )));
        }
        return Ok(Some(RecreatedUntrackedSummary::Identical));
    }

    let tmp = tempfile::tempdir().map_err(|e| crate::error::Cause(e.to_string()))?;
    let old_file = tmp.path().join("old");
    let new_file = tmp.path().join("new");
    std::fs::write(&old_file, &base_bytes).map_err(|e| crate::error::Cause(e.to_string()))?;
    std::fs::write(&new_file, &untracked_bytes).map_err(|e| crate::error::Cause(e.to_string()))?;

    let old_str = old_file.to_string_lossy();
    let new_str = new_file.to_string_lossy();
    let out = exec::exec(
        git,
        &["diff", "--no-index", "--numstat", "--", &old_str, &new_str],
    )?;
    let mut stats = LineStats::default();
    if let Some(first_line) = out.stdout_text().lines().next() {
        let mut parts = first_line.split('\t');
        if let (Some(add), Some(del)) = (parts.next(), parts.next()) {
            stats.additions = parse_count(add);
            stats.deletions = parse_count(del);
        }
    }
    Ok(Some(RecreatedUntrackedSummary::Modified(stats)))
}

fn build_recreated_untracked_diff(
    git: &Git,
    repo_path: &Path,
    merge_base: &str,
    path: &str,
    options: &DiffOptions,
) -> Inner<Option<DiffPayload>> {
    let base_blob = read_base_blob(git, merge_base, path)?;
    let (base_bytes, base_mode) = match base_blob {
        BaseBlobRead::Missing => return Ok(None),
        BaseBlobRead::TooLarge => {
            return Ok(Some(DiffPayload {
                diff: String::new(),
                size: MAX_DIFF_BYTES + 1,
                too_large: true,
                whole_file_fell_back: false,
            }));
        }
        BaseBlobRead::Bytes { bytes, mode } => (bytes, mode),
    };

    let (untracked_bytes, executable) =
        match read_verified_untracked_file(git, repo_path, path, MAX_DIFF_BYTES)? {
            UntrackedFileRead::TooLarge { size } => {
                return Ok(Some(DiffPayload {
                    diff: String::new(),
                    size,
                    too_large: true,
                    whole_file_fell_back: false,
                }));
            }
            UntrackedFileRead::Bytes {
                bytes, executable, ..
            } => (bytes, executable),
        };

    let mode_transition = mode_changed(base_mode.as_deref(), executable);

    if base_bytes == untracked_bytes {
        if let Some((old_mode, new_mode)) = mode_transition {
            let diff = [
                format!("diff --git a/{path} b/{path}"),
                format!("old mode {old_mode}"),
                format!("new mode {new_mode}"),
            ]
            .join("\n");
            let size = diff.len() as u64;
            return Ok(Some(DiffPayload {
                diff,
                size,
                too_large: false,
                whole_file_fell_back: false,
            }));
        }
        return Ok(Some(DiffPayload::default()));
    }

    let tmp = tempfile::tempdir().map_err(|e| crate::error::Cause(e.to_string()))?;
    let old_file = tmp.path().join("old");
    let new_file = tmp.path().join("new");
    std::fs::write(&old_file, &base_bytes).map_err(|e| crate::error::Cause(e.to_string()))?;
    std::fs::write(&new_file, &untracked_bytes).map_err(|e| crate::error::Cause(e.to_string()))?;

    let old_str = old_file.to_string_lossy().into_owned();
    let new_str = new_file.to_string_lossy().into_owned();
    let mut args = vec!["diff", "--no-index"];
    options.push_args(&mut args);
    args.extend(["--", &old_str, &new_str]);

    let capped = git.exec_capped(args.iter().copied(), MAX_DIFF_BYTES as usize + 1)?;
    if capped.exceeded {
        return Ok(Some(DiffPayload {
            diff: String::new(),
            size: capped.output.stdout.len() as u64,
            too_large: true,
            whole_file_fell_back: false,
        }));
    }
    if !matches!(capped.output.exit_code, Some(0) | Some(1)) {
        return Err(mergeon_gitcmd::GitError::from_output(&capped.output).into());
    }

    let diff = rewrite_no_index_diff_header(&capped.output.stdout_text(), path, mode_transition);
    let size = diff.len() as u64;
    Ok(Some(DiffPayload {
        diff,
        size,
        too_large: false,
        whole_file_fell_back: false,
    }))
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

        let resolution = resolve_merge_base(&git, &resolved_base_ref)?;
        let merge_base = match &resolution {
            MergeBaseResolution::CommonAncestor(sha) => Some(sha.clone()),
            MergeBaseResolution::UnbornHead => None,
        };
        let mut commits_ahead = 0usize;
        let mut by_path: HashMap<String, NetBranchFileChange> = HashMap::new();
        let mut reconciled_untracked: HashSet<String> = HashSet::new();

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

                // Si la rama borró un archivo de la base y el usuario lo recreó
                // sin añadirlo al índice, comparar su contenido actual contra el
                // blob de la base en vez de reportar una eliminación falsa.
                if untracked && change.status == "D" {
                    reconciled_untracked.insert(change.path.clone());
                    if let Some(summary) =
                        compare_recreated_untracked_summary(&git, repo_path, mb, &change.path)?
                    {
                        match summary {
                            RecreatedUntrackedSummary::Identical => continue,
                            RecreatedUntrackedSummary::Modified(line_stats) => {
                                by_path.insert(
                                    change.path.clone(),
                                    NetBranchFileChange {
                                        path: change.path,
                                        status: "M".to_string(),
                                        additions: line_stats.additions,
                                        deletions: line_stats.deletions,
                                        untracked: true,
                                        in_working_tree: true,
                                    },
                                );
                                continue;
                            }
                        }
                    }
                }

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

            // Si la rama renombró `source -> dest` y el usuario recreó `source`
            // sin trackear en el working tree, reconciliar `source` contra el blob
            // de la base y convertir `dest` de `R` a `A` para que resumen y detalle
            // coincidan.
            for (source, dest) in parse_rename_pairs(&status_output) {
                if !untracked_set.contains(source.as_str()) {
                    continue;
                }
                reconciled_untracked.insert(source.clone());
                if let Some(dest_entry) = by_path.get_mut(&dest) {
                    dest_entry.status = "A".to_string();
                }
                if let Some(summary) =
                    compare_recreated_untracked_summary(&git, repo_path, mb, &source)?
                {
                    match summary {
                        RecreatedUntrackedSummary::Identical => {}
                        RecreatedUntrackedSummary::Modified(line_stats) => {
                            by_path.insert(
                                source.clone(),
                                NetBranchFileChange {
                                    path: source,
                                    status: "M".to_string(),
                                    additions: line_stats.additions,
                                    deletions: line_stats.deletions,
                                    untracked: true,
                                    in_working_tree: true,
                                },
                            );
                        }
                    }
                }
            }
        } else {
            // Repo sin commits (`HEAD` unborn): comparar los archivos staged/rastreados
            // contra el árbol vacío para coincidir exactamente con `get_net_branch_file_diff`.
            let empty_tree = empty_tree_hash(&git);
            let capped_status = git.exec_capped(
                [
                    "diff",
                    "--name-status",
                    "-z",
                    "-M",
                    "--end-of-options",
                    empty_tree,
                ],
                MAX_BRANCH_DIFF_FILES_BYTES,
            )?;
            let capped_stats = git.exec_capped(
                [
                    "diff",
                    "--numstat",
                    "-z",
                    "-M",
                    "--end-of-options",
                    empty_tree,
                ],
                MAX_BRANCH_DIFF_FILES_BYTES,
            )?;
            if !capped_status.output.is_task_error() && !capped_stats.output.is_task_error() {
                let status_output = if capped_status.exceeded {
                    truncate_at_last_nul(&capped_status.output.stdout)
                } else {
                    capped_status.output.stdout_text()
                };
                let stats_output = if capped_stats.exceeded {
                    truncate_at_last_nul(&capped_stats.output.stdout)
                } else {
                    capped_stats.output.stdout_text()
                };
                for change in parse_name_status_with_stats(&status_output, &stats_output) {
                    by_path.insert(
                        change.path.clone(),
                        NetBranchFileChange {
                            path: change.path,
                            status: change.status,
                            additions: change.additions,
                            deletions: change.deletions,
                            untracked: false,
                            in_working_tree: true,
                        },
                    );
                }
            }
        }

        // Añadir archivos untracked del working tree que `git diff <merge-base>` no incluye.
        for path in &status.not_added {
            if by_path.contains_key(path) || reconciled_untracked.contains(path) {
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

        let resolution = resolve_merge_base(&git, &base_ref)?;

        if is_untracked {
            if let MergeBaseResolution::CommonAncestor(mb) = &resolution
                && let Some(payload) =
                    build_recreated_untracked_diff(&git, repo_path, mb, &normalized_path, options)?
            {
                return Ok(payload);
            }
            return build_untracked_diff(&git, repo_path, &normalized_path);
        }

        let target_base = match resolution {
            MergeBaseResolution::CommonAncestor(sha) => sha,
            MergeBaseResolution::UnbornHead => empty_tree_hash(&git).to_string(),
        };
        let pathspec = literal_pathspec(&normalized_path);
        let mut args = vec!["diff", "-M"];
        options.push_args(&mut args);
        args.extend(["--end-of-options", target_base.as_str(), "--", &pathspec]);
        let payload = git_diff_payload(&git, &args)?;

        if !payload.diff.contains("\nnew file mode ") {
            return Ok(payload);
        }
        let Some(source) = diff_rename_source(&git, &target_base, &normalized_path)? else {
            return Ok(payload);
        };
        if is_git_untracked_file(&git, &source)? {
            return Ok(payload);
        }
        let source = literal_pathspec(&source);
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
        // Revision ranges, reflogs, and unknown base refs must be rejected.
        assert!(get_net_branch_diff(&repo.path, Some("main..HEAD")).is_err());
        assert!(get_net_branch_diff(&repo.path, Some("HEAD@{0}")).is_err());
        assert!(get_net_branch_diff(&repo.path, Some("does-not-exist")).is_err());
        assert!(
            get_net_branch_file_diff(
                &repo.path,
                "does-not-exist",
                "a.txt",
                false,
                &DiffOptions::default()
            )
            .is_err()
        );
        // Security: `.git/config` and symlinks must never be readable via `is_untracked: true`.
        assert!(
            get_net_branch_file_diff(
                &repo.path,
                "main",
                ".git/config",
                true,
                &DiffOptions::default()
            )
            .is_err()
        );
    }

    #[test]
    fn net_branch_diff_handles_unborn_repo_and_rejects_unrelated_orphan_histories() {
        // 1. Unborn repo: staged + untracked files both work in summary and file diff.
        let unborn = TestRepo::new();
        unborn.write("staged.txt", "first line\n");
        unborn.git(&["add", "staged.txt"]);
        unborn.write("new.txt", "untracked line\n");

        let summary = get_net_branch_diff(&unborn.path, None).unwrap();
        assert_eq!(summary.base_ref, "HEAD");
        assert!(summary.merge_base.is_none());
        let paths: Vec<&str> = summary.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, vec!["new.txt", "staged.txt"]);

        let staged_diff = get_net_branch_file_diff(
            &unborn.path,
            &summary.base_ref,
            "staged.txt",
            false,
            &DiffOptions::default(),
        )
        .unwrap();
        assert!(
            staged_diff.diff.contains("+first line"),
            "{}",
            staged_diff.diff
        );

        // 2. Two committed branches with unrelated histories must error explicitly instead of
        // reporting "up to date".
        let repo = TestRepo::new();
        repo.commit_file("main.txt", "from main\n", "init main");
        repo.git(&["checkout", "--orphan", "orphan-branch"]);
        repo.git(&["rm", "-rf", "."]);
        repo.commit_file("orphan.txt", "from orphan\n", "init orphan");
        assert!(get_net_branch_diff(&repo.path, Some("main")).is_err());
        assert!(
            get_net_branch_file_diff(
                &repo.path,
                "main",
                "orphan.txt",
                false,
                &DiffOptions::default()
            )
            .is_err()
        );
    }

    #[test]
    fn net_branch_diff_reconciles_deleted_then_recreated_untracked_files_and_renames() {
        let repo = TestRepo::new();
        repo.commit_file("same.txt", "original\n", "init same");
        repo.commit_file("edited.txt", "line 1\nline 2\n", "init edited");
        repo.commit_file("old_name.txt", "alpha\nbeta\ngamma\ndelta\n", "init rename");

        repo.git(&["checkout", "-b", "feature/recreate"]);
        repo.git(&["rm", "-q", "same.txt", "edited.txt"]);
        repo.git(&["mv", "old_name.txt", "new_name.txt"]);
        repo.git(&["commit", "-m", "remove and rename"]);

        // Recreate `same.txt` identically (untracked) -> net change must be 0 (omitted).
        repo.write("same.txt", "original\n");
        // Recreate `edited.txt` with a change (untracked) -> net change must be `M` vs base blob.
        repo.write("edited.txt", "line 1\nline 2 modified\n");

        let summary = get_net_branch_diff(&repo.path, Some("main")).unwrap();
        let paths: Vec<&str> = summary.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, vec!["edited.txt", "new_name.txt"]);

        let edited = summary
            .files
            .iter()
            .find(|f| f.path == "edited.txt")
            .unwrap();
        assert_eq!(edited.status, "M");
        assert_eq!(edited.additions, 1);
        assert_eq!(edited.deletions, 1);
        assert!(edited.untracked);

        let edited_diff = get_net_branch_file_diff(
            &repo.path,
            "main",
            "edited.txt",
            true,
            &DiffOptions::default(),
        )
        .unwrap();
        assert!(edited_diff.diff.contains("-line 2"), "{}", edited_diff.diff);
        assert!(
            edited_diff.diff.contains("+line 2 modified"),
            "{}",
            edited_diff.diff
        );
        assert!(
            !edited_diff.diff.contains("new file mode"),
            "{}",
            edited_diff.diff
        );

        let same_diff = get_net_branch_file_diff(
            &repo.path,
            "main",
            "same.txt",
            true,
            &DiffOptions::default(),
        )
        .unwrap();
        assert!(same_diff.diff.is_empty(), "{}", same_diff.diff);

        // Rename path in `get_net_branch_file_diff` must show rename, not new file.
        let rename_diff = get_net_branch_file_diff(
            &repo.path,
            "main",
            "new_name.txt",
            false,
            &DiffOptions::default(),
        )
        .unwrap();
        assert!(
            rename_diff.diff.contains("rename to new_name.txt"),
            "{}",
            rename_diff.diff
        );

        // Recreating the rename source identically untracked turns the net result into
        // only adding `new_name.txt` (status `A` and `new file mode`), omitting `old_name.txt`.
        repo.write("old_name.txt", "alpha\nbeta\ngamma\ndelta\n");
        let after_recreate_src = get_net_branch_diff(&repo.path, Some("main")).unwrap();
        let after_paths: Vec<&str> = after_recreate_src
            .files
            .iter()
            .map(|f| f.path.as_str())
            .collect();
        assert_eq!(after_paths, vec!["edited.txt", "new_name.txt"]);
        let new_name_entry = after_recreate_src
            .files
            .iter()
            .find(|f| f.path == "new_name.txt")
            .unwrap();
        assert_eq!(new_name_entry.status, "A");
        let new_name_diff = get_net_branch_file_diff(
            &repo.path,
            "main",
            "new_name.txt",
            false,
            &DiffOptions::default(),
        )
        .unwrap();
        assert!(
            new_name_diff.diff.contains("new file mode"),
            "{}",
            new_name_diff.diff
        );
    }

    #[test]
    fn recreated_untracked_diff_preserves_sql_comment_lines_and_mode_changes() {
        let repo = TestRepo::new();
        repo.commit_file("query.sql", "-- drop old comment\nSELECT 1;\n", "init sql");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            repo.write("run.sh", "#!/bin/sh\necho ok\n");
            let mut perms = std::fs::metadata(repo.path.join("run.sh"))
                .unwrap()
                .permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(repo.path.join("run.sh"), perms).unwrap();
            repo.git(&["add", "run.sh"]);
            repo.git(&["commit", "-m", "init script"]);
        }

        repo.git(&["checkout", "-b", "feature/sql-mode"]);
        repo.git(&["rm", "-q", "query.sql"]);
        #[cfg(unix)]
        repo.git(&["rm", "-q", "run.sh"]);
        repo.git(&["commit", "-m", "remove files"]);

        // Recreate `query.sql` removing the `-- ` SQL comment line and adding `++ ` line.
        repo.write("query.sql", "++ keep\nSELECT 1;\n");
        let sql_diff = get_net_branch_file_diff(
            &repo.path,
            "main",
            "query.sql",
            true,
            &DiffOptions::default(),
        )
        .unwrap();
        assert!(
            sql_diff.diff.contains("--- drop old comment"),
            "SQL comment deletion must not be rewritten as a diff header:\n{}",
            sql_diff.diff
        );
        assert!(
            sql_diff.diff.contains("+++ keep"),
            "Added `++ ` line must not be rewritten as a diff header:\n{}",
            sql_diff.diff
        );

        #[cfg(unix)]
        {
            // Recreate `run.sh` with identical bytes but non-executable mode (0o644).
            repo.write("run.sh", "#!/bin/sh\necho ok\n");
            let summary = get_net_branch_diff(&repo.path, Some("main")).unwrap();
            let run_entry = summary
                .files
                .iter()
                .find(|f| f.path == "run.sh")
                .expect("mode change must remain visible in net branch summary");
            assert_eq!(run_entry.status, "M");

            let mode_diff = get_net_branch_file_diff(
                &repo.path,
                "main",
                "run.sh",
                true,
                &DiffOptions::default(),
            )
            .unwrap();
            assert!(
                mode_diff.diff.contains("old mode 100755"),
                "{}",
                mode_diff.diff
            );
            assert!(
                mode_diff.diff.contains("new mode 100644"),
                "{}",
                mode_diff.diff
            );
        }
    }

    #[test]
    fn collect_available_bases_ignores_dangling_origin_head() {
        let repo = TestRepo::new();
        repo.commit_file("a.txt", "1\n", "init");
        // Point origin/HEAD at a pruned/nonexistent remote branch.
        repo.git(&[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/deleted-default",
        ]);
        let summary = get_net_branch_diff(&repo.path, None).unwrap();
        assert!(
            !summary
                .available_bases
                .iter()
                .any(|b| b.contains("deleted-default")),
            "{:?}",
            summary.available_bases
        );
        assert_eq!(summary.base_ref, "main");
    }
}
