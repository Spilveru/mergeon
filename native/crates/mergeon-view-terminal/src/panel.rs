//! `TerminalPanel`: el panel inferior del workspace con terminales en
//! pestañas (fase 1 de `native/docs/terminal.md`).
//!
//! Cada pestaña es un [`TerminalView`] con su shell en la carpeta del
//! repositorio. El panel se redimensiona arrastrando su borde superior y avisa
//! a la cáscara con [`TerminalPanelEvent`] para que guarde el alto y la
//! visibilidad por repositorio. Cerrar una pestaña con un proceso en primer
//! plano pide confirmación; cuando el shell termina, su pestaña se cierra sola.
//!
//! Fase 2: una pestaña puede abrir Claude Code o Codex ([`Launch`]). El shell
//! de cada pestaña recibe el id de la pestaña y el spool de estado
//! ([`mergeon_agent::ENV_TERMINAL`], [`mergeon_agent::ENV_SPOOL`]); el estado
//! que la cáscara lee del spool vuelve con [`TerminalPanel::set_agent_statuses`]
//! y se pinta como un punto en la pestaña. Lo que solo el panel ve (OSC 9 de
//! Codex, Enter, el foco, el fin de la sesión) sale como [`TerminalPanelEvent`].

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use gpui_kit::prelude::*;
use gpui_kit::{
    App, ClickEvent, Context, Entity, EventEmitter, FocusHandle, Focusable, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, SharedString, Subscription, Window,
    canvas, div, px,
};
use mergeon_agent::launch::{ShellFlavor, launch_command};
use mergeon_agent::{AgentKind, AgentRecord, AgentState, ENV_SPOOL, ENV_TERMINAL, codex};
use mergeon_terminal::TerminalOptions;
use mergeon_ui::dialog::{ConfirmOptions, ConfirmVariant, confirm};
use mergeon_ui::menu::{MenuItem, MenuTriggerExt as _};
use mergeon_ui::{ActivePaletteExt as _, Lucide, icon};

use crate::{TerminalView, TerminalViewEvent};

/// Alto mínimo del panel.
pub const MIN_HEIGHT: f32 = 120.;
/// Alto inicial del panel.
pub const DEFAULT_HEIGHT: f32 = 280.;
/// Fracción máxima de la ventana que puede ocupar el panel.
const MAX_FRACTION: f32 = 0.7;
const HEADER_HEIGHT: f32 = 32.;
/// Cuántos terminales caben lado a lado.
pub const MAX_PANES: usize = 4;
/// Cada cuánto se mira si el agente de una pestaña con estado sigue vivo.
const LIVENESS_INTERVAL: Duration = Duration::from_secs(2);

/// Numeración de las pestañas de todo el proceso: cada panel (uno por
/// repositorio) abre pestañas con ids distintos.
static NEXT_TERMINAL: AtomicU64 = AtomicU64::new(1);

/// Lo que la cáscara guarda o atiende.
#[derive(Debug, Clone, PartialEq)]
pub enum TerminalPanelEvent {
    /// Ocultar el panel (botón, o se cerró la última pestaña).
    Hide,
    /// Terminó un arrastre de redimensión: el alto nuevo.
    Resized(Pixels),
    /// Estado de un agente que el panel ve directamente (Codex).
    AgentSignal(AgentRecord),
    /// Alguien miró la pestaña: sus avisos pendientes quedan vistos.
    Seen(String),
    /// La pestaña se cerró o su agente ya no corre: su estado sobra.
    TerminalGone(String),
    /// Se abrió una pestaña (su id).
    TabOpened(String),
}

/// Qué abre una pestaña nueva.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Launch {
    Shell,
    Agent(AgentKind),
}

/// Lo que necesitan los terminales para informar del estado de sus agentes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgentEnv {
    /// Directorio del spool; sin él no hay estado.
    pub spool: Option<PathBuf>,
    /// Archivo de `claude --settings` con los hooks de Mergeon.
    pub claude_settings: Option<PathBuf>,
}

/// El estado de agente que pinta una pestaña.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabAgentStatus {
    pub agent: AgentKind,
    pub state: AgentState,
    pub reason: Option<String>,
    /// Pide atención y nadie miró la pestaña desde entonces.
    pub unseen: bool,
}

impl TabAgentStatus {
    /// Color del punto, o ninguno si no hay nada que mostrar.
    fn dot(&self, palette: &mergeon_ui::Palette) -> Option<gpui_kit::Rgba> {
        match self.state {
            AgentState::Working => Some(palette.info),
            AgentState::NeedsInput => Some(palette.warning),
            AgentState::Finished if self.unseen => Some(palette.success),
            AgentState::Error if self.unseen => Some(palette.destructive),
            _ => None,
        }
    }

    fn describe(&self) -> String {
        let state = match self.state {
            AgentState::Idle => "Idle",
            AgentState::Working => "Working",
            AgentState::NeedsInput => "Needs your input",
            AgentState::Finished => "Finished",
            AgentState::Error => "Stopped with an error",
        };
        match &self.reason {
            Some(reason) => format!("{} — {state}: {reason}", self.agent.label()),
            None => format!("{} — {state}", self.agent.label()),
        }
    }
}

struct Tab {
    id: usize,
    /// Id de la pestaña para los agentes ([`ENV_TERMINAL`]).
    terminal_id: String,
    launch: Launch,
    /// Carpeta del shell: la del repositorio o la de un worktree.
    cwd: PathBuf,
    view: Entity<TerminalView>,
    _subscription: Subscription,
}

#[derive(Debug, Clone, Copy)]
struct ResizeDrag {
    start_y: Pixels,
    start_height: Pixels,
}

pub struct TerminalPanel {
    cwd: PathBuf,
    /// Programa de las pestañas nuevas; `None`, el shell del usuario.
    program: Option<String>,
    args: Vec<String>,
    env_remove: Vec<String>,
    tabs: Vec<Tab>,
    active: usize,
    /// Pestañas (por id) a la vista lado a lado; vacío (o una) = solo la
    /// activa. Si hay división, la activa siempre está entre ellas.
    panes: Vec<usize>,
    next_id: usize,
    height: Pixels,
    resizing: Option<ResizeDrag>,
    focus_handle: FocusHandle,
    agent_env: AgentEnv,
    /// Ver [`TerminalOptions::shell_integration`].
    shell_integration: Option<PathBuf>,
    /// Estado por id de pestaña, tal como lo manda la cáscara.
    statuses: HashMap<String, TabAgentStatus>,
}

impl EventEmitter<TerminalPanelEvent> for TerminalPanel {}

impl Focusable for TerminalPanel {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.tabs
            .get(self.active)
            .map(|tab| tab.view.focus_handle(cx))
            .unwrap_or_else(|| self.focus_handle.clone())
    }
}

impl TerminalPanel {
    /// Un panel sin pestañas: la primera se abre con [`Self::ensure_tab`] al
    /// mostrarlo. `env_remove` son variables del entorno de Mergeon que no
    /// deben llegar al shell (las del AppImage, por ejemplo).
    pub fn new(
        cwd: impl Into<PathBuf>,
        height: Option<Pixels>,
        env_remove: Vec<String>,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(LIVENESS_INTERVAL).await;
                if this
                    .update(cx, |panel, cx| panel.check_liveness(cx))
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        Self {
            cwd: cwd.into(),
            program: None,
            args: Vec::new(),
            env_remove,
            tabs: Vec::new(),
            active: 0,
            panes: Vec::new(),
            next_id: 1,
            height: height.unwrap_or(px(DEFAULT_HEIGHT)).max(px(MIN_HEIGHT)),
            resizing: None,
            focus_handle: cx.focus_handle(),
            agent_env: AgentEnv::default(),
            shell_integration: None,
            statuses: HashMap::new(),
        }
    }

    /// Spool y settings de Claude para las pestañas que se abran a partir de
    /// ahora.
    pub fn set_agent_env(&mut self, env: AgentEnv) {
        self.agent_env = env;
    }

    /// Carpeta de los scripts con los que bash y zsh emiten las marcas de
    /// comando en las pestañas que se abran a partir de ahora.
    pub fn set_shell_integration(&mut self, dir: Option<PathBuf>) {
        self.shell_integration = dir;
    }

    /// Ids de las pestañas abiertas, en orden.
    pub fn terminal_ids(&self) -> Vec<String> {
        self.tabs
            .iter()
            .map(|tab| tab.terminal_id.clone())
            .collect()
    }

    /// El estado de agente de cada pestaña (por id). Si la pestaña activa
    /// tiene el foco, sus avisos quedan vistos en el acto.
    pub fn set_agent_statuses(
        &mut self,
        statuses: HashMap<String, TabAgentStatus>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if statuses == self.statuses {
            return;
        }
        self.statuses = statuses;
        self.mark_active_seen(window, cx);
        cx.notify();
    }

    /// Si alguien mira la pestaña activa (tiene el foco y la ventana está
    /// activa), sus avisos quedan vistos. La cáscara lo llama también al
    /// volver a la ventana.
    pub fn mark_active_seen(&mut self, window: &Window, cx: &mut Context<Self>) {
        if let Some(tab) = self.tabs.get(self.active)
            && self
                .statuses
                .get(&tab.terminal_id)
                .is_some_and(|status| status.unseen)
            && window.is_window_active()
            && tab.view.focus_handle(cx).is_focused(window)
        {
            cx.emit(TerminalPanelEvent::Seen(tab.terminal_id.clone()));
        }
    }

    pub fn agent_status(&self, terminal_id: &str) -> Option<&TabAgentStatus> {
        self.statuses.get(terminal_id)
    }

    /// Una pestaña con estado cuyo shell ya no tiene nada en primer plano:
    /// el agente salió sin avisar (se cayó, o se cerró con Ctrl+C dos veces
    /// antes del hook de fin).
    fn check_liveness(&mut self, cx: &mut Context<Self>) {
        let gone: Vec<String> = self
            .tabs
            .iter()
            .filter(|tab| self.statuses.contains_key(&tab.terminal_id))
            .filter(|tab| {
                tab.view
                    .read(cx)
                    .terminal()
                    .and_then(|terminal| terminal.has_foreground_job())
                    == Some(false)
            })
            .map(|tab| tab.terminal_id.clone())
            .collect();
        for terminal in gone {
            self.statuses.remove(&terminal);
            cx.emit(TerminalPanelEvent::TerminalGone(terminal));
            cx.notify();
        }
    }

    /// El programa de las pestañas que se abran a partir de ahora (`None`:
    /// el shell del usuario).
    pub fn set_shell(&mut self, program: Option<String>, args: Vec<String>) {
        self.program = program;
        self.args = args;
    }

    pub fn height(&self) -> Pixels {
        self.height
    }

    pub fn tab_count(&self) -> usize {
        self.tabs.len()
    }

    pub fn active_view(&self) -> Option<&Entity<TerminalView>> {
        self.tabs.get(self.active).map(|tab| &tab.view)
    }

    /// Ids de las pestañas a la vista, de izquierda a derecha.
    pub fn visible_terminal_ids(&self) -> Vec<String> {
        self.visible_tabs()
            .iter()
            .filter_map(|id| self.tabs.iter().find(|tab| tab.id == *id))
            .map(|tab| tab.terminal_id.clone())
            .collect()
    }

    fn visible_tabs(&self) -> Vec<usize> {
        if self.panes.len() >= 2 {
            self.panes.clone()
        } else {
            self.tabs
                .get(self.active)
                .map(|tab| vec![tab.id])
                .unwrap_or_default()
        }
    }

    /// Un terminal nuevo al lado del activo, en su misma carpeta (hasta
    /// [`MAX_PANES`]). Devuelve el id de la pestaña nueva.
    pub fn split(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<String> {
        let current = self.tabs.get(self.active)?;
        if self.panes.len() >= MAX_PANES {
            return None;
        }
        let (current_id, cwd) = (current.id, current.cwd.clone());
        if self.panes.len() < 2 {
            self.panes = vec![current_id];
        }
        let position = self
            .panes
            .iter()
            .position(|id| *id == current_id)
            .map_or(self.panes.len(), |index| index + 1);
        // Reserva el lugar: `open_tab_in` pone ahí la pestaña nueva.
        self.panes.insert(position, current_id);
        let terminal = self.open_tab_in(Launch::Shell, Some(cwd), window, cx);
        Some(terminal)
    }

    /// Si hay división y la pestaña activa no está a la vista, ocupa el lugar
    /// de `previous` (la que tenía el foco) o el último.
    fn show_active(&mut self, previous: Option<usize>) {
        if self.panes.len() < 2 {
            return;
        }
        let Some(active) = self.tabs.get(self.active).map(|tab| tab.id) else {
            return;
        };
        // `split` reserva el lugar de la pestaña nueva duplicando la anterior.
        let reserved = previous
            .filter(|previous| self.panes.iter().filter(|id| *id == previous).count() > 1)
            .and_then(|previous| self.panes.iter().rposition(|id| *id == previous));
        if let Some(slot) = reserved {
            if self.panes.contains(&active) {
                self.panes.remove(slot);
            } else {
                self.panes[slot] = active;
            }
            return;
        }
        if self.panes.contains(&active) {
            return;
        }
        let slot = previous
            .and_then(|previous| self.panes.iter().position(|id| *id == previous))
            .unwrap_or(self.panes.len() - 1);
        self.panes[slot] = active;
    }

    fn split_action(
        &mut self,
        _: &crate::SplitTerminal,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.split(window, cx);
        cx.stop_propagation();
    }

    /// Abre la primera pestaña si no hay ninguna.
    pub fn ensure_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.tabs.is_empty() {
            self.add_tab(window, cx);
        }
    }

    pub fn add_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_tab(Launch::Shell, window, cx);
    }

    /// Abre una pestaña con el shell del usuario y, si es de un agente, le
    /// escribe el comando que lo lanza.
    pub fn open_tab(&mut self, launch: Launch, window: &mut Window, cx: &mut Context<Self>) {
        self.open_tab_in(launch, None, window, cx);
    }

    /// Como [`Self::open_tab`], en otra carpeta (un worktree del repositorio).
    /// Devuelve el id de la pestaña.
    pub fn open_tab_in(
        &mut self,
        launch: Launch,
        cwd: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> String {
        let terminal_id = mergeon_agent::terminal_id(NEXT_TERMINAL.fetch_add(1, Ordering::Relaxed));
        let cwd = cwd.unwrap_or_else(|| self.cwd.clone());
        let mut options = TerminalOptions::new(cwd.clone());
        options.program = self.program.clone();
        options.args = self.args.clone();
        options.env_remove = self.env_remove.clone();
        options.shell_integration = self.shell_integration.clone();
        options
            .env
            .insert(ENV_TERMINAL.to_string(), terminal_id.clone());
        if let Some(spool) = &self.agent_env.spool {
            options
                .env
                .insert(ENV_SPOOL.to_string(), spool.to_string_lossy().into_owned());
        }
        let flavor = ShellFlavor::for_program(self.program.as_deref());
        let view = cx.new(|cx| {
            let mut view = TerminalView::new(options, window, cx);
            view.set_shell_flavor(flavor);
            view
        });
        if let Launch::Agent(kind) = launch {
            let command = launch_command(kind, self.agent_env.claude_settings.as_deref(), flavor);
            // La PTY guarda lo escrito hasta que el shell lo lee.
            if let Some(terminal) = view.read(cx).terminal() {
                terminal.write(format!("{command}\r").into_bytes());
            }
        }
        let id = self.next_id;
        self.next_id += 1;
        let subscription = cx.subscribe_in(&view, window, move |panel, _, event, window, cx| {
            panel.handle_view_event(id, event, window, cx)
        });
        self.tabs.push(Tab {
            id,
            terminal_id: terminal_id.clone(),
            launch,
            cwd,
            view,
            _subscription: subscription,
        });
        let previous = self.tabs.get(self.active).map(|tab| tab.id);
        self.active = self.tabs.len() - 1;
        self.show_active(previous);
        self.focus_active(window, cx);
        cx.emit(TerminalPanelEvent::TabOpened(terminal_id.clone()));
        cx.notify();
        terminal_id
    }

    /// Activa y enfoca la pestaña con ese id; `false` si no está en este panel.
    pub fn focus_terminal(
        &mut self,
        terminal_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(index) = self
            .tabs
            .iter()
            .position(|tab| tab.terminal_id == terminal_id)
        else {
            return false;
        };
        self.activate(index, window, cx);
        true
    }

    fn handle_view_event(
        &mut self,
        id: usize,
        event: &TerminalViewEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.iter().find(|tab| tab.id == id) else {
            return;
        };
        let terminal_id = tab.terminal_id.clone();
        let tab_cwd = tab.cwd.clone();
        let codex_tab = tab.launch == Launch::Agent(AgentKind::Codex);
        match event {
            TerminalViewEvent::Exited(_) => self.remove_tab(id, window, cx),
            TerminalViewEvent::TitleChanged(_) => cx.notify(),
            TerminalViewEvent::Focused => {
                // Clic en otro terminal de la división: pasa a ser el activo.
                if let Some(index) = self.tabs.iter().position(|tab| tab.id == id)
                    && index != self.active
                {
                    let previous = self.tabs.get(self.active).map(|tab| tab.id);
                    self.active = index;
                    self.show_active(previous);
                    cx.notify();
                }
                if self
                    .statuses
                    .get(&terminal_id)
                    .is_some_and(|status| status.unseen)
                {
                    cx.emit(TerminalPanelEvent::Seen(terminal_id));
                }
            }
            TerminalViewEvent::Notification { title, body } if codex_tab => {
                let (state, reason) = codex::classify(title.as_deref(), body);
                self.emit_codex(terminal_id, &tab_cwd, state, reason, cx);
            }
            TerminalViewEvent::InputSubmitted if codex_tab => {
                // Enter con Codex en primer plano: empieza (o sigue) un turno.
                let running = tab
                    .view
                    .read(cx)
                    .terminal()
                    .and_then(|terminal| terminal.has_foreground_job())
                    == Some(true);
                let already = self
                    .statuses
                    .get(&terminal_id)
                    .is_some_and(|status| status.state == AgentState::Working);
                if running && !already {
                    self.emit_codex(terminal_id, &tab_cwd, AgentState::Working, None, cx);
                }
            }
            TerminalViewEvent::Notification { .. }
            | TerminalViewEvent::InputSubmitted
            | TerminalViewEvent::Bell => {}
        }
    }

    fn emit_codex(
        &self,
        terminal_id: String,
        cwd: &std::path::Path,
        state: AgentState,
        reason: Option<String>,
        cx: &mut Context<Self>,
    ) {
        cx.emit(TerminalPanelEvent::AgentSignal(AgentRecord {
            agent: AgentKind::Codex,
            session: format!("codex-{terminal_id}"),
            state,
            reason,
            cwd: cwd.to_string_lossy().into_owned(),
            terminal: Some(terminal_id),
            ts: mergeon_agent::now_ms(),
        }));
    }

    pub fn focus_active(&self, window: &mut Window, cx: &mut App) {
        if let Some(tab) = self.tabs.get(self.active) {
            window.focus(&tab.view.focus_handle(cx), cx);
        }
    }

    /// El terminal de la pestaña activa tiene el foco.
    pub fn contains_focus(&self, window: &Window, cx: &App) -> bool {
        self.tabs
            .iter()
            .any(|tab| tab.view.focus_handle(cx).is_focused(window))
    }

    fn activate(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if index < self.tabs.len() {
            let previous = self.tabs.get(self.active).map(|tab| tab.id);
            self.active = index;
            self.show_active(previous);
            self.focus_active(window, cx);
            cx.notify();
        }
    }

    /// Cierra la pestaña; si hay un proceso en primer plano, pregunta antes.
    fn request_close(&mut self, id: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.iter().find(|tab| tab.id == id) else {
            return;
        };
        let view = tab.view.read(cx);
        let busy = view
            .terminal()
            .and_then(|terminal| terminal.has_foreground_job())
            .unwrap_or(false);
        if !busy {
            self.remove_tab(id, window, cx);
            return;
        }
        let title = view.title();
        let panel = cx.entity();
        confirm(
            window,
            cx,
            ConfirmOptions {
                title: "Close terminal?".into(),
                description: format!(
                    "“{title}” is still running a process. Closing the terminal will stop it."
                )
                .into(),
                confirm_text: "Close".into(),
                cancel_text: "Cancel".into(),
                dismiss_value: false,
                variant: ConfirmVariant::Destructive,
            },
            move |confirmed, window, cx| {
                if confirmed {
                    panel.update(cx, |panel, cx| panel.remove_tab(id, window, cx));
                }
            },
        );
    }

    fn remove_tab(&mut self, id: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(index) = self.tabs.iter().position(|tab| tab.id == id) else {
            return;
        };
        let had_focus = self.contains_focus(window, cx);
        // Soltar la vista suelta el terminal: su `Drop` cierra la PTY.
        let tab = self.tabs.remove(index);
        self.statuses.remove(&tab.terminal_id);
        cx.emit(TerminalPanelEvent::TerminalGone(tab.terminal_id));
        let pane = self.panes.iter().position(|id| *id == tab.id);
        self.panes.retain(|id| *id != tab.id);
        if self.panes.len() < 2 {
            self.panes.clear();
        }
        if self.tabs.is_empty() {
            self.active = 0;
            cx.emit(TerminalPanelEvent::Hide);
        } else {
            if self.active > index || self.active >= self.tabs.len() {
                self.active = self.active.saturating_sub(1);
            }
            // Se cerró un terminal de la división: el foco pasa al vecino.
            if let Some(pane) = pane
                && !self.panes.is_empty()
            {
                let neighbor = self.panes[pane.min(self.panes.len() - 1)];
                if let Some(index) = self.tabs.iter().position(|tab| tab.id == neighbor) {
                    self.active = index;
                }
            }
            if had_focus {
                self.focus_active(window, cx);
            }
        }
        cx.notify();
    }

    fn start_resize(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.prevent_default();
        self.resizing = Some(ResizeDrag {
            start_y: event.position.y,
            start_height: self.height,
        });
        cx.stop_propagation();
        cx.notify();
    }

    fn drag_resize(&mut self, event: &MouseMoveEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(drag) = self.resizing else {
            return;
        };
        let max = (window.viewport_size().height * MAX_FRACTION).max(px(MIN_HEIGHT));
        let height = (drag.start_height + (drag.start_y - event.position.y))
            .clamp(px(MIN_HEIGHT), max)
            .round();
        if height != self.height {
            self.height = height;
            cx.notify();
        }
    }

    fn stop_resize(&mut self, cx: &mut Context<Self>) {
        if self.resizing.take().is_some() {
            cx.emit(TerminalPanelEvent::Resized(self.height));
            cx.notify();
        }
    }

    fn render_tab(&self, index: usize, tab: &Tab, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = cx.palette();
        let active = index == self.active;
        let shown = self.panes.contains(&tab.id);
        let title: SharedString = tab.view.read(cx).title();
        let id = tab.id;
        let status = self.statuses.get(&tab.terminal_id);
        let dot = status.and_then(|status| status.dot(palette));
        let tooltip = status.map(TabAgentStatus::describe);
        let tab_icon = match tab.launch {
            Launch::Shell => Lucide::SquareTerminal,
            Launch::Agent(AgentKind::Claude) => Lucide::Sparkles,
            Launch::Agent(AgentKind::Codex) => Lucide::Bot,
        };
        div()
            .id(("terminal-tab", id))
            .group("terminal-tab")
            .flex()
            .items_center()
            .gap_1p5()
            .h(px(24.))
            .pl_2()
            .pr_1()
            .max_w(px(220.))
            .rounded_md()
            .text_xs()
            .cursor_pointer()
            .text_color(if active || shown {
                palette.foreground
            } else {
                palette.muted_foreground
            })
            .when(active, |tab| tab.bg(palette.bg_pressed))
            .when(!active, |tab| tab.hover(|style| style.bg(palette.bg_hover)))
            .on_click(cx.listener(move |panel, _: &ClickEvent, window, cx| {
                panel.activate(index, window, cx)
            }))
            .on_mouse_down(
                MouseButton::Middle,
                cx.listener(move |panel, _: &MouseDownEvent, window, cx| {
                    panel.request_close(id, window, cx)
                }),
            )
            .when_some(tooltip, |tab, text| tab.tooltip(mergeon_ui::tooltip(text)))
            .child(
                div()
                    .relative()
                    .flex_shrink_0()
                    .child(icon(tab_icon).size_3p5())
                    .when_some(dot, |slot, color| {
                        slot.child(
                            div()
                                .id(("terminal-tab-agent", id))
                                .absolute()
                                .top(px(-2.))
                                .right(px(-3.))
                                .size(px(7.))
                                .rounded_full()
                                .border_1()
                                .border_color(palette.background)
                                .bg(color),
                        )
                    }),
            )
            .child(div().min_w_0().truncate().child(title))
            .child(
                div()
                    .id(("terminal-tab-close", id))
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(18.))
                    .rounded_sm()
                    .flex_shrink_0()
                    .text_color(palette.muted_foreground)
                    .hover(|style| style.bg(palette.bg_hover).text_color(palette.foreground))
                    .tooltip(mergeon_ui::tooltip("Close terminal"))
                    .on_click(cx.listener(move |panel, _: &ClickEvent, window, cx| {
                        cx.stop_propagation();
                        panel.request_close(id, window, cx)
                    }))
                    .child(icon(Lucide::X).size_3()),
            )
    }
}

impl Render for TerminalPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = *cx.palette();
        let resizing = self.resizing.is_some();
        let tabs = self
            .tabs
            .iter()
            .enumerate()
            .map(|(index, tab)| self.render_tab(index, tab, cx).into_any_element())
            .collect::<Vec<_>>();
        let visible = self.visible_tabs();
        let split = visible.len() > 1;
        let active_id = self.tabs.get(self.active).map(|tab| tab.id);
        let panes = visible
            .iter()
            .enumerate()
            .filter_map(|(position, id)| {
                let tab = self.tabs.iter().find(|tab| tab.id == *id)?;
                Some(
                    div()
                        .id(("terminal-pane", *id))
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .when(position > 0, |pane| {
                            pane.border_l_1().border_color(palette.border)
                        })
                        // En la división, una raya arriba dice cuál recibe el teclado.
                        .when(split, |pane| {
                            pane.border_t_2().border_color(if active_id == Some(*id) {
                                palette.primary.opacity(0.7)
                            } else {
                                palette.background
                            })
                        })
                        .child(tab.view.clone())
                        .into_any_element(),
                )
            })
            .collect::<Vec<_>>();

        div()
            .id("terminal-panel")
            .relative()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .h(self.height)
            .w_full()
            .on_action(cx.listener(Self::split_action))
            .border_t_1()
            .border_color(palette.border)
            .bg(palette.background)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .h(px(HEADER_HEIGHT))
                    .px_1p5()
                    .flex_shrink_0()
                    .border_b_1()
                    .border_color(palette.border_hair)
                    .child(
                        div()
                            .id("terminal-tabs")
                            .flex()
                            .items_center()
                            .gap_1()
                            .min_w_0()
                            .overflow_x_scroll()
                            .children(tabs),
                    )
                    .child(
                        mergeon_ui::button("terminal-new-tab")
                            .ghost()
                            .xs()
                            .icon(Lucide::Plus)
                            .tooltip("New terminal")
                            .on_click(cx.listener(|panel, _: &ClickEvent, window, cx| {
                                panel.add_tab(window, cx)
                            })),
                    )
                    .child({
                        let panel = cx.entity();
                        mergeon_ui::button("terminal-new-agent")
                            .ghost()
                            .xs()
                            .icon(Lucide::Bot)
                            .tooltip("New agent terminal")
                            .dropdown_menu_items(move |_, _| {
                                [AgentKind::Claude, AgentKind::Codex]
                                    .into_iter()
                                    .map(|kind| {
                                        let panel = panel.clone();
                                        MenuItem::new(kind.label())
                                            .icon(match kind {
                                                AgentKind::Claude => Lucide::Sparkles,
                                                AgentKind::Codex => Lucide::Bot,
                                            })
                                            .on_click(move |window, cx| {
                                                panel.update(cx, |panel, cx| {
                                                    panel.open_tab(Launch::Agent(kind), window, cx)
                                                });
                                            })
                                    })
                                    .collect()
                            })
                    })
                    .child(div().flex_1())
                    .child(
                        mergeon_ui::button("terminal-split")
                            .ghost()
                            .xs()
                            .icon(Lucide::Columns2)
                            .tooltip(if cfg!(target_os = "macos") {
                                "Split terminal (⌘D)"
                            } else {
                                "Split terminal (Ctrl+Shift+D)"
                            })
                            .disabled(self.panes.len() >= MAX_PANES)
                            .on_click(cx.listener(|panel, _: &ClickEvent, window, cx| {
                                panel.split(window, cx);
                            })),
                    )
                    .child(
                        mergeon_ui::button("terminal-hide")
                            .ghost()
                            .xs()
                            .icon(Lucide::ChevronDown)
                            .tooltip("Hide terminal panel")
                            .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
                                cx.emit(TerminalPanelEvent::Hide)
                            })),
                    ),
            )
            .child(div().flex().flex_1().min_h_0().children(panes))
            .child(
                // El borde superior se arrastra para cambiar el alto. Va el último para
                // quedar encima de la cabecera en el hit test.
                div()
                    .id("terminal-panel-resizer")
                    .absolute()
                    .top(px(-4.))
                    .left_0()
                    .right_0()
                    .h(px(8.))
                    .cursor_row_resize()
                    .when(resizing, |handle| handle.bg(palette.primary.opacity(0.42)))
                    .hover(|style| style.bg(palette.primary.opacity(0.42)))
                    .on_mouse_down(MouseButton::Left, cx.listener(Self::start_resize))
                    .child(
                        canvas(|_, _, _| (), {
                            let panel = cx.entity();
                            move |_, _, window, _| {
                                if !resizing {
                                    return;
                                }
                                let move_panel = panel.clone();
                                window.on_mouse_event(
                                    move |event: &MouseMoveEvent, phase, window, cx| {
                                        if phase.bubble() {
                                            move_panel.update(cx, |panel, cx| {
                                                panel.drag_resize(event, window, cx)
                                            });
                                        }
                                    },
                                );
                                let up_panel = panel.clone();
                                window.on_mouse_event(move |_: &MouseUpEvent, phase, _, cx| {
                                    if phase.bubble() {
                                        up_panel.update(cx, |panel, cx| panel.stop_resize(cx));
                                    }
                                });
                            }
                        })
                        .absolute()
                        .size_full(),
                    ),
            )
    }
}
