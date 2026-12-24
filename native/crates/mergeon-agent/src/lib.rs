//! Estado de los agentes que corren en los terminales de Mergeon (fase 2 de
//! `native/docs/terminal.md`), sin GPUI.
//!
//! - [`claude`]: traduce los hooks de Claude Code a un [`AgentState`] y genera
//!   el archivo de `claude --settings` que los registra.
//! - [`codex`]: clasifica las notificaciones OSC 9 de Codex.
//! - [`spool`]: un archivo JSON por sesión en un directorio que la app vigila.
//! - [`hook`]: lo que corre `mergeon --agent-hook claude` cuando Claude Code
//!   llama al hook (nada en stdout, siempre código 0).
//!
//! El shell de cada pestaña recibe [`ENV_SPOOL`] y [`ENV_TERMINAL`]; Claude
//! Code se los pasa a sus hooks, que así saben dónde escribir y de qué
//! terminal vienen. Fuera de un terminal de Mergeon no hay spool y el hook no
//! hace nada.

use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

pub mod claude;
pub mod codex;
pub mod hook;
pub mod install;
pub mod launch;
pub mod spool;

/// Directorio del spool, en el entorno del shell de cada terminal.
pub const ENV_SPOOL: &str = "MERGEON_AGENT_SPOOL";
/// Id de la pestaña de terminal, en el entorno de su shell.
pub const ENV_TERMINAL: &str = "MERGEON_TERMINAL_ID";
/// Primer argumento con el que el binario de la app hace de hook.
pub const HOOK_FLAG: &str = "--agent-hook";
/// Largo máximo del motivo que se guarda y se muestra.
pub const MAX_REASON: usize = 120;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentKind {
    Claude,
    Codex,
}

impl AgentKind {
    pub fn label(self) -> &'static str {
        match self {
            AgentKind::Claude => "Claude Code",
            AgentKind::Codex => "Codex",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentState {
    /// Sesión abierta, esperando un prompt.
    Idle,
    /// Trabajando en un turno.
    Working,
    /// Pide algo: un permiso, una respuesta, revisar un plan.
    NeedsInput,
    /// Terminó el turno.
    Finished,
    /// El turno terminó con un error (límite de uso, API…).
    Error,
}

impl AgentState {
    /// Para elegir el estado que se muestra cuando hay varios (pestaña de
    /// repositorio): mayor es más urgente.
    pub fn urgency(self) -> u8 {
        match self {
            AgentState::Idle => 0,
            AgentState::Working => 1,
            AgentState::Finished => 2,
            AgentState::Error => 3,
            AgentState::NeedsInput => 4,
        }
    }

    /// Los estados que avisan hasta que alguien mira el terminal.
    pub fn wants_attention(self) -> bool {
        matches!(
            self,
            AgentState::NeedsInput | AgentState::Finished | AgentState::Error
        )
    }
}

/// Una sesión de agente, tal como se guarda en el spool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentRecord {
    pub agent: AgentKind,
    /// Id de la sesión del agente (de Claude Code) o uno propio.
    pub session: String,
    pub state: AgentState,
    /// Motivo corto ("Permission: Bash"), nunca el prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default)]
    pub cwd: String,
    /// Pestaña de terminal de la que viene ([`ENV_TERMINAL`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal: Option<String>,
    /// Milisegundos desde 1970 del último cambio.
    pub ts: u64,
}

/// Lo que se pinta de una sesión fuera de su pestaña (pestaña del
/// repositorio, worktrees del sidebar y del Live Canvas).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentMark {
    pub cwd: String,
    pub state: AgentState,
    /// "Claude Code needs your input: Permission: Bash".
    pub text: String,
}

impl AgentMark {
    /// `None` si no hay nada que mostrar: sesión en espera de un prompt, o
    /// un fin o un error que ya se vio.
    pub fn new(record: &AgentRecord, unseen: bool) -> Option<Self> {
        let doing = match record.state {
            AgentState::Working => "is working",
            AgentState::NeedsInput => "needs your input",
            AgentState::Finished if unseen => "finished",
            AgentState::Error if unseen => "stopped with an error",
            _ => return None,
        };
        let agent = record.agent.label();
        let text = match &record.reason {
            Some(reason) => format!("{agent} {doing}: {reason}"),
            None => format!("{agent} {doing}"),
        };
        Some(Self {
            cwd: record.cwd.clone(),
            state: record.state,
            text,
        })
    }
}

/// Id de la pestaña `n` de este proceso: `<pid>-<n>`. El pid separa las
/// pestañas de dos instancias de la app que compartan directorio de datos.
pub fn terminal_id(n: u64) -> String {
    format!("{}-{n}", std::process::id())
}

/// La pestaña es de este proceso de la app.
pub fn is_own_terminal(id: &str) -> bool {
    id.split_once('-')
        .is_some_and(|(pid, _)| pid == std::process::id().to_string())
}

/// Milisegundos desde 1970.
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or_default()
}

/// Texto apto para un motivo: sin caracteres de control, espacios colapsados
/// y como mucho [`MAX_REASON`] caracteres.
pub fn clean_reason(text: &str) -> Option<String> {
    let mut out = String::new();
    for word in text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
    {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    if out.is_empty() {
        return None;
    }
    if out.chars().count() > MAX_REASON {
        out = out.chars().take(MAX_REASON - 1).collect::<String>();
        out.push('…');
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reasons_are_short_and_clean() {
        assert_eq!(
            clean_reason("  Permission:\n\tBash  "),
            Some("Permission: Bash".into())
        );
        assert_eq!(clean_reason("\u{1b}[31m"), Some("[31m".into()));
        assert_eq!(clean_reason("   "), None);
        let long = "x".repeat(300);
        let reason = clean_reason(&long).unwrap();
        assert_eq!(reason.chars().count(), MAX_REASON);
        assert!(reason.ends_with('…'));
    }

    #[test]
    fn terminal_ids_carry_the_process() {
        let id = terminal_id(3);
        assert!(id.ends_with("-3"));
        assert!(is_own_terminal(&id));
        assert!(!is_own_terminal("1-3"));
        assert!(!is_own_terminal("garbage"));
    }

    #[test]
    fn needs_input_is_the_most_urgent() {
        let mut states = [
            AgentState::Working,
            AgentState::NeedsInput,
            AgentState::Idle,
            AgentState::Finished,
            AgentState::Error,
        ];
        states.sort_by_key(|state| std::cmp::Reverse(state.urgency()));
        assert_eq!(states[0], AgentState::NeedsInput);
        assert_eq!(states[4], AgentState::Idle);
    }

    #[test]
    fn records_roundtrip_with_snake_case_states() {
        let record = AgentRecord {
            agent: AgentKind::Claude,
            session: "abc".into(),
            state: AgentState::NeedsInput,
            reason: Some("Permission: Bash".into()),
            cwd: "/repo".into(),
            terminal: Some("42-1".into()),
            ts: 7,
        };
        let json = serde_json::to_string(&record).unwrap();
        assert!(json.contains("\"needs_input\""), "{json}");
        assert_eq!(serde_json::from_str::<AgentRecord>(&json).unwrap(), record);
    }

    #[test]
    fn marks_show_work_waits_and_unseen_ends() {
        let mut record = AgentRecord {
            agent: AgentKind::Codex,
            session: "s".into(),
            state: AgentState::NeedsInput,
            reason: Some("Approval requested: cargo test".into()),
            cwd: "/w".into(),
            terminal: None,
            ts: 1,
        };
        assert_eq!(
            AgentMark::new(&record, false).unwrap().text,
            "Codex needs your input: Approval requested: cargo test"
        );
        record.state = AgentState::Finished;
        record.reason = None;
        assert!(AgentMark::new(&record, false).is_none());
        assert_eq!(
            AgentMark::new(&record, true).unwrap().text,
            "Codex finished"
        );
        record.state = AgentState::Idle;
        assert!(AgentMark::new(&record, true).is_none());
    }
}
