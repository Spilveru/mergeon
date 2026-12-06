//! Galería interactiva de `mergeon-view-canvas` sobre un repositorio Git real
//! con worktree enlazado, commits, cambios en working tree y diff neto de rama.
//!
//! ```bash
//! MERGEON_THEME=dark MERGEON_CANVAS_STATE=worktree-branch-diff \
//!   cargo run -p mergeon-view-canvas --example canvas_gallery
//! ```
//!
//! Variables de entorno:
//! - `MERGEON_THEME=dark|light` (por defecto `dark`).
//! - `MERGEON_CANVAS_STATE=overview|worktree-popover|branch-diff|worktree-branch-diff|worktree-working-tree|diff-spotlight`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gpui_kit::*;
use mergeon_observe::{LocalObserveSource, ObserveConnectionState};
use mergeon_ui::ThemePreference;
use mergeon_view_canvas::CanvasView;

fn git(dir: &Path, args: &[&str]) {
    let output = Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Spilveru")
        .env("GIT_AUTHOR_EMAIL", "dev@example.com")
        .env("GIT_COMMITTER_NAME", "Spilveru")
        .env("GIT_COMMITTER_EMAIL", "dev@example.com")
        .output()
        .expect("git must execute");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

struct TempDemoDir(PathBuf);

impl TempDemoDir {
    fn create() -> Self {
        let pid = std::process::id();
        let root = std::env::temp_dir();
        for attempt in 0u32..64 {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let candidate = root.join(format!("mergeon-canvas-gallery-{pid}-{nanos}-{attempt}"));
            match fs::create_dir(&candidate) {
                Ok(()) => return Self(candidate),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => panic!("create unique gallery temp dir: {err}"),
            }
        }
        panic!("could not allocate unique gallery temp dir");
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDemoDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn setup_demo_repo() -> (TempDemoDir, PathBuf, PathBuf) {
    let temp_dir = TempDemoDir::create();
    let base = temp_dir.path();
    let repo = base.join("mergeon-demo");
    let wt_auth = base.join("agent-auth");
    fs::create_dir_all(repo.join("src/auth")).expect("create repo dirs");

    git(&repo, &["init", "-b", "main"]);
    fs::write(
        repo.join("README.md"),
        "# Mergeon Demo\n\nLive Git Canvas fixture.\n",
    )
    .unwrap();
    fs::write(
        repo.join("src/app.rs"),
        "pub fn start() {\n    println!(\"starting server\");\n}\n",
    )
    .unwrap();
    fs::write(
        repo.join("src/auth/session.rs"),
        "pub struct Session {\n    pub user_id: String,\n}\n",
    )
    .unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-m", "Initial project scaffold"]);

    git(&repo, &["branch", "develop"]);

    // Root branch: feature/live-canvas
    git(&repo, &["checkout", "-b", "feature/live-canvas"]);
    fs::write(
        repo.join("src/canvas.rs"),
        "pub fn render_grid(zoom: f32) -> f32 {\n    zoom.clamp(0.35, 2.0)\n}\n",
    )
    .unwrap();
    git(&repo, &["add", "src/canvas.rs"]);
    git(&repo, &["commit", "-m", "Add dot-grid camera framing"]);

    fs::write(
        repo.join("src/app.rs"),
        "pub fn start() {\n    let zoom = crate::canvas::render_grid(1.0);\n    println!(\"starting server at zoom {zoom}\");\n}\n",
    )
    .unwrap();
    // Leave live unstaged modification on root checkout too
    fs::write(
        repo.join("README.md"),
        "# Mergeon Demo\n\nLive Git Canvas fixture with worktree inspection.\n",
    )
    .unwrap();

    // Linked worktree: agent-auth on feature/agent-auth
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-b",
            "feature/agent-auth",
            wt_auth.to_str().unwrap(),
            "main",
        ],
    );
    fs::create_dir_all(wt_auth.join("src/auth")).unwrap();
    fs::write(
        wt_auth.join("src/auth/token.rs"),
        "pub fn issue_token(user: &str) -> String {\n    format!(\"tok_{user}\")\n}\n",
    )
    .unwrap();
    fs::write(
        wt_auth.join("src/temp_debug.rs"),
        "pub const DEBUG: bool = true;\n",
    )
    .unwrap();
    git(&wt_auth, &["add", "."]);
    git(&wt_auth, &["commit", "-m", "Add token issuance helper"]);

    // Second commit removes temp_debug.rs (net branch diff should NOT include it!)
    fs::remove_file(wt_auth.join("src/temp_debug.rs")).unwrap();
    fs::write(
        wt_auth.join("src/auth/session.rs"),
        "pub struct Session {\n    pub user_id: String,\n    pub scopes: Vec<String>,\n    pub expires_at: u64,\n}\n\nimpl Session {\n    pub fn is_valid(&self, now: u64) -> bool {\n        now < self.expires_at\n    }\n}\n",
    )
    .unwrap();
    git(&wt_auth, &["add", "-A"]);
    git(
        &wt_auth,
        &[
            "commit",
            "-m",
            "Add session expiry and drop temp debug file",
        ],
    );

    // Unstaged edit in linked worktree (shows `dirty` badge in net branch diff!)
    fs::write(
        wt_auth.join("src/auth/token.rs"),
        "use std::time::Duration;\n\npub const DEFAULT_TTL: Duration = Duration::from_secs(900);\n\npub fn issue_token(user: &str) -> String {\n    format!(\"tok_{user}_v2\")\n}\n\npub fn verify_token(token: &str) -> bool {\n    token.starts_with(\"tok_\") && token.ends_with(\"_v2\")\n}\n",
    )
    .unwrap();
    // Untracked new file in linked worktree
    fs::write(
        wt_auth.join("src/auth/refresh.rs"),
        "pub fn rotate_refresh_token(prev: &str) -> String {\n    format!(\"{prev}:rotated\")\n}\n",
    )
    .unwrap();

    (temp_dir, repo, wt_auth)
}

fn main() {
    let preference = ThemePreference::parse(&std::env::var("MERGEON_THEME").unwrap_or_default());
    let state = std::env::var("MERGEON_CANVAS_STATE").unwrap_or_else(|_| "overview".into());
    let (_temp_dir, repo_dir, wt_dir) = setup_demo_repo();
    let wt_path = wt_dir.to_string_lossy().into_owned();

    gpui_kit::application()
        .with_assets(mergeon_ui::Assets)
        .run(move |cx| {
            mergeon_ui::init(cx);
            mergeon_view_diff::init(cx);
            mergeon_ui::theme::apply(preference, cx);

            let source = Arc::new(LocalObserveSource::new(repo_dir.clone()));
            let bounds = Bounds::centered(None, size(px(1440.0), px(900.0)), cx);
            let (_window, view) = gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    ..Default::default()
                },
                cx,
                |window, cx| {
                    cx.new(|cx| {
                        CanvasView::new(source, ObserveConnectionState::Local, true, window, cx)
                    })
                },
            )
            .expect("open canvas gallery window");

            let state_clone = state.clone();
            let wt_path_clone = wt_path.clone();
            cx.spawn(async move |cx| {
                // Allow initial LocalObserveSource snapshot and camera framing to settle.
                cx.background_executor()
                    .timer(Duration::from_millis(700))
                    .await;

                match state_clone.as_str() {
                    "worktree-popover" => {
                        view.update(cx, |v, cx| v.set_worktree_popover_open(true, cx));
                    }
                    "branch-diff" => {
                        view.update(cx, |v, cx| v.open_branch_diff(cx));
                    }
                    "worktree-branch-diff" => {
                        view.update(cx, |v, cx| {
                            v.select_worktree(Some(wt_path_clone.clone()), cx);
                            v.open_branch_diff(cx);
                        });
                    }
                    "worktree-working-tree" => {
                        view.update(cx, |v, cx| {
                            v.select_worktree(Some(wt_path_clone.clone()), cx);
                            v.open_working_tree_tab(cx);
                        });
                    }
                    "diff-spotlight" => {
                        view.update(cx, |v, cx| {
                            v.select_worktree(Some(wt_path_clone.clone()), cx);
                            v.open_branch_diff(cx);
                        });
                        cx.background_executor()
                            .timer(Duration::from_millis(600))
                            .await;
                        view.update(cx, |v, cx| {
                            v.open_first_branch_diff_file(cx);
                        });
                    }
                    _ => {}
                }
            })
            .detach();
        });
}
