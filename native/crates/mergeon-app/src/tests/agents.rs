//! Estado de los agentes de los terminales: el spool de los hooks de Claude
//! Code, los estados que reporta el panel (Codex), lo visto y las
//! notificaciones con la ventana sin foco.

use gpui_kit::TestAppContext;
use mergeon_agent::{AgentKind, AgentRecord, AgentState, spool, terminal_id};

use super::support::{TestApp, TestRepo};
use crate::AppEvent;
use crate::agents::TerminalRequest;

fn record(session: &str, state: AgentState, terminal: &str, cwd: &str, ts: u64) -> AgentRecord {
    AgentRecord {
        agent: AgentKind::Claude,
        session: session.into(),
        state,
        reason: (state == AgentState::NeedsInput).then(|| "Permission: Bash".into()),
        cwd: cwd.into(),
        terminal: Some(terminal.into()),
        ts,
    }
}

fn start(app: &TestApp, dir: &std::path::Path, cx: &mut TestAppContext) {
    cx.update(|cx| cx.set_app_identity("io.github.spilveru.Mergeon", "Mergeon"));
    app.model.update(cx, |model, cx| {
        model.start_agent_spool(dir.to_path_buf(), None, cx)
    });
}

#[gpui_kit::test]
async fn the_spool_feeds_the_status_of_this_process_terminals(cx: &mut TestAppContext) {
    let app = TestApp::new(cx);
    let dir = tempfile::tempdir().unwrap();
    let own = terminal_id(901);
    spool::write(
        dir.path(),
        &record("mine", AgentState::Working, &own, "/r", 1),
    )
    .unwrap();
    // Una pestaña de otra instancia de la app (reciente, así que no se
    // limpia al arrancar): no es nuestra.
    spool::write(
        dir.path(),
        &record(
            "theirs",
            AgentState::NeedsInput,
            "1-1",
            "/r",
            mergeon_agent::now_ms(),
        ),
    )
    .unwrap();
    start(&app, dir.path(), cx);

    let statuses = app.model.read_with(cx, |model, _| model.agent_statuses());
    assert_eq!(statuses.len(), 1, "{statuses:?}");
    assert_eq!(statuses[0].record.session, "mine");
    assert!(!statuses[0].unseen, "trabajar no pide atención");

    // El hook escribe un estado nuevo; la app lo lee al sondear.
    spool::write(
        dir.path(),
        &record("mine", AgentState::NeedsInput, &own, "/r", 3),
    )
    .unwrap();
    app.model
        .update(cx, |model, cx| model.reload_agent_spool(cx));
    let status = app
        .model
        .read_with(cx, |model, _| model.agent_for_terminal(&own))
        .unwrap();
    assert_eq!(status.record.state, AgentState::NeedsInput);
    assert!(status.unseen);

    // Mirar la pestaña lo deja visto; un estado nuevo vuelve a avisar.
    app.model
        .update(cx, |model, cx| model.mark_agent_terminal_seen(&own, cx));
    assert!(
        !app.model
            .read_with(cx, |model, _| model.agent_for_terminal(&own))
            .unwrap()
            .unseen
    );
    spool::write(
        dir.path(),
        &record("mine", AgentState::Finished, &own, "/r", 4),
    )
    .unwrap();
    app.model
        .update(cx, |model, cx| model.reload_agent_spool(cx));
    assert!(
        app.model
            .read_with(cx, |model, _| model.agent_for_terminal(&own))
            .unwrap()
            .unseen
    );

    // Cerrar la pestaña borra sus sesiones, también del spool.
    app.model
        .update(cx, |model, cx| model.end_agent_terminal(&own, cx));
    assert!(
        app.model
            .read_with(cx, |model, _| model.agent_statuses())
            .is_empty()
    );
    assert!(spool::read(dir.path(), "mine").is_none());
    assert!(spool::read(dir.path(), "theirs").is_some());
}

#[gpui_kit::test]
async fn codex_reports_and_repository_attention(cx: &mut TestAppContext) {
    let app = TestApp::new(cx);
    let repo = TestRepo::new();
    app.open(&repo, cx).await;
    let dir = tempfile::tempdir().unwrap();
    start(&app, dir.path(), cx);
    let repo_path = repo.path_string();
    let working = terminal_id(902);
    let waiting = terminal_id(903);
    app.model.update(cx, |model, cx| {
        model.report_agent(
            record(
                "a",
                AgentState::Working,
                &working,
                &format!("{repo_path}/src"),
                1,
            ),
            cx,
        );
        let mut codex = record("codex-b", AgentState::NeedsInput, &waiting, &repo_path, 2);
        codex.agent = AgentKind::Codex;
        model.report_agent(codex, cx);
    });

    let attention = app
        .model
        .read_with(cx, |model, _| {
            model.agent_attention_for_repository(&repo_path)
        })
        .unwrap();
    assert_eq!(attention.record.session, "codex-b", "lo más urgente gana");
    assert!(
        app.model
            .read_with(cx, |model, _| model.agent_attention_for_repository("/otro"))
            .is_none()
    );
    assert_eq!(
        app.model
            .read_with(cx, |model, _| model.agent_statuses())
            .len(),
        2
    );
}

#[gpui_kit::test]
async fn attention_without_focus_posts_a_system_notification(cx: &mut TestAppContext) {
    let app = TestApp::new(cx);
    let dir = tempfile::tempdir().unwrap();
    start(&app, dir.path(), cx);
    let own = terminal_id(904);

    app.model
        .update(cx, |model, cx| model.set_window_focused(false, cx));
    app.model.update(cx, |model, cx| {
        model.report_agent(record("n", AgentState::Working, &own, "/w/app", 1), cx);
        model.report_agent(record("n", AgentState::NeedsInput, &own, "/w/app", 2), cx);
    });
    let shown = cx.shown_system_notifications();
    assert_eq!(shown.len(), 1, "trabajar no notifica: {shown:?}");
    assert_eq!(shown[0].title.as_ref(), "Claude Code needs your input");
    assert_eq!(shown[0].body.as_ref(), "app: Permission: Bash");

    // Con la ventana enfocada, no.
    app.model.update(cx, |model, cx| {
        model.set_window_focused(true, cx);
        model.report_agent(record("n", AgentState::Finished, &own, "/w/app", 3), cx);
    });
    assert_eq!(cx.shown_system_notifications().len(), 1);
}

#[gpui_kit::test]
async fn terminal_requests_open_the_panel_and_queue_tabs(cx: &mut TestAppContext) {
    let app = TestApp::new(cx);
    let repo = TestRepo::new();
    app.open(&repo, cx).await;
    let path = repo.path_string();

    app.model.update(cx, |model, cx| {
        assert!(!model.terminal_open(&path));
        model.request_agent_terminal(AgentKind::Claude, cx);
        model.request_terminal(&path, Some(format!("{path}-feature")), None, cx);
    });
    app.model.update(cx, |model, _| {
        assert!(
            model.terminal_open(&path),
            "pedir una pestaña abre el panel"
        );
        assert_eq!(model.terminal_request_count(), 2);
        assert_eq!(
            model.take_terminal_requests(&path),
            vec![
                TerminalRequest::Open {
                    cwd: None,
                    agent: Some(AgentKind::Claude)
                },
                TerminalRequest::Open {
                    cwd: Some(format!("{path}-feature")),
                    agent: None
                },
            ]
        );
        assert!(model.take_terminal_requests(&path).is_empty());
    });
}

/// Un agente en un worktree hermano (`/code/shop-feature` no está dentro de
/// `/code/shop`) cuenta para el repositorio de su panel; al terminar el turno
/// se relee el repositorio y se avisa a las vistas.
#[gpui_kit::test]
async fn sibling_worktree_agents_count_for_their_panel_repository(cx: &mut TestAppContext) {
    let app = TestApp::new(cx);
    let repo = TestRepo::new();
    let repo_id = app.open(&repo, cx).await;
    let dir = tempfile::tempdir().unwrap();
    start(&app, dir.path(), cx);
    let path = repo.path_string();
    let worktree = format!("{path}-feature");
    let terminal = terminal_id(905);

    app.model.update(cx, |model, cx| {
        model.register_agent_terminal(&terminal, &path);
        model.report_agent(
            record("w", AgentState::Working, &terminal, &worktree, 1),
            cx,
        );
    });
    let attention = app
        .model
        .read_with(cx, |model, _| model.agent_attention_for_repository(&path))
        .expect("el agente del worktree cuenta para el repositorio");
    assert_eq!(attention.record.session, "w");

    let marks = app.model.read_with(cx, |model, _| {
        model.agent_attention_for_worktrees(&[path.clone(), worktree.clone()])
    });
    assert_eq!(marks.len(), 1);
    assert!(marks.contains_key(&worktree));

    app.model.update(cx, |model, cx| {
        model.report_agent(
            record("w", AgentState::Finished, &terminal, &worktree, 2),
            cx,
        );
    });
    cx.run_until_parked();
    assert!(
        app.events().iter().any(|event| matches!(
            event,
            AppEvent::AgentTurnEnded { repo_id: id, cwd } if *id == repo_id && *cwd == worktree
        )),
        "{:?}",
        app.events()
    );
}

#[gpui_kit::test]
async fn going_to_the_waiting_agent_selects_its_repository_and_tab(cx: &mut TestAppContext) {
    let app = TestApp::new(cx);
    let first = TestRepo::new();
    let second = TestRepo::new();
    app.open(&first, cx).await;
    app.open(&second, cx).await;
    let dir = tempfile::tempdir().unwrap();
    start(&app, dir.path(), cx);
    let first_path = first.path_string();
    let waiting = terminal_id(906);
    let working = terminal_id(907);

    assert!(
        !app.model
            .update(cx, |model, cx| model.focus_waiting_agent(cx))
    );
    app.model.update(cx, |model, cx| {
        model.register_agent_terminal(&waiting, &first_path);
        model.register_agent_terminal(&working, &second.path_string());
        model.report_agent(
            record("a", AgentState::NeedsInput, &waiting, &first_path, 1),
            cx,
        );
        model.report_agent(
            record("b", AgentState::Working, &working, &second.path_string(), 2),
            cx,
        );
    });
    let status = app
        .model
        .read_with(cx, |model, _| model.waiting_agent())
        .unwrap();
    assert_eq!(status.record.session, "a", "trabajar no es esperar");

    assert!(
        app.model
            .update(cx, |model, cx| model.focus_waiting_agent(cx))
    );
    app.model.update(cx, |model, _| {
        assert_eq!(
            model.active_repository().map(|repo| repo.path.clone()),
            Some(first_path.clone())
        );
        assert!(model.terminal_open(&first_path));
        assert_eq!(
            model.take_terminal_requests(&first_path),
            vec![TerminalRequest::Focus {
                terminal: waiting.clone()
            }]
        );
    });
}

#[gpui_kit::test]
async fn global_claude_hooks_install_after_confirming_and_uninstall(cx: &mut TestAppContext) {
    let app = TestApp::new(cx);
    let home = tempfile::tempdir().unwrap();
    let settings = home.path().join(".claude").join("settings.json");
    std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
    std::fs::write(&settings, r#"{"model":"opus"}"#).unwrap();
    let launch = home.path().join("launch-settings.json");
    app.model.update(cx, |model, cx| {
        model.set_claude_user_settings(Some(settings.clone()));
        model.start_agent_spool(home.path().join("spool"), Some(launch.clone()), cx);
    });
    assert!(
        !app.model
            .read_with(cx, |model, _| model.global_claude_hooks_installed())
    );

    // Cancelar no toca nada.
    app.host.answer_confirm(false);
    app.model
        .update(cx, |model, cx| model.install_global_claude_hooks(cx))
        .await;
    assert_eq!(app.host.confirms().len(), 1);
    assert_eq!(
        std::fs::read_to_string(&settings).unwrap(),
        r#"{"model":"opus"}"#
    );

    app.host.answer_confirm(true);
    app.model
        .update(cx, |model, cx| model.install_global_claude_hooks(cx))
        .await;
    cx.run_until_parked();
    let text = std::fs::read_to_string(&settings).unwrap();
    assert!(text.contains("--agent-hook"), "{text}");
    assert!(
        text.contains("MERGEON_AGENT_SPOOL"),
        "solo dentro de Mergeon: {text}"
    );
    assert!(text.contains("opus"));
    app.model.read_with(cx, |model, _| {
        assert!(model.global_claude_hooks_installed());
        // Con los globales, la pestaña «Claude Code» no repite los hooks.
        assert_eq!(model.claude_settings_path(), None);
    });

    app.model
        .update(cx, |model, cx| model.uninstall_global_claude_hooks(cx))
        .await;
    cx.run_until_parked();
    let text = std::fs::read_to_string(&settings).unwrap();
    assert!(!text.contains("--agent-hook"), "{text}");
    app.model.read_with(cx, |model, _| {
        assert!(!model.global_claude_hooks_installed());
        assert_eq!(model.claude_settings_path(), Some(launch.as_path()));
    });
}

#[gpui_kit::test]
async fn remote_tabs_follow_the_host_agents_and_notify_without_focus(cx: &mut TestAppContext) {
    let app = TestApp::new(cx);
    cx.update(|cx| cx.set_app_identity("io.github.spilveru.Mergeon", "Mergeon"));
    app.model.update(cx, |model, cx| {
        model.open_remote_repository(
            "host-1",
            mergeon_remote_protocol::RemoteRepoDescriptor {
                id: "repo-1".into(),
                name: "api".into(),
                path: "/srv/api".into(),
                current_branch: "main".into(),
                is_dirty: false,
                last_commit_message: None,
                last_commit_date: None,
                additions: 0,
                deletions: 0,
            },
            cx,
        );
        model.set_window_focused(false, cx);
    });
    let tab_id = crate::OpenRemoteRepoTab::make_id("host-1", "repo-1");
    let remote = |session: &str, state: AgentState, ts: u64| AgentRecord {
        terminal: None,
        ..record(session, state, "", "/srv/api", ts)
    };

    app.model.update(cx, |model, cx| {
        model.update_remote_tab_agents(&tab_id, vec![remote("r", AgentState::Working, 1)], cx);
    });
    let mark = app
        .model
        .read_with(cx, |model, _| model.open_remote_tabs()[0].agent_mark());
    assert_eq!(mark.map(|m| m.state), Some(AgentState::Working));
    assert!(cx.shown_system_notifications().is_empty());

    // Pedir permiso avisa una vez (repetir el mismo estado, no).
    for _ in 0..2 {
        app.model.update(cx, |model, cx| {
            model.update_remote_tab_agents(
                &tab_id,
                vec![remote("r", AgentState::NeedsInput, 2)],
                cx,
            );
        });
    }
    let shown = cx.shown_system_notifications();
    assert_eq!(shown.len(), 1, "{shown:?}");
    assert_eq!(shown[0].title.as_ref(), "Claude Code needs your input");
    assert_eq!(shown[0].body.as_ref(), "api (host-1): Permission: Bash");

    // Un host v2 no manda agentes: la marca se va.
    app.model.update(cx, |model, cx| {
        model.update_remote_tab_agents(&tab_id, Vec::new(), cx);
    });
    let mark = app
        .model
        .read_with(cx, |model, _| model.open_remote_tabs()[0].agent_mark());
    assert_eq!(mark, None);
}
