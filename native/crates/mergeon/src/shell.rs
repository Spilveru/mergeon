//! Cáscara de la aplicación (`App.vue`): la barra de título con las pestañas
//! de proyecto, "+" (abrir repositorio) tras ellas y, en su borde derecho, la
//! lista de repositorios, el log de operaciones y Settings; debajo, el
//! contenido (inicio, ajustes o el espacio de trabajo del repositorio activo).
//!
//! Ya no hay barra de actividad lateral: sus botones caben en la barra de
//! título y la app gana 48px de ancho en todas las vistas.

use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;
use std::sync::Arc;

use futures::StreamExt as _;
use futures::channel::mpsc;
use gpui_kit::Focusable as _;
use gpui_kit::TestSupportExt as _;
use gpui_kit::component::{ActiveTheme, TitleBar};
use gpui_kit::prelude::*;
use gpui_kit::{
    Context, Entity, FontWeight, MouseButton, ScrollHandle, SharedString, Subscription, Window,
    div, px,
};
use mergeon_app::shell::WindowRequest;
use mergeon_app::{AppEvent, AppModel, OpenRemoteRepoTab, RepositoryTabLabel};
use mergeon_model::keyboard_shortcuts::{ShortcutAction, effective_combo_label};
use mergeon_observe::{ObserveConnectionState, ObserveEvent};
use mergeon_ui::menu::{MenuItem, MenuTriggerExt as _};
use mergeon_ui::style::text;
use mergeon_ui::{
    ActivePaletteExt, IconTone, Lucide, Radius, SpinnerColor, SpinnerSize, ThemePreference,
};
use mergeon_updater::UpdateStatus;
use mergeon_view_canvas::{CanvasView, CanvasViewEvent};
use mergeon_view_home::{HomeView, SettingsEvent, SettingsView};
use mergeon_view_sidebar::{Sidebar, SidebarEvent};
use mergeon_view_toolbar::{
    HistoryPosition, OperationStatusSlot, StatusBarView, ToolbarEvent, ToolbarView,
};

use crate::commands::{self, COMMANDS, Command, CommandContext, Picker};
use crate::file_index::FileIndex;
use crate::palette::{
    CommandPalette, DEFAULT_PLACEHOLDER, FileIntent, PaletteAction, PaletteEntry, PaletteEvent,
};
use crate::views;
use crate::workspace::{RepositoryWorkspaceEvent, RepositoryWorkspaceView, insertion_marker};
use crate::workspace_switcher::{WorkspaceItem, WorkspaceSwitcher, WorkspaceSwitcherEvent};
use mergeon_model::command_palette::PaletteKind;
use mergeon_model::workspace_tabs::FileTabDescriptor;
use mergeon_ui::dialog::{AppDialog, DialogId, DialogWidth};
use mergeon_view_sidebar::SidebarCommand;

const TAB_BAR_HEIGHT: f32 = 36.0;
/// Alto de la fila de los menús y los botones de la ventana (Windows y Linux).
const MENU_ROW_HEIGHT: f32 = 28.0;
/// Ancho máximo de una pestaña (el nombre se corta con elipsis). Las pestañas
/// no se encogen por debajo de su contenido, como en VS Code y Zed: con
/// muchas, la tira se desplaza (rueda), la activa se trae a la vista y "▾"
/// las lista todas.
const TAB_MAX_WIDTH: f32 = 220.0;

/// Un botón de solo ícono del borde de la barra de título.
struct TitleBarButton {
    id: &'static str,
    icon: Lucide,
    tooltip: SharedString,
    active: bool,
    /// Punto de aviso (errores sin ver, actualización disponible).
    dot: Option<gpui_kit::Hsla>,
}

/// Qué marca lleva una pestaña de repositorio junto al nombre. El color se
/// reserva para lo que pide atención; los cambios sin commitear son lo normal
/// y van en gris.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TabMark {
    None,
    /// Cambios locales sin commitear (punto neutro).
    Dirty,
    /// Merge, rebase, cherry-pick… a medias (punto `warning`).
    Operation,
    /// Conflictos sin resolver (punto `destructive`).
    Conflict,
}

impl TabMark {
    fn describe(self) -> Option<&'static str> {
        match self {
            TabMark::None => None,
            TabMark::Dirty => Some("Uncommitted changes"),
            TabMark::Operation => Some("Operation in progress"),
            TabMark::Conflict => Some("Merge conflicts"),
        }
    }
}

/// Una pestaña de la barra de título (Home, un repositorio o Settings).
struct ProjectTab {
    id: SharedString,
    icon: Lucide,
    /// Tono `active`/`muted` del ícono, como las pestañas de repositorio.
    icon_active_tone: bool,
    name: SharedString,
    /// Carpeta que distingue a un repositorio de otro con el mismo nombre.
    suffix: Option<SharedString>,
    title: Option<SharedString>,
    active: bool,
    mark: TabMark,
    /// Operación en curso o en cola (spinner en lugar del ícono).
    busy: bool,
    closable: bool,
    /// Solo en las de repositorio: menú contextual y arrastre.
    repository: Option<RepositoryTabMenu>,
    /// Un agente de sus terminales trabaja o pide atención.
    agent: Option<RepositoryAgentMark>,
}

/// Lo que la pestaña de un repositorio muestra del agente más urgente de sus
/// terminales.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RepositoryAgentMark {
    state: mergeon_agent::AgentState,
    /// "Claude Code needs your input: Permission: Bash".
    text: String,
}

impl RepositoryAgentMark {
    fn for_repository(model: &AppModel, path: &str) -> Option<Self> {
        let status = model.agent_attention_for_repository(path)?;
        let mark = mergeon_agent::AgentMark::new(&status.record, status.unseen)?;
        Some(Self {
            state: mark.state,
            text: mark.text,
        })
    }

    fn color(&self, palette: &mergeon_ui::Palette) -> gpui_kit::Hsla {
        use mergeon_agent::AgentState;
        match self.state {
            AgentState::NeedsInput => palette.warning.into(),
            AgentState::Finished => palette.success.into(),
            AgentState::Error => palette.destructive.into(),
            AgentState::Working | AgentState::Idle => palette.info.into(),
        }
    }
}

/// Lo que la pestaña de un repositorio necesita para su menú y su arrastre.
#[derive(Clone)]
struct RepositoryTabMenu {
    index: usize,
    id: String,
    path: String,
    label: SharedString,
    is_last: bool,
    is_only: bool,
}

/// Lo que la barra lee de cada repositorio abierto.
#[derive(Debug, Clone, PartialEq)]
struct RepositoryTabInfo {
    id: String,
    path: String,
    label: RepositoryTabLabel,
    mark: TabMark,
    busy: bool,
    agent: Option<RepositoryAgentMark>,
}

/// Pestaña de repositorio que se está arrastrando.
#[derive(Clone)]
struct DraggedRepositoryTab {
    index: usize,
    label: SharedString,
}

/// Lo que se ve bajo el puntero al arrastrar una pestaña.
struct DragPreview {
    label: SharedString,
}

impl Render for DragPreview {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = *cx.palette();
        div()
            .px_3()
            .py_1()
            .rounded(Radius::Xl.px(cx))
            .border_1()
            .border_color(palette.border_base)
            .bg(palette.bg_raised)
            .text_size(text::BODY)
            .text_color(palette.text_1)
            .child(self.label.clone())
    }
}

/// Una acción del modelo que puede invocarse varias veces.
type ModelAction = Rc<dyn Fn(&mut AppModel, &mut Context<AppModel>)>;

/// Lo que hace una pestaña al cerrarse (botón y clic central).
type TabCloseHandler = Rc<dyn Fn(&mut AppShell, &mut Context<AppShell>)>;

/// Menú contextual de una pestaña de repositorio.
fn repository_tab_menu(
    model: &Entity<AppModel>,
    tab: &RepositoryTabMenu,
    cx: &gpui_kit::App,
) -> Vec<MenuItem> {
    let action = |run: ModelAction| {
        let model = model.clone();
        move |_: &mut Window, cx: &mut gpui_kit::App| {
            let run = run.clone();
            model.update(cx, move |model, cx| run(model, cx));
        }
    };
    let id = tab.id.clone();
    let close = {
        let id = id.clone();
        action(Rc::new(move |model, cx| {
            model
                .request_close_repositories(vec![id.clone()], cx)
                .detach();
        }))
    };
    let close_others = {
        let id = id.clone();
        action(Rc::new(move |model, cx| {
            model.close_other_repositories(&id, cx).detach();
        }))
    };
    let close_right = {
        let id = id.clone();
        action(Rc::new(move |model, cx| {
            model.close_repositories_to_the_right(&id, cx).detach();
        }))
    };
    let reveal = {
        let path = tab.path.clone();
        action(Rc::new(move |model, cx| {
            model.show_item_in_folder(&path, cx).detach();
        }))
    };
    let open_in_editor = {
        let path = tab.path.clone();
        action(Rc::new(move |model, cx| {
            model.open_in_editor(&path, None, cx).detach();
        }))
    };
    let copy_path = {
        let path = tab.path.clone();
        move |_: &mut Window, cx: &mut gpui_kit::App| {
            cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(path.clone()));
        }
    };
    let new_workspace_with_repo = {
        let path = tab.path.clone();
        action(Rc::new(move |model, cx| {
            model
                .prompt_create_workspace(vec![path.clone()], cx)
                .detach();
        }))
    };

    let (workspaces, close_shortcut): (Vec<(String, String, bool)>, Option<String>) = {
        let read = model.read(cx);
        let workspaces = read
            .workspaces()
            .iter()
            .map(|workspace| {
                (
                    workspace.id.clone(),
                    workspace.name.clone(),
                    read.is_repository_in_workspace(&tab.path, &workspace.id),
                )
            })
            .collect();
        // `mod+w` cierra documentos; el repositorio, `mod+shift+w` (o lo que el
        // usuario haya configurado).
        let close_shortcut = effective_combo_label(
            ShortcutAction::CloseRepository,
            read.keyboard_shortcuts(),
            cfg!(target_os = "macos"),
        );
        (workspaces, close_shortcut)
    };

    let workspace_entry = if workspaces.is_empty() {
        MenuItem::new("New workspace with this repository…")
            .icon(Lucide::Folders)
            .on_click(new_workspace_with_repo)
    } else {
        let mut sub_items: Vec<MenuItem> = workspaces
            .into_iter()
            .map(|(ws_id, ws_name, is_member)| {
                let path = tab.path.clone();
                let toggle = action(Rc::new(move |model, cx| {
                    if is_member {
                        model.remove_repository_from_workspace(&path, &ws_id, cx);
                    } else {
                        model.add_repository_to_workspace(&path, &ws_id, cx);
                    }
                }));
                MenuItem::new(ws_name).checked(is_member).on_click(toggle)
            })
            .collect();
        sub_items.push(MenuItem::separator());
        sub_items.push(
            MenuItem::new("New workspace with this repository…")
                .icon(Lucide::Plus)
                .on_click(new_workspace_with_repo),
        );
        MenuItem::submenu("Workspaces", sub_items).icon(Lucide::Folders)
    };

    let mut close_item = MenuItem::new("Close").icon(Lucide::X).on_click(close);
    if let Some(shortcut) = close_shortcut {
        close_item = close_item.shortcut(shortcut);
    }
    vec![
        close_item,
        MenuItem::new("Close others")
            .disabled(tab.is_only)
            .on_click(close_others),
        MenuItem::new("Close to the right")
            .disabled(tab.is_last)
            .on_click(close_right),
        MenuItem::separator(),
        workspace_entry,
        MenuItem::separator(),
        MenuItem::new("Copy path")
            .icon(Lucide::Copy)
            .on_click(copy_path),
        MenuItem::new("Show in folder")
            .icon(Lucide::FolderOpen)
            .on_click(reveal),
        MenuItem::new("Open in editor")
            .icon(Lucide::CodeXml)
            .on_click(open_in_editor),
    ]
}

/// Si una acción de la paleta trabaja sobre el repositorio activo (y por
/// tanto hay que volver al que lo era al abrirla).
fn palette_action_uses_repository(action: &PaletteAction) -> bool {
    use ShortcutAction as A;
    match action {
        PaletteAction::OpenRepository { .. }
        | PaletteAction::OpenRecent { .. }
        | PaletteAction::SelectWorkspace { .. } => false,
        PaletteAction::Branch(_)
        | PaletteAction::RemoteBranch { .. }
        | PaletteAction::File { .. }
        | PaletteAction::FileHistory { .. }
        | PaletteAction::Compare { .. }
        | PaletteAction::Fixup { .. }
        | PaletteAction::PullRequest { .. } => true,
        PaletteAction::Command(command) => !matches!(
            command,
            Command::GoHome
                | Command::ToggleTheme
                | Command::Scope(_)
                | Command::CreateWorkspace
                | Command::RenameWorkspace
                | Command::DeleteWorkspace
                | Command::PairRemoteMachine
                | Command::OpenRemoteWatchSettings
                | Command::GoToWaitingAgent
                | Command::InstallClaudeHooks
                | Command::UninstallClaudeHooks
                | Command::Pick(Picker::Workspace)
                | Command::Shortcut(
                    A::OpenRepository
                        | A::CloneFromGitHub
                        | A::CloneFromUrl
                        | A::ReloadApplication
                        | A::Quit
                        | A::MinimizeWindow
                        | A::ToggleDevTools
                        | A::OpenPreferences
                        | A::OpenShortcutsHelp
                        | A::ShowOperationsLog
                        | A::ReopenClosedRepository
                        | A::NextRepositoryTab
                        | A::PreviousRepositoryTab
                        | A::SelectRepositoryTab(_)
                        | A::OpenCommandPalette
                        | A::SwitchWorkspace
                )
        ),
    }
}

/// Commit seleccionado (1-based) y commits cargados en el historial de un
/// espacio de trabajo; `None` mientras no hay historial cargado.
fn history_position(
    workspace: &Entity<RepositoryWorkspaceView>,
    cx: &gpui_kit::App,
) -> Option<HistoryPosition> {
    let commits = workspace.read(cx).commits().read(cx);
    let rows = commits.commits();
    if rows.is_empty() {
        return None;
    }
    let selected = commits.selected_commit().and_then(|selected| {
        rows.iter()
            .position(|row| row.full_hash == selected.full_hash && row.hash == selected.hash)
            .map(|index| index + 1)
    });
    Some(HistoryPosition {
        selected,
        total: rows.len(),
    })
}

/// Resumen de un grupo de repositorios para el selector de la barra de título.
#[derive(Debug, Clone, PartialEq, Eq)]
struct WorkspaceSummary {
    id: String,
    name: String,
    repo_count: usize,
}

/// Lo que la cáscara pinta del modelo (rail, pestañas y qué contenido va
/// debajo). Solo se repinta si cambia; lo de dentro de cada vista hija lo
/// vigila esa vista.
#[derive(Debug, Clone, PartialEq)]
struct ShellState {
    /// Lo que pinta cada pestaña de repositorio visible en el workspace activo.
    tabs: Vec<RepositoryTabInfo>,
    /// Ids de todos los repositorios abiertos (para conservar vistas montadas
    /// al cambiar de workspace y mostrar el contador de "All").
    open_repo_ids: Vec<String>,
    /// Posición del repositorio activo dentro de `tabs`.
    active_tab_index: Option<usize>,
    /// Id del repositorio activo.
    active_repo_id: Option<String>,
    /// Pestañas remotas de solo lectura abiertas por Tailscale.
    remote_tabs: Vec<OpenRemoteRepoTab>,
    /// Id de la pestaña remota activa.
    active_remote_tab_id: Option<String>,
    workspaces: Vec<WorkspaceSummary>,
    active_workspace_id: Option<String>,
    settings_tab_open: bool,
    show_preferences: bool,
    restoring: bool,
    unseen_errors: bool,
    update_status: UpdateStatus,
    keyboard_shortcuts: BTreeMap<String, String>,
}

impl ShellState {
    fn read(model: &AppModel) -> Self {
        let visible = model.visible_repositories();
        let active_repo_id = model.active_repository().map(|repo| repo.id.clone());
        let active_tab_index = active_repo_id
            .as_deref()
            .and_then(|active_id| visible.iter().position(|repo| repo.id == active_id));
        Self {
            tabs: visible
                .into_iter()
                .zip(model.repository_tab_labels())
                .map(|(repo, label)| RepositoryTabInfo {
                    id: repo.id.clone(),
                    path: repo.path.clone(),
                    label,
                    mark: if repo.conflict_state.in_conflict {
                        TabMark::Conflict
                    } else if repo
                        .operation_state
                        .as_ref()
                        .is_some_and(|state| state.in_progress)
                    {
                        TabMark::Operation
                    } else if repo.is_dirty {
                        TabMark::Dirty
                    } else {
                        TabMark::None
                    },
                    busy: repo.mutation_queue.active.is_some()
                        || !repo.mutation_queue.queued.is_empty(),
                    agent: RepositoryAgentMark::for_repository(model, &repo.path),
                })
                .collect(),
            open_repo_ids: model
                .open_repositories()
                .iter()
                .map(|repo| repo.id.clone())
                .collect(),
            active_tab_index,
            active_repo_id,
            remote_tabs: model.open_remote_tabs().to_vec(),
            active_remote_tab_id: model.active_remote_tab_id().map(str::to_string),
            workspaces: model
                .workspaces()
                .iter()
                .map(|workspace| WorkspaceSummary {
                    id: workspace.id.clone(),
                    name: workspace.name.clone(),
                    repo_count: workspace.repositories.len(),
                })
                .collect(),
            active_workspace_id: model.active_workspace_id().map(str::to_string),
            settings_tab_open: model.settings_tab_open(),
            show_preferences: model.show_preferences(),
            restoring: model.is_restoring_workspace(),
            unseen_errors: model.operations_log().unseen_errors > 0,
            update_status: model.updater_state().status,
            keyboard_shortcuts: model.keyboard_shortcuts().clone(),
        }
    }
}

/// La cáscara de la ventana, para quien solo tiene `App` (el atajo de la
/// paleta llega como acción global).
pub struct ShellHandle(pub gpui_kit::WeakEntity<AppShell>);

impl gpui_kit::Global for ShellHandle {}

/// El repositorio activo al abrir la paleta: sus acciones van a él.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaletteTarget {
    pub repo_id: String,
    pub repo_path: String,
}

/// Cómo se abre la paleta: la de siempre o como selector de un comando.
#[derive(Debug, Clone, Default)]
struct PaletteOptions {
    placeholder: Option<String>,
    /// La consulta con la que empieza (un prefijo como `/`).
    query: Option<String>,
    /// Con los archivos del repositorio, y qué hace uno elegido.
    files: Option<FileIntent>,
}

struct OpenPalette {
    dialog: DialogId,
    view: Entity<CommandPalette>,
    _subscriptions: Vec<Subscription>,
}

struct OpenWorkspaceSwitcher {
    dialog: DialogId,
    view: Entity<WorkspaceSwitcher>,
    _subscriptions: Vec<Subscription>,
}

enum RemoteStreamMessage {
    Event(Box<ObserveEvent>),
    State(ObserveConnectionState),
}

struct RemoteCanvasEntry {
    view: Entity<CanvasView>,
    _subscription: Option<mergeon_remote_client::EventSubscription>,
    _event_subscription: Subscription,
    _pump: gpui_kit::Task<()>,
}

/// Un menú de la barra de título (Windows y Linux): su nombre y las filas ya
/// construidas una vez, para no rehacerlas en cada fotograma.
struct TitleBarMenu {
    name: SharedString,
    items: Rc<Vec<mergeon_ui::menu::MenuItem>>,
}

pub struct AppShell {
    model: Entity<AppModel>,
    shown: ShellState,
    workspaces: HashMap<String, Entity<RepositoryWorkspaceView>>,
    workspace_subscriptions: HashMap<String, Subscription>,
    remote_canvases: HashMap<String, RemoteCanvasEntry>,
    zen_mode: bool,
    toolbar: Entity<ToolbarView>,
    operation_status: Entity<OperationStatusSlot>,
    status_bar: Entity<StatusBarView>,
    sidebar: Entity<Sidebar>,
    home: Entity<HomeView>,
    settings: Entity<SettingsView>,
    /// Scroll de la tira de pestañas de proyecto.
    tab_scroll: ScrollHandle,
    /// Pestaña que se trajo a la vista por última vez: hijo de la tira,
    /// número de repositorios y lo que cambia su ancho (punto, spinner).
    scrolled_tab: Option<(usize, usize, bool, bool)>,
    /// Archivos de cada repositorio para "Go to file…".
    file_index: Entity<FileIndex>,
    /// Menús de la ventana para Windows y Linux (`AppMenuBar` no encaja en una
    /// fila tan baja; se pintan con los botones de `mergeon_ui`).
    /// En macOS los lleva la barra del sistema y no se dibujan aquí.
    app_menus: Vec<TitleBarMenu>,
    palette: Option<OpenPalette>,
    workspace_switcher: Option<OpenWorkspaceSwitcher>,
    _subscriptions: Vec<Subscription>,
}

impl AppShell {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let model = AppModel::global(cx);
        cx.set_global(ShellHandle(cx.entity().downgrade()));
        let initial_shortcuts = model.read(cx).keyboard_shortcuts().clone();
        if !initial_shortcuts.is_empty() {
            crate::rebind_shortcuts(&initial_shortcuts, cx);
        }
        let sidebar = cx.new(|cx| Sidebar::new(window, cx));
        let home = cx.new(|cx| HomeView::new(window, cx));
        let settings = cx.new(|cx| SettingsView::new(window, cx));
        let toolbar = cx.new(|cx| ToolbarView::new(window, cx));
        let subscriptions = vec![
            cx.subscribe_in(
                &toolbar,
                window,
                |this, _, event: &ToolbarEvent, window, cx| match event {
                    ToolbarEvent::OpenBranchPicker => this.open_branch_picker(window, cx),
                },
            ),
            cx.subscribe_in(&sidebar, window, Self::handle_sidebar_event),
            cx.subscribe(&settings, |this, _, event: &SettingsEvent, cx| {
                if matches!(event, SettingsEvent::Close) {
                    this.model
                        .update(cx, |model, cx| model.hide_preferences(cx));
                }
            }),
            cx.observe(&model, |this: &mut Self, model, cx| {
                let state = ShellState::read(model.read(cx));
                if state != this.shown {
                    let view_switched = state.active_repo_id != this.shown.active_repo_id
                        || state.active_remote_tab_id != this.shown.active_remote_tab_id
                        || (state.settings_tab_open && state.show_preferences)
                            != (this.shown.settings_tab_open && this.shown.show_preferences);
                    this.shown = state;
                    if view_switched && this.zen_mode {
                        this.exit_zen_mode(cx);
                    }
                    cx.notify();
                }
            }),
            cx.subscribe_in(&model, window, Self::handle_app_event),
            cx.observe_window_activation(window, |this, window, cx| {
                let focused = window.is_window_active();
                this.model
                    .update(cx, |model, cx| model.set_window_focused(focused, cx));
            }),
        ];
        let this = cx.weak_entity();
        cx.defer(move |cx| {
            this.update(cx, |this, cx| {
                let state = ShellState::read(this.model.read(cx));
                if state != this.shown {
                    this.shown = state;
                    cx.notify();
                }
            })
            .ok();
        });
        Self {
            shown: ShellState::read(model.read(cx)),
            model,
            workspaces: HashMap::new(),
            workspace_subscriptions: HashMap::new(),
            remote_canvases: HashMap::new(),
            zen_mode: false,
            toolbar,
            operation_status: cx.new(|cx| OperationStatusSlot::new(window, cx)),
            status_bar: cx.new(|cx| StatusBarView::new(window, cx)),
            sidebar,
            home,
            settings,
            tab_scroll: ScrollHandle::new(),
            scrolled_tab: None,
            file_index: cx.new(|_| FileIndex::new()),
            app_menus: if cfg!(target_os = "macos") {
                Vec::new()
            } else {
                crate::menus::app_menus()
                    .into_iter()
                    .map(|menu| {
                        let menu = menu.owned();
                        TitleBarMenu {
                            name: menu.name.clone(),
                            items: Rc::new(crate::menus::ui_items(&menu.items)),
                        }
                    })
                    .collect()
            },
            palette: None,
            workspace_switcher: None,
            _subscriptions: subscriptions,
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn file_index(&self) -> &Entity<FileIndex> {
        &self.file_index
    }

    /// El espacio de trabajo montado de un repositorio.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn workspace(&self, repo_id: &str) -> Option<&Entity<RepositoryWorkspaceView>> {
        self.workspaces.get(repo_id)
    }

    /// La paleta abierta, si la hay.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn command_palette(&self) -> Option<&Entity<CommandPalette>> {
        self.palette.as_ref().map(|open| &open.view)
    }

    /// El selector rápido de workspaces abierto, si lo hay.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn workspace_switcher(&self) -> Option<&Entity<WorkspaceSwitcher>> {
        self.workspace_switcher.as_ref().map(|open| &open.view)
    }

    /// Tooltip actual del botón selector de workspaces de la barra de título.
    pub(crate) fn workspace_switcher_tooltip(&self) -> String {
        let active_name = self.shown.active_workspace_id.as_deref().and_then(|id| {
            self.shown
                .workspaces
                .iter()
                .find(|ws| ws.id == id)
                .map(|ws| ws.name.as_str())
        });
        let base = match active_name {
            Some(name) => format!("Workspace: {name}"),
            None => "Workspace: All repositories".to_string(),
        };
        tooltip_with_shortcut(
            &base,
            ShortcutAction::SwitchWorkspace,
            &self.shown.keyboard_shortcuts,
            cfg!(target_os = "macos"),
        )
    }

    /// Lo que lista la paleta: comandos, repositorios y las ramas del
    /// repositorio activo (los archivos llegan aparte).
    fn palette_entries(&self, cx: &gpui_kit::App) -> Vec<PaletteEntry> {
        let model = self.model.read(cx);
        let context = CommandContext::read(model);
        let shortcuts = model.keyboard_shortcuts();
        let mut entries: Vec<PaletteEntry> = COMMANDS
            .iter()
            .filter(|spec| spec.visible(model))
            .map(|spec| PaletteEntry {
                kind: PaletteKind::Command,
                icon: spec.icon,
                label: spec.display_label(model).into(),
                context: spec.group.into(),
                shortcut: spec.shortcut_label_with(shortcuts).map(Into::into),
                enabled: spec.available(context),
                action: PaletteAction::Command(spec.command),
            })
            .collect();

        let active = model.active_repository_index();
        let open = model.open_repositories();
        let open_suffixes = mergeon_model::repositories::distinguishing_parent_suffixes(
            open.iter()
                .map(|repo| (repo.name.as_str(), repo.path.as_str())),
        );
        for (index, (repo, suffix)) in open.iter().zip(open_suffixes).enumerate() {
            let label = RepositoryTabLabel {
                name: repo.name.clone(),
                suffix,
            };
            entries.push(PaletteEntry {
                kind: PaletteKind::Repository,
                icon: Lucide::FolderGit2,
                label: label.text().into(),
                context: if active == Some(index) {
                    format!("Current · {}", repo.path).into()
                } else {
                    repo.path.clone().into()
                },
                shortcut: None,
                enabled: true,
                action: PaletteAction::OpenRepository {
                    id: repo.id.clone(),
                },
            });
        }
        for recent in model.recent_repositories() {
            if open.iter().any(|repo| repo.path == recent.path) {
                continue;
            }
            entries.push(PaletteEntry {
                kind: PaletteKind::Repository,
                icon: Lucide::Clock,
                label: recent.name.clone().into(),
                context: format!("Recent · {}", recent.path).into(),
                shortcut: None,
                enabled: true,
                action: PaletteAction::OpenRecent {
                    path: recent.path.clone(),
                },
            });
        }

        if let Some(repo) = model.active_repository() {
            for branch in repo.branches.iter().filter(|branch| !branch.is_remote) {
                entries.push(PaletteEntry {
                    kind: PaletteKind::Branch,
                    icon: Lucide::GitBranch,
                    label: branch.name.clone().into(),
                    context: if branch.active {
                        "Current branch".into()
                    } else {
                        match &branch.upstream {
                            Some(upstream) => format!("Local · {upstream}").into(),
                            None => "Local branch".into(),
                        }
                    },
                    shortcut: None,
                    enabled: !branch.active,
                    action: PaletteAction::Branch(branch.name.clone()),
                });
            }
            for remote in &repo.remotes {
                for branch in remote.branches.iter().filter(|branch| *branch != "HEAD") {
                    entries.push(PaletteEntry {
                        kind: PaletteKind::Branch,
                        icon: Lucide::Globe,
                        label: format!("{}/{branch}", remote.name).into(),
                        context: "Remote branch".into(),
                        shortcut: None,
                        enabled: true,
                        action: PaletteAction::RemoteBranch {
                            remote: remote.name.clone(),
                            branch: branch.clone(),
                        },
                    });
                }
            }
        }
        entries
    }

    /// Ctrl+Shift+P / ⌘⇧P: abre la paleta sobre el repositorio activo.
    pub fn open_command_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(open) = &self.palette {
            if mergeon_ui::dialog::open_count(window, cx) > 0 {
                let input = open.view.read(cx).input().clone();
                let handle = input.read(cx).focus_handle(cx);
                window.focus(&handle, cx);
                return;
            }
            self.palette = None;
        }
        // Encima de otro diálogo, no.
        if mergeon_ui::dialog::open_count(window, cx) > 0 {
            return;
        }

        let target = self
            .model
            .read(cx)
            .active_repository()
            .map(|repo| PaletteTarget {
                repo_id: repo.id.clone(),
                repo_path: repo.path.clone(),
            });
        let entries = self.palette_entries(cx);
        let options = PaletteOptions {
            files: Some(FileIntent::Open),
            ..PaletteOptions::default()
        };
        self.show_palette(entries, options, target, window, cx);
    }

    /// Clic en la rama de la barra: la paleta con solo las ramas (`@`).
    pub fn open_branch_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if mergeon_ui::dialog::open_count(window, cx) > 0 {
            return;
        }
        let target = self
            .model
            .read(cx)
            .active_repository()
            .map(|repo| PaletteTarget {
                repo_id: repo.id.clone(),
                repo_path: repo.path.clone(),
            });
        if target.is_none() {
            return;
        }
        let entries = self.palette_entries(cx);
        let options = PaletteOptions {
            placeholder: Some("Switch branch… (type a name)".to_string()),
            query: Some(
                mergeon_model::command_palette::PaletteScope::Branches
                    .prefix()
                    .to_string(),
            ),
            files: None,
        };
        self.show_palette(entries, options, target, window, cx);
    }

    /// Los comandos que piden elegir algo ("File history…", "Compare with
    /// current branch…", "Fixup into…") reabren la paleta con esa lista,
    /// sobre el mismo repositorio.
    fn open_picker(
        &mut self,
        picker: Picker,
        target: Option<PaletteTarget>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if mergeon_ui::dialog::open_count(window, cx) > 0 {
            return;
        }
        if picker != Picker::Workspace && target.is_none() {
            return;
        }
        let (entries, options) = match picker {
            Picker::Workspace => (
                self.workspace_entries(cx),
                PaletteOptions {
                    placeholder: Some("Switch workspace… (type a name)".to_string()),
                    ..PaletteOptions::default()
                },
            ),
            Picker::FileHistory => (
                Vec::new(),
                PaletteOptions {
                    placeholder: Some("File history of… (type a path)".to_string()),
                    query: Some("/".to_string()),
                    files: Some(FileIntent::History),
                },
            ),
            Picker::CompareBranch => {
                let current = self
                    .model
                    .read(cx)
                    .active_repository()
                    .and_then(|repo| repo.current_branch.clone())
                    .filter(|branch| !branch.is_empty())
                    .unwrap_or_else(|| "HEAD".to_string());
                (
                    self.compare_entries(cx),
                    PaletteOptions {
                        placeholder: Some(format!("Compare '{current}' with… (branch)")),
                        ..PaletteOptions::default()
                    },
                )
            }
            Picker::FixupTarget => {
                let entries = target
                    .as_ref()
                    .map(|target| self.fixup_entries(&target.repo_id, cx))
                    .unwrap_or_default();
                if entries.is_empty() {
                    self.model.update(cx, |model, cx| {
                        model.notify_info("There are no commits to fix up on this branch.", cx);
                    });
                    return;
                }
                (
                    entries,
                    PaletteOptions {
                        placeholder: Some("Fixup into… (commit)".to_string()),
                        ..PaletteOptions::default()
                    },
                )
            }
            Picker::PullRequest => {
                let entries = self.pull_request_entries(cx);
                if entries.is_empty() {
                    self.model.update(cx, |model, cx| {
                        model.notify_info("There are no open pull requests to check out.", cx);
                    });
                    return;
                }
                (
                    entries,
                    PaletteOptions {
                        placeholder: Some("Checkout pull request… (number or title)".to_string()),
                        ..PaletteOptions::default()
                    },
                )
            }
        };
        self.show_palette(entries, options, target, window, cx);
    }

    /// "Switch workspace…": "All" seguido de cada grupo de repositorios.
    fn workspace_entries(&self, cx: &gpui_kit::App) -> Vec<PaletteEntry> {
        let model = self.model.read(cx);
        let active_id = model.active_workspace_id();
        let open_count = model.open_repositories().len();
        let repo_count_label = |count: usize| {
            if count == 1 {
                "1 repository".to_string()
            } else {
                format!("{count} repositories")
            }
        };

        let mut entries = Vec::with_capacity(model.workspaces().len() + 1);
        entries.push(PaletteEntry {
            kind: PaletteKind::Command,
            icon: Lucide::Folders,
            label: "All".into(),
            context: if active_id.is_none() {
                format!("Current · {} open", repo_count_label(open_count)).into()
            } else {
                format!("All open · {}", repo_count_label(open_count)).into()
            },
            shortcut: None,
            enabled: true,
            action: PaletteAction::SelectWorkspace { id: None },
        });
        for workspace in model.workspaces() {
            let is_active = active_id == Some(workspace.id.as_str());
            let count = repo_count_label(workspace.repositories.len());
            entries.push(PaletteEntry {
                kind: PaletteKind::Command,
                icon: Lucide::Folder,
                label: workspace.name.clone().into(),
                context: if is_active {
                    format!("Current · {count}").into()
                } else {
                    count.into()
                },
                shortcut: None,
                enabled: true,
                action: PaletteAction::SelectWorkspace {
                    id: Some(workspace.id.clone()),
                },
            });
        }
        entries
    }

    /// "Compare with current branch…": las ramas locales (menos la actual) y
    /// remotas del repositorio activo.
    fn compare_entries(&self, cx: &gpui_kit::App) -> Vec<PaletteEntry> {
        let Some(repo) = self.model.read(cx).active_repository() else {
            return Vec::new();
        };
        let local = repo
            .branches
            .iter()
            .filter(|branch| !branch.is_remote && !branch.active)
            .map(|branch| PaletteEntry {
                kind: PaletteKind::Branch,
                icon: Lucide::GitBranch,
                label: branch.name.clone().into(),
                context: "Local branch".into(),
                shortcut: None,
                enabled: true,
                action: PaletteAction::Compare {
                    reference: branch.name.clone(),
                },
            });
        let remote = repo.remotes.iter().flat_map(|remote| {
            remote
                .branches
                .iter()
                .filter(|branch| *branch != "HEAD")
                .map(|branch| {
                    let reference = format!("{}/{branch}", remote.name);
                    PaletteEntry {
                        kind: PaletteKind::Branch,
                        icon: Lucide::Globe,
                        label: reference.clone().into(),
                        context: "Remote branch".into(),
                        shortcut: None,
                        enabled: true,
                        action: PaletteAction::Compare { reference },
                    }
                })
        });
        local.chain(remote).collect()
    }

    /// "Fixup into…": los commits que ofrece la caja de commit de Local
    /// Changes (ya leídos fuera del hilo de la interfaz).
    fn fixup_entries(&self, repo_id: &str, cx: &gpui_kit::App) -> Vec<PaletteEntry> {
        let Some(workspace) = self.workspaces.get(repo_id) else {
            return Vec::new();
        };
        let changes = workspace.read(cx).changes().read(cx);
        changes
            .fixup_targets()
            .iter()
            .map(|target| PaletteEntry {
                kind: PaletteKind::Command,
                icon: Lucide::GitCommitHorizontal,
                label: format!("{} {}", target.short_hash, target.subject).into(),
                context: if target.published {
                    "Pushed · asks first".into()
                } else {
                    "Not pushed".into()
                },
                shortcut: None,
                enabled: true,
                action: PaletteAction::Fixup {
                    hash: target.hash.clone(),
                },
            })
            .collect()
    }

    /// "Checkout pull request…": los PRs abiertos que conoce el modelo del
    /// repositorio activo (ya leídos por la sección del sidebar).
    fn pull_request_entries(&self, cx: &gpui_kit::App) -> Vec<PaletteEntry> {
        let Some(state) = self.model.read(cx).active_pull_requests() else {
            return Vec::new();
        };
        state
            .pulls
            .iter()
            .map(|item| {
                let pull = &item.pull;
                PaletteEntry {
                    kind: PaletteKind::Command,
                    icon: Lucide::GitPullRequest,
                    label: format!("#{} {}", pull.number, pull.title).into(),
                    context: if pull.head_ref.is_empty() {
                        SharedString::default()
                    } else {
                        pull.head_ref.clone().into()
                    },
                    shortcut: None,
                    enabled: true,
                    action: PaletteAction::PullRequest {
                        number: pull.number,
                    },
                }
            })
            .collect()
    }

    /// Abre el diálogo de la paleta con estas entradas (y los archivos de
    /// `target` si `options.files` lo pide).
    fn show_palette(
        &mut self,
        entries: Vec<PaletteEntry>,
        options: PaletteOptions,
        target: Option<PaletteTarget>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let view = cx.new(|cx| {
            CommandPalette::with_options(
                entries,
                options
                    .placeholder
                    .as_deref()
                    .unwrap_or(DEFAULT_PLACEHOLDER),
                options.files.unwrap_or_default(),
                window,
                cx,
            )
        });
        if let Some(query) = &options.query {
            view.update(cx, |view, cx| view.set_query(query, window, cx));
        }

        let mut subscriptions = Vec::new();
        if let Some(target) = target.as_ref().filter(|_| options.files.is_some()) {
            let path = target.repo_path.clone();
            self.file_index
                .update(cx, |index, cx| index.ensure(&path, cx));
            let sync_files = {
                let view = view.clone();
                let path = path.clone();
                move |index: &Entity<FileIndex>, cx: &mut gpui_kit::App| {
                    let (files, loading) = {
                        let index = index.read(cx);
                        (
                            index.get(&path).cloned().unwrap_or_default(),
                            index.is_loading(&path),
                        )
                    };
                    view.update(cx, |view, cx| view.set_files(files, loading, cx));
                }
            };
            sync_files(&self.file_index, cx);
            subscriptions.push(cx.observe(&self.file_index, move |_, index, cx| {
                sync_files(&index, cx);
            }));
        }
        subscriptions.push(cx.subscribe_in(&view, window, {
            let target = target.clone();
            move |this: &mut Self, _, event: &PaletteEvent, window, cx| {
                this.close_command_palette(window, cx);
                if let PaletteEvent::Run(action) = event {
                    this.run_palette_action(action.clone(), target.clone(), window, cx);
                }
            }
        }));

        let shell = cx.entity().downgrade();
        let dialog = AppDialog::new()
            .width(DialogWidth::Xl2)
            .top_anchored()
            .flush_body()
            .close_button(false)
            .body({
                let view = view.clone();
                move |_, _| view.clone()
            })
            .on_close(move |_, cx| {
                shell.update(cx, |shell, _| shell.palette = None).ok();
            })
            .open(window, cx);
        let handle = view.read(cx).input().read(cx).focus_handle(cx);
        window.focus(&handle, cx);
        self.palette = Some(OpenPalette {
            dialog,
            view,
            _subscriptions: subscriptions,
        });
        cx.notify();
    }

    fn close_command_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(open) = self.palette.take() {
            mergeon_ui::dialog::close_id(window, cx, open.dialog);
        }
    }

    /// Ctrl+Alt+W / ⌘⌥W: abre el selector rápido de workspaces (0 = All, 1–9 = workspaces).
    pub fn open_workspace_switcher(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(open) = &self.workspace_switcher {
            if mergeon_ui::dialog::open_count(window, cx) > 0 {
                let handle = open.view.read(cx).focus_handle(cx);
                window.focus(&handle, cx);
                return;
            }
            self.workspace_switcher = None;
        }
        // Encima de otro diálogo, no.
        if mergeon_ui::dialog::open_count(window, cx) > 0 {
            return;
        }

        let (items, active_workspace_id, total_open) = {
            let model = self.model.read(cx);
            let items: Vec<WorkspaceItem> = model
                .workspaces()
                .iter()
                .map(|ws| WorkspaceItem {
                    id: ws.id.clone(),
                    name: ws.name.clone(),
                    repo_count: ws.repositories.len(),
                })
                .collect();
            (
                items,
                model.active_workspace_id().map(str::to_string),
                model.open_repositories().len(),
            )
        };

        let view = cx.new(|cx| WorkspaceSwitcher::new(items, active_workspace_id, total_open, cx));
        let subscriptions = vec![cx.subscribe_in(
            &view,
            window,
            |this: &mut Self, _, event: &WorkspaceSwitcherEvent, window, cx| {
                if !this.close_workspace_switcher(window, cx) {
                    return;
                }
                match event {
                    WorkspaceSwitcherEvent::Select(id) => {
                        let id = id.clone();
                        this.model.update(cx, |model, cx| {
                            model.select_workspace(id, cx).detach();
                        });
                    }
                    WorkspaceSwitcherEvent::CreateNew => {
                        this.model.update(cx, |model, cx| {
                            let initial = model
                                .active_repository()
                                .map(|repo| vec![repo.path.clone()])
                                .unwrap_or_default();
                            model.prompt_create_workspace(initial, cx).detach();
                        });
                    }
                }
            },
        )];

        let shell = cx.entity().downgrade();
        let dialog = AppDialog::new()
            .top_anchored()
            .width(DialogWidth::Sm)
            .flush_body()
            .close_button(false)
            .body({
                let view = view.clone();
                move |_, _| view.clone()
            })
            .on_confirm({
                let view = view.clone();
                move |_, cx| {
                    view.update(cx, |view, cx| view.confirm(cx));
                    true
                }
            })
            .on_close(move |_, cx| {
                shell
                    .update(cx, |shell, _| shell.workspace_switcher = None)
                    .ok();
            })
            .open(window, cx);
        let handle = view.read(cx).focus_handle(cx);
        window.focus(&handle, cx);
        self.workspace_switcher = Some(OpenWorkspaceSwitcher {
            dialog,
            view,
            _subscriptions: subscriptions,
        });
        cx.notify();
    }

    fn close_workspace_switcher(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if let Some(open) = self.workspace_switcher.take() {
            mergeon_ui::dialog::close_id(window, cx, open.dialog);
            true
        } else {
            false
        }
    }

    /// Ejecuta lo elegido en la paleta sobre el repositorio que estaba activo
    /// al abrirla (si entretanto se cerró, se avisa y no se hace nada).
    pub fn run_palette_action(
        &mut self,
        action: PaletteAction,
        target: Option<PaletteTarget>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let model = self.model.clone();
        if palette_action_uses_repository(&action)
            && let Some(target) = &target
        {
            let (index, active, settings) = {
                let model = model.read(cx);
                (
                    model
                        .open_repositories()
                        .iter()
                        .position(|repo| repo.id == target.repo_id),
                    model.active_repository_index(),
                    model.show_preferences(),
                )
            };
            match index {
                None => {
                    model.update(cx, |model, cx| {
                        model.notify_warning("That repository is no longer open.", cx);
                    });
                    return;
                }
                Some(index) if active != Some(index) || settings => {
                    model.update(cx, |model, cx| model.select_repository_tab(index, cx));
                }
                Some(_) => {}
            }
        }

        match action {
            PaletteAction::Command(Command::Pick(picker)) => {
                self.open_picker(picker, target, window, cx);
            }
            PaletteAction::Command(Command::Sidebar(task)) => {
                self.sidebar.update(cx, |sidebar, cx| {
                    sidebar.run_command(task.command(), window, cx);
                });
            }
            PaletteAction::Command(command) => commands::run(command, &model, cx),
            PaletteAction::PullRequest { number } => {
                let section = self.sidebar.read(cx).pull_requests_section().clone();
                section.update(cx, |section, cx| {
                    section.run_command(
                        mergeon_view_sidebar::PullRequestCommand::Checkout(number),
                        window,
                        cx,
                    );
                });
            }
            PaletteAction::Branch(name) => self.sidebar.update(cx, |sidebar, cx| {
                sidebar.run_command(SidebarCommand::CheckoutBranch(name), window, cx);
            }),
            PaletteAction::RemoteBranch { remote, branch } => {
                self.sidebar.update(cx, |sidebar, cx| {
                    sidebar.run_command(
                        SidebarCommand::CheckoutRemoteBranch { remote, branch },
                        window,
                        cx,
                    );
                })
            }
            PaletteAction::OpenRepository { id } => model.update(cx, |model, cx| {
                model.select_repository_by_id(&id, cx);
            }),
            PaletteAction::SelectWorkspace { id } => model.update(cx, |model, cx| {
                model.select_workspace(id, cx).detach();
            }),
            PaletteAction::OpenRecent { path } => model.update(cx, |model, cx| {
                model
                    .open_repository_path(
                        &path,
                        "The selected directory is not a valid Git repository",
                        cx,
                    )
                    .detach();
            }),
            PaletteAction::File { path, head } => {
                let Some(target) = target else {
                    return;
                };
                // La paleta reutiliza la pestaña de vista previa.
                model.update(cx, |model, cx| {
                    model.open_workspace_file_preview(
                        &target.repo_path,
                        &FileTabDescriptor::tree(path, &head),
                        cx,
                    );
                });
            }
            PaletteAction::FileHistory { path } => {
                let Some(target) = target else {
                    return;
                };
                model.update(cx, |model, cx| {
                    model.open_workspace_file_preview(
                        &target.repo_path,
                        &FileTabDescriptor::history(path, None),
                        cx,
                    );
                });
            }
            PaletteAction::Compare { reference } => self.sidebar.update(cx, |sidebar, cx| {
                sidebar.run_command(SidebarCommand::CompareWithCurrent(reference), window, cx);
            }),
            PaletteAction::Fixup { hash } => {
                let Some(changes) = target
                    .and_then(|target| self.workspaces.get(&target.repo_id))
                    .map(|workspace| workspace.read(cx).changes().clone())
                else {
                    return;
                };
                changes.update(cx, |changes, cx| {
                    let chosen = changes
                        .fixup_targets()
                        .iter()
                        .find(|candidate| candidate.hash == hash)
                        .cloned();
                    if let Some(chosen) = chosen {
                        changes.commit_fixup(&chosen, cx);
                    }
                });
            }
        }
    }

    fn handle_app_event(
        &mut self,
        _model: &Entity<AppModel>,
        event: &AppEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            AppEvent::ThemeChanged { dark } => {
                let preference = if *dark {
                    ThemePreference::Dark
                } else {
                    ThemePreference::Light
                };
                mergeon_ui::theme::apply(preference, cx);
            }
            AppEvent::ShortcutsChanged => {
                let overrides = self.model.read(cx).keyboard_shortcuts().clone();
                crate::rebind_shortcuts(&overrides, cx);
            }
            AppEvent::ShowDialog(request) => {
                views::open_dialog(request, window, cx);
            }
            AppEvent::Window(WindowRequest::Minimize) => window.minimize_window(),
            AppEvent::Window(WindowRequest::Close) => window.remove_window(),
            AppEvent::Window(WindowRequest::Quit) => {
                let shutdown = self.model.update(cx, |model, cx| model.shutdown(cx));
                cx.spawn(async move |_, cx| {
                    shutdown.await;
                    cx.update(|cx| cx.quit());
                })
                .detach();
            }
            AppEvent::Window(WindowRequest::Reloaded) => {
                self.workspaces.clear();
                self.workspace_subscriptions.clear();
                self.remote_canvases.clear();
                self.zen_mode = false;
            }
            AppEvent::Window(WindowRequest::ToggleDevTools) => {}
            AppEvent::MutationRecorded { repo_id, .. } => {
                // Los archivos pudieron cambiar: la próxima paleta los relee.
                if let Some(path) = self
                    .model
                    .read(cx)
                    .repository(repo_id.as_str())
                    .map(|repo| repo.path.clone())
                {
                    self.file_index
                        .update(cx, |index, _| index.invalidate(&path));
                }
                return;
            }
            _ => {}
        }
        cx.notify();
    }

    fn handle_sidebar_event(
        &mut self,
        _sidebar: &Entity<Sidebar>,
        event: &SidebarEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            SidebarEvent::CommitSelectionRequested { repo_id, request } => {
                if let Some(workspace) = self.workspaces.get(repo_id) {
                    let commits = workspace.read(cx).commits().clone();
                    let hash = request.hash.clone();
                    commits.update(cx, |view, cx| view.request_commit_selection(&hash, cx));
                }
            }
            SidebarEvent::OpenStashDiff { repo_path, stash } => {
                mergeon_view_changes::open_stash_diff_dialog(repo_path, &stash.hash, window, cx);
            }
            SidebarEvent::OpenComparison(request) => {
                let view = mergeon_view_commits::open_compare_view(request, window, cx);
                let repo_id = request.repo_id.clone();
                // Doble clic en un commit: se cierra la comparación y el
                // historial lo selecciona (como el hash de "File history" o
                // del blame: activa el repositorio y la pestaña Commits).
                cx.subscribe_in(&view, window, move |this, _, event, window, cx| {
                    let mergeon_view_commits::CompareViewEvent::ShowCommit { full_hash } = event;
                    mergeon_ui::dialog::close(window, cx);
                    this.model.update(cx, |model, cx| {
                        model.show_commit_in_history(&repo_id, full_hash, cx);
                    });
                })
                .detach();
            }
        }
    }

    fn exit_zen_mode(&mut self, cx: &mut Context<Self>) {
        self.zen_mode = false;
        for workspace in self.workspaces.values() {
            if workspace.read(cx).is_zen_mode() {
                workspace.update(cx, |workspace, cx| workspace.set_zen_mode(false, cx));
            }
        }
        for remote in self.remote_canvases.values() {
            remote
                .view
                .update(cx, |canvas, cx| canvas.set_zen_mode(false, cx));
        }
    }

    fn workspace_for(
        &mut self,
        repo_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<RepositoryWorkspaceView> {
        if let Some(workspace) = self.workspaces.get(repo_id) {
            return workspace.clone();
        }
        let id = repo_id.to_string();
        let sidebar = self.sidebar.clone();
        let workspace = cx.new(|cx| RepositoryWorkspaceView::new(id, sidebar, window, cx));
        let repo_key = repo_id.to_string();
        let subscription = cx.subscribe(
            &workspace,
            move |this, _, event: &RepositoryWorkspaceEvent, cx| {
                let RepositoryWorkspaceEvent::ZenModeChanged(zen) = *event;
                if this.shown.active_repo_id.as_deref() == Some(repo_key.as_str()) {
                    if this.zen_mode != zen {
                        this.zen_mode = zen;
                        cx.notify();
                    }
                } else if !zen && this.zen_mode {
                    this.zen_mode = false;
                    cx.notify();
                }
            },
        );
        self.workspace_subscriptions
            .insert(repo_id.to_string(), subscription);
        self.workspaces
            .insert(repo_id.to_string(), workspace.clone());
        workspace
    }

    fn remote_canvas_for(
        &mut self,
        tab: &OpenRemoteRepoTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<Entity<CanvasView>> {
        if let Some(entry) = self.remote_canvases.get(&tab.tab_id) {
            return Ok(entry.view.clone());
        }
        let source = Arc::new(self.model.read(cx).remote_observe_source_for_tab(tab)?);
        let canvas = cx.new(|cx| {
            CanvasView::new(
                source.clone(),
                ObserveConnectionState::Connecting,
                false,
                window,
                cx,
            )
        });
        let (tx, mut rx) = mpsc::unbounded::<RemoteStreamMessage>();
        let event_tx = tx.clone();
        let state_tx = tx;
        let subscription = source.subscribe_events(
            move |envelope| {
                let _ =
                    event_tx.unbounded_send(RemoteStreamMessage::Event(Box::new(envelope.event)));
            },
            move |state| {
                let _ = state_tx.unbounded_send(RemoteStreamMessage::State(state));
            },
        );
        let tab_id = tab.tab_id.clone();
        let model = self.model.clone();
        let canvas_weak = canvas.downgrade();
        let pump = cx.spawn(async move |_, cx| {
            while let Some(message) = rx.next().await {
                match message {
                    RemoteStreamMessage::Event(event) => {
                        let event = *event;
                        let status_update = match &event {
                            ObserveEvent::Snapshot { snapshot } => Some((
                                Some(snapshot.current_branch.clone()),
                                !snapshot.working_tree.is_clean(),
                            )),
                            ObserveEvent::WorkingTreeUpdated { working_tree, .. } => {
                                Some((None, !working_tree.is_clean()))
                            }
                            ObserveEvent::GraphUpdated {
                                current_branch,
                                working_tree,
                                ..
                            } => Some((Some(current_branch.clone()), !working_tree.is_clean())),
                            ObserveEvent::Heartbeat { .. } | ObserveEvent::AgentsUpdated { .. } => {
                                None
                            }
                        };
                        let agents_update = match &event {
                            ObserveEvent::Snapshot { snapshot } => Some(snapshot.agents.clone()),
                            ObserveEvent::AgentsUpdated { agents, .. } => Some(agents.clone()),
                            _ => None,
                        };
                        if canvas_weak
                            .update(cx, |canvas, cx| canvas.apply_event(event, cx))
                            .is_err()
                        {
                            break;
                        }
                        if let Some((branch, is_dirty)) = status_update {
                            model.update(cx, |model, cx| {
                                model.update_remote_tab_status(&tab_id, branch, is_dirty, cx);
                            });
                        }
                        if let Some(agents) = agents_update {
                            model.update(cx, |model, cx| {
                                model.update_remote_tab_agents(&tab_id, agents, cx);
                            });
                        }
                    }
                    RemoteStreamMessage::State(state) => {
                        if canvas_weak
                            .update(cx, |canvas, cx| canvas.set_connection_state(state, cx))
                            .is_err()
                        {
                            break;
                        }
                    }
                }
            }
        });
        let tab_id_for_zen = tab.tab_id.clone();
        let event_subscription =
            cx.subscribe(&canvas, move |this, canvas, event: &CanvasViewEvent, cx| {
                if let CanvasViewEvent::ToggleZenMode = event
                    && this.shown.active_remote_tab_id.as_deref() == Some(tab_id_for_zen.as_str())
                {
                    this.zen_mode = !this.zen_mode;
                    let zen = this.zen_mode;
                    canvas.update(cx, |canvas, cx| canvas.set_zen_mode(zen, cx));
                    cx.notify();
                }
            });
        self.remote_canvases.insert(
            tab.tab_id.clone(),
            RemoteCanvasEntry {
                view: canvas.clone(),
                _subscription: Some(subscription),
                _event_subscription: event_subscription,
                _pump: pump,
            },
        );
        Ok(canvas)
    }

    fn render_remote_canvas_error(
        &self,
        tab: &OpenRemoteRepoTab,
        error: String,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        let palette = *cx.palette();
        let close_tab_id = tab.tab_id.clone();
        div()
            .id("remote-canvas-error")
            .flex()
            .flex_col()
            .flex_1()
            .items_center()
            .justify_center()
            .gap(px(12.))
            .p(px(24.))
            .bg(cx.theme().background)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(8.))
                    .max_w(px(460.))
                    .p(px(20.))
                    .rounded(Radius::Xl.px(cx))
                    .border_1()
                    .border_color(palette.border)
                    .bg(palette.card)
                    .child(
                        mergeon_ui::icon(Lucide::TriangleAlert)
                            .size(px(24.))
                            .text_color(palette.destructive),
                    )
                    .child(
                        div()
                            .text_size(text::TITLE)
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(palette.text_1)
                            .child(format!(
                                "Unable to open {} ({})",
                                tab.repo_name, tab.host_label
                            )),
                    )
                    .child(
                        div()
                            .text_size(text::BODY)
                            .text_color(palette.text_2)
                            .text_center()
                            .child(error),
                    )
                    .child(
                        div().pt(px(6.)).child(
                            mergeon_ui::button("remote-canvas-error-close")
                                .outline()
                                .sm()
                                .icon(Lucide::X)
                                .label("Close tab")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    let tab_id = close_tab_id.clone();
                                    this.model.update(cx, |model, cx| {
                                        model.close_remote_tab(&tab_id, cx);
                                    });
                                })),
                        ),
                    ),
            )
            .into_any_element()
    }

    /// Botón de solo ícono de la barra de título (abrir repositorio, log,
    /// Settings), con su punto de aviso. No es zona de arrastre.
    fn title_bar_button(
        &self,
        button: TitleBarButton,
        on_click: impl Fn(&mut Self, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        let TitleBarButton {
            id,
            icon,
            tooltip,
            active,
            dot,
        } = button;
        div()
            .relative()
            .flex_none()
            .occlude()
            .child(
                mergeon_ui::button(id)
                    .ghost()
                    .xs()
                    .icon(icon)
                    .tooltip(tooltip)
                    .selected(active)
                    .on_click(cx.listener(move |this, _, _, cx| on_click(this, cx))),
            )
            .when_some(dot, |button, color| {
                button.child(
                    div()
                        .absolute()
                        .right(px(3.))
                        .top(px(3.))
                        .size(px(6.))
                        .rounded_full()
                        .bg(color),
                )
            })
            .into_any_element()
    }

    /// El borde derecho de la barra de título: log de operaciones y Settings.
    fn render_title_bar_actions(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = *cx.palette();
        // Pinta desde `self.shown` sin leer `AppModel` en `render`: leer el
        // modelo aquí registraría la entidad en GPUI y repintaría toda la
        // ventana ante cualquier aviso ajeno.
        let settings_open = self.shown.show_preferences;
        let unseen_errors = self.shown.unseen_errors;
        let has_update = matches!(
            self.shown.update_status,
            UpdateStatus::Available | UpdateStatus::Downloading | UpdateStatus::Downloaded
        );
        let is_mac = cfg!(target_os = "macos");
        let shortcuts = &self.shown.keyboard_shortcuts;
        let ops_log_tooltip = tooltip_with_shortcut(
            "Operation log",
            ShortcutAction::ShowOperationsLog,
            shortcuts,
            is_mac,
        );
        let settings_tooltip = if has_update {
            "Settings · Update available".to_string()
        } else {
            tooltip_with_shortcut(
                "Settings",
                ShortcutAction::OpenPreferences,
                shortcuts,
                is_mac,
            )
        };
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(2.))
            .px(px(6.))
            .child(self.title_bar_button(
                TitleBarButton {
                    id: "titlebar-operations-log",
                    icon: Lucide::RotateCcwClock,
                    tooltip: ops_log_tooltip.into(),
                    active: false,
                    dot: unseen_errors.then_some(palette.destructive.into()),
                },
                |this, cx| {
                    this.model.update(cx, |model, cx| {
                        model.handle_shortcut(ShortcutAction::ShowOperationsLog, cx)
                    });
                },
                cx,
            ))
            .child(self.title_bar_button(
                TitleBarButton {
                    id: "titlebar-settings",
                    icon: Lucide::Settings,
                    tooltip: settings_tooltip.into(),
                    active: settings_open,
                    dot: has_update.then_some(palette.primary.into()),
                },
                move |this, cx| {
                    let section = if has_update { "help" } else { "appearance" };
                    this.model
                        .update(cx, |model, cx| model.open_settings(section, cx));
                },
                cx,
            ))
    }

    fn project_tab(
        &self,
        tab: ProjectTab,
        on_select: impl Fn(&mut Self, &mut Context<Self>) + 'static,
        on_close: impl Fn(&mut Self, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        let ProjectTab {
            id,
            icon,
            icon_active_tone,
            name,
            suffix,
            title,
            active,
            mark,
            busy,
            closable,
            repository,
            agent,
        } = tab;
        let palette = *cx.palette();
        let foreground = cx.theme().foreground;
        let muted = cx.theme().muted_foreground;
        let border = cx.theme().border;
        let on_close: TabCloseHandler = Rc::new(on_close);
        let group = SharedString::from(format!("{id}-group"));
        let title = match (title, mark.describe()) {
            (Some(title), Some(mark)) => Some(SharedString::from(format!("{title} · {mark}"))),
            (title, _) => title,
        };
        let title = match (title, &agent) {
            (Some(title), Some(agent)) => {
                Some(SharedString::from(format!("{title} · {}", agent.text)))
            }
            (title, _) => title,
        };
        // `AppIcon` del original: tono `active`/`muted` en repos, `default` en el resto.
        let icon_tone = match (icon_active_tone, active) {
            (true, true) => IconTone::Active,
            (true, false) => IconTone::Muted,
            (false, _) => IconTone::Default,
        };

        let tab = div()
            .id(SharedString::from(format!("{id}-select")))
            .flex()
            .items_center()
            .gap_2()
            .min_w_0()
            .max_w(px(TAB_MAX_WIDTH))
            .h(px(26.))
            .pl(px(10.))
            .pr(px(8.))
            .rounded(Radius::Md.px(cx))
            .text_size(text::BODY)
            .cursor_pointer()
            .text_color(if active { foreground } else { muted })
            .when(!active && !closable, |tab| {
                tab.hover(move |tab| tab.bg(palette.accent).text_color(foreground))
            })
            .when(!active && closable, |tab| {
                tab.hover(move |tab| tab.text_color(foreground))
            })
            .when_some(title, |tab, title| tab.tooltip(mergeon_ui::tooltip(title)))
            .child(if busy {
                // Hay una operación en curso o en cola en este repositorio.
                mergeon_ui::spinner()
                    .size(SpinnerSize::Sm)
                    .color(SpinnerColor::Primary)
                    .into_any_element()
            } else {
                mergeon_ui::icon(icon)
                    .size(px(14.))
                    .tone(icon_tone)
                    .into_any_element()
            })
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .items_baseline()
                    .gap(px(6.))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .child(
                        div()
                            .flex_shrink(1.)
                            .min_w(px(32.))
                            .overflow_hidden()
                            .text_ellipsis()
                            .child(name),
                    )
                    .when_some(suffix, |label, suffix| {
                        // La carpeta que distingue repositorios homónimos.
                        label.child(
                            div()
                                .flex_shrink(1.)
                                .min_w_0()
                                .overflow_hidden()
                                .text_ellipsis()
                                .text_size(text::CAPTION)
                                .text_color(muted)
                                .child(suffix),
                        )
                    }),
            )
            .when_some(agent, |tab, agent| {
                tab.child(
                    mergeon_ui::icon(Lucide::Bot)
                        .size(px(13.))
                        .text_color(agent.color(&palette)),
                )
            })
            .when(mark != TabMark::None, |tab| {
                let color: gpui_kit::Hsla = match mark {
                    TabMark::Conflict => palette.destructive.into(),
                    TabMark::Operation => palette.warning.into(),
                    TabMark::Dirty | TabMark::None => palette.text_2.into(),
                };
                tab.child(div().flex_none().size(px(6.)).rounded_full().bg(color))
            })
            .on_click(cx.listener(move |this, _, _, cx| on_select(this, cx)));

        // La pestaña tapa la zona de arrastre de la barra de título. Sin esto
        // el clic arrancaba "mover ventana" al menor movimiento del ratón, y
        // en Windows el sistema se quedaba con él (HTCAPTION). Deja pasar la
        // rueda: con `occlude` la tira no se podía desplazar sobre una pestaña.
        let container = div()
            .id(id.clone())
            .group(group.clone())
            .block_mouse_except_scroll()
            .flex()
            .flex_none()
            .items_center()
            .rounded(Radius::Md.px(cx))
            .border_1()
            .border_color(gpui_kit::transparent_black())
            .when(active, |tab| {
                tab.bg(palette.card)
                    .border_color(border)
                    .shadow(vec![gpui_kit::BoxShadow {
                        color: palette.shadow_raised.into(),
                        offset: gpui_kit::point(px(0.), px(1.)),
                        blur_radius: px(2.),
                        spread_radius: px(0.),
                        inset: false,
                    }])
            })
            .when(!active && closable, |tab| {
                tab.hover(move |tab| tab.bg(palette.accent))
            })
            .child(tab);

        if !closable {
            return container.test_support().into_any_element();
        }
        let container = container
            .pr(px(4.))
            // Clic central: cerrar, como en navegadores y editores.
            .on_mouse_up(MouseButton::Middle, {
                let on_close = on_close.clone();
                cx.listener(move |this, _, _, cx| on_close(this, cx))
            })
            .child(
                div()
                    .id(SharedString::from(format!("{id}-close")))
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .size(px(18.))
                    .rounded(Radius::Md.px(cx))
                    .cursor_pointer()
                    .text_color(muted)
                    // × solo en la activa y al pasar por encima.
                    .when(!active, |button| {
                        button
                            .opacity(0.)
                            .group_hover(group.clone(), |style| style.opacity(1.))
                    })
                    .hover(move |button| button.bg(palette.bg_pressed))
                    .child(
                        mergeon_ui::icon(Lucide::X)
                            .size(px(12.))
                            .tone(IconTone::Muted),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| on_close(this, cx)))
                    .test_support(),
            );

        let Some(repository) = repository else {
            return container.test_support().into_any_element();
        };
        let index = repository.index;
        let drag_label = repository.label.clone();
        let model = self.model.clone();
        container
            .test_support()
            // Arrastrar para reordenar.
            .on_drag(
                DraggedRepositoryTab {
                    index,
                    label: drag_label,
                },
                |dragged, _, _, cx| {
                    let label = dragged.label.clone();
                    cx.new(|_| DragPreview { label })
                },
            )
            .drag_over::<DraggedRepositoryTab>(move |style, _, _, _| {
                style.shadow(insertion_marker(palette.primary))
            })
            .on_drop(
                cx.listener(move |this, dragged: &DraggedRepositoryTab, _, cx| {
                    this.model.update(cx, |model, cx| {
                        model.move_repository_tab(dragged.index, index, cx);
                    });
                }),
            )
            .context_menu_items(move |_, cx| repository_tab_menu(&model, &repository, cx))
            .into_any_element()
    }

    fn render_workspace_switcher(&self) -> Option<gpui_kit::AnyElement> {
        if self.shown.workspaces.is_empty() {
            return None;
        }
        let workspaces = self.shown.workspaces.clone();
        let active_workspace_id = self.shown.active_workspace_id.clone();
        let active_label = active_workspace_id
            .as_deref()
            .and_then(|id| workspaces.iter().find(|ws| ws.id == id))
            .map(|ws| ws.name.clone())
            .unwrap_or_else(|| "All".to_string());
        let tooltip = self.workspace_switcher_tooltip();
        let model = self.model.clone();

        Some(
            div()
                .occlude()
                .flex_none()
                .child(
                    mergeon_ui::button("workspace-switcher")
                        .outline()
                        .xs()
                        .icon(Lucide::Folders)
                        .label(active_label)
                        .trailing_icon(Lucide::ChevronDown)
                        .tooltip(tooltip)
                        .dropdown_menu_items(move |_, _| {
                            let mut items = Vec::new();
                            let all_model = model.clone();
                            items.push(
                                MenuItem::new("All")
                                    .icon(Lucide::Folders)
                                    .shortcut("0")
                                    .checked(active_workspace_id.is_none())
                                    .on_click(move |_, cx| {
                                        all_model.update(cx, |model, cx| {
                                            model.select_workspace(None, cx).detach();
                                        });
                                    }),
                            );
                            for (index, workspace) in workspaces.iter().enumerate() {
                                let ws_model = model.clone();
                                let ws_id = workspace.id.clone();
                                let is_active =
                                    active_workspace_id.as_deref() == Some(workspace.id.as_str());
                                let mut item = MenuItem::new(workspace.name.clone())
                                    .icon(Lucide::Folder)
                                    .checked(is_active)
                                    .on_click(move |_, cx| {
                                        ws_model.update(cx, |model, cx| {
                                            model
                                                .select_workspace(Some(ws_id.clone()), cx)
                                                .detach();
                                        });
                                    });
                                if index < 9 {
                                    item = item.shortcut((index + 1).to_string());
                                } else {
                                    item = item.detail(workspace.repo_count.to_string());
                                }
                                items.push(item);
                            }
                            items.push(MenuItem::separator());
                            let create_model = model.clone();
                            items.push(
                                MenuItem::new("New workspace…").icon(Lucide::Plus).on_click(
                                    move |_, cx| {
                                        create_model.update(cx, |model, cx| {
                                            let initial = model
                                                .active_repository()
                                                .map(|repo| vec![repo.path.clone()])
                                                .unwrap_or_default();
                                            model.prompt_create_workspace(initial, cx).detach();
                                        });
                                    },
                                ),
                            );
                            if let Some(active_id) = &active_workspace_id {
                                let rename_model = model.clone();
                                let rename_id = active_id.clone();
                                items.push(
                                    MenuItem::new("Rename workspace…")
                                        .icon(Lucide::Pencil)
                                        .on_click(move |_, cx| {
                                            rename_model.update(cx, |model, cx| {
                                                model
                                                    .prompt_rename_workspace(&rename_id, cx)
                                                    .detach();
                                            });
                                        }),
                                );
                                let delete_model = model.clone();
                                let delete_id = active_id.clone();
                                items.push(
                                    MenuItem::new("Delete workspace")
                                        .icon(Lucide::Trash)
                                        .danger()
                                        .on_click(move |_, cx| {
                                            delete_model.update(cx, |model, cx| {
                                                model
                                                    .confirm_delete_workspace(&delete_id, cx)
                                                    .detach();
                                            });
                                        }),
                                );
                            }
                            items
                        }),
                )
                .into_any_element(),
        )
    }

    /// Lleva la pestaña activa a la vista cuando cambia (o cambia el número de
    /// pestañas), sin pelear con el scroll que haga el usuario después.
    fn scroll_active_tab_into_view(
        &mut self,
        target: (usize, usize, bool, bool),
        window: &mut Window,
    ) {
        let child_index = target.0;
        if self.scrolled_tab == Some(target) {
            return;
        }
        self.tab_scroll.scroll_to_item(child_index);
        // GPUI calcula el desplazamiento con el tamaño de la tira del
        // fotograma anterior: en el primero aún no lo tiene, así que se
        // repite en el siguiente.
        if self.tab_scroll.bounds().size.width > px(0.) {
            self.scrolled_tab = Some(target);
        } else {
            window.request_animation_frame();
        }
    }

    /// La barra de menús de Windows y Linux, en la fila de encima de las pestañas.
    /// En macOS devuelve `None`: el menú lo pinta el sistema.
    fn render_app_menu_bar(&self) -> Option<gpui_kit::AnyElement> {
        if cfg!(target_os = "macos") || self.app_menus.is_empty() {
            return None;
        }
        Some(
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap(px(1.))
                .children(self.app_menus.iter().enumerate().map(|(index, menu)| {
                    let items = menu.items.clone();
                    mergeon_ui::button(SharedString::from(format!("app-menu-{index}")))
                        .ghost()
                        .xs()
                        .label(menu.name.clone())
                        .dropdown_menu_items(move |_, _| (*items).clone())
                }))
                .into_any_element(),
        )
    }

    fn render_tab_bar(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        let repositories: Vec<RepositoryTabInfo> = self.shown.tabs.clone();
        let remote_tabs: Vec<OpenRemoteRepoTab> = self.shown.remote_tabs.clone();
        let active_index = self.shown.active_tab_index;
        let active_remote_tab_id = self.shown.active_remote_tab_id.clone();
        let active_remote_index = active_remote_tab_id
            .as_deref()
            .and_then(|id| remote_tabs.iter().position(|tab| tab.tab_id == id));
        let settings_open = self.shown.settings_tab_open;
        let settings_active = self.shown.show_preferences;
        let settings_visible = settings_open && settings_active;
        let restoring = self.shown.restoring;
        let home_active = !settings_visible
            && self.shown.active_repo_id.is_none()
            && active_remote_tab_id.is_none();
        let repository_count = repositories.len();
        let remote_tab_count = remote_tabs.len();
        let total_tab_count = repository_count + remote_tab_count;

        // Hijos de la tira desplazable: repositorios locales, pestañas remotas y Settings.
        if !restoring
            && (settings_visible || active_index.is_some() || active_remote_index.is_some())
        {
            let active_child = if settings_visible {
                total_tab_count
            } else if let Some(remote_index) = active_remote_index {
                repository_count + remote_index
            } else {
                active_index.unwrap_or(0)
            };
            // El punto de cambios o el spinner llegan después y ensanchan la
            // pestaña: también cuentan para volver a traerla a la vista.
            let active_mark = if settings_visible {
                false
            } else if let Some(remote_index) = active_remote_index {
                remote_tabs
                    .get(remote_index)
                    .is_some_and(|tab| tab.is_dirty)
            } else {
                active_index
                    .and_then(|index| repositories.get(index))
                    .is_some_and(|info| info.mark != TabMark::None)
            };
            let active_busy = if settings_visible || active_remote_index.is_some() {
                false
            } else {
                active_index
                    .and_then(|index| repositories.get(index))
                    .is_some_and(|info| info.busy)
            };
            let target = (active_child, total_tab_count, active_mark, active_busy);
            self.scroll_active_tab_into_view(target, window);
        }

        let home_tab = self.project_tab(
            ProjectTab {
                id: "tab-home".into(),
                icon: Lucide::House,
                icon_active_tone: false,
                name: "Home".into(),
                suffix: None,
                title: None,
                active: home_active,
                mark: TabMark::None,
                busy: false,
                closable: false,
                repository: None,
                agent: None,
            },
            |this, cx| this.model.update(cx, |model, cx| model.show_home_tab(cx)),
            |_, _| {},
            cx,
        );
        let workspace_switcher = self.render_workspace_switcher();

        let mut tabs = div()
            .id("project-tabs")
            .flex()
            // Tan ancha como sus pestañas y, si no caben, encoge y se desplaza
            // (rueda) en vez de cortarse: así "+" queda pegado a la última.
            .flex_shrink(1.)
            .min_w_0()
            .h_full()
            .items_center()
            .gap(px(6.))
            .overflow_x_scroll()
            .track_scroll(&self.tab_scroll);

        for (index, info) in repositories.iter().enumerate() {
            let active =
                !settings_visible && active_remote_tab_id.is_none() && active_index == Some(index);
            let select_id = info.id.clone();
            let close_id = info.id.clone();
            tabs = tabs.child(self.project_tab(
                ProjectTab {
                    id: SharedString::from(format!("tab-repo-{}", info.id)),
                    icon: Lucide::FolderGit2,
                    icon_active_tone: true,
                    name: info.label.name.clone().into(),
                    suffix: info.label.suffix.clone().map(Into::into),
                    title: Some(info.path.clone().into()),
                    active,
                    mark: info.mark,
                    busy: info.busy,
                    closable: true,
                    repository: Some(RepositoryTabMenu {
                        index,
                        id: info.id.clone(),
                        path: info.path.clone(),
                        label: info.label.text().into(),
                        is_last: index + 1 == repository_count,
                        is_only: repository_count == 1,
                    }),
                    agent: info.agent.clone(),
                },
                move |this, cx| {
                    let id = select_id.clone();
                    this.model.update(cx, |model, cx| {
                        model.select_repository_by_id(&id, cx);
                    })
                },
                move |this, cx| {
                    let id = close_id.clone();
                    this.model.update(cx, |model, cx| {
                        model.request_close_repositories(vec![id], cx).detach();
                    })
                },
                cx,
            ));
        }

        for remote_tab in &remote_tabs {
            let active = !settings_visible
                && active_remote_tab_id.as_deref() == Some(remote_tab.tab_id.as_str());
            let select_tab_id = remote_tab.tab_id.clone();
            let close_tab_id = remote_tab.tab_id.clone();
            let tooltip = format!(
                "{} ({}) — Read-only Live Canvas over Tailscale",
                remote_tab.repo_path, remote_tab.host_label
            );
            tabs = tabs.child(self.project_tab(
                ProjectTab {
                    id: SharedString::from(format!("tab-remote-{}", remote_tab.tab_id)),
                    icon: Lucide::Cloud,
                    icon_active_tone: true,
                    name: remote_tab.repo_name.clone().into(),
                    suffix: Some(remote_tab.host_label.clone().into()),
                    title: Some(tooltip.into()),
                    active,
                    mark: if remote_tab.is_dirty {
                        TabMark::Dirty
                    } else {
                        TabMark::None
                    },
                    busy: false,
                    closable: true,
                    repository: None,
                    agent: remote_tab.agent_mark().map(|mark| RepositoryAgentMark {
                        state: mark.state,
                        text: mark.text,
                    }),
                },
                move |this, cx| {
                    let tab_id = select_tab_id.clone();
                    this.model.update(cx, |model, cx| {
                        model.select_remote_tab(&tab_id, cx);
                    });
                },
                move |this, cx| {
                    let tab_id = close_tab_id.clone();
                    this.model.update(cx, |model, cx| {
                        model.close_remote_tab(&tab_id, cx);
                    });
                },
                cx,
            ));
        }

        if settings_open {
            tabs = tabs.child(self.project_tab(
                ProjectTab {
                    id: "tab-settings".into(),
                    icon: Lucide::Settings,
                    icon_active_tone: false,
                    name: "Settings".into(),
                    suffix: None,
                    title: None,
                    active: settings_visible,
                    mark: TabMark::None,
                    busy: false,
                    closable: true,
                    repository: None,
                    agent: None,
                },
                |this, cx| {
                    let section = this.model.read(cx).settings_section().to_string();
                    this.model
                        .update(cx, |model, cx| model.open_settings(&section, cx))
                },
                |this, cx| {
                    this.model
                        .update(cx, |model, cx| model.close_settings_tab(cx))
                },
                cx,
            ));
        }

        // "▾": todas las pestañas de repositorio visibles en una lista, con su
        // carpeta, lo que piden atención y acceso rápido a crear un workspace.
        let tab_list = (repository_count >= 2).then(|| {
            let model = self.model.clone();
            let entries: Vec<(String, String, String, TabMark, bool)> = repositories
                .iter()
                .map(|info| {
                    (
                        info.id.clone(),
                        info.label.text(),
                        parent_folder(&info.path),
                        info.mark,
                        info.busy,
                    )
                })
                .collect();
            let current_id = (!settings_active)
                .then(|| self.shown.active_repo_id.clone())
                .flatten();
            div().occlude().flex_none().child(
                mergeon_ui::button("repository-tab-list")
                    .ghost()
                    .xs()
                    .icon(Lucide::ChevronDown)
                    .tooltip("Open repositories")
                    .dropdown_menu_items(move |_, _| {
                        let mut items: Vec<MenuItem> = entries
                            .iter()
                            .map(|(repo_id, label, folder, mark, busy)| {
                                let model = model.clone();
                                let id = repo_id.clone();
                                let icon = if *busy {
                                    Lucide::LoaderCircle
                                } else {
                                    match mark {
                                        TabMark::Conflict => Lucide::TriangleAlert,
                                        TabMark::Operation => Lucide::CircleAlert,
                                        TabMark::Dirty => Lucide::CircleDot,
                                        TabMark::None => Lucide::FolderGit2,
                                    }
                                };
                                MenuItem::new(label.clone())
                                    .icon(icon)
                                    .detail(folder.clone())
                                    .checked(current_id.as_deref() == Some(repo_id.as_str()))
                                    .on_click(move |_, cx| {
                                        model.update(cx, |model, cx| {
                                            model.select_repository_by_id(&id, cx);
                                        });
                                    })
                            })
                            .collect();
                        let create_model = model.clone();
                        items.push(MenuItem::separator());
                        items.push(
                            MenuItem::new("New workspace…")
                                .icon(Lucide::Folders)
                                .on_click(move |_, cx| {
                                    create_model.update(cx, |model, cx| {
                                        let initial = model
                                            .active_repository()
                                            .map(|repo| vec![repo.path.clone()])
                                            .unwrap_or_default();
                                        model.prompt_create_workspace(initial, cx).detach();
                                    });
                                }),
                        );
                        items
                    }),
            )
        });

        let open_repository_tooltip = tooltip_with_shortcut(
            "Open repository",
            ShortcutAction::OpenRepository,
            &self.shown.keyboard_shortcuts,
            cfg!(target_os = "macos"),
        );
        let open_repository = self.title_bar_button(
            TitleBarButton {
                id: "titlebar-open-repository",
                icon: Lucide::Plus,
                tooltip: open_repository_tooltip.into(),
                active: false,
                dot: None,
            },
            |this, cx| {
                this.model
                    .update(cx, |model, cx| model.show_repository_options(cx));
            },
            cx,
        );

        let tab_row = div()
            .flex()
            .items_center()
            .gap(px(4.))
            .child(home_tab)
            .children(workspace_switcher)
            .when(
                repository_count > 0 || remote_tab_count > 0 || settings_open,
                |bar| bar.child(tabs),
            )
            .child(open_repository)
            // Hueco libre: en macOS arrastra la ventana.
            .child(div().flex_1().min_w(px(24.)).h_full())
            .children(tab_list)
            .child(self.render_title_bar_actions(cx));

        let background = cx.theme().background;
        let border = cx.theme().border;
        if cfg!(target_os = "macos") {
            // El menú va en la barra del sistema: las pestañas comparten fila
            // con los semáforos, que tienen su margen en `TitleBar`.
            return TitleBar::new()
                .h(px(TAB_BAR_HEIGHT))
                .bg(background)
                .border_color(border)
                .child(
                    // Fuera del flujo, a todo lo ancho de la barra. El
                    // contenedor de `TitleBar` es un `flex_1` sin `min-width:
                    // 0`: crecía hasta el ancho de todas las pestañas juntas,
                    // así que la tira nunca se desplazaba y "+", "▾", el log y
                    // Settings salían de la ventana (#27). Así la barra mide lo
                    // que la ventana y la tira encoge.
                    tab_row
                        .absolute()
                        .inset_0()
                        // El margen que `TitleBar` le pone a su contenedor en
                        // pantalla completa (no alcanza a un hijo absoluto).
                        .when(window.is_fullscreen(), |row| row.pl_3()),
                )
                .into_any_element();
        }

        // Windows y Linux: arriba los menús y los botones de la ventana (la fila
        // que la arrastra); debajo, las pestañas a todo el ancho.
        div()
            .flex()
            .flex_col()
            .flex_none()
            .child(
                TitleBar::new()
                    .h(px(MENU_ROW_HEIGHT))
                    .pl_2()
                    .bg(background)
                    // Sin línea entre las dos filas.
                    .border_color(background)
                    .children(self.render_app_menu_bar()),
            )
            .child(
                tab_row
                    .w_full()
                    .h(px(TAB_BAR_HEIGHT))
                    .px_2()
                    .bg(background)
                    .border_b_1()
                    .border_color(border),
            )
            .into_any_element()
    }

    fn render_content(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        let show_preferences = self.shown.show_preferences;
        let settings_open = self.shown.settings_tab_open;
        let active = self.shown.active_repo_id.clone();
        let active_remote_tab = self.shown.active_remote_tab_id.as_deref().and_then(|id| {
            self.shown
                .remote_tabs
                .iter()
                .find(|tab| tab.tab_id == id)
                .cloned()
        });
        let restoring = self.shown.restoring;

        if settings_open && show_preferences {
            return self.settings.clone().into_any_element();
        }

        if let Some(remote_tab) = active_remote_tab {
            return match self.remote_canvas_for(&remote_tab, window, cx) {
                Ok(canvas) => div()
                    .id("remote-canvas-content")
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .overflow_hidden()
                    .bg(cx.theme().background)
                    .child(canvas)
                    .into_any_element(),
                Err(error) => self.render_remote_canvas_error(&remote_tab, error.to_string(), cx),
            };
        }

        let Some(repo_id) = active else {
            return self.home.clone().into_any_element();
        };
        // Al restaurar la sesión cada repositorio pasa un momento por activo:
        // montar su espacio de trabajo lo hidrataba a medias (y le ponía o no
        // el punto de cambios según los fotogramas que se pintaran).
        if restoring && !self.workspaces.contains_key(&repo_id) {
            return div()
                .flex()
                .flex_1()
                .items_center()
                .justify_center()
                .bg(cx.theme().background)
                .child(mergeon_ui::spinner().size(SpinnerSize::Lg))
                .into_any_element();
        }
        let workspace = self.workspace_for(&repo_id, window, cx);
        if self.zen_mode {
            return div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .overflow_hidden()
                .bg(cx.theme().background)
                .child(workspace)
                .into_any_element();
        }
        // La barra de estado muestra dónde está la selección del historial.
        // Se recalcula en cada frame (la cáscara se repinta con cualquier
        // cambio de sus vistas hijas) y solo la notifica si cambia.
        let history = history_position(&workspace, cx);
        self.status_bar
            .update(cx, |status_bar, cx| status_bar.set_history(history, cx));

        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .bg(cx.theme().background)
            .child(self.toolbar.clone())
            .child(self.operation_status.clone())
            .child(workspace)
            .child(self.status_bar.clone())
            .into_any_element()
    }
}

fn tooltip_with_shortcut(
    label: &str,
    action: ShortcutAction,
    shortcuts: &BTreeMap<String, String>,
    is_mac: bool,
) -> String {
    match effective_combo_label(action, shortcuts, is_mac) {
        Some(keys) => format!("{label} ({keys})"),
        None => label.to_string(),
    }
}

/// La carpeta que contiene un repositorio, abreviando el directorio personal
/// (`/home/ana/src/demo` → `~/src`), para la lista de "▾".
fn parent_folder(path: &str) -> String {
    let parent = std::path::Path::new(path)
        .parent()
        .map(|parent| parent.to_string_lossy().into_owned())
        .unwrap_or_default();
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_default();
    match parent.strip_prefix(home.as_str()) {
        Some(rest) if !home.is_empty() && (rest.is_empty() || rest.starts_with(['/', '\\'])) => {
            format!("~{rest}")
        }
        _ => parent,
    }
}

impl Render for AppShell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        static FIRST_FRAME: std::sync::Once = std::sync::Once::new();
        FIRST_FRAME.call_once(|| mergeon_app::startup::trace("first frame"));
        // Los espacios de trabajo de repos cerrados no deben seguir vivos
        // (los de otros workspaces que siguen abiertos sí se conservan).
        let open_ids = &self.shown.open_repo_ids;
        self.workspaces
            .retain(|id, _| open_ids.iter().any(|open_id| open_id == id));
        self.workspace_subscriptions
            .retain(|id, _| open_ids.iter().any(|open_id| open_id == id));
        // Las pestañas remotas cerradas sueltan su Canvas y detienen su hilo SSE.
        let open_remote_tabs = &self.shown.remote_tabs;
        self.remote_canvases
            .retain(|tab_id, _| open_remote_tabs.iter().any(|tab| tab.tab_id == *tab_id));

        let content = self.render_content(window, cx);
        div()
            .flex()
            .flex_col()
            .size_full()
            .overflow_hidden()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .when(!self.zen_mode, |el| {
                el.child(self.render_tab_bar(window, cx))
            })
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .overflow_hidden()
                    .child(content),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{
        AnyWindowHandle, MouseMoveEvent, PlatformInput, TestAppContext, WindowControlArea,
        WindowDecorations, WindowOptions, point,
    };

    /// La ventana real con la barra de título de la app y Settings abierto.
    fn shell_with_settings_tab(cx: &mut TestAppContext) -> AnyWindowHandle {
        cx.executor().allow_parking();
        let (backend, events) = mergeon_app::testing::TestBackend::new().build();
        let model = cx.update(|cx| {
            crate::init_bindings(cx);
            AppModel::init(backend, events, cx)
        });
        model.update(cx, |model, cx| model.open_settings("appearance", cx));
        let window = cx.update(|cx| {
            let options = WindowOptions {
                window_decorations: Some(WindowDecorations::Client),
                ..TitleBar::window_options()
            };
            gpui_kit::open_window(options, cx, |window, cx| {
                cx.new(|cx| AppShell::new(window, cx))
            })
            .expect("ventana de prueba")
            .0
        });
        cx.run_until_parked();
        window
    }

    /// Lo que la ventana le contesta a la plataforma (WM_NCHITTEST en Windows)
    /// con el ratón sobre el centro de `id`.
    fn control_area_over(
        cx: &mut TestAppContext,
        window: AnyWindowHandle,
        id: &'static str,
    ) -> Option<WindowControlArea> {
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.hover(id, cx);
        })
        .expect("ventana");
        cx.simulate_hit_test_window_control(window)
    }

    // Antes: las pestañas de la barra de título usaban `block_mouse_except_scroll`
    // y la consulta miraba todos los hitboxes bajo el ratón, así que encima de
    // una pestaña contestaba `Drag`. En Windows eso es HTCAPTION: el sistema se
    // quedaba con el clic y ni la pestaña Settings ni su × respondían.
    #[gpui_kit::test]
    async fn title_bar_tabs_and_their_close_buttons_are_not_drag_areas(cx: &mut TestAppContext) {
        let window = shell_with_settings_tab(cx);

        for id in [
            "tab-home",
            "tab-settings",
            "tab-settings-close",
            "titlebar-open-repository",
            "titlebar-operations-log",
            "titlebar-settings",
        ] {
            assert_eq!(control_area_over(cx, window, id), None, "{id}");
        }

        // El hueco libre sí mueve la ventana (junto a los menús o, en macOS, a
        // la derecha de las pestañas): la consulta funciona y la prueba de
        // arriba no pasa por vacía.
        let empty = cx
            .update_window(window, |_, window, cx| {
                window.render_frame(cx);
                // Pasado "Help" o, en macOS, "+" (pegado a la última pestaña).
                let last = if cfg!(target_os = "macos") {
                    window.find("titlebar-open-repository").bounds()
                } else {
                    window.find("app-menu-5").bounds()
                };
                let empty = point(last.right() + px(80.), last.center().y);
                window.dispatch_event(
                    PlatformInput::MouseMove(MouseMoveEvent {
                        position: empty,
                        pressed_button: None,
                        modifiers: Default::default(),
                    }),
                    cx,
                );
                empty
            })
            .expect("ventana");
        assert_eq!(
            cx.simulate_hit_test_window_control(window),
            Some(WindowControlArea::Drag),
            "{empty:?}"
        );
    }

    #[gpui_kit::test]
    async fn workspace_switcher_uses_progressive_disclosure_and_filters_titlebar_tabs(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        let (backend, events) = mergeon_app::testing::TestBackend::new().build();
        let model = cx.update(|cx| {
            crate::init_bindings(cx);
            AppModel::init(backend, events, cx)
        });
        model
            .update(cx, |model, cx| {
                model.add_repository("/tmp/ws-alpha", mergeon_app::AddRepository::default(), cx)
            })
            .await
            .expect("alpha");
        model
            .update(cx, |model, cx| {
                model.add_repository("/tmp/ws-beta", mergeon_app::AddRepository::default(), cx)
            })
            .await
            .expect("beta");
        let window = cx.update(|cx| {
            let options = WindowOptions {
                window_decorations: Some(WindowDecorations::Client),
                ..TitleBar::window_options()
            };
            gpui_kit::open_window(options, cx, |window, cx| {
                cx.new(|cx| AppShell::new(window, cx))
            })
            .expect("ventana de prueba")
            .0
        });
        cx.run_until_parked();

        // Sin workspaces: la barra de título no muestra el selector y muestra ambas pestañas.
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("workspace-switcher").is_none());
            assert!(window.try_find("tab-repo-/tmp/ws-alpha").is_some());
            assert!(window.try_find("tab-repo-/tmp/ws-beta").is_some());
        })
        .expect("ventana");

        // Al crear y activar un workspace con solo alpha, aparece el selector y beta se oculta.
        let ws = model.update(cx, |model, cx| {
            model
                .create_workspace("Work", vec!["/tmp/ws-alpha".into()], cx)
                .expect("workspace")
        });
        model
            .update(cx, |model, cx| model.select_workspace(Some(ws.id), cx))
            .await;
        cx.run_until_parked();

        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("workspace-switcher").is_some());
            assert!(window.try_find("tab-repo-/tmp/ws-alpha").is_some());
            assert!(window.try_find("tab-repo-/tmp/ws-beta").is_none());
        })
        .expect("ventana");
        assert_eq!(control_area_over(cx, window, "workspace-switcher"), None);
    }

    // #27: con muchos repositorios abiertos, la tira de pestañas crecía con
    // ellos y empujaba fuera de la ventana "▾", el log de operaciones y
    // Settings. La tira debe encogerse y desplazarse; los controles de la
    // derecha, quedarse dentro de la ventana.
    #[gpui_kit::test]
    async fn many_repository_tabs_scroll_instead_of_pushing_title_bar_controls_off_screen(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        let (backend, events) = mergeon_app::testing::TestBackend::new().build();
        let model = cx.update(|cx| {
            crate::init_bindings(cx);
            AppModel::init(backend, events, cx)
        });
        let paths: Vec<String> = (0..14)
            .map(|index| format!("/tmp/a-rather-long-repository-name-{index:02}"))
            .collect();
        for path in &paths {
            model
                .update(cx, |model, cx| {
                    model.add_repository(path, mergeon_app::AddRepository::default(), cx)
                })
                .await
                .expect("repositorio");
        }
        let window = cx.update(|cx| {
            let options = WindowOptions {
                window_decorations: Some(WindowDecorations::Client),
                window_bounds: Some(gpui_kit::WindowBounds::Windowed(gpui_kit::Bounds::new(
                    point(px(0.), px(0.)),
                    gpui_kit::size(px(900.), px(700.)),
                ))),
                ..TitleBar::window_options()
            };
            gpui_kit::open_window(options, cx, |window, cx| {
                cx.new(|cx| AppShell::new(window, cx))
            })
            .expect("ventana de prueba")
            .0
        });
        cx.run_until_parked();

        for _ in 0..3 {
            cx.update_window(window, |_, window, cx| window.render_frame(cx))
                .expect("ventana");
            cx.run_until_parked();
        }
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            let width = window.viewport_size().width;
            for id in [
                "titlebar-open-repository",
                "repository-tab-list",
                "titlebar-operations-log",
                "titlebar-settings",
            ] {
                let bounds = window.find(id).bounds();
                assert!(
                    bounds.left() >= px(0.) && bounds.right() <= width,
                    "{id} fuera de la ventana ({width:?}): {bounds:?}"
                );
            }
            // Windows y Linux: los menús van en su fila, encima de las pestañas.
            if !cfg!(target_os = "macos") {
                let menu = window.find("app-menu-0").bounds();
                let home = window.find("tab-home").bounds();
                assert!(
                    menu.top() >= px(0.) && menu.bottom() <= home.top(),
                    "menús {menu:?}, Home {home:?}"
                );
            }
            // La tira se desplaza: la pestaña activa (la última abierta) se ve
            // entera entre Home y "+", y la primera quedó a la izquierda.
            let home = window.find("tab-home").bounds();
            let plus = window.find("titlebar-open-repository").bounds();
            let tab = |path: &str| {
                window
                    .find(SharedString::from(format!("tab-repo-{path}")))
                    .bounds()
            };
            let active = tab(&paths[paths.len() - 1]);
            assert!(
                active.left() >= home.right() && active.right() <= plus.left(),
                "activa {active:?} fuera de la tira (Home {home:?}, + {plus:?})"
            );
            assert!(tab(&paths[0]).right() <= home.right(), "no se desplazó");
        })
        .expect("ventana");

        // Minimizar, maximizar y cerrar siguen en la esquina. La ventana de
        // prueba solo los dibuja en Windows.
        if cfg!(target_os = "windows") {
            cx.update_window(window, |_, window, cx| {
                let menu = window.find("app-menu-0").bounds();
                let corner = point(window.viewport_size().width - px(8.), menu.center().y);
                window.dispatch_event(
                    PlatformInput::MouseMove(MouseMoveEvent {
                        position: corner,
                        pressed_button: None,
                        modifiers: Default::default(),
                    }),
                    cx,
                );
            })
            .expect("ventana");
            assert_eq!(
                cx.simulate_hit_test_window_control(window),
                Some(WindowControlArea::Close),
                "el botón de cerrar salió de la ventana"
            );
        }
    }
}
