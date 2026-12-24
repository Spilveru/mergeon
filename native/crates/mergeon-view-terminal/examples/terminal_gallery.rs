//! Galería de `mergeon-view-terminal`: una ventana con un terminal real.
//!
//! ```bash
//! MERGEON_THEME=dark cargo run -p mergeon-view-terminal --example terminal_gallery
//! MERGEON_TERMINAL_CMD='ls --color=always -la; git log --oneline --graph --color | head -20' \
//!   cargo run -p mergeon-view-terminal --example terminal_gallery
//! ```
//!
//! Variables de entorno:
//! - `MERGEON_THEME=dark|light` (por defecto `dark`).
//! - `MERGEON_TERMINAL_CWD`: carpeta inicial (por defecto la actual).
//! - `MERGEON_TERMINAL_CMD`: comando a ejecutar antes de dejar el shell abierto.

use gpui_kit::*;
use mergeon_ui::ThemePreference;
use mergeon_view_terminal::TerminalView;
use mergeon_view_terminal::mergeon_terminal::TerminalOptions;

fn main() {
    let preference = ThemePreference::parse(&std::env::var("MERGEON_THEME").unwrap_or_default());
    let cwd = std::env::var("MERGEON_TERMINAL_CWD")
        .map(Into::into)
        .unwrap_or_else(|_| std::env::current_dir().expect("cwd"));
    let command = std::env::var("MERGEON_TERMINAL_CMD").ok();

    let mut options = TerminalOptions::new(cwd);
    if let Some(command) = command {
        #[cfg(unix)]
        {
            let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into());
            options.program = Some(shell.clone());
            options.args = vec!["-c".into(), format!("{command}; exec {shell} -l -i")];
        }
        #[cfg(windows)]
        {
            options.program = Some("powershell.exe".into());
            options.args = vec![
                "-NoLogo".into(),
                "-NoExit".into(),
                "-Command".into(),
                command,
            ];
        }
    }

    gpui_kit::application()
        .with_assets(mergeon_ui::Assets)
        .run(move |cx| {
            mergeon_ui::init(cx);
            mergeon_view_terminal::init(cx);
            mergeon_ui::theme::apply(preference, cx);

            let bounds = Bounds::centered(None, size(px(1100.0), px(700.0)), cx);
            let options = options.clone();
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    ..Default::default()
                },
                cx,
                move |window, cx| {
                    let view = cx.new(|cx| TerminalView::new(options.clone(), window, cx));
                    let handle = view.read(cx).focus_handle(cx);
                    window.focus(&handle, cx);
                    view
                },
            )
            .expect("open terminal gallery window");
            cx.activate(true);
        });
}
