//! Read-only repository discovery and catalog management for Mergeon Remote Watch.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::RwLock;

use anyhow::{Result, anyhow, bail};
use mergeon_git_query::{
    CommitLogOptions, get_standard_ref_commits, get_status, get_working_tree_stats,
    is_valid_repository,
};
use mergeon_remote_protocol::{ExposureMode, RemoteRepoDescriptor, sha256_hex};
use serde_json::Value;

/// Heavy or irrelevant directory names skipped when scanning root directories.
const SKIPPED_DIR_NAMES: &[&str] = &[
    "node_modules",
    "target",
    ".git",
    ".cache",
    "dist",
    "build",
    "vendor",
];

/// Computes the deterministic 16-character hex SHA-256 repository ID for a
/// canonical filesystem path.
pub fn repo_id_for_path(canonical_path: &Path) -> String {
    let full = sha256_hex(canonical_path.to_string_lossy().as_bytes());
    full[..16].to_string()
}

/// Returns the default OS path to Mergeon's `settings.json`, matching `mergeon-store`.
pub fn default_mergeon_settings_path() -> Option<PathBuf> {
    let app_data = default_app_data_dir()?;
    Some(app_data.join("Mergeon").join("settings.json"))
}

#[cfg(target_os = "windows")]
fn default_app_data_dir() -> Option<PathBuf> {
    std::env::var_os("APPDATA")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

#[cfg(target_os = "macos")]
fn default_app_data_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(|home| {
            PathBuf::from(home)
                .join("Library")
                .join("Application Support")
        })
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn default_app_data_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(|home| PathBuf::from(home).join(".config"))
        })
}

struct CatalogState {
    exposure_mode: ExposureMode,
    mergeon_settings_path: Option<PathBuf>,
    browsed_repos: HashMap<String, PathBuf>,
    known_paths: HashMap<String, PathBuf>,
}

/// Thread-safe read-only catalog of repositories exposed by the Remote Watch host.
pub struct RepoCatalog {
    state: RwLock<CatalogState>,
}

impl RepoCatalog {
    /// Creates a new catalog configured with `exposure_mode` and an optional
    /// override path to Mergeon's `settings.json`.
    pub fn new(exposure_mode: ExposureMode, mergeon_settings_path: Option<PathBuf>) -> Self {
        Self {
            state: RwLock::new(CatalogState {
                exposure_mode,
                mergeon_settings_path,
                browsed_repos: HashMap::new(),
                known_paths: HashMap::new(),
            }),
        }
    }

    /// Returns the currently active exposure mode.
    pub fn exposure_mode(&self) -> ExposureMode {
        self.state
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .exposure_mode
            .clone()
    }

    /// Updates the active exposure mode at runtime.
    pub fn set_exposure_mode(&self, mode: ExposureMode) {
        let mut state = self.state.write().unwrap_or_else(|p| p.into_inner());
        state.exposure_mode = mode;
        state.known_paths.clear();
    }

    /// Discovers exposed repositories according to the current [`ExposureMode`]
    /// and builds lightweight [`RemoteRepoDescriptor`] entries for each.
    pub fn list_repos(&self) -> Vec<RemoteRepoDescriptor> {
        let paths = self.refresh_discovered_paths();
        let mut descriptors = Vec::with_capacity(paths.len());
        for canonical in paths {
            match describe_repository(&canonical) {
                Ok(desc) => descriptors.push(desc),
                Err(err) => {
                    log::debug!(
                        "Skipping repository {} during catalog build: {err}",
                        canonical.display()
                    );
                }
            }
        }
        descriptors.sort_by(|a, b| {
            a.name
                .to_ascii_lowercase()
                .cmp(&b.name.to_ascii_lowercase())
                .then_with(|| a.path.cmp(&b.path))
        });
        descriptors
    }

    /// Dynamically validates and registers an arbitrary repository path on disk.
    ///
    /// Only allowed when [`ExposureMode::BrowseAll`] is active.
    pub fn browse_path(&self, raw_path: &str) -> Result<RemoteRepoDescriptor> {
        let trimmed = raw_path.trim();
        if trimmed.is_empty() {
            bail!("Repository path must not be empty");
        }

        let allows_browse = {
            let state = self.state.read().unwrap_or_else(|p| p.into_inner());
            state.exposure_mode.allows_browse()
        };
        if !allows_browse {
            bail!("Host exposure mode does not allow browsing arbitrary paths");
        }

        let candidate = PathBuf::from(trimmed);
        if !candidate.exists() {
            bail!("Repository path does not exist: {}", candidate.display());
        }
        if !candidate.is_dir() {
            bail!(
                "Repository path is not a directory: {}",
                candidate.display()
            );
        }

        let canonical = fs::canonicalize(&candidate)
            .map_err(|e| anyhow!("Failed to resolve repository path: {e}"))?;

        if !is_valid_repository(&canonical) {
            bail!(
                "Path is not a valid Git repository: {}",
                canonical.display()
            );
        }

        let descriptor = describe_repository(&canonical)?;
        {
            let mut state = self.state.write().unwrap_or_else(|p| p.into_inner());
            state
                .browsed_repos
                .insert(descriptor.id.clone(), canonical.clone());
            state.known_paths.insert(descriptor.id.clone(), canonical);
        }

        Ok(descriptor)
    }

    /// Resolves an opaque `repo_id` back to its canonical local filesystem path.
    pub fn resolve_repo_path(&self, repo_id: &str) -> Option<PathBuf> {
        let cached = {
            let state = self.state.read().unwrap_or_else(|p| p.into_inner());
            state.known_paths.get(repo_id).cloned()
        };

        if let Some(path) = cached
            && path.is_dir()
            && is_valid_repository(&path)
        {
            return Some(path);
        }

        // Refresh discovery in case the repo was added since the last list call.
        let _ = self.refresh_discovered_paths();
        let state = self.state.read().unwrap_or_else(|p| p.into_inner());
        state
            .known_paths
            .get(repo_id)
            .cloned()
            .filter(|p| p.is_dir() && is_valid_repository(p))
    }

    fn refresh_discovered_paths(&self) -> Vec<PathBuf> {
        let (mode, settings_path, browsed) = {
            let state = self.state.read().unwrap_or_else(|p| p.into_inner());
            (
                state.exposure_mode.clone(),
                state.mergeon_settings_path.clone(),
                state.browsed_repos.values().cloned().collect::<Vec<_>>(),
            )
        };

        let mut seen = HashSet::new();
        let mut discovered = Vec::new();

        let mut push_valid = |candidate: PathBuf| {
            let Ok(canonical) = fs::canonicalize(&candidate) else {
                return;
            };
            if !canonical.is_dir() {
                return;
            }
            if !seen.insert(canonical.clone()) {
                return;
            }
            if is_valid_repository(&canonical) {
                discovered.push(canonical);
            }
        };

        match mode {
            ExposureMode::MergeonList => {
                let path = settings_path.or_else(default_mergeon_settings_path);
                if let Some(path) = path {
                    for repo_path in read_mergeon_settings_repos(&path) {
                        push_valid(repo_path);
                    }
                }
            }
            ExposureMode::RootDirectories { roots, max_depth } => {
                let mut visited_dirs = HashSet::new();
                for root in roots {
                    let root_path = PathBuf::from(root.trim());
                    if root_path.is_dir() {
                        scan_root_dir(&root_path, 0, max_depth, &mut visited_dirs, &mut push_valid);
                    }
                }
            }
            ExposureMode::BrowseAll => {
                let path = settings_path.or_else(default_mergeon_settings_path);
                if let Some(path) = path {
                    for repo_path in read_mergeon_settings_repos(&path) {
                        push_valid(repo_path);
                    }
                }
                for repo_path in browsed {
                    push_valid(repo_path);
                }
            }
        }

        let mut known_paths = HashMap::with_capacity(discovered.len());
        for path in &discovered {
            known_paths.insert(repo_id_for_path(path), path.clone());
        }

        {
            let mut state = self.state.write().unwrap_or_else(|p| p.into_inner());
            state.known_paths = known_paths;
        }

        discovered
    }
}

/// Extracts open and recent repository paths from Mergeon's `settings.json`.
pub fn read_mergeon_settings_repos(settings_path: &Path) -> Vec<PathBuf> {
    let Ok(raw) = fs::read_to_string(settings_path) else {
        return Vec::new();
    };
    let Ok(root) = serde_json::from_str::<Value>(&raw) else {
        return Vec::new();
    };

    let mut paths = Vec::new();

    if let Some(ws) = root.get("workspaceSession").and_then(Value::as_object) {
        if let Some(active) = ws.get("activeRepositoryPath").and_then(Value::as_str)
            && !active.trim().is_empty()
        {
            paths.push(PathBuf::from(active));
        }

        if let Some(open) = ws.get("openRepositories").and_then(Value::as_array) {
            for item in open {
                if let Some(p) = item.as_str()
                    && !p.trim().is_empty()
                {
                    paths.push(PathBuf::from(p));
                }
            }
        }

        if let Some(workspaces) = ws.get("workspaces").and_then(Value::as_array) {
            for group in workspaces {
                if let Some(repos) = group.get("repositories").and_then(Value::as_array) {
                    for item in repos {
                        if let Some(p) = item.as_str()
                            && !p.trim().is_empty()
                        {
                            paths.push(PathBuf::from(p));
                        }
                    }
                }
            }
        }
    }

    if let Some(recents) = root.get("recentRepositories").and_then(Value::as_array) {
        for entry in recents {
            if let Some(p) = entry.get("path").and_then(Value::as_str)
                && !p.trim().is_empty()
            {
                paths.push(PathBuf::from(p));
            }
        }
    }

    paths
}

fn scan_root_dir<F>(
    dir: &Path,
    depth: usize,
    max_depth: usize,
    visited_dirs: &mut HashSet<PathBuf>,
    on_repo: &mut F,
) where
    F: FnMut(PathBuf),
{
    let Ok(canonical) = fs::canonicalize(dir) else {
        return;
    };
    if !visited_dirs.insert(canonical.clone()) {
        return;
    }

    // `.git` may be a directory (standard repo) or a file (worktree/submodule).
    if canonical.join(".git").exists() {
        on_repo(canonical);
        // Do not descend inside a discovered repository.
        return;
    }

    if depth >= max_depth {
        return;
    }

    let Ok(entries) = fs::read_dir(&canonical) else {
        return;
    };

    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        // Skip symlinks during recursive walk to avoid escaping roots or cycles.
        if file_type.is_symlink() || !file_type.is_dir() {
            continue;
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if SKIPPED_DIR_NAMES.iter().any(|skip| *skip == name_str) {
            continue;
        }
        scan_root_dir(&entry.path(), depth + 1, max_depth, visited_dirs, on_repo);
    }
}

/// Builds a lightweight [`RemoteRepoDescriptor`] for a canonical repository path.
pub fn describe_repository(canonical_path: &Path) -> Result<RemoteRepoDescriptor> {
    let status = get_status(canonical_path).map_err(|e| anyhow!("{e}"))?;
    let is_dirty = !status.files.is_empty();

    let (additions, deletions) = if is_dirty {
        match get_working_tree_stats(canonical_path, &status.not_added) {
            Ok(stats) => {
                let mut add = 0u64;
                let mut del = 0u64;
                for stat in stats.staged.values().chain(stats.unstaged.values()) {
                    add = add.saturating_add(stat.additions);
                    del = del.saturating_add(stat.deletions);
                }
                (add, del)
            }
            Err(_) => (0, 0),
        }
    } else {
        (0, 0)
    };

    let last_commit = get_standard_ref_commits(
        canonical_path,
        &CommitLogOptions {
            max_count: Some(1),
            skip: None,
        },
    )
    .ok()
    .and_then(|mut list| list.drain(..).next());

    let name = canonical_path
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("repository")
        .to_string();

    let current_branch = status
        .current
        .filter(|b| !b.is_empty())
        .unwrap_or_else(|| "HEAD".to_string());

    Ok(RemoteRepoDescriptor {
        id: repo_id_for_path(canonical_path),
        name,
        path: canonical_path.to_string_lossy().to_string(),
        current_branch,
        is_dirty,
        last_commit_message: last_commit.as_ref().map(|c| c.message.clone()),
        last_commit_date: last_commit.map(|c| c.date),
        additions,
        deletions,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn init_repo(path: &Path, commit_msg: &str) {
        fs::create_dir_all(path).unwrap();
        let run = |args: &[&str]| {
            let status = Command::new("git")
                .current_dir(path)
                .args(args)
                .env("GIT_AUTHOR_NAME", "Tester")
                .env("GIT_AUTHOR_EMAIL", "tester@example.com")
                .env("GIT_COMMITTER_NAME", "Tester")
                .env("GIT_COMMITTER_EMAIL", "tester@example.com")
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed");
        };
        run(&["init", "-b", "main"]);
        fs::write(path.join("README.md"), "# Demo\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-m", commit_msg]);
    }

    #[test]
    fn repo_id_is_deterministic_16_hex_chars() {
        let id1 = repo_id_for_path(Path::new("/tmp/example/repo"));
        let id2 = repo_id_for_path(Path::new("/tmp/example/repo"));
        let id3 = repo_id_for_path(Path::new("/tmp/example/other"));
        assert_eq!(id1, id2);
        assert_ne!(id1, id3);
        assert_eq!(id1.len(), 16);
        assert!(id1.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn mergeon_list_mode_reads_open_and_recent_repos_and_deduplicates() {
        let tmp = tempfile::tempdir().unwrap();
        let repo_a = tmp.path().join("alpha");
        let repo_b = tmp.path().join("beta");
        let not_a_repo = tmp.path().join("plain");
        init_repo(&repo_a, "Alpha commit");
        init_repo(&repo_b, "Beta commit");
        fs::create_dir_all(&not_a_repo).unwrap();
        // Dirty beta slightly.
        fs::write(repo_b.join("README.md"), "# Demo\nextra line\n").unwrap();

        let settings_path = tmp.path().join("settings.json");
        let settings = serde_json::json!({
            "workspaceSession": {
                "activeRepositoryPath": repo_a.to_string_lossy(),
                "openRepositories": [
                    repo_a.to_string_lossy(),
                    not_a_repo.to_string_lossy()
                ]
            },
            "recentRepositories": [
                { "path": repo_b.to_string_lossy() },
                { "path": repo_a.to_string_lossy() },
                { "path": "/nonexistent/mergeon/path" }
            ]
        });
        fs::write(
            &settings_path,
            serde_json::to_vec_pretty(&settings).unwrap(),
        )
        .unwrap();

        let catalog = RepoCatalog::new(ExposureMode::MergeonList, Some(settings_path));
        let repos = catalog.list_repos();
        assert_eq!(repos.len(), 2);
        assert_eq!(repos[0].name, "alpha");
        assert!(!repos[0].is_dirty);
        assert_eq!(
            repos[0].last_commit_message.as_deref(),
            Some("Alpha commit")
        );

        assert_eq!(repos[1].name, "beta");
        assert!(repos[1].is_dirty);
        assert_eq!(repos[1].additions, 1);
        assert_eq!(repos[1].deletions, 0);

        // Browse is disallowed in MergeonList mode.
        assert!(catalog.browse_path(&repo_a.to_string_lossy()).is_err());
    }

    #[test]
    fn root_directories_mode_scans_bounded_depth_and_skips_heavy_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("projects");
        let top_repo = root.join("service-a");
        let nested_repo = root.join("group").join("service-b");
        let too_deep = root.join("a").join("b").join("c").join("too-deep");
        let ignored_vendor = root.join("node_modules").join("fake-pkg");
        let sub_inside_repo = top_repo.join("nested-child");

        init_repo(&top_repo, "Top repo");
        init_repo(&nested_repo, "Nested repo");
        init_repo(&too_deep, "Too deep");
        init_repo(&ignored_vendor, "Ignored vendor");
        init_repo(&sub_inside_repo, "Sub inside repo");

        let catalog = RepoCatalog::new(
            ExposureMode::RootDirectories {
                roots: vec![root.to_string_lossy().to_string()],
                max_depth: 2,
            },
            None,
        );
        let repos = catalog.list_repos();
        let names: Vec<&str> = repos.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, vec!["service-a", "service-b"]);
    }

    #[test]
    fn browse_all_mode_combines_mergeon_list_and_dynamic_browsing() {
        let tmp = tempfile::tempdir().unwrap();
        let repo_listed = tmp.path().join("listed");
        let repo_browsed = tmp.path().join("browsed");
        let plain_dir = tmp.path().join("plain");
        init_repo(&repo_listed, "Listed commit");
        init_repo(&repo_browsed, "Browsed commit");
        fs::create_dir_all(&plain_dir).unwrap();

        let settings_path = tmp.path().join("settings.json");
        let settings = serde_json::json!({
            "workspaceSession": {
                "openRepositories": [repo_listed.to_string_lossy()]
            }
        });
        fs::write(&settings_path, serde_json::to_vec(&settings).unwrap()).unwrap();

        let catalog = RepoCatalog::new(ExposureMode::BrowseAll, Some(settings_path));
        assert_eq!(catalog.list_repos().len(), 1);

        // Non-git dir fails.
        assert!(catalog.browse_path(&plain_dir.to_string_lossy()).is_err());

        // Valid git repo succeeds and becomes visible in catalog + resolvable by ID.
        let desc = catalog
            .browse_path(&repo_browsed.to_string_lossy())
            .unwrap();
        assert_eq!(desc.name, "browsed");
        assert!(catalog.resolve_repo_path(&desc.id).is_some());

        let repos = catalog.list_repos();
        let names: Vec<&str> = repos.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, vec!["browsed", "listed"]);
    }
}
