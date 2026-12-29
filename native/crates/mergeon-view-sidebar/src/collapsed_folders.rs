//! Las carpetas plegadas de Branches y Remotes (y los remotos plegados
//! enteros), recordadas por repositorio: al cambiar de pestaña, y también al
//! cerrar y volver a abrir la aplicación, cada repositorio arranca con sus
//! carpetas como se dejaron.
//!
//! Se guardan en `settings.sidebarSections.collapsedFolders` (una clave que el
//! store conserva sin conocerla, como `worktrees` o `pullRequests`), por id de
//! repositorio (su ruta normalizada), con cada plegado que cambia.

use std::collections::{BTreeMap, BTreeSet};

use gpui_kit::Context;
use mergeon_app::OpenRepository;
use mergeon_model::branch_tree::branch_ancestor_folders;
use mergeon_store::SidebarSections;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::sidebar::Sidebar;

/// Clave de `settings.sidebarSections` con las carpetas plegadas de cada
/// repositorio, por id.
const KEY: &str = "collapsedFolders";

/// Las carpetas plegadas de un repositorio, tal como las tiene el sidebar y
/// como se guardan en `settings.sidebarSections.collapsedFolders[id]`.
/// Ordenadas: el archivo sale siempre igual.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CollapsedFolders {
    /// Carpetas de ramas locales, por ruta completa (`"feature/auth"`).
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    branch: BTreeSet<String>,
    /// Carpetas de ramas remotas, por remoto y ruta.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    remote_branch: BTreeMap<String, BTreeSet<String>>,
    /// Remotos plegados enteros, por nombre.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    remote: BTreeSet<String>,
}

impl CollapsedFolders {
    fn is_empty(&self) -> bool {
        self.branch.is_empty() && self.remote_branch.is_empty() && self.remote.is_empty()
    }

    pub(crate) fn has_branch(&self, path: &str) -> bool {
        self.branch.contains(path)
    }

    pub(crate) fn has_remote_branch(&self, remote: &str, path: &str) -> bool {
        self.remote_branch
            .get(remote)
            .is_some_and(|paths| paths.contains(path))
    }

    pub(crate) fn has_remote(&self, remote: &str) -> bool {
        self.remote.contains(remote)
    }

    pub(crate) fn toggle_branch(&mut self, path: &str) {
        toggle(&mut self.branch, path);
    }

    pub(crate) fn toggle_remote_branch(&mut self, remote: &str, path: &str) {
        let paths = self.remote_branch.entry(remote.to_string()).or_default();
        toggle(paths, path);
        // Un remoto sin nada plegado no deja entrada.
        if paths.is_empty() {
            self.remote_branch.remove(remote);
        }
    }

    pub(crate) fn toggle_remote(&mut self, remote: &str) {
        toggle(&mut self.remote, remote);
    }

    /// Despliega una carpeta de ramas locales. Devuelve si estaba plegada.
    pub(crate) fn expand_branch(&mut self, path: &str) -> bool {
        self.branch.remove(path)
    }

    /// Olvida las carpetas y los remotos que `repository` ya no tiene. Una
    /// sección que aún no se ha leído no dice nada de lo que existe: sus
    /// carpetas se conservan.
    fn retain_existing(&mut self, repository: &OpenRepository) {
        let loaded = repository.sidebar_loaded;
        if loaded.branches {
            let existing = folders_of(repository.branches.iter().map(|branch| &branch.name));
            self.branch.retain(|path| existing.contains(path));
        }
        if loaded.remotes {
            let remotes = &repository.remotes;
            self.remote
                .retain(|name| remotes.iter().any(|remote| remote.name == *name));
            self.remote_branch.retain(|name, paths| {
                let Some(remote) = remotes.iter().find(|remote| remote.name == *name) else {
                    return false;
                };
                let existing = folders_of(&remote.branches);
                paths.retain(|path| existing.contains(path));
                !paths.is_empty()
            });
        }
    }
}

/// Todas las carpetas que contienen alguna de `branches`.
fn folders_of<'a>(branches: impl IntoIterator<Item = &'a String>) -> BTreeSet<String> {
    branches
        .into_iter()
        .flat_map(|name| branch_ancestor_folders(name))
        .collect()
}

fn toggle(names: &mut BTreeSet<String>, name: &str) {
    if !names.remove(name) {
        names.insert(name.to_string());
    }
}

/// Las secciones sin las carpetas plegadas de todos los repositorios: lo que el
/// sidebar compara en cada cambio del modelo no crece con ellas.
pub(crate) fn sections_without_folders(sections: &SidebarSections) -> SidebarSections {
    SidebarSections {
        extra: sections
            .extra
            .iter()
            .filter(|(key, _)| *key != KEY)
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
        ..*sections
    }
}

/// Lo guardado para `repo_id`. Lo que falte, o no tenga la forma esperada,
/// cuenta como nada plegado.
fn saved_for(sections: &SidebarSections, repo_id: &str) -> CollapsedFolders {
    sections
        .extra
        .get(KEY)
        .and_then(|all| all.get(repo_id))
        .and_then(|entry| CollapsedFolders::deserialize(entry).ok())
        .unwrap_or_default()
}

/// Guarda lo plegado de `repo_id` bajo [`KEY`]; sin nada plegado, sin su
/// entrada. La clave se queda (vacía, `{}`) aunque no quede ninguna entrada: el
/// store mezcla `sidebarSections` por dentro, así que omitirla no la borraría.
fn save_for(extra: &mut Map<String, Value>, repo_id: &str, folders: &CollapsedFolders) {
    // Si no era un objeto (ajustes editados a mano), se empieza de cero.
    let mut all = match extra.remove(KEY) {
        Some(Value::Object(all)) => all,
        _ => Map::new(),
    };
    if folders.is_empty() {
        all.remove(repo_id);
    } else {
        all.insert(
            repo_id.to_string(),
            serde_json::to_value(folders).unwrap_or(Value::Null),
        );
    }
    extra.insert(KEY.to_string(), Value::Object(all));
}

impl Sidebar {
    /// Deja las carpetas como se guardaron para el repositorio activo (al
    /// arrancar la aplicación y al cambiar de pestaña); sin repositorio, o sin
    /// nada guardado, desplegadas.
    pub(crate) fn restore_collapsed_folders(&mut self, cx: &mut Context<Self>) {
        let saved = self
            .active_repo(cx)
            .map(|repo| saved_for(self.model.read(cx).sidebar_sections(), &repo.id))
            .unwrap_or_default();
        self.set_collapsed_folders(saved, cx);
    }

    /// Guarda las carpetas plegadas del repositorio activo, con cada plegado,
    /// sin las que ya no existen.
    ///
    /// Hasta que llegan los ajustes guardados no se guarda nada: el store
    /// sustituye `collapsedFolders` entero y se perderían los demás
    /// repositorios.
    pub(crate) fn persist_collapsed_folders(&mut self, cx: &mut Context<Self>) {
        if !self.saved_folders_loaded {
            return;
        }
        let Some(repo) = self.active_repo(cx) else {
            return;
        };
        if let Some(repository) = self.model.read(cx).active_repository() {
            self.collapsed_folders.retain_existing(repository);
        }
        let folders = &self.collapsed_folders;
        self.model
            .update(cx, |model, cx| {
                model.update_sidebar_sections(cx, |sections| {
                    save_for(&mut sections.extra, &repo.id, folders)
                })
            })
            .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn folders(
        branch: &[&str],
        remote_branch: &[(&str, &str)],
        remote: &[&str],
    ) -> CollapsedFolders {
        let mut folders = CollapsedFolders::default();
        for path in branch {
            folders.toggle_branch(path);
        }
        for (remote_name, path) in remote_branch {
            folders.toggle_remote_branch(remote_name, path);
        }
        for name in remote {
            folders.toggle_remote(name);
        }
        folders
    }

    #[test]
    fn saves_only_what_is_collapsed_and_always_in_the_same_order() {
        // Ordenadas, se plegaran en el orden que se plegaran.
        assert_eq!(
            serde_json::to_value(folders(&["feature/auth", "feature"], &[], &[])).unwrap(),
            json!({ "branch": ["feature", "feature/auth"] })
        );
        // Nada plegado: nada que guardar.
        assert_eq!(
            serde_json::to_value(CollapsedFolders::default()).unwrap(),
            json!({})
        );
    }

    #[test]
    fn remote_folders_go_under_their_remote() {
        assert_eq!(
            serde_json::to_value(folders(
                &[],
                &[("upstream", "release"), ("origin", "feature")],
                &["backup"]
            ))
            .unwrap(),
            json!({
                "remoteBranch": { "origin": ["feature"], "upstream": ["release"] },
                "remote": ["backup"]
            })
        );
    }

    #[test]
    fn round_trips_through_the_file() {
        let saved = folders(&["fix"], &[("origin", "feature")], &["backup"]);
        let disk = serde_json::to_value(&saved).unwrap();
        assert_eq!(
            serde_json::from_value::<CollapsedFolders>(disk).unwrap(),
            saved
        );
    }

    #[test]
    fn toggling_twice_leaves_nothing_collapsed() {
        let mut twice = folders(&["fix"], &[("origin", "feature")], &["backup"]);
        twice.toggle_branch("fix");
        twice.toggle_remote_branch("origin", "feature");
        twice.toggle_remote("backup");
        assert!(twice.is_empty());
    }

    #[test]
    fn sections_not_read_yet_forget_nothing() {
        let saved = folders(&["fix"], &[("origin", "feature")], &["backup"]);
        let mut kept = saved.clone();
        kept.retain_existing(&OpenRepository::new("/work/demo", None).unwrap());
        assert_eq!(kept, saved);
    }

    #[test]
    fn sections_without_folders_keep_everything_else() {
        let mut sections = SidebarSections {
            tags: true,
            ..Default::default()
        };
        sections.extra.insert("worktrees".to_string(), json!(true));
        let without = sections.clone();
        save_for(&mut sections.extra, "repo", &folders(&["fix"], &[], &[]));
        assert_eq!(sections_without_folders(&sections), without);
    }

    #[test]
    fn reads_tolerantly() {
        let mut sections = SidebarSections::default();
        assert_eq!(saved_for(&sections, "repo"), CollapsedFolders::default());
        // Un repositorio que no está, o con una entrada de otra forma.
        sections
            .extra
            .insert(KEY.to_string(), json!({ "repo": { "branch": 5 } }));
        assert_eq!(saved_for(&sections, "repo"), CollapsedFolders::default());
        sections.extra.insert(KEY.to_string(), json!("nothing"));
        assert_eq!(saved_for(&sections, "repo"), CollapsedFolders::default());
        // Lo que falta se lee como "nada plegado"; una clave que no se conoce
        // no estorba.
        sections.extra.insert(
            KEY.to_string(),
            json!({ "repo": { "branch": ["feature"], "later": true }, "other": {} }),
        );
        assert_eq!(
            saved_for(&sections, "repo"),
            folders(&["feature"], &[], &[])
        );
        assert_eq!(saved_for(&sections, "other"), CollapsedFolders::default());
        assert_eq!(saved_for(&sections, "missing"), CollapsedFolders::default());
    }

    #[test]
    fn saving_with_nothing_collapsed_removes_the_entry_of_that_repository() {
        let mut extra = Map::new();
        save_for(&mut extra, "repo", &folders(&["feature"], &[], &[]));
        assert_eq!(extra[KEY], json!({ "repo": { "branch": ["feature"] } }));

        // El otro repositorio no se toca.
        save_for(&mut extra, "other", &folders(&[], &[], &["backup"]));
        assert_eq!(
            extra[KEY],
            json!({ "repo": { "branch": ["feature"] }, "other": { "remote": ["backup"] } })
        );

        // Sin nada plegado, sin entrada; la clave se queda (vacía) para que el
        // store, que mezcla, no conserve la anterior.
        save_for(&mut extra, "repo", &CollapsedFolders::default());
        assert_eq!(extra[KEY], json!({ "other": { "remote": ["backup"] } }));
        save_for(&mut extra, "other", &CollapsedFolders::default());
        assert_eq!(extra[KEY], json!({}));
    }

    #[test]
    fn saving_replaces_a_value_that_was_not_an_object() {
        let mut extra = Map::new();
        extra.insert(KEY.to_string(), json!("nothing"));
        save_for(
            &mut extra,
            "repo",
            &folders(&[], &[("origin", "feature")], &[]),
        );
        assert_eq!(
            extra[KEY],
            json!({ "repo": { "remoteBranch": { "origin": ["feature"] } } })
        );
    }
}
