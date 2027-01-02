//! Mergeon: cliente Git de escritorio (versión nativa en GPUI).

mod commands;
mod file_index;
mod logging;
mod menus;
mod palette;
#[cfg(test)]
mod palette_tests;
mod restart;
mod shell;
mod shortcuts;
mod test_mode;
mod ui_host;
mod views;
mod workspace;
mod workspace_switcher;

use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::component::TitleBar;
use gpui_kit::prelude::*;
use gpui_kit::{Bounds, WindowBounds, WindowDecorations, WindowOptions, px, size};
use mergeon_app::{AppModel, AppUpdaterBridge, backend_with_events};
use mergeon_backend::BackendOptions;
use mergeon_updater::{AppUpdater, UpdaterConfig};

use crate::shell::AppShell;
use crate::ui_host::ShellUiHost;

/// Datos de la app: `MERGEON_USER_DATA_DIR` (perfil alternativo) o el
/// directorio de siempre.
pub(crate) fn user_data_dir() -> Option<std::path::PathBuf> {
    if let Some(dir) = std::env::var_os("MERGEON_USER_DATA_DIR")
        && !dir.is_empty()
    {
        return Some(std::path::PathBuf::from(dir));
    }
    mergeon_backend::default_user_data_dir()
}

/// Archivos de settings de Claude de otros binarios que no se reescriben en
/// este tiempo se borran.
const STALE_CLAUDE_SETTINGS: std::time::Duration =
    std::time::Duration::from_secs(30 * 24 * 60 * 60);

/// Estado de agentes de los terminales: escribe el archivo de
/// `claude --settings` con los hooks (este mismo binario con `--agent-hook`)
/// y vigila el spool donde escriben (`<datos>/agents`).
fn start_agents(model: &gpui_kit::Entity<AppModel>, cx: &mut gpui_kit::App) {
    let Some(dir) = user_data_dir().map(|dir| dir.join("agents")) else {
        return;
    };
    let settings = std::env::current_exe()
        .and_then(|exe| mergeon_agent::claude::write_settings(&dir, &exe, STALE_CLAUDE_SETTINGS))
        .inspect_err(|error| log::warn!("no se pudo escribir el settings de Claude: {error}"))
        .ok();
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|home| !home.is_empty())
        .map(std::path::PathBuf::from);
    let user_settings = mergeon_agent::install::claude_settings_path(home.as_deref(), |name| {
        std::env::var_os(name)
    });
    model.update(cx, |model, cx| {
        model.set_claude_user_settings(user_settings);
        model.start_agent_spool(dir.join("spool"), settings, cx)
    });
}

/// Un binario instalado se actualiza solo; uno de desarrollo, no.
fn is_packaged() -> bool {
    !cfg!(debug_assertions) && std::env::var_os("MERGEON_DEV").is_none()
}

/// Registra los atajos y componentes de toda la interfaz en el orden correcto.
///
/// Los atajos globales de `shortcuts::init` van sin contexto (`None`) para
/// funcionar también cuando nada tiene el foco; en GPUI un binding sin contexto
/// empata en profundidad con el contexto más interno y gana el registrado
/// después, así que `shortcuts::init` debe ir ANTES que `mergeon_ui::init`
/// (`Input`: Ctrl+Z / Ctrl+Y) y las vistas (`DiffViewer`: Ctrl+F).
pub(crate) fn init_bindings(cx: &mut gpui_kit::App) {
    shortcuts::init(cx);
    bind_ui_and_view_keys(cx);
}

/// Vuelve a registrar los atajos en caliente tras un cambio del usuario,
/// manteniendo exactamente la misma precedencia (`shortcuts` antes que
/// `mergeon_ui` y las vistas para que `Input`, `DiffViewer` y `CommitPanel`
/// sigan ganando en sus contextos).
pub(crate) fn rebind_shortcuts(
    overrides: &std::collections::BTreeMap<String, String>,
    cx: &mut gpui_kit::App,
) {
    cx.clear_key_bindings();
    shortcuts::bind_keys(cx, overrides);
    bind_ui_and_view_keys(cx);
    // Los equivalentes del menú nativo (macOS) se congelan al crearlo: al
    // cambiar un atajo hay que volver a publicarlo o el menú seguiría
    // mostrando (y ejecutando) el anterior.
    menus::install(cx);
}

fn bind_ui_and_view_keys(cx: &mut gpui_kit::App) {
    mergeon_ui::init(cx);
    mergeon_view_diff::init(cx);
    mergeon_view_toolbar::init(cx);
    mergeon_view_sidebar::init(cx);
    mergeon_view_home::init(cx);
    mergeon_view_commits::init(cx);
    mergeon_view_changes::init(cx);
    mergeon_view_terminal::init(cx);
}

/// Abre la ventana principal y hace que los avisos, confirmaciones y prompts
/// del modelo apunten a ella.
///
/// En macOS cerrar la ventana no termina la aplicación; el modelo sigue vivo
/// con los repositorios abiertos. Al pulsar el ícono del Dock sin ventanas
/// visibles se vuelve a llamar para crear otra ventana sobre la misma sesión.
fn open_main_window(
    cx: &mut gpui_kit::App,
    pick_directory: crate::test_mode::PickDirectoryAnswer,
) -> anyhow::Result<gpui_kit::AnyWindowHandle> {
    let bounds = Bounds::centered(None, size(px(1440.), px(900.)), cx);
    let window_options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        window_min_size: Some(size(px(960.), px(600.))),
        window_decorations: Some(WindowDecorations::Client),
        app_id: Some("io.github.spilveru.Mergeon".into()),
        ..TitleBar::window_options()
    };
    let (window, _shell) = gpui_kit::open_window(window_options, cx, |window, cx| {
        window.set_window_title("Mergeon");
        cx.new(|cx| AppShell::new(window, cx))
    })?;
    AppModel::global(cx).update(cx, |model, cx| {
        model.set_ui_host(Rc::new(ShellUiHost::new(window, pick_directory)), cx);
    });
    Ok(window)
}

fn main() {
    // `mergeon --agent-hook claude`: la app hace de hook de Claude Code. Va
    // antes que nada (logging, GPUI): debe ser rápido y no escribir en stdout.
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    if args
        .first()
        .is_some_and(|arg| arg == mergeon_agent::HOOK_FLAG)
    {
        std::process::exit(mergeon_agent::hook::run(&args[1..]));
    }
    mergeon_app::startup::mark_origin();
    logging::init();

    let application = gpui_kit::application().with_assets(mergeon_ui::Assets);
    // En macOS cerrar la ventana no termina la aplicación. Al pulsar el ícono
    // del Dock sin ventanas visibles macOS pide reabrir: se crea otra ventana
    // sobre el mismo modelo (con los repositorios y pestañas que siguen
    // abiertos) o se trae al frente la que estuviera minimizada.
    application.on_reopen(|cx| {
        // Antes de que `run` cree el modelo, el arranque normal abrirá la
        // ventana; este callback solo reabre una sesión ya iniciada.
        if AppModel::try_global(cx).is_none() {
            return;
        }
        let windows = cx.windows();
        if let Some(window) = windows.first().copied() {
            let _ = window.update(cx, |_, window, _| window.activate_window());
            return;
        }
        match open_main_window(cx, test_mode::PickDirectoryAnswer::default()) {
            Ok(_) => cx.activate(true),
            Err(error) => log::error!("no se pudo reabrir la ventana: {error}"),
        }
    });
    application.run(|cx| {
        // Identidad para las notificaciones del sistema (AppUserModelID en
        // Windows; sin ella GPUI no publica ninguna).
        cx.set_app_identity("io.github.spilveru.Mergeon", "Mergeon");
        init_bindings(cx);
        menus::init(cx);
        menus::install(cx);
        test_mode::install_ui_doubles(cx);
        mergeon_app::startup::trace("ui initialized");

        let (updater, quit_requests) = restart::build_updater(AppUpdater::builder(
            UpdaterConfig::for_current_process(env!("CARGO_PKG_VERSION"), is_packaged()),
        ));
        let updater = Arc::new(updater);
        let mut options =
            BackendOptions::new().updater(Arc::new(AppUpdaterBridge::new(updater.clone())));
        // Perfil alternativo (desarrollo, capturas, pruebas manuales) sin tocar
        // la configuración real del usuario.
        if let Some(dir) = std::env::var_os("MERGEON_USER_DATA_DIR") {
            let dir = std::path::PathBuf::from(dir);
            if let Err(error) = std::fs::create_dir_all(&dir) {
                log::error!("no se pudo crear {}: {error}", dir.display());
            }
            options = options
                .store_path(dir.join("settings.json"))
                .without_electron_import();
        }
        let options = test_mode::configure_backend(options);
        let (backend, events) = match backend_with_events(options) {
            Ok(backend) => backend,
            Err(error) => {
                log::error!("no se pudo iniciar el backend: {error}");
                cx.quit();
                return;
            }
        };
        mergeon_app::startup::trace("backend ready");
        let model = AppModel::init(backend, events, cx);
        start_agents(&model, cx);
        restart::restart_on_request(quit_requests, &model, cx);

        let pick_directory = test_mode::PickDirectoryAnswer::default();
        let window = match open_main_window(cx, pick_directory.clone()) {
            Ok(window) => window,
            Err(error) => {
                log::error!("no se pudo abrir la ventana: {error}");
                cx.quit();
                return;
            }
        };

        mergeon_app::startup::trace("window opened");
        model.update(cx, |model, cx| {
            test_mode::start_control(window, pick_directory, cx);
            let started = model.start(cx);
            // `mergeon <ruta>...`: abre esos repositorios al arrancar.
            let paths: Vec<String> = std::env::args().skip(1).collect();
            cx.spawn(async move |this, cx| {
                started.await;
                for path in paths {
                    let opened = this.update(cx, |model, cx| {
                        model.open_repository_path(
                            &path,
                            "The selected directory is not a valid Git repository",
                            cx,
                        )
                    });
                    if let Ok(opened) = opened {
                        let _ = opened.await;
                    }
                }
            })
            .detach();
        });
        updater.start();
        cx.activate(true);
    });
}
