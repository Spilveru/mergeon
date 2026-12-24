//! On-demand, reference-counted per-repository live watchers producing SSE envelopes.

use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

use anyhow::Result;
use mergeon_agent::{AgentRecord, now_ms, spool};
use mergeon_observe::{
    DEFAULT_OBSERVE_COMMIT_LIMIT, ObserveEvent, ObserveSnapshot, ObservedWorktree,
    WorkingTreeSnapshot, compute_working_tree_deltas, now_timestamp_ms, read_local_snapshot,
    read_local_working_tree, read_observed_worktrees,
};
use mergeon_remote_protocol::SseEnvelope;
use mergeon_runtime::{
    RepositoryStatusWatcher, StatusWatcherOptions, WatchReason, get_head_fingerprint,
    get_refs_fingerprint,
};
use tokio::runtime::Handle;
use tokio::sync::{broadcast, mpsc, oneshot};

use crate::agents::{SpoolFingerprint, agents_for_repository, attach_agents};

const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(20);
const WORKTREE_POLL_INTERVAL: Duration = Duration::from_millis(2500);
const WATCH_DEBOUNCE: Duration = Duration::from_millis(120);
const WATCH_POLL_INTERVAL: Duration = Duration::from_millis(750);
const BROADCAST_CAPACITY: usize = 64;
const AGENT_POLL_INTERVAL: Duration = Duration::from_secs(1);

struct ActiveWatch {
    repo_path: PathBuf,
    tx: broadcast::Sender<SseEnvelope>,
    watcher: Arc<RepositoryStatusWatcher>,
    shutdown_tx: Option<oneshot::Sender<()>>,
    subscriber_count: usize,
    seq: Arc<AtomicU64>,
}

/// Manages on-demand, reference-counted repository watchers.
///
/// A [`RepositoryStatusWatcher`] is started only when the first client subscribes
/// to a `repo_id`, shared among concurrent subscribers to that same repository,
/// and stopped cleanly as soon as the last subscriber disconnects.
pub struct RepoWatcherHub {
    runtime: Handle,
    active: Mutex<HashMap<String, ActiveWatch>>,
    /// Spool de los hooks de agentes; `None` apaga el estado de agentes.
    agent_spool: Option<PathBuf>,
}

/// RAII subscription handle for a watched repository's live SSE stream.
///
/// Dropping this handle decrements the reference count and stops the underlying
/// filesystem watcher once no subscribers remain.
pub struct RepoSubscription {
    hub: Arc<RepoWatcherHub>,
    repo_id: String,
    repo_path: PathBuf,
    rx: broadcast::Receiver<SseEnvelope>,
    seq: Arc<AtomicU64>,
    agent_spool: Option<PathBuf>,
}

impl RepoSubscription {
    /// Receives the next live [`SseEnvelope`] for this repository.
    pub async fn recv(&mut self) -> Result<SseEnvelope, broadcast::error::RecvError> {
        self.rx.recv().await
    }

    /// Reads a fresh snapshot (e.g., for recovery after a lagged broadcast) and
    /// wraps it in a sequenced [`SseEnvelope`].
    pub async fn fresh_snapshot_envelope(&self) -> Result<SseEnvelope> {
        let path = self.repo_path.clone();
        let agent_spool = self.agent_spool.clone();
        let snap = tokio::task::spawn_blocking(move || {
            read_local_snapshot(&path, DEFAULT_OBSERVE_COMMIT_LIMIT).map(|mut snap| {
                attach_agents(&mut snap, agent_spool.as_deref(), &path);
                snap
            })
        })
        .await??;
        let id = self.seq.fetch_add(1, Ordering::Relaxed) + 1;
        Ok(SseEnvelope {
            id,
            event: ObserveEvent::Snapshot { snapshot: snap },
        })
    }
}

impl Drop for RepoSubscription {
    fn drop(&mut self) {
        self.hub.unsubscribe(&self.repo_id);
    }
}

impl RepoWatcherHub {
    /// Creates a new watcher hub running background refresh tasks on `runtime`.
    /// With `agent_spool`, snapshots and streams carry the agent sessions of
    /// each repository (protocol v3).
    pub fn new(runtime: Handle, agent_spool: Option<PathBuf>) -> Arc<Self> {
        Arc::new(Self {
            runtime,
            active: Mutex::new(HashMap::new()),
            agent_spool,
        })
    }

    /// The agent hooks spool, if agent status is on.
    pub fn agent_spool(&self) -> Option<&Path> {
        self.agent_spool.as_deref()
    }

    /// Subscribes to live events for `(repo_id, repo_path)` and returns the
    /// initial [`SseEnvelope`] (`ObserveEvent::Snapshot`) plus the live [`RepoSubscription`].
    pub async fn subscribe(
        self: &Arc<Self>,
        repo_id: String,
        repo_path: PathBuf,
    ) -> Result<(SseEnvelope, RepoSubscription)> {
        let path_for_snap = repo_path.clone();
        let agent_spool = self.agent_spool.clone();
        let (initial_snapshot, initial_head_fp, initial_refs_fp, initial_wt_fp) =
            tokio::task::spawn_blocking(move || -> Result<_> {
                let mut snap = read_local_snapshot(&path_for_snap, DEFAULT_OBSERVE_COMMIT_LIMIT)?;
                attach_agents(&mut snap, agent_spool.as_deref(), &path_for_snap);
                let head_fp = get_head_fingerprint(&path_for_snap);
                let refs_fp = get_refs_fingerprint(&path_for_snap);
                let wt_fp = compute_linked_worktree_fingerprint(&snap.worktrees);
                Ok((snap, head_fp, refs_fp, wt_fp))
            })
            .await??;

        let (rx, seq, initial_id) = {
            let mut active = self.active.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(entry) = active.get_mut(&repo_id) {
                entry.subscriber_count += 1;
                let rx = entry.tx.subscribe();
                let seq = Arc::clone(&entry.seq);
                let id = seq.fetch_add(1, Ordering::Relaxed) + 1;
                (rx, seq, id)
            } else {
                let (tx, rx) = broadcast::channel::<SseEnvelope>(BROADCAST_CAPACITY);
                let seq = Arc::new(AtomicU64::new(1));
                let (reason_tx, reason_rx) = mpsc::unbounded_channel::<WatchReason>();
                let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();

                let options = StatusWatcherOptions {
                    debounce: WATCH_DEBOUNCE,
                    poll_interval: WATCH_POLL_INTERVAL,
                    ..Default::default()
                };
                let watcher = Arc::new(RepositoryStatusWatcher::with_options(options));
                let reason_sender = reason_tx.clone();
                let _mode = watcher.start(&repo_path, move |change| {
                    let _ = reason_sender.send(change.reason);
                });

                let initial_state = WatchBaseline::from_parts(
                    &initial_snapshot,
                    initial_head_fp,
                    initial_refs_fp,
                    initial_wt_fp,
                );
                let task_tx = tx.clone();
                let task_seq = Arc::clone(&seq);
                let task_path = repo_path.clone();

                self.runtime.spawn(run_repo_watch_loop(
                    task_path,
                    initial_state,
                    reason_rx,
                    shutdown_rx,
                    task_tx,
                    task_seq,
                    self.agent_spool.clone(),
                ));

                active.insert(
                    repo_id.clone(),
                    ActiveWatch {
                        repo_path: repo_path.clone(),
                        tx,
                        watcher,
                        shutdown_tx: Some(shutdown_tx),
                        subscriber_count: 1,
                        seq: Arc::clone(&seq),
                    },
                );
                (rx, seq, 1)
            }
        };

        let initial_envelope = SseEnvelope {
            id: initial_id,
            event: ObserveEvent::Snapshot {
                snapshot: initial_snapshot,
            },
        };

        let subscription = RepoSubscription {
            hub: Arc::clone(self),
            repo_id,
            repo_path,
            rx,
            seq,
            agent_spool: self.agent_spool.clone(),
        };

        Ok((initial_envelope, subscription))
    }

    /// Returns the number of currently watched repositories (useful for tests/diagnostics).
    pub fn active_watcher_count(&self) -> usize {
        self.active.lock().unwrap_or_else(|p| p.into_inner()).len()
    }

    /// Stops all active repository watchers immediately (called on host shutdown).
    pub fn shutdown_all(&self) {
        let entries: Vec<ActiveWatch> = {
            let mut active = self.active.lock().unwrap_or_else(|p| p.into_inner());
            active.drain().map(|(_, v)| v).collect()
        };

        for mut entry in entries {
            if let Some(tx) = entry.shutdown_tx.take() {
                let _ = tx.send(());
            }
            entry.watcher.stop();
        }
    }

    fn unsubscribe(&self, repo_id: &str) {
        let removed = {
            let mut active = self.active.lock().unwrap_or_else(|p| p.into_inner());
            let should_remove = match active.get_mut(repo_id) {
                Some(entry) => {
                    entry.subscriber_count = entry.subscriber_count.saturating_sub(1);
                    entry.subscriber_count == 0
                }
                None => false,
            };
            if should_remove {
                active.remove(repo_id)
            } else {
                None
            }
        };

        if let Some(mut entry) = removed {
            if let Some(tx) = entry.shutdown_tx.take() {
                let _ = tx.send(());
            }
            entry.watcher.stop();
            log::debug!("Stopped idle watcher for {}", entry.repo_path.display());
        }
    }
}

struct WatchBaseline {
    working_tree: WorkingTreeSnapshot,
    worktrees: Vec<ObservedWorktree>,
    linked_worktree_fingerprint: u64,
    head_hash: Option<String>,
    current_branch: String,
    head_fingerprint: Option<String>,
    refs_fingerprint: Option<String>,
    /// Las últimas sesiones de agente enviadas.
    agents: Vec<AgentRecord>,
    /// Con qué se calcularon: huella del spool, worktrees y minuto (para que
    /// las sesiones viejas caigan aunque el spool no cambie).
    agent_inputs: Option<(SpoolFingerprint, Vec<String>, u64)>,
}

impl WatchBaseline {
    fn from_parts(
        snapshot: &ObserveSnapshot,
        head_fingerprint: Option<String>,
        refs_fingerprint: Option<String>,
        linked_worktree_fingerprint: u64,
    ) -> Self {
        Self {
            working_tree: snapshot.working_tree.clone(),
            worktrees: snapshot.worktrees.clone(),
            linked_worktree_fingerprint,
            head_hash: snapshot.head_hash.clone(),
            current_branch: snapshot.current_branch.clone(),
            head_fingerprint,
            refs_fingerprint,
            agents: snapshot.agents.clone(),
            agent_inputs: None,
        }
    }
}

const MAX_FINGERPRINT_CONTENT_FILES_PER_WT: usize = 64;
const MAX_FINGERPRINT_BYTES_PER_FILE: u64 = 64 * 1024;
const MAX_FINGERPRINT_INDEX_BYTES: u64 = 2 * 1024 * 1024;

fn hash_file_meta_and_bounded_bytes(
    path: &Path,
    hash_bytes: bool,
    max_bytes: u64,
    hasher: &mut DefaultHasher,
) {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return;
    };
    if !meta.file_type().is_file() {
        return;
    }
    meta.len().hash(hasher);
    if let Ok(modified) = meta.modified()
        && let Ok(dur) = modified.duration_since(UNIX_EPOCH)
    {
        dur.as_nanos().hash(hasher);
    }
    if hash_bytes && let Ok(file) = std::fs::File::open(path) {
        let mut buf = Vec::new();
        if file.take(max_bytes).read_to_end(&mut buf).is_ok() {
            buf.hash(hasher);
        }
    }
}

fn resolve_worktree_git_dir(wt_root: &Path) -> Option<PathBuf> {
    let dot_git = wt_root.join(".git");
    if dot_git.is_dir() {
        return Some(dot_git);
    }
    let text = std::fs::read_to_string(&dot_git).ok()?;
    let raw = text.lines().next()?.strip_prefix("gitdir:")?.trim();
    if raw.is_empty() {
        return None;
    }
    let path = PathBuf::from(raw);
    if path.is_absolute() {
        Some(path)
    } else {
        Some(wt_root.join(path))
    }
}

/// Computes a lightweight fingerprint across all linked (`!is_current`) worktrees
/// including their Git index (staged blobs) and dirty file metadata/bounded content
/// prefixes, so in-place or staged-only edits that preserve line counts still trigger
/// live SSE invalidation.
fn compute_linked_worktree_fingerprint(worktrees: &[ObservedWorktree]) -> u64 {
    let mut hasher = DefaultHasher::new();
    for wt in worktrees.iter().filter(|w| !w.is_current) {
        wt.path.hash(&mut hasher);
        wt.branch.hash(&mut hasher);
        wt.head_hash.hash(&mut hasher);
        wt.dirty_files.hash(&mut hasher);
        wt.additions.hash(&mut hasher);
        wt.deletions.hash(&mut hasher);

        let wt_root = Path::new(&wt.path);
        // Hash the worktree's Git index so staged-only blob changes (even with identical
        // line stats and working-tree copy) always invalidate the fingerprint.
        if let Some(git_dir) = resolve_worktree_git_dir(wt_root) {
            let index_path = git_dir.join("index");
            let index_small = std::fs::symlink_metadata(&index_path)
                .ok()
                .is_some_and(|m| m.is_file() && m.len() <= MAX_FINGERPRINT_INDEX_BYTES);
            hash_file_meta_and_bounded_bytes(
                &index_path,
                index_small,
                MAX_FINGERPRINT_INDEX_BYTES,
                &mut hasher,
            );
        }

        if wt.dirty_files == 0 {
            continue;
        }
        let Ok(tree) = read_local_working_tree(wt_root) else {
            continue;
        };
        for (idx, entry) in tree.files.iter().enumerate() {
            entry.path.hash(&mut hasher);
            entry.status.hash(&mut hasher);
            entry.staged.hash(&mut hasher);
            entry.unstaged.hash(&mut hasher);
            entry.untracked.hash(&mut hasher);
            entry.additions.hash(&mut hasher);
            entry.deletions.hash(&mut hasher);

            let full = wt_root.join(&entry.path);
            let hash_content = idx < MAX_FINGERPRINT_CONTENT_FILES_PER_WT;
            hash_file_meta_and_bounded_bytes(
                &full,
                hash_content,
                MAX_FINGERPRINT_BYTES_PER_FILE,
                &mut hasher,
            );
        }
    }
    hasher.finish()
}

fn repo_may_have_linked_worktrees(repo_path: &Path, known: &[ObservedWorktree]) -> bool {
    if known.iter().any(|w| !w.is_current) {
        return true;
    }
    let wt_dir = repo_path.join(".git").join("worktrees");
    std::fs::read_dir(wt_dir)
        .ok()
        .is_some_and(|mut entries| entries.next().is_some())
}

struct WorktreePollOutcome {
    snapshot: ObserveSnapshot,
    head_fp: Option<String>,
    refs_fp: Option<String>,
    linked_wt_fp: u64,
}

async fn run_repo_watch_loop(
    repo_path: PathBuf,
    mut baseline: WatchBaseline,
    mut reason_rx: mpsc::UnboundedReceiver<WatchReason>,
    mut shutdown_rx: oneshot::Receiver<()>,
    tx: broadcast::Sender<SseEnvelope>,
    seq: Arc<AtomicU64>,
    agent_spool: Option<PathBuf>,
) {
    let mut agent_poll = tokio::time::interval(AGENT_POLL_INTERVAL);
    agent_poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    agent_poll.tick().await;
    let mut heartbeat = tokio::time::interval(HEARTBEAT_INTERVAL);
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // Skip the immediate first tick so we don't spam a heartbeat right after Snapshot.
    heartbeat.tick().await;
    let mut worktree_poll = tokio::time::interval(WORKTREE_POLL_INTERVAL);
    worktree_poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    worktree_poll.tick().await;

    loop {
        tokio::select! {
            _ = &mut shutdown_rx => {
                break;
            }
            _ = agent_poll.tick(), if agent_spool.is_some() => {
                let Some(dir) = agent_spool.clone() else {
                    continue;
                };
                let path = repo_path.clone();
                let worktrees: Vec<String> =
                    baseline.worktrees.iter().map(|w| w.path.clone()).collect();
                let prev_inputs = baseline.agent_inputs.clone();
                let probe = tokio::task::spawn_blocking(move || {
                    let now = now_ms();
                    let inputs = (spool::fingerprint(&dir), worktrees, now / 60_000);
                    if prev_inputs.as_ref() == Some(&inputs) {
                        return None;
                    }
                    let agents =
                        agents_for_repository(&spool::read_all(&dir), &path, &inputs.1, now);
                    Some((inputs, agents))
                })
                .await;
                if let Ok(Some((inputs, agents))) = probe {
                    baseline.agent_inputs = Some(inputs);
                    if agents != baseline.agents {
                        baseline.agents = agents.clone();
                        let id = seq.fetch_add(1, Ordering::Relaxed) + 1;
                        let _ = tx.send(SseEnvelope {
                            id,
                            event: ObserveEvent::AgentsUpdated {
                                agents,
                                timestamp_ms: now_timestamp_ms(),
                            },
                        });
                    }
                }
            }
            _ = heartbeat.tick() => {
                let id = seq.fetch_add(1, Ordering::Relaxed) + 1;
                let _ = tx.send(SseEnvelope {
                    id,
                    event: ObserveEvent::Heartbeat {
                        timestamp_ms: now_timestamp_ms(),
                    },
                });
            }
            _ = worktree_poll.tick() => {
                // Linked worktree edits happen outside the main checkout directory;
                // probe their status lightly so Remote Watch streams live updates for them.
                let path = repo_path.clone();
                let current_wt = baseline.working_tree.clone();
                let prev_worktrees = baseline.worktrees.clone();
                let prev_linked_fp = baseline.linked_worktree_fingerprint;
                let probe = tokio::task::spawn_blocking(move || {
                    if !repo_may_have_linked_worktrees(&path, &prev_worktrees) {
                        return None;
                    }
                    let next_worktrees = read_observed_worktrees(&path, &current_wt);
                    let next_linked_fp = compute_linked_worktree_fingerprint(&next_worktrees);
                    let linked_changed = next_linked_fp != prev_linked_fp
                        || next_worktrees
                            .iter()
                            .filter(|w| !w.is_current)
                            .ne(prev_worktrees.iter().filter(|w| !w.is_current));
                    if linked_changed {
                        let snapshot = read_local_snapshot(&path, DEFAULT_OBSERVE_COMMIT_LIMIT).ok()?;
                        let head_fp = get_head_fingerprint(&path);
                        let refs_fp = get_refs_fingerprint(&path);
                        let linked_wt_fp = compute_linked_worktree_fingerprint(&snapshot.worktrees);
                        Some(WorktreePollOutcome {
                            snapshot,
                            head_fp,
                            refs_fp,
                            linked_wt_fp,
                        })
                    } else {
                        None
                    }
                })
                .await;
                if let Ok(Some(outcome)) = probe {
                    let snapshot = outcome.snapshot;
                    let deltas = compute_working_tree_deltas(
                        &baseline.working_tree,
                        &snapshot.working_tree,
                    );
                    baseline.working_tree = snapshot.working_tree.clone();
                    baseline.worktrees = snapshot.worktrees.clone();
                    baseline.linked_worktree_fingerprint = outcome.linked_wt_fp;
                    baseline.head_hash = snapshot.head_hash.clone();
                    baseline.current_branch = snapshot.current_branch.clone();
                    baseline.head_fingerprint = outcome.head_fp;
                    baseline.refs_fingerprint = outcome.refs_fp;
                    let id = seq.fetch_add(1, Ordering::Relaxed) + 1;
                    let _ = tx.send(SseEnvelope {
                        id,
                        event: ObserveEvent::GraphUpdated {
                            current_branch: snapshot.current_branch,
                            head_hash: snapshot.head_hash,
                            branches: snapshot.branches,
                            commits: snapshot.commits,
                            working_tree: snapshot.working_tree,
                            worktrees: snapshot.worktrees,
                            deltas,
                            timestamp_ms: now_timestamp_ms(),
                        },
                    });
                }
            }
            maybe_reason = reason_rx.recv() => {
                let Some(first_reason) = maybe_reason else {
                    break;
                };

                let mut graph_hint = first_reason.is_head_change() || first_reason.is_refs_change();
                // Drain any coalesced reasons that arrived together.
                while let Ok(extra) = reason_rx.try_recv() {
                    if extra.is_head_change() || extra.is_refs_change() {
                        graph_hint = true;
                    }
                }

                let path = repo_path.clone();
                let prev_head_fp = baseline.head_fingerprint.clone();
                let prev_refs_fp = baseline.refs_fingerprint.clone();

                let probe = tokio::task::spawn_blocking(move || {
                    let next_head_fp = get_head_fingerprint(&path);
                    let next_refs_fp = get_refs_fingerprint(&path);
                    let head_or_refs_changed = graph_hint
                        || next_head_fp != prev_head_fp
                        || next_refs_fp != prev_refs_fp;

                    if head_or_refs_changed {
                        read_local_snapshot(&path, DEFAULT_OBSERVE_COMMIT_LIMIT).map(|snap| {
                            let linked_wt_fp = compute_linked_worktree_fingerprint(&snap.worktrees);
                            RefreshOutcome::Full {
                                snapshot: Box::new(snap),
                                head_fp: next_head_fp,
                                refs_fp: next_refs_fp,
                                linked_wt_fp,
                            }
                        })
                    } else {
                        read_local_working_tree(&path)
                            .map(|working_tree| RefreshOutcome::WorkingTree {
                                working_tree,
                                head_fp: next_head_fp,
                                refs_fp: next_refs_fp,
                            })
                    }
                })
                .await;

                let Ok(Ok(outcome)) = probe else {
                    continue;
                };

                match outcome {
                    RefreshOutcome::Full {
                        snapshot,
                        head_fp,
                        refs_fp,
                        linked_wt_fp,
                    } => {
                        let snapshot = *snapshot;
                        let deltas = compute_working_tree_deltas(
                            &baseline.working_tree,
                            &snapshot.working_tree,
                        );
                        let graph_changed = snapshot.head_hash != baseline.head_hash
                            || snapshot.current_branch != baseline.current_branch
                            || snapshot.worktrees != baseline.worktrees
                            || linked_wt_fp != baseline.linked_worktree_fingerprint
                            || head_fp != baseline.head_fingerprint
                            || refs_fp != baseline.refs_fingerprint;
                        let wt_changed =
                            !deltas.is_empty() || snapshot.working_tree != baseline.working_tree;

                        baseline.working_tree = snapshot.working_tree.clone();
                        baseline.worktrees = snapshot.worktrees.clone();
                        baseline.linked_worktree_fingerprint = linked_wt_fp;
                        baseline.head_hash = snapshot.head_hash.clone();
                        baseline.current_branch = snapshot.current_branch.clone();
                        baseline.head_fingerprint = head_fp;
                        baseline.refs_fingerprint = refs_fp;

                        if graph_changed {
                            let id = seq.fetch_add(1, Ordering::Relaxed) + 1;
                            let _ = tx.send(SseEnvelope {
                                id,
                                event: ObserveEvent::GraphUpdated {
                                    current_branch: snapshot.current_branch,
                                    head_hash: snapshot.head_hash,
                                    branches: snapshot.branches,
                                    commits: snapshot.commits,
                                    working_tree: snapshot.working_tree,
                                    worktrees: snapshot.worktrees,
                                    deltas,
                                    timestamp_ms: now_timestamp_ms(),
                                },
                            });
                        } else if wt_changed {
                            let id = seq.fetch_add(1, Ordering::Relaxed) + 1;
                            let _ = tx.send(SseEnvelope {
                                id,
                                event: ObserveEvent::WorkingTreeUpdated {
                                    working_tree: snapshot.working_tree,
                                    deltas,
                                    timestamp_ms: now_timestamp_ms(),
                                },
                            });
                        }
                    }
                    RefreshOutcome::WorkingTree { working_tree, head_fp, refs_fp } => {
                        let deltas = compute_working_tree_deltas(&baseline.working_tree, &working_tree);
                        let wt_changed = !deltas.is_empty() || working_tree != baseline.working_tree;

                        baseline.head_fingerprint = head_fp;
                        baseline.refs_fingerprint = refs_fp;

                        if wt_changed {
                            baseline.working_tree = working_tree.clone();
                            for wt in &mut baseline.worktrees {
                                if wt.is_current {
                                    wt.dirty_files = working_tree.files.len();
                                    wt.additions = working_tree.total_additions;
                                    wt.deletions = working_tree.total_deletions;
                                }
                            }
                            let id = seq.fetch_add(1, Ordering::Relaxed) + 1;
                            let _ = tx.send(SseEnvelope {
                                id,
                                event: ObserveEvent::WorkingTreeUpdated {
                                    working_tree,
                                    deltas,
                                    timestamp_ms: now_timestamp_ms(),
                                },
                            });
                        }
                    }
                }
            }
        }
    }
}

enum RefreshOutcome {
    Full {
        snapshot: Box<ObserveSnapshot>,
        head_fp: Option<String>,
        refs_fp: Option<String>,
        linked_wt_fp: u64,
    },
    WorkingTree {
        working_tree: WorkingTreeSnapshot,
        head_fp: Option<String>,
        refs_fp: Option<String>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn git(dir: &Path, args: &[&str]) {
        let status = Command::new("git")
            .current_dir(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "Tester")
            .env("GIT_AUTHOR_EMAIL", "tester@example.com")
            .env("GIT_COMMITTER_NAME", "Tester")
            .env("GIT_COMMITTER_EMAIL", "tester@example.com")
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    }

    #[tokio::test]
    async fn watcher_hub_is_ref_counted_and_stops_when_last_subscriber_drops() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        git(root, &["init", "-b", "main"]);
        std::fs::write(root.join("a.txt"), "hello\n").unwrap();
        git(root, &["add", "."]);
        git(root, &["commit", "-m", "Initial"]);

        let hub = RepoWatcherHub::new(Handle::current(), None);
        assert_eq!(hub.active_watcher_count(), 0);

        let (env1, sub1) = hub
            .subscribe("repo-1".into(), root.to_path_buf())
            .await
            .unwrap();
        assert!(matches!(env1.event, ObserveEvent::Snapshot { .. }));
        assert_eq!(hub.active_watcher_count(), 1);

        let (_env2, sub2) = hub
            .subscribe("repo-1".into(), root.to_path_buf())
            .await
            .unwrap();
        assert_eq!(hub.active_watcher_count(), 1);

        drop(sub1);
        assert_eq!(hub.active_watcher_count(), 1);

        drop(sub2);
        assert_eq!(hub.active_watcher_count(), 0);
    }

    #[tokio::test]
    async fn main_checkout_edit_does_not_emit_spurious_graph_updated_on_worktree_poll() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        git(root, &["init", "-b", "main"]);
        std::fs::write(root.join("a.txt"), "hello\n").unwrap();
        git(root, &["add", "."]);
        git(root, &["commit", "-m", "Initial"]);

        let hub = RepoWatcherHub::new(Handle::current(), None);
        let (_init, mut sub) = hub
            .subscribe("repo-main-only".into(), root.to_path_buf())
            .await
            .unwrap();

        std::fs::write(root.join("a.txt"), "hello\nworld\n").unwrap();

        let first = tokio::time::timeout(Duration::from_secs(3), sub.recv())
            .await
            .expect("should receive WorkingTreeUpdated")
            .unwrap();
        assert!(
            matches!(first.event, ObserveEvent::WorkingTreeUpdated { .. }),
            "expected WorkingTreeUpdated, got {:?}",
            first.event
        );

        // Wait past WORKTREE_POLL_INTERVAL (2.5s) and verify no spurious GraphUpdated arrives.
        let spurious = tokio::time::timeout(Duration::from_millis(3000), sub.recv()).await;
        if let Ok(Ok(env)) = spurious {
            assert!(
                !matches!(env.event, ObserveEvent::GraphUpdated { .. }),
                "unexpected spurious GraphUpdated after main checkout edit: {:?}",
                env.event
            );
        }
    }

    #[tokio::test]
    async fn linked_worktree_same_line_count_edit_triggers_graph_updated() {
        let dir = tempfile::tempdir().unwrap();
        let main_dir = dir.path().join("main");
        let wt_dir = dir.path().join("linked-wt");
        std::fs::create_dir_all(&main_dir).unwrap();
        git(&main_dir, &["init", "-b", "main"]);
        std::fs::write(main_dir.join("a.txt"), "alpha\n").unwrap();
        git(&main_dir, &["add", "."]);
        git(&main_dir, &["commit", "-m", "Initial"]);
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
        // Make `a.txt` already dirty with +1/-1 before subscribing.
        std::fs::write(wt_dir.join("a.txt"), "bravo\n").unwrap();

        let hub = RepoWatcherHub::new(Handle::current(), None);
        let (_init, mut sub) = hub
            .subscribe("repo-linked".into(), main_dir.clone())
            .await
            .unwrap();

        // Replace in-place keeping the exact same line count (+1/-1) and file length.
        std::fs::write(wt_dir.join("a.txt"), "delta\n").unwrap();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let mut saw_graph_updated = false;
        while tokio::time::Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            match tokio::time::timeout(remaining, sub.recv()).await {
                Ok(Ok(env)) if matches!(env.event, ObserveEvent::GraphUpdated { .. }) => {
                    saw_graph_updated = true;
                    break;
                }
                Ok(Ok(_)) => continue,
                _ => break,
            }
        }
        assert!(
            saw_graph_updated,
            "expected GraphUpdated SSE event after in-place same-line-count edit in linked worktree"
        );
    }
}
