//! Estado de los agentes de los terminales (fase 2 de `native/docs/terminal.md`).
//!
//! Dos fuentes: el spool que escriben los hooks de Claude Code
//! (`mergeon --agent-hook claude`), que se sondea cada [`SPOOL_POLL`], y los
//! estados que el panel de terminal deduce de Codex (OSC 9) y reporta con
//! [`AppModel::report_agent`]. Solo cuentan las pestañas de este proceso.
//!
//! Un estado que pide atención (necesita algo, terminó, falló) queda "sin
//! ver" hasta que alguien enfoca su terminal; al llegar con la ventana sin
//! foco publica una notificación del sistema.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use gpui_kit::{Context, SharedString, SystemNotification, Task};
use mergeon_agent::{AgentRecord, AgentState, is_own_terminal, spool};

use crate::AppModel;

/// Cada cuánto se mira el spool.
pub const SPOOL_POLL: Duration = Duration::from_millis(400);
/// Registros de pestañas ajenas más viejos que esto se borran al arrancar.
const STALE_RECORD: Duration = Duration::from_secs(7 * 24 * 60 * 60);

#[derive(Default)]
pub struct AgentStore {
    spool: Option<PathBuf>,
    claude_settings: Option<PathBuf>,
    from_spool: Vec<AgentRecord>,
    /// Estados deducidos en la app (Codex), por sesión.
    local: HashMap<String, AgentRecord>,
    /// `ts` del estado ya visto, por sesión.
    seen: HashMap<String, u64>,
    fingerprint: Vec<(String, u64, Option<SystemTime>)>,
    _poll: Option<Task<()>>,
}

/// Una sesión tal como se muestra.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentStatus {
    pub record: AgentRecord,
    /// Pide atención y nadie miró todavía su terminal.
    pub unseen: bool,
}

/// Título y cuerpo de la notificación de un cambio de estado; `None` si el
/// estado no avisa.
pub fn agent_notification_text(record: &AgentRecord, place: &str) -> Option<(String, String)> {
    let agent = record.agent.label();
    let title = match record.state {
        AgentState::NeedsInput => format!("{agent} needs your input"),
        AgentState::Finished => format!("{agent} finished"),
        AgentState::Error => format!("{agent} stopped with an error"),
        AgentState::Idle | AgentState::Working => return None,
    };
    let body = match (place.is_empty(), record.reason.as_deref()) {
        (false, Some(reason)) => format!("{place}: {reason}"),
        (false, None) => place.to_string(),
        (true, Some(reason)) => reason.to_string(),
        (true, None) => String::new(),
    };
    Some((title, body))
}

impl AppModel {
    /// Empieza a vigilar el spool de los hooks (lo llama la cáscara al
    /// arrancar con el directorio que pasa a los terminales, y el archivo de
    /// `claude --settings` que registra los hooks, si se pudo escribir).
    pub fn start_agent_spool(
        &mut self,
        dir: PathBuf,
        claude_settings: Option<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        self.agents.claude_settings = claude_settings;
        // Pestañas de otros procesos que ya no están: basura de otra sesión.
        for record in spool::read_all(&dir) {
            let foreign = !record.terminal.as_deref().is_some_and(is_own_terminal);
            let age = mergeon_agent::now_ms().saturating_sub(record.ts);
            if foreign && Duration::from_millis(age) > STALE_RECORD {
                let _ = spool::remove(&dir, &record.session);
            }
        }
        self.agents.spool = Some(dir);
        self.reload_agent_spool(cx);
        self.agents._poll = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(SPOOL_POLL).await;
                if this
                    .update(cx, |model, cx| model.poll_agent_spool(cx))
                    .is_err()
                {
                    break;
                }
            }
        }));
    }

    /// El directorio del spool, si se vigila.
    pub fn agent_spool_dir(&self) -> Option<&Path> {
        self.agents.spool.as_deref()
    }

    /// El archivo de `claude --settings` con los hooks de Mergeon.
    pub fn claude_settings_path(&self) -> Option<&Path> {
        self.agents.claude_settings.as_deref()
    }

    fn poll_agent_spool(&mut self, cx: &mut Context<Self>) {
        let Some(dir) = self.agents.spool.clone() else {
            return;
        };
        if spool::fingerprint(&dir) != self.agents.fingerprint {
            self.reload_agent_spool(cx);
        }
    }

    /// Relee el spool ahora (también lo usan los tests en vez de esperar al sondeo).
    pub fn reload_agent_spool(&mut self, cx: &mut Context<Self>) {
        let Some(dir) = self.agents.spool.clone() else {
            return;
        };
        let before = self.agent_statuses();
        self.agents.fingerprint = spool::fingerprint(&dir);
        self.agents.from_spool = spool::read_all(&dir)
            .into_iter()
            .filter(|record| record.terminal.as_deref().is_some_and(is_own_terminal))
            .collect();
        self.agents_changed(before, cx);
    }

    /// Un estado deducido fuera del spool (Codex por OSC 9).
    pub fn report_agent(&mut self, record: AgentRecord, cx: &mut Context<Self>) {
        let before = self.agent_statuses();
        self.agents.local.insert(record.session.clone(), record);
        self.agents_changed(before, cx);
    }

    /// La pestaña se cerró, su shell salió o el agente ya no corre en ella:
    /// sus sesiones desaparecen (también del spool).
    pub fn end_agent_terminal(&mut self, terminal: &str, cx: &mut Context<Self>) {
        let before = self.agent_statuses();
        if let Some(dir) = &self.agents.spool {
            spool::remove_terminal(dir, terminal);
        }
        self.agents
            .from_spool
            .retain(|record| record.terminal.as_deref() != Some(terminal));
        self.agents
            .local
            .retain(|_, record| record.terminal.as_deref() != Some(terminal));
        self.agents_changed(before, cx);
    }

    /// Alguien está mirando el terminal: lo que pedía atención queda visto.
    pub fn mark_agent_terminal_seen(&mut self, terminal: &str, cx: &mut Context<Self>) {
        let before = self.agent_statuses();
        for status in &before {
            if status.unseen && status.record.terminal.as_deref() == Some(terminal) {
                self.agents
                    .seen
                    .insert(status.record.session.clone(), status.record.ts);
            }
        }
        self.agents_changed(before, cx);
    }

    /// Todas las sesiones, la más reciente primero.
    pub fn agent_statuses(&self) -> Vec<AgentStatus> {
        let mut records: Vec<&AgentRecord> = self.agents.from_spool.iter().collect();
        for record in self.agents.local.values() {
            if !records.iter().any(|other| other.session == record.session) {
                records.push(record);
            }
        }
        records.sort_by(|a, b| b.ts.cmp(&a.ts).then_with(|| a.session.cmp(&b.session)));
        records
            .into_iter()
            .map(|record| AgentStatus {
                unseen: record.state.wants_attention()
                    && self
                        .agents
                        .seen
                        .get(&record.session)
                        .is_none_or(|seen| *seen < record.ts),
                record: record.clone(),
            })
            .collect()
    }

    /// La sesión más reciente de una pestaña.
    pub fn agent_for_terminal(&self, terminal: &str) -> Option<AgentStatus> {
        self.agent_statuses()
            .into_iter()
            .find(|status| status.record.terminal.as_deref() == Some(terminal))
    }

    /// Avisa a las vistas si algo cambió y notifica los estados nuevos que
    /// piden atención, con la ventana sin foco.
    fn agents_changed(&mut self, before: Vec<AgentStatus>, cx: &mut Context<Self>) {
        let after = self.agent_statuses();
        if after == before {
            return;
        }
        for status in &after {
            let record = &status.record;
            let previous = before
                .iter()
                .find(|old| old.record.session == record.session)
                .map(|old| old.record.state);
            if status.unseen && previous != Some(record.state) {
                self.notify_agent_if_unfocused(record, cx);
            }
        }
        // Lo visto de sesiones que ya no existen se olvida.
        self.agents
            .seen
            .retain(|session, _| after.iter().any(|status| &status.record.session == session));
        cx.notify();
    }

    fn notify_agent_if_unfocused(&mut self, record: &AgentRecord, cx: &mut Context<Self>) {
        if self.shell.window_focused || !self.settings.desktop_notifications {
            return;
        }
        let place = self.repository_name_for_path(&record.cwd);
        let Some((title, body)) = agent_notification_text(record, &place) else {
            return;
        };
        cx.show_system_notification(SystemNotification {
            tag: SharedString::from(format!("mergeon-agent-{}", record.session)),
            title: title.into(),
            body: body.into(),
            actions: Vec::new(),
        });
    }

    /// Nombre del repositorio abierto que contiene la ruta (el más interno),
    /// o el nombre de la carpeta.
    pub fn repository_name_for_path(&self, path: &str) -> String {
        let target = Path::new(path);
        self.repositories
            .repositories
            .iter()
            .filter(|repository| target.starts_with(&repository.path))
            .max_by_key(|repository| repository.path.len())
            .map(|repository| repository.name.clone())
            .unwrap_or_else(|| {
                target
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default()
            })
    }

    /// El estado más urgente de las sesiones que corren dentro de un
    /// repositorio (para su pestaña), con si está sin ver.
    pub fn agent_attention_for_repository(&self, repository_path: &str) -> Option<AgentStatus> {
        let root = Path::new(repository_path);
        self.agent_statuses()
            .into_iter()
            .filter(|status| Path::new(&status.record.cwd).starts_with(root))
            .max_by_key(|status| (status.unseen, status.record.state.urgency()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mergeon_agent::AgentKind;

    fn record(state: AgentState, reason: Option<&str>) -> AgentRecord {
        AgentRecord {
            agent: AgentKind::Claude,
            session: "s".into(),
            state,
            reason: reason.map(str::to_string),
            cwd: "/repo".into(),
            terminal: None,
            ts: 1,
        }
    }

    #[test]
    fn notifications_say_what_the_agent_wants() {
        assert_eq!(
            agent_notification_text(
                &record(AgentState::NeedsInput, Some("Permission: Bash")),
                "mergeon"
            ),
            Some((
                "Claude Code needs your input".into(),
                "mergeon: Permission: Bash".into()
            ))
        );
        assert_eq!(
            agent_notification_text(&record(AgentState::Finished, None), "mergeon"),
            Some(("Claude Code finished".into(), "mergeon".into()))
        );
        assert_eq!(
            agent_notification_text(&record(AgentState::Error, Some("rate limit")), ""),
            Some((
                "Claude Code stopped with an error".into(),
                "rate limit".into()
            ))
        );
        assert_eq!(
            agent_notification_text(&record(AgentState::Working, None), "x"),
            None
        );
    }
}
