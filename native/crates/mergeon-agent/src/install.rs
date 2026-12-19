//! Hooks globales de Claude Code (opcional, con un botón explícito): los
//! mismos hooks que el archivo de `claude --settings`, escritos en el
//! `settings.json` del usuario para que también informe un `claude` tecleado
//! a mano (en un terminal de Mergeon o, con Remote Watch, en el host).
//!
//! Reglas: antes de tocar el archivo se guarda una copia; las entradas de
//! Mergeon se reconocen por su comando (`--agent-hook`), así que instalar dos
//! veces no duplica nada y desinstalar solo quita lo nuestro; un archivo que no
//! se entiende no se toca.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use crate::HOOK_FLAG;
use crate::claude::EVENTS;

/// Lo que pasó al instalar o desinstalar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallOutcome {
    /// Si el archivo cambió (instalar lo ya instalado no lo toca).
    pub changed: bool,
    /// La copia del archivo anterior, si había uno y cambió.
    pub backup: Option<PathBuf>,
}

/// `~/.claude/settings.json`, o el de `CLAUDE_CONFIG_DIR` si está definido.
pub fn claude_settings_path(
    home: Option<&Path>,
    env: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> Option<PathBuf> {
    if let Some(dir) = env("CLAUDE_CONFIG_DIR").filter(|dir| !dir.is_empty()) {
        return Some(PathBuf::from(dir).join("settings.json"));
    }
    home.map(|home| home.join(".claude").join("settings.json"))
}

/// El comando del hook global de la app: solo llama al binario dentro de un
/// terminal de Mergeon (con spool); fuera no lanza nada y sale con 0.
pub fn guarded_hook_command(exe: &Path) -> String {
    format!(
        "[ -z \"${}\" ] || {}",
        crate::ENV_SPOOL,
        crate::claude::hook_command(exe)
    )
}

/// El comando del hook global de `mergeon-watch`: toda sesión del host va a
/// su spool (y, dentro de un terminal de Mergeon, también al de la app).
pub fn watch_hook_command(exe: &Path, state_dir: Option<&Path>) -> String {
    let mut command = crate::claude::hook_command(exe);
    if let Some(dir) = state_dir {
        command.push_str(" --state-dir ");
        command.push_str(&crate::claude::quote_hook_path(dir));
    }
    command
}

fn is_mergeon_handler(handler: &Value) -> bool {
    handler
        .get("command")
        .and_then(Value::as_str)
        .is_some_and(|command| command.contains(HOOK_FLAG))
}

/// Quita los handlers de Mergeon; los grupos y eventos que quedan vacíos por
/// eso desaparecen. Lo demás queda igual (y en el mismo orden).
fn strip(hooks: &mut Map<String, Value>) {
    hooks.retain(|_, groups| {
        let Some(list) = groups.as_array_mut() else {
            return true;
        };
        let before = list.len();
        list.retain_mut(|group| {
            let Some(handlers) = group.get_mut("hooks").and_then(Value::as_array_mut) else {
                return true;
            };
            let count = handlers.len();
            handlers.retain(|handler| !is_mergeon_handler(handler));
            count == handlers.len() || !handlers.is_empty()
        });
        before == list.len() || !list.is_empty()
    });
}

fn read_settings(path: &Path) -> io::Result<Option<Map<String, Value>>> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if text.trim().is_empty() {
        return Ok(Some(Map::new()));
    }
    match serde_json::from_str::<Value>(&text) {
        Ok(Value::Object(map)) => Ok(Some(map)),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} is not a JSON object", path.display()),
        )),
        Err(error) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} is not valid JSON: {error}", path.display()),
        )),
    }
}

fn apply(path: &Path, edit: impl FnOnce(&mut Map<String, Value>)) -> io::Result<InstallOutcome> {
    let existing = read_settings(path)?;
    let original = existing.clone().unwrap_or_default();
    let mut settings = original.clone();
    edit(&mut settings);
    if settings == original {
        return Ok(InstallOutcome {
            changed: false,
            backup: None,
        });
    }
    let backup = match existing {
        Some(_) => {
            let backup = path.with_file_name(format!(
                "{}.mergeon-backup-{}",
                path.file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "settings.json".into()),
                crate::now_ms()
            ));
            fs::copy(path, &backup)?;
            Some(backup)
        }
        None => None,
    };
    let dir = path.parent().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "settings path has no folder")
    })?;
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "settings path has no name"))?
        .to_string_lossy()
        .into_owned();
    let mut text =
        serde_json::to_string_pretty(&Value::Object(settings)).map_err(io::Error::other)?;
    text.push('\n');
    crate::spool::write_atomic(dir, &name, text.as_bytes())?;
    Ok(InstallOutcome {
        changed: true,
        backup,
    })
}

/// Agrega (o actualiza) los hooks de Mergeon con `command` en el
/// `settings.json` de Claude Code.
pub fn install_claude_hooks(path: &Path, command: &str) -> io::Result<InstallOutcome> {
    apply(path, |settings| {
        let hooks = settings
            .entry("hooks")
            .or_insert_with(|| Value::Object(Map::new()));
        if !hooks.is_object() {
            *hooks = Value::Object(Map::new());
        }
        let hooks = hooks.as_object_mut().expect("objeto");
        strip(hooks);
        for (event, matcher) in EVENTS {
            let handler = json!({ "type": "command", "command": command, "timeout": 10 });
            let group = match matcher {
                Some(matcher) => json!({ "matcher": matcher, "hooks": [handler] }),
                None => json!({ "hooks": [handler] }),
            };
            let list = hooks
                .entry((*event).to_string())
                .or_insert_with(|| Value::Array(Vec::new()));
            if !list.is_array() {
                *list = Value::Array(Vec::new());
            }
            list.as_array_mut().expect("lista").push(group);
        }
    })
}

/// Quita los hooks de Mergeon (y nada más).
pub fn uninstall_claude_hooks(path: &Path) -> io::Result<InstallOutcome> {
    apply(path, |settings| {
        let Some(hooks) = settings.get_mut("hooks").and_then(Value::as_object_mut) else {
            return;
        };
        let before = hooks.len();
        strip(hooks);
        if hooks.is_empty() && before > 0 {
            settings.remove("hooks");
        }
    })
}

/// Si están instalados los hooks de Mergeon para todos los eventos.
pub fn claude_hooks_installed(path: &Path) -> bool {
    let Ok(Some(settings)) = read_settings(path) else {
        return false;
    };
    let Some(hooks) = settings.get("hooks").and_then(Value::as_object) else {
        return false;
    };
    EVENTS.iter().all(|(event, _)| {
        hooks
            .get(*event)
            .and_then(Value::as_array)
            .is_some_and(|groups| {
                groups.iter().any(|group| {
                    group
                        .get("hooks")
                        .and_then(Value::as_array)
                        .is_some_and(|handlers| handlers.iter().any(is_mergeon_handler))
                })
            })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const COMMAND: &str = "'/opt/mergeon' --agent-hook claude";

    fn user_settings() -> &'static str {
        r#"{
  "model": "opus",
  "hooks": {
    "Stop": [
      { "hooks": [ { "type": "command", "command": "notify-send done" } ] }
    ],
    "PreToolUse": [
      { "matcher": "Bash", "hooks": [ { "type": "command", "command": "audit.sh" } ] }
    ]
  },
  "permissions": { "allow": ["Bash(ls)"] }
}
"#
    }

    #[test]
    fn install_keeps_the_users_settings_and_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        fs::write(&path, user_settings()).unwrap();

        let first = install_claude_hooks(&path, COMMAND).unwrap();
        assert!(first.changed);
        let backup = first.backup.expect("copia");
        assert_eq!(fs::read_to_string(&backup).unwrap(), user_settings());
        assert!(claude_hooks_installed(&path));

        let text = fs::read_to_string(&path).unwrap();
        let value: Value = serde_json::from_str(&text).unwrap();
        // Lo del usuario sigue, en su orden.
        let keys: Vec<&String> = value.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["model", "hooks", "permissions"]);
        let stop = value["hooks"]["Stop"].as_array().unwrap();
        assert_eq!(stop.len(), 2);
        assert_eq!(stop[0]["hooks"][0]["command"], "notify-send done");
        assert_eq!(stop[1]["hooks"][0]["command"], COMMAND);
        assert_eq!(
            value["hooks"]["PreToolUse"][0]["hooks"][0]["command"],
            "audit.sh"
        );

        // Otra vez: nada cambia ni se copia.
        let again = install_claude_hooks(&path, COMMAND).unwrap();
        assert_eq!(
            again,
            InstallOutcome {
                changed: false,
                backup: None
            }
        );
        // Con otro binario, se reemplaza (no se duplica).
        install_claude_hooks(&path, "'/usr/bin/mergeon' --agent-hook claude").unwrap();
        let value: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(value["hooks"]["Stop"].as_array().unwrap().len(), 2);

        // Desinstalar deja el archivo como estaba (en contenido).
        let removed = uninstall_claude_hooks(&path).unwrap();
        assert!(removed.changed && removed.backup.is_some());
        assert!(!claude_hooks_installed(&path));
        let value: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        let original: Value = serde_json::from_str(user_settings()).unwrap();
        assert_eq!(value, original);
    }

    #[test]
    fn install_creates_the_file_and_uninstall_cleans_up() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".claude").join("settings.json");
        let outcome = install_claude_hooks(&path, COMMAND).unwrap();
        assert!(outcome.changed && outcome.backup.is_none());
        assert!(claude_hooks_installed(&path));
        uninstall_claude_hooks(&path).unwrap();
        let value: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(value, json!({}));
        // Sin nada nuestro, desinstalar no toca el archivo.
        assert!(!uninstall_claude_hooks(&path).unwrap().changed);
    }

    #[test]
    fn a_file_that_is_not_understood_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        fs::write(&path, "{ \"model\": ").unwrap();
        assert!(install_claude_hooks(&path, COMMAND).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "{ \"model\": ");
        fs::write(&path, "[1]").unwrap();
        assert!(install_claude_hooks(&path, COMMAND).is_err());
    }

    #[test]
    fn the_app_hook_does_nothing_outside_mergeon() {
        let command = guarded_hook_command(Path::new("/opt/Mergeon/mergeon"));
        if cfg!(unix) {
            assert_eq!(
                command,
                "[ -z \"$MERGEON_AGENT_SPOOL\" ] || '/opt/Mergeon/mergeon' --agent-hook claude"
            );
        }
        assert!(command.contains(HOOK_FLAG));
    }

    #[test]
    fn the_watch_hook_reports_every_session_with_its_state_dir() {
        let exe = Path::new("/usr/bin/mergeon-watch");
        let plain = watch_hook_command(exe, None);
        let custom = watch_hook_command(exe, Some(Path::new("/srv/it's")));
        if cfg!(unix) {
            assert_eq!(plain, "'/usr/bin/mergeon-watch' --agent-hook claude");
            assert_eq!(
                custom,
                r"'/usr/bin/mergeon-watch' --agent-hook claude --state-dir '/srv/it'\''s'"
            );
        }
        assert!(is_mergeon_handler(&json!({ "command": custom })));
    }

    #[test]
    fn the_settings_path_follows_claude_config_dir() {
        let none = |_: &str| None;
        assert_eq!(
            claude_settings_path(Some(Path::new("/home/a")), none),
            Some(PathBuf::from("/home/a/.claude/settings.json"))
        );
        let env = |name: &str| (name == "CLAUDE_CONFIG_DIR").then(|| "/cfg".into());
        assert_eq!(
            claude_settings_path(Some(Path::new("/home/a")), env),
            Some(PathBuf::from("/cfg/settings.json"))
        );
    }
}
