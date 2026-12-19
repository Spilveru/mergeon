//! Vista GPUI de un terminal de Mergeon (fase 0 del plan, `native/docs/terminal.md`).
//!
//! `TerminalView` es dueña de un [`mergeon_terminal::Terminal`]: recibe sus
//! eventos por un canal (el callback corre en el hilo de la PTY), traduce el
//! teclado a bytes, recibe el texto por la vía de entrada de la plataforma
//! (IME, teclas muertas, AltGr), selecciona y abre links con el ratón, informa
//! del ratón a los programas que lo piden, y pinta la rejilla con
//! [`element::TerminalElement`]. [`TerminalPanel`] agrupa varios en pestañas.
//!
//! Los atajos de la app se despachan antes que el teclado de la vista: la
//! cáscara reasigna en el contexto [`KEY_CONTEXT`] los que el terminal necesita
//! (Ctrl+W, Ctrl+R…) a [`SendKeystroke`].

mod element;
mod palette;
mod panel;

use futures::StreamExt as _;
use futures::channel::mpsc;
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::prelude::*;
use gpui_kit::{
    App, Bounds, ClipboardItem, Context, EntityInputHandler, EventEmitter, FocusHandle, Focusable,
    Font, KeyBinding, KeyDownEvent, Keystroke, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, Pixels, Point, ScrollWheelEvent, SharedString, Subscription, UTF16Selection,
    Window, div, point, px,
};
use mergeon_terminal::keys::{self, KeyMode, Modifiers};
use mergeon_terminal::mouse::{MouseAction, MouseButton as TermButton};
use mergeon_terminal::{
    DefaultColors, SelectionKind, Snapshot, TermMode, Terminal, TerminalEvent, TerminalOptions,
    TerminalSize,
};
use std::ops::Range;

pub use mergeon_agent;
pub use mergeon_terminal;
pub use panel::{AgentEnv, Launch, TabAgentStatus, TerminalPanel, TerminalPanelEvent};

use crate::element::{CellMetrics, TerminalElement, terminal_font};
use crate::palette::TerminalPalette;

/// Contexto de teclado de la vista del terminal.
pub const KEY_CONTEXT: &str = "Terminal";

const MACOS: bool = cfg!(target_os = "macos");

/// Manda al terminal una combinación que de otro modo sería un atajo de la
/// app (`ctrl-w`, `ctrl-r`…): la cáscara la enlaza en [`KEY_CONTEXT`].
#[derive(Clone, PartialEq, Debug, gpui_kit::Action)]
#[action(namespace = mergeon_view_terminal, no_json)]
pub struct SendKeystroke(pub SharedString);

gpui_kit::actions!(
    mergeon_view_terminal,
    [
        /// Copia la selección del terminal.
        Copy,
        /// Pega en el terminal (con bracketed paste si el programa lo pidió).
        Paste,
    ]
);

/// Enlaza copiar y pegar en el terminal: Cmd+C/V en macOS, Ctrl+Shift+C/V en
/// el resto (Ctrl+C es la interrupción del proceso).
pub fn init(cx: &mut App) {
    let context = Some(KEY_CONTEXT);
    if MACOS {
        cx.bind_keys([
            KeyBinding::new("cmd-c", Copy, context),
            KeyBinding::new("cmd-v", Paste, context),
        ]);
    } else {
        cx.bind_keys([
            KeyBinding::new("ctrl-shift-c", Copy, context),
            KeyBinding::new("ctrl-shift-v", Paste, context),
            KeyBinding::new("shift-insert", Paste, context),
        ]);
    }
}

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
    /// Se mandó Enter al proceso (para el estado de Codex: empezó un turno).
    InputSubmitted,
    /// El terminal recibió el foco del teclado.
    Focused,
}

pub struct TerminalView {
    terminal: Option<Terminal>,
    error: Option<SharedString>,
    focus_handle: FocusHandle,
    _focus_subscriptions: [Subscription; 2],
    title: SharedString,
    exit_code: Option<Option<i32>>,
    metrics: Option<CellMetrics>,
    /// Esquina de la rejilla en la ventana (la pone el elemento al pintar).
    grid_origin: Point<Pixels>,
    /// Celda del cursor en la ventana: ahí va el texto en composición del IME.
    cursor_bounds: Option<Bounds<Pixels>>,
    /// Texto en composición (preedit) del IME.
    marked_text: Option<String>,
    /// Desplazamiento de la rueda que aún no completa una línea.
    scroll_remainder: f32,
    default_colors: Option<DefaultColors>,
    /// Arrastre de selección en curso; `moved` dice si llegó a moverse.
    selecting: Option<SelectionDrag>,
    /// Botón cuyo clic se informó al programa (modo ratón): su arrastre y su
    /// soltar también son del programa.
    reported_button: Option<TermButton>,
}

#[derive(Debug, Clone, Copy)]
struct SelectionDrag {
    moved: bool,
}

impl EventEmitter<TerminalViewEvent> for TerminalView {}

impl Focusable for TerminalView {
    fn focus_handle(&self, _: &gpui_kit::App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl TerminalView {
    pub fn new(options: TerminalOptions, window: &mut Window, cx: &mut Context<Self>) -> Self {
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
                    Some(format!("Couldn't start the terminal: {err:#}").into()),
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

        // Reporte de foco (`CSI ? 1004 h`): vim, Claude Code y otros lo usan
        // para saber si alguien está mirando.
        let focus_handle = cx.focus_handle();
        let focus_subscriptions = [
            cx.on_focus(&focus_handle, window, |view: &mut Self, _, cx| {
                view.report_focus(true);
                cx.emit(TerminalViewEvent::Focused);
            }),
            cx.on_blur(&focus_handle, window, |view: &mut Self, _, _| {
                view.report_focus(false);
            }),
        ];

        Self {
            terminal,
            error,
            focus_handle,
            _focus_subscriptions: focus_subscriptions,
            title: "Terminal".into(),
            exit_code: None,
            metrics: None,
            grid_origin: Point::default(),
            cursor_bounds: None,
            marked_text: None,
            scroll_remainder: 0.,
            default_colors: None,
            selecting: None,
            reported_button: None,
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

    fn report_focus(&self, focused: bool) {
        if let Some(terminal) = &self.terminal
            && terminal.mode().contains(TermMode::FOCUS_IN_OUT)
        {
            terminal.write(if focused {
                &b"\x1b[I"[..]
            } else {
                &b"\x1b[O"[..]
            });
        }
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

    fn set_layout(&mut self, metrics: CellMetrics, origin: Point<Pixels>) {
        self.metrics = Some(metrics);
        self.grid_origin = origin;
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
        let mods = modifiers(stroke.modifiers);
        // El texto llega por la vía de entrada de la plataforma
        // (`replace_text_in_range`): así funcionan el IME, las teclas muertas
        // y AltGr.
        if self.marked_text.is_some()
            || event.prefer_character_input
            || keys::is_text_input(&stroke.key, stroke.key_char.as_deref(), mods, MACOS)
        {
            return;
        }
        let mode = KeyMode {
            app_cursor: terminal.mode().contains(TermMode::APP_CURSOR),
        };
        if let Some(bytes) = keys::key_to_bytes(&stroke.key, stroke.key_char.as_deref(), mods, mode)
        {
            terminal.scroll_to_bottom();
            terminal.write(bytes);
            cx.stop_propagation();
            if stroke.key == "enter" && stroke.modifiers.number_of_modifiers() == 0 {
                cx.emit(TerminalViewEvent::InputSubmitted);
            }
        }
    }

    fn send_keystroke(&mut self, action: &SendKeystroke, _: &mut Window, cx: &mut Context<Self>) {
        let (Some(terminal), Ok(stroke)) = (&self.terminal, Keystroke::parse(&action.0)) else {
            return;
        };
        let mode = KeyMode {
            app_cursor: terminal.mode().contains(TermMode::APP_CURSOR),
        };
        let mods = modifiers(stroke.modifiers);
        if let Some(bytes) = keys::key_to_bytes(&stroke.key, None, mods, mode) {
            terminal.scroll_to_bottom();
            terminal.write(bytes);
            cx.stop_propagation();
        }
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = self.terminal.as_ref().and_then(Terminal::selection_text)
            && !text.is_empty()
        {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
    }

    fn paste(&mut self, _: &Paste, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            self.paste_text(&text, cx);
        }
    }

    fn paste_text(&mut self, text: &str, cx: &mut Context<Self>) {
        if let Some(terminal) = &self.terminal {
            terminal.scroll_to_bottom();
            terminal.paste(text);
            cx.notify();
        }
    }

    /// Celda visible bajo un punto de la ventana: (línea, columna, mitad derecha).
    fn cell_at(&self, position: Point<Pixels>) -> Option<(usize, usize, bool)> {
        let (terminal, metrics) = (self.terminal.as_ref()?, self.metrics?);
        let size = terminal.size();
        let x = f32::from((position.x - self.grid_origin.x).max(px(0.)));
        let y = f32::from((position.y - self.grid_origin.y).max(px(0.)));
        let cell_width = f32::from(metrics.cell_width);
        let column = (x / cell_width).floor();
        let right_half = x - column * cell_width > cell_width / 2.;
        let line = (y / f32::from(metrics.line_height)).floor();
        Some((
            (line as usize).min(usize::from(size.lines).saturating_sub(1)),
            (column as usize).min(usize::from(size.columns).saturating_sub(1)),
            right_half,
        ))
    }

    /// El programa quiere el ratón (y Shift no lo reclama para la vista).
    fn mouse_mode(&self, shift: bool) -> bool {
        !shift
            && self
                .terminal
                .as_ref()
                .is_some_and(|terminal| terminal.mode().intersects(TermMode::MOUSE_MODE))
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus_handle, cx);
        let Some((line, column, right_half)) = self.cell_at(event.position) else {
            return;
        };
        let Some(terminal) = &self.terminal else {
            return;
        };
        let mods = modifiers(event.modifiers);
        let button = match event.button {
            MouseButton::Left => TermButton::Left,
            MouseButton::Middle => TermButton::Middle,
            MouseButton::Right => TermButton::Right,
            _ => return,
        };
        if self.mouse_mode(event.modifiers.shift)
            && terminal.report_mouse(button, MouseAction::Press, line, column, mods)
        {
            self.reported_button = Some(button);
            cx.stop_propagation();
            return;
        }
        match event.button {
            MouseButton::Left => {}
            #[cfg(any(target_os = "linux", target_os = "freebsd"))]
            MouseButton::Middle => {
                // Pegar la selección primaria, como en cualquier terminal de X11/Wayland.
                if let Some(text) = cx.read_from_primary().and_then(|item| item.text()) {
                    self.paste_text(&text, cx);
                }
                return;
            }
            _ => return,
        }

        let link_modifier = if MACOS {
            event.modifiers.platform
        } else {
            event.modifiers.control
        };
        if link_modifier && let Some(url) = terminal.link_at(line, column) {
            cx.open_url(&url);
            cx.stop_propagation();
            return;
        }

        let kind = match event.click_count {
            2 => SelectionKind::Word,
            n if n >= 3 => SelectionKind::Line,
            _ => SelectionKind::Simple,
        };
        if event.modifiers.shift && kind == SelectionKind::Simple && terminal.has_selection() {
            terminal.update_selection(line, column, right_half);
            self.selecting = Some(SelectionDrag { moved: true });
        } else {
            terminal.start_selection(line, column, right_half, kind);
            self.selecting = Some(SelectionDrag {
                moved: kind != SelectionKind::Simple,
            });
        }
        cx.notify();
    }

    /// Movimiento del ratón en toda la ventana: el arrastre sigue aunque el
    /// puntero salga del terminal.
    pub(crate) fn on_mouse_drag(&mut self, event: &MouseMoveEvent, cx: &mut Context<Self>) {
        if event.pressed_button.is_none() {
            return;
        }
        let Some((line, column, right_half)) = self.cell_at(event.position) else {
            return;
        };
        let Some(terminal) = &self.terminal else {
            return;
        };
        if let Some(button) = self.reported_button {
            terminal.report_mouse(
                button,
                MouseAction::Drag,
                line,
                column,
                modifiers(event.modifiers),
            );
            return;
        }
        if let Some(drag) = self.selecting.as_mut() {
            terminal.update_selection(line, column, right_half);
            drag.moved = true;
            cx.notify();
        }
    }

    pub(crate) fn on_mouse_release(&mut self, event: &MouseUpEvent, cx: &mut Context<Self>) {
        let Some(terminal) = &self.terminal else {
            return;
        };
        if let Some(button) = self.reported_button.take() {
            if let Some((line, column, _)) = self.cell_at(event.position) {
                terminal.report_mouse(
                    button,
                    MouseAction::Release,
                    line,
                    column,
                    modifiers(event.modifiers),
                );
            }
            return;
        }
        if event.button != MouseButton::Left {
            return;
        }
        if let Some(drag) = self.selecting.take() {
            if !drag.moved {
                // Un clic sin arrastre no deja selección.
                terminal.clear_selection();
            } else {
                #[cfg(any(target_os = "linux", target_os = "freebsd"))]
                if let Some(text) = terminal.selection_text().filter(|text| !text.is_empty()) {
                    cx.write_to_primary(ClipboardItem::new_string(text));
                }
            }
            cx.notify();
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
        let count = lines.abs() as usize;
        if self.mouse_mode(event.modifiers.shift)
            && let Some((line, column, _)) = self.cell_at(event.position)
        {
            let button = if lines > 0. {
                TermButton::WheelUp
            } else {
                TermButton::WheelDown
            };
            let mods = modifiers(event.modifiers);
            for _ in 0..count {
                terminal.report_mouse(button, MouseAction::Press, line, column, mods);
            }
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
                for _ in 0..count {
                    terminal.write(bytes.clone());
                }
            }
        } else {
            terminal.scroll(lines as i32);
            cx.notify();
        }
    }

    fn commit_text(&mut self, text: &str, cx: &mut Context<Self>) {
        if let Some(terminal) = &self.terminal {
            terminal.scroll_to_bottom();
            terminal.write(text.as_bytes().to_vec());
            cx.notify();
        }
    }

    pub(crate) fn focus_handle_ref(&self) -> &FocusHandle {
        &self.focus_handle
    }

    pub(crate) fn marked_text(&self) -> Option<&str> {
        self.marked_text.as_deref()
    }

    pub(crate) fn set_cursor_bounds(&mut self, bounds: Option<Bounds<Pixels>>) {
        self.cursor_bounds = bounds;
    }
}

fn modifiers(m: gpui_kit::Modifiers) -> Modifiers {
    Modifiers {
        ctrl: m.control,
        alt: m.alt,
        shift: m.shift,
        platform: m.platform,
    }
}

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// Rango UTF-16 → rango de bytes del texto (acotado).
fn utf16_to_bytes(text: &str, range: Range<usize>) -> Range<usize> {
    let byte_at = |target: usize| {
        let mut units = 0;
        for (index, ch) in text.char_indices() {
            if units >= target {
                return index;
            }
            units += ch.len_utf16();
        }
        text.len()
    };
    let start = byte_at(range.start);
    start..byte_at(range.end).max(start)
}

/// La vista recibe el texto como un campo de texto: lo que se confirma va a la
/// PTY y el texto en composición se pinta sobre el cursor.
impl EntityInputHandler for TerminalView {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        adjusted_range: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let marked = self.marked_text.as_deref().unwrap_or("");
        let len = utf16_len(marked);
        let range = range.start.min(len)..range.end.min(len);
        let bytes = utf16_to_bytes(marked, range.clone());
        *adjusted_range = Some(range);
        Some(marked[bytes].to_string())
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let len = self.marked_text.as_deref().map_or(0, utf16_len);
        Some(UTF16Selection {
            range: len..len,
            reversed: false,
        })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        self.marked_text.as_deref().map(|text| 0..utf16_len(text))
    }

    fn unmark_text(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.marked_text = None;
        cx.notify();
    }

    fn paste(&mut self, item: ClipboardItem, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = item.text() {
            self.paste_text(&text, cx);
        }
    }

    fn replace_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let was_composing = self.marked_text.take().is_some();
        if !text.is_empty() {
            self.commit_text(text, cx);
        } else if was_composing {
            cx.notify();
        }
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        new_text: &str,
        _: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.marked_text = (!new_text.is_empty()).then(|| new_text.to_string());
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        _: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let cursor = self.cursor_bounds?;
        let cell_width = self.metrics?.cell_width;
        Some(Bounds::new(
            point(
                cursor.origin.x + cell_width * range_utf16.start as f32,
                cursor.origin.y,
            ),
            cursor.size,
        ))
    }

    fn character_index_for_point(
        &mut self,
        _: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }
}

impl Render for TerminalView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = TerminalPalette::from_theme(cx);
        let focused = self.focus_handle.is_focused(window);
        let root = div()
            .id("terminal-view")
            .key_context(KEY_CONTEXT)
            .track_focus(&self.focus_handle)
            .size_full()
            .flex()
            .flex_col()
            .bg(palette.background)
            .text_color(palette.foreground)
            .px(px(8.))
            .py(px(6.))
            .on_key_down(cx.listener(Self::on_key_down))
            .on_action(cx.listener(Self::send_keystroke))
            .on_action(cx.listener(Self::copy))
            .on_action(cx.listener(Self::paste))
            .on_scroll_wheel(cx.listener(Self::on_scroll))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_down(MouseButton::Middle, cx.listener(Self::on_mouse_down))
            .on_mouse_down(MouseButton::Right, cx.listener(Self::on_mouse_down));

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
                            Some(code) => format!("[process exited with code {code}]"),
                            None => "[process exited]".to_string(),
                        }),
                )
                .into_any_element(),
            None => root.into_any_element(),
        }
    }
}

#[cfg(test)]
mod utf16_tests {
    use super::utf16_to_bytes;

    #[test]
    fn converts_utf16_ranges_to_bytes() {
        let text = "aé😀b";
        assert_eq!(utf16_to_bytes(text, 0..1), 0..1);
        assert_eq!(utf16_to_bytes(text, 1..2), 1..3);
        assert_eq!(utf16_to_bytes(text, 2..4), 3..7);
        assert_eq!(utf16_to_bytes(text, 4..9), 7..8);
        assert_eq!(utf16_to_bytes(text, 9..12), 8..8);
    }
}
