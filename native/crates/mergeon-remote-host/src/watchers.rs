//! On-demand, reference-counted per-repository live watchers producing SSE envelopes.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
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

const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(20);
const WORKTREE_POLL_INTERVAL: Duration = Duration::from_millis(2500);
const WATCH_DEBOUNCE: Duration = Duration::from_millis(120);
const WATCH_POLL_INTERVAL: Duration = Duration::from_millis(750);
const BROADCAST_CAPACITY: usize = 64;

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
        let snap = tokio::task::spawn_blocking(move || {
            read_local_snapshot(&path, DEFAULT_OBSERVE_COMMIT_LIMIT)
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
    pub fn new(runtime: Handle) -> Arc<Self> {
        Arc::new(Self {
            runtime,
            active: Mutex::new(HashMap::new()),
        })
    }

    /// Subscribes to live events for `(repo_id, repo_path)` and returns the
    /// initial [`SseEnvelope`] (`ObserveEvent::Snapshot`) plus the live [`RepoSubscription`].
    pub async fn subscribe(
        self: &Arc<Self>,
        repo_id: String,
        repo_path: PathBuf,
    ) -> Result<(SseEnvelope, RepoSubscription)> {
        let path_for_snap = repo_path.clone();
        let initial_snapshot = tokio::task::spawn_blocking(move || {
            read_local_snapshot(&path_for_snap, DEFAULT_OBSERVE_COMMIT_LIMIT)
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

                let initial_state = WatchBaseline::from_snapshot(&repo_path, &initial_snapshot);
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
    head_hash: Option<String>,
    current_branch: String,
    head_fingerprint: Option<String>,
    refs_fingerprint: Option<String>,
}

impl WatchBaseline {
    fn from_snapshot(repo_path: &Path, snapshot: &ObserveSnapshot) -> Self {
        Self {
            working_tree: snapshot.working_tree.clone(),
            worktrees: snapshot.worktrees.clone(),
            head_hash: snapshot.head_hash.clone(),
            current_branch: snapshot.current_branch.clone(),
            head_fingerprint: get_head_fingerprint(repo_path),
            refs_fingerprint: get_refs_fingerprint(repo_path),
        }
    }
}

async fn run_repo_watch_loop(
    repo_path: PathBuf,
    mut baseline: WatchBaseline,
    mut reason_rx: mpsc::UnboundedReceiver<WatchReason>,
    mut shutdown_rx: oneshot::Receiver<()>,
    tx: broadcast::Sender<SseEnvelope>,
    seq: Arc<AtomicU64>,
) {
    let mut heartbeat = tokio::time::interval(HEARTBEAT_INTERVAL);
    // Skip the immediate first tick so we don't spam a heartbeat right after Snapshot.
    heartbeat.tick().await;
    let mut worktree_poll = tokio::time::interval(WORKTREE_POLL_INTERVAL);
    worktree_poll.tick().await;

    loop {
        tokio::select! {
            _ = &mut shutdown_rx => {
                break;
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
                let probe = tokio::task::spawn_blocking(move || {
                    let next_worktrees = read_observed_worktrees(&path, &current_wt);
                    if next_worktrees != prev_worktrees {
                        read_local_snapshot(&path, DEFAULT_OBSERVE_COMMIT_LIMIT).ok()
                    } else {
                        None
                    }
                })
                .await;
                if let Ok(Some(snapshot)) = probe {
                    let deltas = compute_working_tree_deltas(
                        &baseline.working_tree,
                        &snapshot.working_tree,
                    );
                    baseline.working_tree = snapshot.working_tree.clone();
                    baseline.worktrees = snapshot.worktrees.clone();
                    baseline.head_hash = snapshot.head_hash.clone();
                    baseline.current_branch = snapshot.current_branch.clone();
                    baseline.head_fingerprint = get_head_fingerprint(&repo_path);
                    baseline.refs_fingerprint = get_refs_fingerprint(&repo_path);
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
                        read_local_snapshot(&path, DEFAULT_OBSERVE_COMMIT_LIMIT)
                            .map(|snap| RefreshOutcome::Full {
                                snapshot: Box::new(snap),
                                head_fp: next_head_fp,
                                refs_fp: next_refs_fp,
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
                    RefreshOutcome::Full { snapshot, head_fp, refs_fp } => {
                        let snapshot = *snapshot;
                        let deltas = compute_working_tree_deltas(
                            &baseline.working_tree,
                            &snapshot.working_tree,
                        );
                        let graph_changed = snapshot.head_hash != baseline.head_hash
                            || snapshot.current_branch != baseline.current_branch
                            || snapshot.worktrees != baseline.worktrees
                            || head_fp != baseline.head_fingerprint
                            || refs_fp != baseline.refs_fingerprint;
                        let wt_changed =
                            !deltas.is_empty() || snapshot.working_tree != baseline.working_tree;

                        baseline.working_tree = snapshot.working_tree.clone();
                        baseline.worktrees = snapshot.worktrees.clone();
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

        let hub = RepoWatcherHub::new(Handle::current());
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
}
