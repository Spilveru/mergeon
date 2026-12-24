//! Una sesión entera de Claude Code, hook por hook, con lo que Claude Code
//! manda por stdin (`tests/fixtures/claude`): el registro del spool sigue el
//! estado y nunca guarda el prompt, la salida de las herramientas ni la
//! respuesta.

use std::ffi::OsString;
use std::path::Path;

use mergeon_agent::{AgentKind, AgentState, ENV_SPOOL, ENV_TERMINAL, hook, spool};

const SESSION: &str = "9d1c7c2e-5a41-4f0e-9b7a-2f3c1d0e8a11";

/// Lo que debe quedar en el spool después de cada hook: `None`, sin registro.
fn expected(file: &str) -> Option<(AgentState, Option<&'static str>)> {
    use AgentState::*;
    match file {
        "01-session-start.json" => Some((Idle, None)),
        "02-user-prompt-submit.json" => Some((Working, None)),
        // Otras herramientas no cambian nada.
        "03-pre-tool-use-bash.json" => Some((Working, None)),
        "04-permission-request.json" => Some((NeedsInput, Some("Permission: Bash"))),
        "05-notification-permission.json" => {
            Some((NeedsInput, Some("Claude needs your permission to use Bash")))
        }
        "06-post-tool-use.json" => Some((Working, None)),
        "07-pre-tool-use-ask.json" => Some((NeedsInput, Some("Has a question for you"))),
        "08-post-tool-use-failure.json" => Some((Working, None)),
        "09-pre-tool-use-plan.json" => Some((NeedsInput, Some("Plan ready for review"))),
        "10-stop.json" => Some((Finished, None)),
        // Esperar un prompt y compactar no cambian el estado.
        "11-notification-idle.json" => Some((Finished, None)),
        "12-session-start-compact.json" => Some((Finished, None)),
        "13-stop-failure.json" => Some((Error, Some("rate limit"))),
        "14-session-end.json" => None,
        other => panic!("fixture sin estado esperado: {other}"),
    }
}

#[test]
fn a_whole_session_through_the_hook() {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/claude");
    let mut files: Vec<_> = std::fs::read_dir(&fixtures)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    files.sort();
    assert_eq!(files.len(), 14);

    let dir = tempfile::tempdir().unwrap();
    let spool_dir = dir.path().join("spool");
    let env = |name: &str| -> Option<OsString> {
        match name {
            ENV_SPOOL => Some(spool_dir.clone().into()),
            ENV_TERMINAL => Some("77-1".into()),
            _ => None,
        }
    };
    for path in files {
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        let payload = std::fs::read(&path).unwrap();
        hook::handle("claude", payload.as_slice(), env);

        let record = spool::read(&spool_dir, SESSION);
        match expected(&name) {
            Some((state, reason)) => {
                let record = record.unwrap_or_else(|| panic!("{name}: sin registro"));
                assert_eq!(record.state, state, "{name}");
                assert_eq!(record.reason.as_deref(), reason, "{name}");
                assert_eq!(record.agent, AgentKind::Claude);
                assert_eq!(record.cwd, "/home/dev/app");
                assert_eq!(record.terminal.as_deref(), Some("77-1"));
                let raw = std::fs::read_to_string(spool::path_for(&spool_dir, SESSION)).unwrap();
                assert!(!raw.contains("SECRET"), "{name} filtró contenido: {raw}");
            }
            None => assert!(record.is_none(), "{name}: el registro debía borrarse"),
        }
    }
}
