//! Estado de los agentes de los terminales: el spool de los hooks de Claude
//! Code, los estados que reporta el panel (Codex), lo visto y las
//! notificaciones con la ventana sin foco.

use gpui_kit::TestAppContext;
use mergeon_agent::{AgentKind, AgentRecord, AgentState, spool, terminal_id};

use super::support::{TestApp, TestRepo};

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
