//! El panel en una ventana sin pantalla, con un shell de verdad: el texto
//! llega por la vía de entrada de la plataforma y Ctrl+W, que en la app
//! cierra el documento, es del terminal cuando tiene el foco.
#![cfg(unix)]

use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, Entity, KeyBinding, TestAppContext, WindowOptions, actions};
use mergeon_view_terminal::{KEY_CONTEXT, SendKeystroke, TerminalPanel};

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
