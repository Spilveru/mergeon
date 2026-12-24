//! Hooks de Claude Code: qué estado significa cada evento y el archivo de
//! `claude --settings` que los registra para una sesión lanzada desde Mergeon
//! (sin tocar la configuración del usuario).
//!
//! Formato del JSON de entrada y de los settings según
//! <https://code.claude.com/docs/en/hooks>. El intérprete tolera campos y
//! eventos que no conoce: un evento nuevo simplemente no cambia el estado.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde_json::{Value, json};

use crate::{AgentState, clean_reason};

/// Lo que un hook hace con la sesión.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookOutcome {
    Set {
        state: AgentState,
        reason: Option<String>,
    },
    /// La sesión terminó: se borra del spool.
    End,
    /// No cambia nada.
    Ignore,
}

/// Herramientas cuyo `PreToolUse` significa que Claude espera al usuario.
pub const WAITING_TOOLS: &str = "AskUserQuestion|ExitPlanMode";
/// Tipos de `Notification` que piden algo al usuario.
pub const WAITING_NOTIFICATIONS: &str =
    "permission_prompt|elicitation_dialog|elicitation_url_dialog|agent_needs_input";

/// Eventos que se registran y su matcher (`None`: todos).
pub const EVENTS: &[(&str, Option<&str>)] = &[
    ("SessionStart", None),
    ("UserPromptSubmit", None),
    ("PreToolUse", Some(WAITING_TOOLS)),
    ("PostToolUse", None),
    ("PostToolUseFailure", None),
    ("PermissionRequest", None),
    ("Notification", Some(WAITING_NOTIFICATIONS)),
    ("Stop", None),
    ("StopFailure", None),
    ("SessionEnd", None),
];

fn text<'a>(input: &'a Value, key: &str) -> Option<&'a str> {
    input.get(key).and_then(Value::as_str)
}

fn set(state: AgentState, reason: Option<String>) -> HookOutcome {
    HookOutcome::Set { state, reason }
}

/// El estado que deja un evento (el JSON que Claude Code manda por stdin).
pub fn interpret(input: &Value) -> HookOutcome {
    let Some(event) = text(input, "hook_event_name") else {
        return HookOutcome::Ignore;
    };
    match event {
        // Tras compactar la conversación el turno sigue: no es una sesión nueva.
        "SessionStart" if text(input, "source") == Some("compact") => HookOutcome::Ignore,
        "SessionStart" => set(AgentState::Idle, None),
        "UserPromptSubmit" | "PostToolUse" | "PostToolUseFailure" => set(AgentState::Working, None),
        "PreToolUse" => match text(input, "tool_name") {
            Some("AskUserQuestion") => set(
                AgentState::NeedsInput,
                Some("Has a question for you".into()),
            ),
            Some("ExitPlanMode") => {
                set(AgentState::NeedsInput, Some("Plan ready for review".into()))
            }
            _ => HookOutcome::Ignore,
        },
        "PermissionRequest" => {
            let reason = match text(input, "tool_name") {
                Some(tool) => format!("Permission: {tool}"),
                None => "Permission requested".to_string(),
            };
            set(AgentState::NeedsInput, clean_reason(&reason))
        }
        "Notification" => {
            let kind = text(input, "notification_type").unwrap_or_default();
            if WAITING_NOTIFICATIONS
                .split('|')
                .any(|waiting| waiting == kind)
            {
                let reason = text(input, "message").and_then(clean_reason);
                set(
                    AgentState::NeedsInput,
                    reason.or_else(|| Some("Needs your input".into())),
                )
            } else {
                HookOutcome::Ignore
            }
        }
        "Stop" => set(AgentState::Finished, None),
        "StopFailure" => {
            let reason = text(input, "error")
                .map(|error| error.replace('_', " "))
                .and_then(|error| clean_reason(&error));
            set(AgentState::Error, reason)
        }
        "SessionEnd" => HookOutcome::End,
        _ => HookOutcome::Ignore,
    }
}

/// El comando de shell que corre el hook: el binario de la app con
/// `--agent-hook claude`. La ruta va entre comillas (macOS la tiene con
/// espacios); en Windows los hooks corren en Git Bash, que entiende `/`.
pub fn hook_command(exe: &Path) -> String {
    format!("{} {} claude", quote_hook_path(exe), crate::HOOK_FLAG)
}

/// Una ruta citada para la línea de comandos de un hook (Claude Code los
/// corre con `sh`, también en Windows con Git Bash: ahí con `/`).
pub(crate) fn quote_hook_path(path: &Path) -> String {
    let path = path.to_string_lossy();
    if cfg!(windows) {
        format!("\"{}\"", path.replace('\\', "/"))
    } else {
        format!("'{}'", path.replace('\'', r"'\''"))
    }
}

/// El JSON de `claude --settings <archivo>`: los hooks de [`EVENTS`] con el
/// comando dado. Claude Code los suma a los hooks del usuario.
pub fn settings_json(command: &str) -> String {
    let mut hooks = serde_json::Map::new();
    for (event, matcher) in EVENTS {
        let handler = json!({ "type": "command", "command": command, "timeout": 10 });
        let group = match matcher {
            Some(matcher) => json!({ "matcher": matcher, "hooks": [handler] }),
            None => json!({ "hooks": [handler] }),
        };
        hooks.insert((*event).to_string(), json!([group]));
    }
    serde_json::to_string_pretty(&json!({ "hooks": hooks })).expect("JSON de settings")
}

const SETTINGS_PREFIX: &str = "claude-settings-";

/// Nombre del archivo de settings de un binario: uno por ruta, para que dos
/// instalaciones (o una de desarrollo) que comparten datos no se pisen.
pub fn settings_file_name(exe: &Path) -> String {
    // FNV-1a: estable entre versiones de Rust, a diferencia de `DefaultHasher`.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in exe.to_string_lossy().bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{SETTINGS_PREFIX}{hash:016x}.json")
}

/// Escribe en `dir` el archivo de `claude --settings` que llama a `exe` y
/// devuelve su ruta. Borra los de otros binarios que llevan más de
/// `stale_after` sin reescribirse (el AppImage cambia de ruta en cada
/// arranque).
pub fn write_settings(dir: &Path, exe: &Path, stale_after: Duration) -> io::Result<PathBuf> {
    let name = settings_file_name(exe);
    crate::spool::write_atomic(dir, &name, settings_json(&hook_command(exe)).as_bytes())?;
    if let Ok(entries) = fs::read_dir(dir) {
        let now = SystemTime::now();
        for entry in entries.flatten() {
            let file = entry.file_name();
            let file = file.to_string_lossy();
            if !file.starts_with(SETTINGS_PREFIX) || file == name {
                continue;
            }
            let stale = entry
                .metadata()
                .and_then(|meta| meta.modified())
                .ok()
                .and_then(|modified| now.duration_since(modified).ok())
                .is_some_and(|age| age > stale_after);
            if stale {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
    Ok(dir.join(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(name: &str, extra: Value) -> Value {
        let mut base = json!({
            "session_id": "s-1",
            "transcript_path": "/tmp/t.jsonl",
            "cwd": "/repo",
            "hook_event_name": name,
            "permission_mode": "default",
        });
        if let (Some(base), Some(extra)) = (base.as_object_mut(), extra.as_object()) {
            base.extend(extra.clone());
        }
        base
    }

    fn state(outcome: HookOutcome) -> Option<(AgentState, Option<String>)> {
        match outcome {
            HookOutcome::Set { state, reason } => Some((state, reason)),
            _ => None,
        }
    }

    #[test]
    fn a_turn_goes_from_idle_to_working_to_finished() {
        assert_eq!(
            state(interpret(&event(
                "SessionStart",
                json!({ "source": "startup" })
            ))),
            Some((AgentState::Idle, None))
        );
        assert_eq!(
            state(interpret(&event(
                "UserPromptSubmit",
                json!({ "prompt": "secreto" })
            ))),
            Some((AgentState::Working, None))
        );
        assert_eq!(
            state(interpret(&event(
                "PostToolUse",
                json!({ "tool_name": "Bash", "tool_input": {}, "tool_response": {} })
            ))),
            Some((AgentState::Working, None))
        );
        assert_eq!(
            state(interpret(&event(
                "PostToolUseFailure",
                json!({ "tool_name": "Bash", "error": "exit 1" })
            ))),
            Some((AgentState::Working, None))
        );
        assert_eq!(
            state(interpret(&event(
                "Stop",
                json!({ "stop_hook_active": false })
            ))),
            Some((AgentState::Finished, None))
        );
        assert_eq!(
            interpret(&event(
                "SessionEnd",
                json!({ "reason": "prompt_input_exit" })
            )),
            HookOutcome::End
        );
    }

    #[test]
    fn the_prompt_never_becomes_the_reason() {
        let outcome = interpret(&event(
            "UserPromptSubmit",
            json!({ "prompt": "mi contraseña es hunter2" }),
        ));
        assert_eq!(state(outcome), Some((AgentState::Working, None)));
    }

    #[test]
    fn permissions_questions_and_plans_need_input() {
        assert_eq!(
            state(interpret(&event(
                "PermissionRequest",
                json!({ "tool_name": "Bash", "tool_input": { "command": "rm -rf build" } })
            ))),
            Some((AgentState::NeedsInput, Some("Permission: Bash".into())))
        );
        assert_eq!(
            state(interpret(&event(
                "PreToolUse",
                json!({ "tool_name": "AskUserQuestion", "tool_input": {} })
            ))),
            Some((
                AgentState::NeedsInput,
                Some("Has a question for you".into())
            ))
        );
        assert_eq!(
            state(interpret(&event(
                "PreToolUse",
                json!({ "tool_name": "ExitPlanMode", "tool_input": {} })
            ))),
            Some((AgentState::NeedsInput, Some("Plan ready for review".into())))
        );
        assert_eq!(
            interpret(&event("PreToolUse", json!({ "tool_name": "Read" }))),
            HookOutcome::Ignore
        );
        assert_eq!(
            state(interpret(&event(
                "Notification",
                json!({
                    "notification_type": "permission_prompt",
                    "message": "Claude needs your permission to use Bash"
                })
            ))),
            Some((
                AgentState::NeedsInput,
                Some("Claude needs your permission to use Bash".into())
            ))
        );
        // `idle_prompt` llega cuando ya terminó: no cambia el estado.
        assert_eq!(
            interpret(&event(
                "Notification",
                json!({ "notification_type": "idle_prompt", "message": "waiting" })
            )),
            HookOutcome::Ignore
        );
    }

    #[test]
    fn failures_and_compaction() {
        assert_eq!(
            state(interpret(&event(
                "StopFailure",
                json!({ "error": "rate_limit" })
            ))),
            Some((AgentState::Error, Some("rate limit".into())))
        );
        assert_eq!(
            interpret(&event("SessionStart", json!({ "source": "compact" }))),
            HookOutcome::Ignore
        );
        assert_eq!(
            interpret(&event("SomethingNew", json!({}))),
            HookOutcome::Ignore
        );
        assert_eq!(interpret(&json!({ "nope": 1 })), HookOutcome::Ignore);
    }

    #[test]
    fn settings_register_every_event_with_its_matcher() {
        let settings: Value =
            serde_json::from_str(&settings_json("'/opt/Mergeon/mergeon' --agent-hook claude"))
                .unwrap();
        let hooks = settings["hooks"].as_object().unwrap();
        assert_eq!(hooks.len(), EVENTS.len());
        assert_eq!(hooks["PreToolUse"][0]["matcher"], WAITING_TOOLS);
        assert_eq!(hooks["Notification"][0]["matcher"], WAITING_NOTIFICATIONS);
        assert!(hooks["Stop"][0].get("matcher").is_none());
        let handler = &hooks["Stop"][0]["hooks"][0];
        assert_eq!(handler["type"], "command");
        assert_eq!(
            handler["command"],
            "'/opt/Mergeon/mergeon' --agent-hook claude"
        );
        assert_eq!(handler["timeout"], 10);
    }

    #[cfg(unix)]
    #[test]
    fn the_command_quotes_paths_with_spaces_and_quotes() {
        assert_eq!(
            hook_command(Path::new(
                "/Applications/Mergeon.app/Contents/MacOS/mergeon"
            )),
            "'/Applications/Mergeon.app/Contents/MacOS/mergeon' --agent-hook claude"
        );
        assert_eq!(
            hook_command(Path::new("/home/o'neil/My Apps/mergeon")),
            r"'/home/o'\''neil/My Apps/mergeon' --agent-hook claude"
        );
    }

    #[test]
    fn settings_files_are_per_binary_and_replace_stale_ones() {
        let dir = tempfile::tempdir().unwrap();
        let first =
            write_settings(dir.path(), Path::new("/opt/a/mergeon"), Duration::ZERO).unwrap();
        let again =
            write_settings(dir.path(), Path::new("/opt/a/mergeon"), Duration::ZERO).unwrap();
        assert_eq!(first, again);
        let text = fs::read_to_string(&first).unwrap();
        let parsed: Value = serde_json::from_str(&text).unwrap();
        assert!(
            parsed["hooks"]["Stop"][0]["hooks"][0]["command"]
                .as_str()
                .unwrap()
                .contains("/opt/a/mergeon")
        );
        fs::write(dir.path().join("other.json"), b"{}").unwrap();
        std::thread::sleep(Duration::from_millis(20));
        let second = write_settings(
            dir.path(),
            Path::new("/opt/b/mergeon"),
            Duration::from_millis(10),
        )
        .unwrap();
        assert_ne!(first, second);
        assert!(!first.exists(), "el archivo viejo de otro binario se borra");
        assert!(second.exists());
        assert!(dir.path().join("other.json").exists());
    }
}
