//! El panel en una ventana sin pantalla, con un shell de verdad: el texto
//! llega por la vía de entrada de la plataforma y Ctrl+W, que en la app
//! cierra el documento, es del terminal cuando tiene el foco.
#![cfg(unix)]

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, Entity, KeyBinding, TestAppContext, WindowOptions, actions};
use mergeon_view_terminal::mergeon_agent::{AgentKind, AgentState};
use mergeon_view_terminal::{
    AgentEnv, KEY_CONTEXT, Launch, SendKeystroke, TabAgentStatus, TerminalPanel, TerminalPanelEvent,
};

actions!(terminal_panel_test, [CloseDocument]);

fn screen(panel: &Entity<TerminalPanel>, cx: &mut TestAppContext) -> String {
    cx.update(|cx| {
        let view = panel.read(cx).active_view().expect("una pestaña").read(cx);
        let terminal = view.terminal().expect("terminal");
        let lines = terminal.size().lines as usize;
        (0..lines)
            .map(|line| terminal.line_text(line))
            .collect::<Vec<_>>()
            .join("\n")
    })
}

fn wait_for_screen(
    panel: &Entity<TerminalPanel>,
    cx: &mut TestAppContext,
    what: &str,
    mut condition: impl FnMut(&str) -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        cx.run_until_parked();
        let text = screen(panel, cx);
        if condition(&text) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "no llegó {what}; pantalla:\n{text}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[gpui_kit::test]
async fn typed_text_and_control_keys_reach_the_shell(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let dir = tempfile::tempdir().unwrap();
    let closed = Rc::new(Cell::new(false));

    let (window, panel) = cx.update(|cx| {
        mergeon_ui::init(cx);
        mergeon_view_terminal::init(cx);
        // Como la app: el atajo global y, en el terminal, su paso a la PTY.
        cx.bind_keys([
            KeyBinding::new("ctrl-w", CloseDocument, None),
            KeyBinding::new("ctrl-w", SendKeystroke("ctrl-w".into()), Some(KEY_CONTEXT)),
        ]);
        let closed = closed.clone();
        cx.on_action(move |_: &CloseDocument, _| closed.set(true));
        let path = dir.path().to_path_buf();
        let (window, panel) = gpui_kit::open_window(WindowOptions::default(), cx, move |_, cx| {
            cx.new(|cx| {
                let mut panel = TerminalPanel::new(path, None, Vec::new(), cx);
                panel.set_shell(Some("/bin/sh".into()), Vec::new());
                panel
            })
        })
        .expect("ventana de prueba");
        (window, panel)
    });
    window
        .update(cx, |_, window, cx| {
            panel.update(cx, |panel, cx| panel.ensure_tab(window, cx));
        })
        .unwrap();
    wait_for_screen(&panel, cx, "el prompt", |text| text.contains('$'));

    window
        .update(cx, |_, window, cx| {
            window.input("echo uno dos", cx);
            // El tty borra la palabra con ^W (modo canónico del shell).
            window.press("ctrl-w", cx);
            window.input("tres", cx);
            window.press("enter", cx);
        })
        .unwrap();
    wait_for_screen(&panel, cx, "la salida", |text| {
        text.lines().any(|line| line.trim_end() == "uno tres")
    });
    assert!(!closed.get(), "Ctrl+W no debe llegar al atajo de la app");

    // Cerrar la única pestaña (sin nada en primer plano) vacía el panel.
    window
        .update(cx, |_, window, cx| {
            window.input("exit", cx);
            window.press("enter", cx);
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while cx.update(|cx| panel.read(cx).tab_count()) > 0 {
        assert!(
            Instant::now() < deadline,
            "la pestaña no se cerró al salir el shell"
        );
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn wait_until(
    cx: &mut TestAppContext,
    what: &str,
    mut condition: impl FnMut(&mut TestAppContext) -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        cx.run_until_parked();
        if condition(cx) {
            return;
        }
        assert!(Instant::now() < deadline, "no pasó: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Las pestañas de agente: el shell recibe el id de la pestaña y el spool,
/// el lanzador escribe el comando, el OSC 9 de Codex sale como estado y una
/// pestaña con estado sin nada en primer plano avisa que el agente se fue.
#[gpui_kit::test]
async fn agent_tabs_carry_their_id_and_report_state(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let dir = tempfile::tempdir().unwrap();
    let spool = dir.path().join("spool");
    let settings = dir.path().join("claude settings.json");
    let events: Rc<RefCell<Vec<TerminalPanelEvent>>> = Rc::default();

    let (window, panel) = cx.update(|cx| {
        mergeon_ui::init(cx);
        mergeon_view_terminal::init(cx);
        let path = dir.path().to_path_buf();
        let env = AgentEnv {
            spool: Some(spool.clone()),
            claude_settings: Some(settings.clone()),
        };
        let (window, panel) = gpui_kit::open_window(WindowOptions::default(), cx, move |_, cx| {
            cx.new(|cx| {
                let mut panel = TerminalPanel::new(path, None, Vec::new(), cx);
                panel.set_shell(Some("/bin/sh".into()), Vec::new());
                panel.set_agent_env(env);
                panel
            })
        })
        .expect("ventana de prueba");
        let events = events.clone();
        cx.subscribe(&panel, move |_, event: &TerminalPanelEvent, _| {
            events.borrow_mut().push(event.clone())
        })
        .detach();
        (window, panel)
    });

    // 1. El shell ve el id de su pestaña y el spool.
    window
        .update(cx, |_, window, cx| {
            panel.update(cx, |panel, cx| panel.ensure_tab(window, cx));
        })
        .unwrap();
    wait_for_screen(&panel, cx, "el prompt", |text| text.contains('$'));
    let shell_tab = cx.update(|cx| panel.read(cx).terminal_ids()[0].clone());
    window
        .update(cx, |_, window, cx| {
            window.input(
                &format!(
                    "echo \"id=$MERGEON_TERMINAL_ID\"; test \"$MERGEON_AGENT_SPOOL\" = '{}' && echo spool-ok",
                    spool.display()
                ),
                cx,
            );
            window.press("enter", cx);
        })
        .unwrap();
    let expected = format!("id={shell_tab}");
    wait_for_screen(&panel, cx, "las variables", |text| {
        text.lines().any(|line| line.trim_end() == expected)
            && text.lines().any(|line| line.trim_end() == "spool-ok")
    });

    // 1b. Una pestaña en otra carpeta (un worktree): su shell arranca ahí.
    let worktree = dir.path().join("worktree");
    std::fs::create_dir(&worktree).unwrap();
    std::fs::write(worktree.join("marker-in-worktree"), "").unwrap();
    let worktree_tab = window
        .update(cx, |_, window, cx| {
            panel.update(cx, |panel, cx| {
                panel.open_tab_in(Launch::Shell, Some(worktree.clone()), window, cx)
            })
        })
        .unwrap();
    wait_for_screen(&panel, cx, "el prompt del worktree", |text| {
        text.contains('$')
    });
    window
        .update(cx, |_, window, cx| {
            window.input("ls", cx);
            window.press("enter", cx);
        })
        .unwrap();
    wait_for_screen(&panel, cx, "el contenido del worktree", |text| {
        text.lines()
            .any(|line| line.trim_end() == "marker-in-worktree")
    });
    assert!(
        events
            .borrow()
            .contains(&TerminalPanelEvent::TabOpened(worktree_tab.clone()))
    );
    assert!(
        events
            .borrow()
            .contains(&TerminalPanelEvent::TabOpened(shell_tab.clone()))
    );

    // 2. Un agente con estado y el shell sin nada en primer plano: se fue.
    window
        .update(cx, |_, window, cx| {
            panel.update(cx, |panel, cx| {
                let status = TabAgentStatus {
                    agent: AgentKind::Claude,
                    state: AgentState::Finished,
                    reason: None,
                    unseen: true,
                };
                panel.set_agent_statuses(HashMap::from([(shell_tab.clone(), status)]), window, cx)
            });
        })
        .unwrap();
    assert!(cx.update(|cx| panel.read(cx).agent_status(&shell_tab).is_some()));
    cx.executor().advance_clock(Duration::from_secs(3));
    wait_until(cx, "el aviso de que el agente se fue", |cx| {
        cx.update(|cx| panel.read(cx).agent_status(&shell_tab).is_none())
    });
    assert!(
        events
            .borrow()
            .contains(&TerminalPanelEvent::TerminalGone(shell_tab.clone()))
    );

    // 3. El lanzador de Claude escribe el comando, con la ruta citada (`cat`
    // hace de shell y lo repite).
    cx.update(|cx| {
        panel.update(cx, |panel, _| {
            panel.set_shell(Some("/bin/cat".into()), Vec::new())
        })
    });
    window
        .update(cx, |_, window, cx| {
            panel.update(cx, |panel, cx| {
                panel.open_tab(Launch::Agent(AgentKind::Claude), window, cx)
            });
        })
        .unwrap();
    let command = format!("claude --settings '{}'", settings.display());
    // Las rutas largas (macOS) pueden partir la línea: se busca sin saltos.
    wait_for_screen(&panel, cx, "el comando de Claude", |text| {
        text.replace('\n', "").contains(&command)
    });

    // 4. Codex avisa por OSC 9: la pestaña lo traduce a un estado; al salir
    // su shell, la pestaña se cierra y su estado sobra.
    cx.update(|cx| {
        panel.update(cx, |panel, _| {
            panel.set_shell(
                Some("/bin/sh".into()),
                vec![
                    "-c".into(),
                    "printf '\\033]9;Approval requested: cargo test\\007'; sleep 1".into(),
                ],
            )
        })
    });
    window
        .update(cx, |_, window, cx| {
            panel.update(cx, |panel, cx| {
                panel.open_tab(Launch::Agent(AgentKind::Codex), window, cx)
            });
        })
        .unwrap();
    let codex_tab = cx.update(|cx| panel.read(cx).terminal_ids().last().unwrap().clone());
    wait_until(cx, "el estado de Codex", |_| {
        events.borrow().iter().any(|event| {
            matches!(event, TerminalPanelEvent::AgentSignal(record)
                if record.agent == AgentKind::Codex
                    && record.state == AgentState::NeedsInput
                    && record.terminal.as_deref() == Some(codex_tab.as_str())
                    && record.session == format!("codex-{codex_tab}"))
        })
    });
    wait_until(cx, "el cierre de la pestaña de Codex", |_| {
        events
            .borrow()
            .contains(&TerminalPanelEvent::TerminalGone(codex_tab.clone()))
    });
}
