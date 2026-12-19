//! `mergeon --agent-hook claude`: lo que corre cada hook de Claude Code.
//!
//! Reglas duras (ver `native/docs/terminal.md`): nada en stdout (en
//! `SessionStart` y `UserPromptSubmit` Claude Code lo agrega al contexto del
//! modelo), siempre código 0 y rápido (`PostToolUse` corre tras cada
//! herramienta). Sin [`ENV_SPOOL`] en el entorno, no hace nada.

use std::ffi::OsString;
use std::io::{IsTerminal as _, Read};
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::{Map, Value};

use crate::claude::{self, HookOutcome};
use crate::{AgentKind, AgentRecord, ENV_SPOOL, ENV_TERMINAL, now_ms, spool};

/// Solo los campos que se usan: `tool_input`, `tool_response`… (que pueden
/// pesar megas) se saltan sin construirlos.
#[derive(Deserialize)]
struct Input {
    session_id: Option<String>,
    cwd: Option<String>,
    hook_event_name: Option<Value>,
    source: Option<Value>,
    tool_name: Option<Value>,
    notification_type: Option<Value>,
    message: Option<Value>,
    error: Option<Value>,
}

impl Input {
    fn as_value(&self) -> Value {
        let mut map = Map::new();
        for (key, value) in [
            ("hook_event_name", &self.hook_event_name),
            ("source", &self.source),
            ("tool_name", &self.tool_name),
            ("notification_type", &self.notification_type),
            ("message", &self.message),
            ("error", &self.error),
        ] {
            if let Some(value) = value {
                map.insert(key.to_string(), value.clone());
            }
        }
        Value::Object(map)
    }
}

/// Punto de entrada desde `main`: los argumentos que siguen a `--agent-hook`.
/// Devuelve el código de salida (siempre 0).
pub fn run(args: &[OsString]) -> i32 {
    run_with_own_spool(args, None)
}

/// [`run`] para `mergeon-watch`: el registro va siempre a su spool (`own`)
/// y además, dentro de un terminal de Mergeon, al de la app.
pub fn run_with_own_spool(args: &[OsString], own: Option<&Path>) -> i32 {
    // Un pánico no debe escribir nada ni cambiar el código de salida.
    std::panic::set_hook(Box::new(|_| {}));
    let _ = std::panic::catch_unwind(|| {
        let agent = args
            .first()
            .and_then(|arg| arg.to_str())
            .unwrap_or_default();
        let stdin = std::io::stdin();
        // A mano en una terminal no hay JSON que esperar.
        if stdin.is_terminal() {
            return;
        }
        let mut bytes = Vec::new();
        if stdin.lock().read_to_end(&mut bytes).is_err() {
            return;
        }
        handle_with_own_spool(agent, &bytes, own, |name| std::env::var_os(name));
    });
    0
}

/// Lo que hace [`run_with_own_spool`] con la entrada ya leída y el entorno
/// inyectado (tests). El registro del spool propio va sin pestaña: esa es
/// un dato de la app.
pub fn handle_with_own_spool(
    agent: &str,
    input: &[u8],
    own: Option<&Path>,
    env: impl Fn(&str) -> Option<OsString>,
) {
    if let Some(own) = own {
        handle(agent, input, |name| match name {
            ENV_SPOOL => Some(own.as_os_str().to_owned()),
            ENV_TERMINAL => None,
            _ => env(name),
        });
    }
    let app_spool = env(ENV_SPOOL).filter(|dir| !dir.is_empty());
    if own.is_none() || app_spool.as_deref() != own.map(Path::as_os_str) {
        handle(agent, input, env);
    }
}

/// Lo mismo que [`run`], con la entrada y el entorno inyectados (tests).
pub fn handle(agent: &str, mut input: impl Read, env: impl Fn(&str) -> Option<OsString>) {
    let Some(dir) = env(ENV_SPOOL)
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
    else {
        return;
    };
    if agent != "claude" {
        return;
    }
    let mut bytes = Vec::new();
    if input.read_to_end(&mut bytes).is_err() {
        return;
    }
    let Ok(parsed) = serde_json::from_slice::<Input>(&bytes) else {
        return;
    };
    let session = parsed
        .session_id
        .clone()
        .filter(|id| !id.is_empty())
        .unwrap_or_else(|| "unknown".into());
    match claude::interpret(&parsed.as_value()) {
        HookOutcome::Set { state, reason } => {
            let record = AgentRecord {
                agent: AgentKind::Claude,
                session,
                state,
                reason,
                cwd: parsed.cwd.unwrap_or_default(),
                terminal: env(ENV_TERMINAL)
                    .and_then(|id| id.into_string().ok())
                    .filter(|id| !id.is_empty()),
                ts: now_ms(),
            };
            let _ = spool::write(&dir, &record);
        }
        HookOutcome::End => {
            let _ = spool::remove(&dir, &session);
        }
        HookOutcome::Ignore => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AgentState;
    use serde_json::json;

    fn env_for(dir: &std::path::Path) -> impl Fn(&str) -> Option<OsString> + '_ {
        move |name| match name {
            ENV_SPOOL => Some(dir.as_os_str().to_owned()),
            ENV_TERMINAL => Some("4242-3".into()),
            _ => None,
        }
    }

    fn send(dir: &std::path::Path, payload: Value) {
        handle("claude", payload.to_string().as_bytes(), env_for(dir));
    }

    #[test]
    fn hooks_write_and_end_the_session_record() {
        let dir = tempfile::tempdir().unwrap();
        let base = |event: &str| json!({ "session_id": "abc-1", "cwd": "/repo", "hook_event_name": event });
        send(dir.path(), base("SessionStart"));
        let record = spool::read(dir.path(), "abc-1").unwrap();
        assert_eq!(record.state, AgentState::Idle);
        assert_eq!(record.cwd, "/repo");
        assert_eq!(record.terminal.as_deref(), Some("4242-3"));

        let mut permission = base("PermissionRequest");
        permission["tool_name"] = json!("Bash");
        permission["tool_input"] = json!({ "command": "x".repeat(100_000) });
        send(dir.path(), permission);
        let record = spool::read(dir.path(), "abc-1").unwrap();
        assert_eq!(record.state, AgentState::NeedsInput);
        assert_eq!(record.reason.as_deref(), Some("Permission: Bash"));

        send(dir.path(), base("SessionEnd"));
        assert!(spool::read(dir.path(), "abc-1").is_none());
    }

    #[test]
    fn without_a_spool_or_with_garbage_it_does_nothing() {
        let dir = tempfile::tempdir().unwrap();
        handle("claude", &b"{\"hook_event_name\":\"Stop\"}"[..], |_| None);
        handle("claude", &b"not json"[..], env_for(dir.path()));
        handle(
            "other",
            &b"{\"hook_event_name\":\"Stop\"}"[..],
            env_for(dir.path()),
        );
        assert!(spool::read_all(dir.path()).is_empty());
    }

    #[test]
    fn own_spool_gets_every_session_and_the_app_spool_only_its_terminals() {
        let own = tempfile::tempdir().unwrap();
        let app = tempfile::tempdir().unwrap();
        let payload =
            json!({ "session_id": "s-9", "cwd": "/repo", "hook_event_name": "Stop" }).to_string();

        // Fuera de un terminal de Mergeon: solo el spool de mergeon-watch.
        handle_with_own_spool("claude", payload.as_bytes(), Some(own.path()), |_| None);
        let record = spool::read(own.path(), "s-9").unwrap();
        assert_eq!(record.state, AgentState::Finished);
        assert_eq!(record.terminal, None);
        assert!(spool::read_all(app.path()).is_empty());

        // Dentro: los dos, y el de la app con su pestaña.
        handle_with_own_spool(
            "claude",
            payload.as_bytes(),
            Some(own.path()),
            env_for(app.path()),
        );
        assert_eq!(spool::read(own.path(), "s-9").unwrap().terminal, None);
        assert_eq!(
            spool::read(app.path(), "s-9").unwrap().terminal.as_deref(),
            Some("4242-3")
        );
    }
}
