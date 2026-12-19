//! Vista GPUI de un terminal de Mergeon (fase 0 del plan, `native/docs/terminal.md`).
//!
//! `TerminalView` es dueña de un [`mergeon_terminal::Terminal`]: recibe sus
//! eventos por un canal (el callback corre en el hilo de la PTY), traduce el
//! teclado a bytes, pega y copia, desplaza el historial con la rueda, y pinta
//! la rejilla con [`element::TerminalElement`].
//!
//! Pendiente para la fase 1: selección con ratón, IME, links, mouse reporting,
//! búsqueda, contexto de teclas propio frente a los atajos de la app.

mod element;
mod palette;

use futures::StreamExt as _;
use futures::channel::mpsc;
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::prelude::*;
use gpui_kit::{
    ClipboardItem, Context, EventEmitter, FocusHandle, Focusable, Font, KeyDownEvent, MouseButton,
    MouseDownEvent, Pixels, ScrollWheelEvent, SharedString, Window, div, px,
};
use mergeon_terminal::keys::{self, KeyMode, Modifiers};
use mergeon_terminal::{
    DefaultColors, Snapshot, TermMode, Terminal, TerminalEvent, TerminalOptions, TerminalSize,
};

pub use mergeon_terminal;

use crate::element::{CellMetrics, TerminalElement, terminal_font};
use crate::palette::TerminalPalette;

/// Lo que la cáscara necesita saber del terminal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminalViewEvent {
    TitleChanged(SharedString),
    /// OSC 9 / 777: la base del estado de agentes sin hooks (Codex).
    Notification {
        title: Option<String>,
        body: String,
    },
    Bell,
    Exited(Option<i32>),
}

pub struct TerminalView {
    terminal: Option<Terminal>,
    error: Option<SharedString>,
    focus_handle: FocusHandle,
    title: SharedString,
    exit_code: Option<Option<i32>>,
    metrics: Option<CellMetrics>,
    /// Desplazamiento de la rueda que aún no completa una línea.
    scroll_remainder: f32,
    default_colors: Option<DefaultColors>,
}

impl EventEmitter<TerminalViewEvent> for TerminalView {}

impl Focusable for TerminalView {
    fn focus_handle(&self, _: &gpui_kit::App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl TerminalView {
    pub fn new(options: TerminalOptions, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let (tx, mut rx) = mpsc::unbounded::<TerminalEvent>();
        let spawned = Terminal::spawn(options, move |event| {
            let _ = tx.unbounded_send(event);
        });
        let (terminal, error) = match spawned {
            Ok(terminal) => (Some(terminal), None),
            Err(err) => {
                log::error!("terminal: {err:#}");
                (
                    None,
                    Some(format!("No se pudo abrir el terminal: {err:#}").into()),
                )
            }
        };

        // Una ráfaga de eventos se atiende de una vez: un solo repintado.
        cx.spawn(async move |this, cx| {
            while let Some(first) = rx.next().await {
                let mut batch = vec![first];
                while let Ok(event) = rx.try_recv() {
                    batch.push(event);
                }
                if this
                    .update(cx, |view, cx| view.handle_events(batch, cx))
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();

        Self {
            terminal,
            error,
            focus_handle: cx.focus_handle(),
            title: "Terminal".into(),
            exit_code: None,
            metrics: None,
            scroll_remainder: 0.,
            default_colors: None,
        }
    }

    pub fn title(&self) -> SharedString {
        self.title.clone()
    }

    /// `Some(código)` cuando el proceso terminó.
    pub fn exit_code(&self) -> Option<Option<i32>> {
        self.exit_code
    }

    pub fn terminal(&self) -> Option<&Terminal> {
        self.terminal.as_ref()
    }

    fn handle_events(&mut self, events: Vec<TerminalEvent>, cx: &mut Context<Self>) {
        let mut dirty = false;
        for event in events {
            match event {
                TerminalEvent::Wakeup => dirty = true,
                TerminalEvent::Title(title) => {
                    self.title = if title.is_empty() {
                        "Terminal".into()
                    } else {
                        title.into()
                    };
                    cx.emit(TerminalViewEvent::TitleChanged(self.title.clone()));
                }
                TerminalEvent::ResetTitle => {
                    self.title = "Terminal".into();
                    cx.emit(TerminalViewEvent::TitleChanged(self.title.clone()));
                }
                TerminalEvent::Bell => cx.emit(TerminalViewEvent::Bell),
                TerminalEvent::Notification { title, body } => {
                    cx.emit(TerminalViewEvent::Notification { title, body })
                }
                TerminalEvent::PromptMark(_) => {}
                // OSC 52: fase 1 decide la política (desactivado o con confirmación).
                TerminalEvent::ClipboardStore(_) => {}
                TerminalEvent::ChildExit(code) => {
                    self.exit_code = Some(code);
                    cx.emit(TerminalViewEvent::Exited(code));
                    dirty = true;
                }
            }
        }
        if dirty {
            cx.notify();
        }
    }

    fn font(&self, cx: &gpui_kit::App) -> (Font, Pixels) {
        let theme = cx.theme();
        (
            terminal_font(theme.mono_font_family.clone()),
            theme.mono_font_size.max(px(12.)),
        )
    }

    fn set_metrics(&mut self, metrics: CellMetrics, _: &mut Context<Self>) {
        self.metrics = Some(metrics);
    }

    fn resize_and_snapshot(
        &mut self,
        size: TerminalSize,
        palette: &TerminalPalette,
    ) -> Option<Snapshot> {
        let terminal = self.terminal.as_ref()?;
        let colors = DefaultColors {
            foreground: palette.foreground_rgb(),
            background: palette.background_rgb(),
        };
        if self.default_colors != Some(colors) {
            terminal.set_default_colors(colors);
            self.default_colors = Some(colors);
        }
        terminal.resize(size);
        Some(terminal.snapshot())
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let Some(terminal) = &self.terminal else {
            return;
        };
        let stroke = &event.keystroke;
        let m = stroke.modifiers;

        // Copiar / pegar: Cmd+C/V en macOS, Ctrl+Shift+C/V en el resto.
        let clipboard_chord = if cfg!(target_os = "macos") {
            m.platform && !m.control && !m.alt
        } else {
            m.control && m.shift && !m.alt
        };
        if clipboard_chord {
            match stroke.key.as_str() {
                "c" => {
                    if let Some(text) = terminal.selection_text() {
                        cx.write_to_clipboard(ClipboardItem::new_string(text));
                    }
                    cx.stop_propagation();
                    return;
                }
                "v" => {
                    if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                        terminal.paste(&text);
                    }
                    cx.stop_propagation();
                    return;
                }
                _ => {}
            }
        }

        let mods = Modifiers {
            ctrl: m.control,
            alt: m.alt,
            shift: m.shift,
            platform: m.platform,
        };
        let mode = KeyMode {
            app_cursor: terminal.mode().contains(TermMode::APP_CURSOR),
        };
        if let Some(bytes) = keys::key_to_bytes(&stroke.key, stroke.key_char.as_deref(), mods, mode)
        {
            terminal.scroll_to_bottom();
            terminal.write(bytes);
            cx.stop_propagation();
        }
    }

    fn on_scroll(&mut self, event: &ScrollWheelEvent, _: &mut Window, cx: &mut Context<Self>) {
        let (Some(terminal), Some(metrics)) = (&self.terminal, self.metrics) else {
            return;
        };
        let delta = event.delta.pixel_delta(metrics.line_height).y / metrics.line_height;
        let total = self.scroll_remainder + delta;
        let lines = total.trunc();
        self.scroll_remainder = total - lines;
        if lines == 0. {
            return;
        }
        let mode = terminal.mode();
        if mode.contains(TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL) {
            // Pantalla alternativa (less, vim): la rueda son flechas.
            let key = if lines > 0. { "up" } else { "down" };
            let app_cursor = mode.contains(TermMode::APP_CURSOR);
            if let Some(bytes) =
                keys::key_to_bytes(key, None, Modifiers::default(), KeyMode { app_cursor })
            {
                for _ in 0..lines.abs() as usize {
                    terminal.write(bytes.clone());
                }
            }
        } else {
            terminal.scroll(lines as i32);
            cx.notify();
        }
    }
}

impl Render for TerminalView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = TerminalPalette::from_theme(cx);
        let focused = self.focus_handle.is_focused(window);
        let root = div()
            .id("terminal-view")
            .key_context("Terminal")
            .track_focus(&self.focus_handle)
            .size_full()
            .flex()
            .flex_col()
            .bg(palette.background)
            .text_color(palette.foreground)
            .px(px(8.))
            .py(px(6.))
            .on_key_down(cx.listener(Self::on_key_down))
            .on_scroll_wheel(cx.listener(Self::on_scroll))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _: &MouseDownEvent, window, cx| {
                    window.focus(&this.focus_handle, cx);
                }),
            );

        if let Some(error) = &self.error {
            return root.child(error.clone()).into_any_element();
        }
        let grid = div()
            .flex_1()
            .min_h_0()
            .child(TerminalElement::new(cx.entity(), focused));
        let root = root.child(grid);
        match self.exit_code {
            Some(code) => root
                .child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(match code {
                            Some(code) => format!("[proceso terminado · código {code}]"),
                            None => "[proceso terminado]".to_string(),
                        }),
                )
                .into_any_element(),
            None => root.into_any_element(),
        }
    }
}
