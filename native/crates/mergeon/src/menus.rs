//! Menú de la aplicación.
//!
//! En macOS vive en la barra del sistema (`cx.set_menus`); en Windows y Linux
//! los mismos menús se pintan dentro de la barra de título con los botones de
//! `mergeon_ui` (`AppShell::render_app_menu_bar`). Las entradas despachan las
//! acciones de GPUI que ya usan los atajos, así que el menú, el teclado y la
//! paleta comparten una sola implementación.
//!
//! Dos clases de entrada:
//!
//! - La acción del atajo (`OpenRepository`, `Fetch`…). En macOS su equivalente
//!   de teclado sale del keymap y se muestra en el menú.
//! - Una acción de este módulo (`UndoGitOperation`, `SearchCommits`…) para lo
//!   que no puede llevar equivalente: AppKit intercepta los equivalentes del
//!   menú antes que la ventana, y un `⌘Z`, `⌘F` o `⌥←` fijado aquí le robaría
//!   la tecla al campo de texto o al buscador del diff. El clic sigue
//!   ejecutando la misma acción, con las mismas guardas.

use std::rc::Rc;

use gpui_kit::{App, KeyBinding, Menu, MenuItem, SystemMenuType, actions};
use mergeon_app::AppModel;
use mergeon_model::keyboard_shortcuts::ShortcutAction;

use crate::shortcuts::{
    CloneFromGitHub, CloneFromUrl, CloseRepository, CloseTab, Fetch, MinimizeWindow, NewBranch,
    NextRepositoryTab, OpenCommandPalette, OpenInEditor, OpenPreferences, OpenRepository,
    OpenShortcutsHelp, PreviousRepositoryTab, Pull, Push, Quit, ReloadApplication,
    ReopenClosedRepository, ShowOperationsLog, ShowReflog, SwitchWorkspace, ToggleTerminal,
};

actions!(
    mergeon_menu,
    [
        About,
        Hide,
        HideOthers,
        ShowAll,
        UndoGitOperation,
        RedoGitOperation,
        SearchCommits,
        ShowCommits,
        ShowChanges,
        NextDocument,
        PreviousDocument,
    ]
);

/// Registra las acciones que solo existen en el menú.
pub fn init(cx: &mut App) {
    cx.on_action(|_: &About, cx| {
        if let Some(model) = AppModel::try_global(cx) {
            model.update(cx, |model, cx| model.open_settings("help", cx));
        }
    });
    cx.on_action(|_: &Hide, cx| cx.hide());
    cx.on_action(|_: &HideOthers, cx| cx.hide_other_apps());
    cx.on_action(|_: &ShowAll, cx| cx.unhide_other_apps());
    cx.on_action(|_: &UndoGitOperation, cx| crate::shortcuts::dispatch(ShortcutAction::Undo, cx));
    cx.on_action(|_: &RedoGitOperation, cx| crate::shortcuts::dispatch(ShortcutAction::Redo, cx));
    cx.on_action(|_: &SearchCommits, cx| {
        crate::shortcuts::dispatch(ShortcutAction::SearchCommits, cx)
    });
    cx.on_action(|_: &ShowCommits, cx| {
        crate::shortcuts::dispatch(ShortcutAction::ShowCommitsView, cx)
    });
    cx.on_action(|_: &ShowChanges, cx| {
        crate::shortcuts::dispatch(ShortcutAction::ShowChangesView, cx)
    });
    cx.on_action(|_: &NextDocument, cx| {
        crate::shortcuts::dispatch(ShortcutAction::NextDocumentTab, cx)
    });
    cx.on_action(|_: &PreviousDocument, cx| {
        crate::shortcuts::dispatch(ShortcutAction::PreviousDocumentTab, cx)
    });

    if cfg!(target_os = "macos") {
        cx.bind_keys([
            KeyBinding::new("secondary-h", Hide, None),
            KeyBinding::new("secondary-alt-h", HideOthers, None),
        ]);
    }
}

/// Publica el menú nativo (macOS). En Windows y Linux `AppShell` pinta la
/// misma definición dentro de la barra de título.
pub fn install(cx: &mut App) {
    if cfg!(target_os = "macos") {
        cx.set_menus(app_menus());
    }
}

/// Todos los menús, en el orden en que se ven. En macOS el primero es el menú
/// de la aplicación (el que lleva el nombre de la app en la barra del sistema).
pub fn app_menus() -> Vec<Menu> {
    let mut menus = Vec::new();
    if cfg!(target_os = "macos") {
        menus.push(app_menu());
    }
    menus.push(file_menu());
    menus.push(edit_menu());
    menus.push(view_menu());
    menus.push(repository_menu());
    menus.push(window_menu());
    menus.push(help_menu());
    menus
}

fn app_menu() -> Menu {
    Menu::new("Mergeon").items([
        MenuItem::action("About Mergeon", About),
        MenuItem::separator(),
        MenuItem::action("Settings…", OpenPreferences),
        MenuItem::separator(),
        MenuItem::os_submenu("Services", SystemMenuType::Services),
        MenuItem::separator(),
        MenuItem::action("Hide Mergeon", Hide),
        MenuItem::action("Hide Others", HideOthers),
        MenuItem::action("Show All", ShowAll),
        MenuItem::separator(),
        MenuItem::action("Quit Mergeon", Quit),
    ])
}

fn file_menu() -> Menu {
    let mut items = vec![
        MenuItem::action("Open Repository…", OpenRepository),
        MenuItem::action("Clone from GitHub…", CloneFromGitHub),
        MenuItem::action("Clone from URL…", CloneFromUrl),
        MenuItem::separator(),
        MenuItem::action("New Branch…", NewBranch),
        MenuItem::separator(),
        MenuItem::action("Close Document", CloseTab),
        MenuItem::action("Close Repository", CloseRepository),
        MenuItem::action("Reopen Closed Repository", ReopenClosedRepository),
    ];
    if !cfg!(target_os = "macos") {
        items.push(MenuItem::separator());
        items.push(MenuItem::action("Quit Mergeon", Quit));
    }
    Menu::new("File").items(items)
}

fn edit_menu() -> Menu {
    Menu::new("Edit").items([
        MenuItem::action("Undo Git Operation", UndoGitOperation),
        MenuItem::action("Redo Git Operation", RedoGitOperation),
        MenuItem::separator(),
        MenuItem::action("Command Palette…", OpenCommandPalette),
        MenuItem::action("Search Commits", SearchCommits),
        MenuItem::separator(),
        MenuItem::action("Switch Workspace…", SwitchWorkspace),
    ])
}

fn view_menu() -> Menu {
    Menu::new("View").items([
        MenuItem::action("Commits", ShowCommits),
        MenuItem::action("Local Changes", ShowChanges),
        MenuItem::action("Terminal", ToggleTerminal),
        MenuItem::separator(),
        MenuItem::action("Operation Log", ShowOperationsLog),
        MenuItem::action("Reflog", ShowReflog),
        MenuItem::separator(),
        MenuItem::action("Reload Application", ReloadApplication),
    ])
}

fn repository_menu() -> Menu {
    Menu::new("Repository").items([
        MenuItem::action("Fetch", Fetch),
        MenuItem::action("Pull", Pull),
        MenuItem::action("Push", Push),
        MenuItem::separator(),
        MenuItem::action("Open in Editor", OpenInEditor),
    ])
}

fn window_menu() -> Menu {
    Menu::new("Window").items([
        MenuItem::action("Minimize", MinimizeWindow),
        MenuItem::separator(),
        MenuItem::action("Next Repository Tab", NextRepositoryTab),
        MenuItem::action("Previous Repository Tab", PreviousRepositoryTab),
        MenuItem::separator(),
        MenuItem::action("Next Document", NextDocument),
        MenuItem::action("Previous Document", PreviousDocument),
    ])
}

fn help_menu() -> Menu {
    let mut items = vec![MenuItem::action("Keyboard Shortcuts", OpenShortcutsHelp)];
    if !cfg!(target_os = "macos") {
        items.push(MenuItem::separator());
        items.push(MenuItem::action("About Mergeon", About));
    }
    Menu::new("Help").items(items)
}

/// Convierte un menú nativo en las filas de `mergeon_ui` para la barra de
/// título de Windows y Linux. Un clic despacha la misma acción de GPUI.
pub fn ui_items(items: &[gpui_kit::OwnedMenuItem]) -> Vec<mergeon_ui::menu::MenuItem> {
    items
        .iter()
        .filter_map(|item| match item {
            gpui_kit::OwnedMenuItem::Separator => Some(mergeon_ui::menu::MenuItem::separator()),
            gpui_kit::OwnedMenuItem::Action {
                name,
                action,
                checked,
                disabled,
                ..
            } => {
                let action: Rc<dyn gpui_kit::Action> = Rc::from(action.boxed_clone());
                Some(
                    mergeon_ui::menu::MenuItem::new(name.clone())
                        .checked(*checked)
                        .disabled(*disabled)
                        .on_click(move |window, cx| {
                            window.dispatch_action(action.boxed_clone(), cx);
                        }),
                )
            }
            gpui_kit::OwnedMenuItem::Submenu(submenu) => Some(
                mergeon_ui::menu::MenuItem::submenu(submenu.name.clone(), ui_items(&submenu.items))
                    .disabled(submenu.disabled),
            ),
            // `Services` lo pinta el sistema en macOS; la barra de la ventana
            // no tiene nada equivalente.
            gpui_kit::OwnedMenuItem::SystemMenu(_) => None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(menu: &Menu) -> Vec<String> {
        menu.items
            .iter()
            .filter_map(|item| match item {
                MenuItem::Action { name, .. } => Some(name.to_string()),
                MenuItem::Submenu(menu) => Some(menu.name.to_string()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn menus_are_named_and_cover_the_app() {
        let menus = app_menus();
        let top: Vec<&str> = menus.iter().map(|menu| menu.name.as_ref()).collect();
        let expected = if cfg!(target_os = "macos") {
            vec![
                "Mergeon",
                "File",
                "Edit",
                "View",
                "Repository",
                "Window",
                "Help",
            ]
        } else {
            vec!["File", "Edit", "View", "Repository", "Window", "Help"]
        };
        assert_eq!(top, expected);

        let file = menus.iter().find(|menu| menu.name == "File").unwrap();
        let file_items = names(file);
        assert!(file_items.contains(&"Open Repository…".to_string()));
        assert!(file_items.contains(&"Close Repository".to_string()));

        let edit = menus.iter().find(|menu| menu.name == "Edit").unwrap();
        let edit_items = names(edit);
        assert!(edit_items.contains(&"Undo Git Operation".to_string()));
        assert!(edit_items.contains(&"Command Palette…".to_string()));

        // Nada vacío: un menú sin filas no se debe dibujar.
        for menu in &menus {
            assert!(
                menu.items
                    .iter()
                    .any(|item| !matches!(item, MenuItem::Separator)),
                "{}",
                menu.name
            );
        }
    }

    #[test]
    fn ui_items_keep_labels_and_separators() {
        let edit = app_menus()
            .into_iter()
            .find(|menu| menu.name == "Edit")
            .unwrap();
        let edit = edit.owned();
        let items = ui_items(&edit.items);
        assert_eq!(items.len(), edit.items.len());
        assert_eq!(items[0].text(), "Undo Git Operation");
        assert!(items[1].text() == "Redo Git Operation");
        assert!(items[2].is_separator());
    }

    #[cfg(target_os = "macos")]
    #[gpui_kit::test]
    async fn install_publishes_the_native_menu_bar(cx: &mut gpui_kit::TestAppContext) {
        cx.update(install);
        let menus = cx.update(|cx| cx.get_menus()).expect("menús publicados");
        let top: Vec<&str> = menus.iter().map(|menu| menu.name.as_ref()).collect();
        assert_eq!(
            top,
            [
                "Mergeon",
                "File",
                "Edit",
                "View",
                "Repository",
                "Window",
                "Help"
            ]
        );
    }
}
