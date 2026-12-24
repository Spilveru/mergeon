//! Full end-to-end integration test exercising `mergeon-remote-protocol`,
//! `mergeon-remote-host`, and `mergeon-remote-client` over loopback HTTP + SSE.

use std::fs;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use std::process::Command;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use mergeon_agent::{AgentKind, AgentRecord, AgentState, now_ms, spool};
use mergeon_git_query::DiffOptions;
use mergeon_observe::{
    FileDeltaKind, ObserveConnectionState, ObserveDiffTarget, ObserveEvent, ObserveSource,
    ObserveSourceKind,
};
use mergeon_remote_client::{RemoteHostClient, RemoteObserveSource, pair_with_uri};
use mergeon_remote_host::{HostConfig, start_host};
use mergeon_remote_protocol::{ExposureMode, PROTOCOL_VERSION, SseEnvelope};

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "E2E Tester")
        .env("GIT_AUTHOR_EMAIL", "e2e@example.com")
        .env("GIT_COMMITTER_NAME", "E2E Tester")
        .env("GIT_COMMITTER_EMAIL", "e2e@example.com")
        .status()
        .expect("git must execute");
    assert!(status.success(), "git {args:?} failed");
}

fn agent(session: &str, cwd: &Path, state: AgentState) -> AgentRecord {
    AgentRecord {
        agent: AgentKind::Claude,
        session: session.into(),
        state,
        reason: Some("Permission: Bash".into()),
        cwd: cwd.to_string_lossy().into_owned(),
        terminal: Some("4242-1".into()),
        ts: now_ms(),
    }
}

fn sessions(agents: &[AgentRecord]) -> Vec<&str> {
    agents.iter().map(|a| a.session.as_str()).collect()
}

fn recv_matching<F>(rx: &mpsc::Receiver<SseEnvelope>, timeout: Duration, mut pred: F) -> SseEnvelope
where
    F: FnMut(&SseEnvelope) -> bool,
{
    let deadline = Instant::now() + timeout;
    let mut seen = Vec::new();
    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(remaining) {
            Ok(env) => {
                if pred(&env) {
                    return env;
                }
                seen.push(env);
            }
            Err(_) => break,
        }
    }
    panic!("Timed out waiting for matching SSE event; received: {seen:?}");
}

#[test]
fn full_remote_watch_end_to_end_flow() {
    let tmp = tempfile::tempdir().unwrap();
    let roots_dir = tmp.path().join("workspace");
    let repo_dir = roots_dir.join("demo-repo");
    let extra_repo_dir = tmp.path().join("external-repo");
    let state_dir = tmp.path().join("host-state");

    fs::create_dir_all(&repo_dir).unwrap();
    git(&repo_dir, &["init", "-b", "main"]);
    fs::write(repo_dir.join("hello.txt"), "line 1\nline 2\nline 3\n").unwrap();
    git(&repo_dir, &["add", "."]);
    git(&repo_dir, &["commit", "-m", "Initial commit"]);

    fs::create_dir_all(&extra_repo_dir).unwrap();
    git(&extra_repo_dir, &["init", "-b", "main"]);
    fs::write(extra_repo_dir.join("extra.txt"), "extra\n").unwrap();
    git(&extra_repo_dir, &["add", "."]);
    git(&extra_repo_dir, &["commit", "-m", "Extra init"]);

    // Agent sessions on the host (protocol v3): one in the exposed repo, one in
    // a repo outside the roots and one in a loose folder.
    let agent_spool = tmp.path().join("agent-spool");
    spool::write(
        &agent_spool,
        &agent("e2e-demo", &repo_dir, AgentState::NeedsInput),
    )
    .unwrap();
    spool::write(
        &agent_spool,
        &agent("e2e-external", &extra_repo_dir, AgentState::Working),
    )
    .unwrap();
    spool::write(
        &agent_spool,
        &agent("e2e-loose", tmp.path(), AgentState::Working),
    )
    .unwrap();

    // 1. Start host on 127.0.0.1:0 in RootDirectories mode.
    let host = start_host(HostConfig {
        bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        advertise_host: "127.0.0.1".to_string(),
        host_id: "host-e2e-1".to_string(),
        label: "E2E Dev Box".to_string(),
        exposure_mode: ExposureMode::RootDirectories {
            roots: vec![roots_dir.to_string_lossy().to_string()],
            max_depth: 2,
        },
        state_dir,
        mergeon_settings_path: None,
        allow_non_tailscale_for_tests: false,
        agent_spool: Some(agent_spool.clone()),
    })
    .unwrap();

    // 2. Pair via `mergeon://pair?...` URI.
    let pairing_uri = host.create_pairing_uri(300).unwrap();
    let uri_str = pairing_uri.to_uri_string();
    assert!(uri_str.starts_with("mergeon://pair?"));

    let creds = pair_with_uri(&uri_str, "Test Laptop").unwrap();
    assert_eq!(creds.host_id, "host-e2e-1");
    assert_eq!(creds.label, "E2E Dev Box");
    assert!(!creds.allows_browse);

    // One-time pairing code cannot be reused.
    assert!(pair_with_uri(&uri_str, "Second Client").is_err());

    let client = RemoteHostClient::new(creds.clone()).unwrap();

    // 3. Health & repo catalog.
    let health = client.health().unwrap();
    assert_eq!(health.protocol_version, PROTOCOL_VERSION);
    assert_eq!(health.host_id, "host-e2e-1");
    assert!(!health.allows_browse);

    let repo_list = client.list_repos().unwrap();
    assert_eq!(repo_list.repos.len(), 1);
    let repo = &repo_list.repos[0];
    assert_eq!(repo.name, "demo-repo");
    assert_eq!(repo.current_branch, "main");
    assert!(!repo.is_dirty);
    assert_eq!(repo.last_commit_message.as_deref(), Some("Initial commit"));

    // Browse is forbidden while in RootDirectories mode.
    assert!(
        client
            .browse_path(&extra_repo_dir.to_string_lossy())
            .is_err()
    );

    // 4. ObserveSource snapshot.
    let source = RemoteObserveSource::new(client.clone(), &repo.id);
    assert_eq!(
        source.source_kind(),
        ObserveSourceKind::Remote {
            host_id: "host-e2e-1".into(),
            host_label: "E2E Dev Box".into(),
        }
    );

    let initial_snap = source.snapshot(20).unwrap();
    assert_eq!(initial_snap.current_branch, "main");
    assert_eq!(initial_snap.commits.len(), 1);
    assert!(initial_snap.working_tree.is_clean());
    // Only the exposed repository's session, without the host's terminal id.
    assert_eq!(sessions(&initial_snap.agents), ["e2e-demo"]);
    assert_eq!(initial_snap.agents[0].state, AgentState::NeedsInput);
    assert_eq!(initial_snap.agents[0].terminal, None);

    // 5. Subscribe to live SSE events.
    let (event_tx, event_rx) = mpsc::channel::<SseEnvelope>();
    let (state_tx, state_rx) = mpsc::channel::<ObserveConnectionState>();
    let subscription = source.subscribe_events(
        move |env| {
            let _ = event_tx.send(env);
        },
        move |st| {
            let _ = state_tx.send(st);
        },
    );

    // Wait for Live connection state and initial Snapshot event.
    let mut saw_live = false;
    let state_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < state_deadline {
        if let Ok(st) = state_rx.recv_timeout(Duration::from_millis(200))
            && matches!(st, ObserveConnectionState::Live { .. })
        {
            saw_live = true;
            break;
        }
    }
    assert!(saw_live, "Expected Live connection state");

    let first_env = recv_matching(&event_rx, Duration::from_secs(5), |env| {
        matches!(env.event, ObserveEvent::Snapshot { .. })
    });
    assert!(first_env.id >= 1);
    let ObserveEvent::Snapshot { snapshot } = &first_env.event else {
        unreachable!()
    };
    assert_eq!(sessions(&snapshot.agents), ["e2e-demo"]);

    // A new session in the repository streams as AgentsUpdated; one outside
    // it does not.
    spool::write(
        &agent_spool,
        &agent("e2e-loose-2", tmp.path(), AgentState::NeedsInput),
    )
    .unwrap();
    spool::write(
        &agent_spool,
        &agent("e2e-live", &repo_dir, AgentState::Working),
    )
    .unwrap();
    let agents_env = recv_matching(&event_rx, Duration::from_secs(5), |env| {
        matches!(env.event, ObserveEvent::AgentsUpdated { .. })
    });
    let ObserveEvent::AgentsUpdated { agents, .. } = &agents_env.event else {
        unreachable!()
    };
    assert_eq!(sessions(agents), ["e2e-demo", "e2e-live"]);

    // 6. Modify a tracked file and assert WorkingTreeUpdated arrives with accurate +N/-N deltas.
    fs::write(
        repo_dir.join("hello.txt"),
        "line 1\nline 2 edited\nline 3\nline 4 added\nline 5 added\n",
    )
    .unwrap();

    let wt_env = recv_matching(&event_rx, Duration::from_secs(8), |env| {
        matches!(
            &env.event,
            ObserveEvent::WorkingTreeUpdated { deltas, .. }
                if deltas.iter().any(|d| d.path == "hello.txt")
        )
    });

    match wt_env.event {
        ObserveEvent::WorkingTreeUpdated {
            working_tree,
            deltas,
            ..
        } => {
            let delta = deltas.iter().find(|d| d.path == "hello.txt").unwrap();
            assert_eq!(delta.kind, FileDeltaKind::Modified);
            assert_eq!(delta.additions, 3);
            assert_eq!(delta.deletions, 1);
            assert_eq!(delta.delta_additions, 3);
            assert_eq!(delta.delta_deletions, 1);
            assert_eq!(working_tree.total_additions, 3);
            assert_eq!(working_tree.total_deletions, 1);
        }
        other => panic!("Unexpected event: {other:?}"),
    }

    // Fetch working-tree diff over remote API.
    let wt_diff = source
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
    assert!(wt_diff.diff.contains("line 2 edited"));
    assert!(wt_diff.diff.contains("line 5 added"));

    // 7. Commit the change and assert GraphUpdated arrives with the new commit.
    git(&repo_dir, &["add", "hello.txt"]);
    git(&repo_dir, &["commit", "-m", "Edit hello.txt remotely"]);

    let graph_env = recv_matching(&event_rx, Duration::from_secs(8), |env| {
        matches!(
            &env.event,
            ObserveEvent::GraphUpdated { commits, .. }
                if commits.iter().any(|c| c.message == "Edit hello.txt remotely")
        )
    });

    let new_commit_sha = match graph_env.event {
        ObserveEvent::GraphUpdated {
            commits,
            working_tree,
            ..
        } => {
            assert!(working_tree.is_clean());
            commits
                .iter()
                .find(|c| c.message == "Edit hello.txt remotely")
                .unwrap()
                .full_hash
                .clone()
        }
        other => panic!("Unexpected event: {other:?}"),
    };

    // 8. Fetch commit files and commit diff via RemoteObserveSource.
    let commit_files = source.commit_files(&new_commit_sha).unwrap();
    assert_eq!(commit_files.len(), 1);
    assert_eq!(commit_files[0].path, "hello.txt");

    let commit_diff = source
        .file_diff(
            &ObserveDiffTarget::CommitFile {
                commit_hash: new_commit_sha,
                path: "hello.txt".into(),
            },
            &DiffOptions::default(),
        )
        .unwrap();
    assert!(commit_diff.diff.contains("line 4 added"));

    // 8b. Create a linked worktree with both committed + uncommitted changes and
    // verify remote worktree inspection + live net branch diff work end-to-end.
    let linked_wt_dir = tmp.path().join("linked-agent-wt");
    git(
        &repo_dir,
        &[
            "worktree",
            "add",
            "-b",
            "feature/remote-agent",
            linked_wt_dir.to_str().unwrap(),
        ],
    );
    std::fs::write(linked_wt_dir.join("agent.rs"), "pub fn run() {}\n").unwrap();
    git(&linked_wt_dir, &["add", "agent.rs"]);
    git(&linked_wt_dir, &["commit", "-m", "Agent adds runner"]);
    std::fs::write(
        linked_wt_dir.join("hello.txt"),
        "line 1\nline 2 edited\nline 3\nline 4 added\nline 5 added\nagent live edit\n",
    )
    .unwrap();
    std::fs::write(linked_wt_dir.join("notes.md"), "draft\n").unwrap();

    let wt_snap = source.snapshot(20).unwrap();
    let linked_wt = wt_snap
        .worktrees
        .iter()
        .find(|w| !w.is_current)
        .expect("linked worktree should appear in remote snapshot");
    assert_eq!(linked_wt.branch.as_deref(), Some("feature/remote-agent"));

    let remote_wt_tree = source.worktree_working_tree(&linked_wt.path).unwrap();
    let wt_paths: Vec<&str> = remote_wt_tree
        .files
        .iter()
        .map(|f| f.path.as_str())
        .collect();
    assert!(wt_paths.contains(&"hello.txt"));
    assert!(wt_paths.contains(&"notes.md"));

    let remote_wt_file_diff = source
        .file_diff(
            &ObserveDiffTarget::WorkingTree {
                path: "hello.txt".into(),
                staged: false,
                untracked: false,
                worktree: Some(linked_wt.path.clone()),
            },
            &DiffOptions::default(),
        )
        .unwrap();
    assert!(remote_wt_file_diff.diff.contains("+agent live edit"));

    let remote_net = source
        .branch_net_diff(Some("main"), Some(&linked_wt.path))
        .unwrap();
    assert_eq!(remote_net.base_ref, "main");
    assert_eq!(remote_net.commits_ahead, 1);
    let net_paths: Vec<&str> = remote_net.files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(net_paths, vec!["agent.rs", "hello.txt", "notes.md"]);

    let remote_net_diff = source
        .file_diff(
            &ObserveDiffTarget::BranchNetFile {
                base_ref: "main".into(),
                path: "agent.rs".into(),
                untracked: false,
                worktree: Some(linked_wt.path.clone()),
            },
            &DiffOptions::default(),
        )
        .unwrap();
    assert!(remote_net_diff.diff.contains("+pub fn run() {}"));

    // Unregistered worktree path must be rejected remotely.
    assert!(
        source
            .worktree_working_tree(&extra_repo_dir.to_string_lossy())
            .is_err()
    );

    // Invalid/nonexistent baseRef must be rejected remotely with an error.
    assert!(
        source
            .branch_net_diff(Some("does-not-exist"), Some(&linked_wt.path))
            .is_err()
    );
    assert!(
        source
            .branch_net_diff(Some("main..HEAD"), Some(&linked_wt.path))
            .is_err()
    );

    // Security: `.git/config` and symlinks pointing outside the worktree must be rejected via HTTP.
    assert!(
        source
            .file_diff(
                &ObserveDiffTarget::BranchNetFile {
                    base_ref: "main".into(),
                    path: ".git/config".into(),
                    untracked: true,
                    worktree: Some(linked_wt.path.clone()),
                },
                &DiffOptions::default(),
            )
            .is_err()
    );
    #[cfg(unix)]
    {
        let host_secret = tmp.path().join("host-private.txt");
        fs::write(&host_secret, "HOST_PRIVATE_SECRET\n").unwrap();
        std::os::unix::fs::symlink(&host_secret, linked_wt_dir.join("leak.txt")).unwrap();
        assert!(
            source
                .file_diff(
                    &ObserveDiffTarget::BranchNetFile {
                        base_ref: "main".into(),
                        path: "leak.txt".into(),
                        untracked: true,
                        worktree: Some(linked_wt.path.clone()),
                    },
                    &DiffOptions::default(),
                )
                .is_err()
        );
        assert!(
            source
                .file_diff(
                    &ObserveDiffTarget::WorkingTree {
                        path: "leak.txt".into(),
                        staged: false,
                        untracked: true,
                        worktree: Some(linked_wt.path.clone()),
                    },
                    &DiffOptions::default(),
                )
                .is_err()
        );
    }

    // 9. Switch host to BrowseAll and verify dynamic repo browsing works.
    host.set_exposure_mode(ExposureMode::BrowseAll);
    let browsed = client
        .browse_path(&extra_repo_dir.to_string_lossy())
        .unwrap();
    assert_eq!(browsed.repo.name, "external-repo");
    let extra_snap = client.snapshot(&browsed.repo.id, 10).unwrap();
    assert_eq!(extra_snap.commits[0].message, "Extra init");
    // Once exposed, its session shows up too.
    assert_eq!(sessions(&extra_snap.agents), ["e2e-external"]);

    // 10. Renew session token and verify requests continue working with rotated token.
    let old_token = client.credentials().access_token;
    let renewed = client.renew().unwrap();
    assert_ne!(renewed.access_token, old_token);
    assert_eq!(client.credentials().access_token, renewed.access_token);
    assert!(client.list_repos().is_ok());

    // 11. Stop SSE subscription, revoke session, and assert 401 afterwards.
    drop(subscription);
    assert_eq!(host.list_sessions().len(), 1);
    assert!(host.revoke_session(&creds.session_id).unwrap());
    assert!(host.list_sessions().is_empty());

    let revoked_err = client.list_repos().unwrap_err().to_string();
    assert!(
        revoked_err.contains("401"),
        "Expected 401 after session revocation, got: {revoked_err}"
    );

    host.shutdown();
}
