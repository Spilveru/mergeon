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
use mergeon_agent::{
    AgentKind, AgentMark, AgentRecord, AgentState, install, is_own_terminal, spool,
};
use mergeon_model::dialogs::ConfirmOptions;

use crate::repository_sync::SyncRequest;
use crate::shell::StatusSyncReason;
use crate::tasks::flow;
use crate::{AppEvent, AppModel};

/// Cada cuánto se mira el spool.
pub const SPOOL_POLL: Duration = Duration::from_millis(400);
/// Registros de pestañas ajenas más viejos que esto se borran al arrancar.
const STALE_RECORD: Duration = Duration::from_secs(7 * 24 * 60 * 60);

#[derive(Default)]
pub struct AgentStore {
    spool: Option<PathBuf>,
    claude_settings: Option<PathBuf>,
    /// El `settings.json` del usuario de Claude Code (hooks globales).
    claude_user_settings: Option<PathBuf>,
    /// Tiene hooks de Mergeon (de la app o de `mergeon-watch`).
    global_hooks: bool,
    from_spool: Vec<AgentRecord>,
    /// Estados deducidos en la app (Codex), por sesión.
    local: HashMap<String, AgentRecord>,
    /// `ts` del estado ya visto, por sesión.
    seen: HashMap<String, u64>,
    fingerprint: Vec<(String, u64, Option<SystemTime>)>,
    _poll: Option<Task<()>>,
    /// Pedidos para el panel de terminal, por ruta del repositorio.
    terminal_requests: HashMap<String, Vec<TerminalRequest>>,
    /// Cuántos pedidos se hicieron (para que los tests vean el efecto).
    terminal_request_count: u64,
    /// Repositorio (ruta) del panel que tiene cada pestaña de terminal: un
    /// agente en un worktree hermano sigue contando para su repositorio.
    terminal_repos: HashMap<String, String>,
}

/// Lo que la paleta, el sidebar o una notificación piden al panel de terminal
/// de un repositorio. La vista del repositorio los recoge con
/// [`AppModel::take_terminal_requests`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminalRequest {
    /// Una pestaña nueva: un shell o un agente, en la carpeta del repositorio
    /// o en otra (un worktree).
    Open {
        cwd: Option<String>,
        agent: Option<AgentKind>,
    },
    /// Activar y enfocar una pestaña.
    Focus { terminal: String },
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

    /// El archivo de `claude --settings` con los hooks de Mergeon que usa
    /// una pestaña «Claude Code». Con los hooks globales instalados no hace
    /// falta (y cada hook correría dos veces).
    pub fn claude_settings_path(&self) -> Option<&Path> {
        if self.agents.global_hooks {
            return None;
        }
        self.agents.claude_settings.as_deref()
    }

    /// Dónde están los hooks globales de Claude Code (lo pone la cáscara al
    /// arrancar; sin él, instalarlos avisa que no se encontró el archivo).
    pub fn set_claude_user_settings(&mut self, path: Option<PathBuf>) {
        self.agents.global_hooks = path.as_deref().is_some_and(install::claude_hooks_installed);
        self.agents.claude_user_settings = path;
    }

    /// Los hooks de Mergeon están en el `settings.json` del usuario.
    pub fn global_claude_hooks_installed(&self) -> bool {
        self.agents.global_hooks
    }

    /// «Install Claude Code hooks…»: tras confirmar, agrega los hooks de
    /// Mergeon al `settings.json` del usuario (con copia previa). Solo
    /// informan dentro de un terminal de Mergeon.
    pub fn install_global_claude_hooks(&mut self, cx: &mut Context<Self>) -> Task<()> {
        let Some(path) = self.agents.claude_user_settings.clone() else {
            self.notify_info("Could not find the Claude Code settings file.", cx);
            return Task::ready(());
        };
        let confirm = self.confirm(
            ConfirmOptions {
                title: Some("Install Claude Code hooks?".to_string()),
                description: Some(format!(
                    "Mergeon adds its hooks to {} and saves a backup of the file next to it. \
                     The hooks only report from Mergeon terminals (outside them they do nothing), \
                     so a claude you start by hand also shows its status. \
                     Uninstall them from the command palette at any time.",
                    path.display()
                )),
                confirm_text: Some("Install".to_string()),
                cancel_text: Some("Cancel".to_string()),
                ..Default::default()
            },
            cx,
        );
        flow(cx, async move |this, cx| {
            if !confirm.await {
                return;
            }
            let target = path.clone();
            let result = cx
                .background_executor()
                .spawn(async move {
                    let exe = std::env::current_exe()?;
                    install::install_claude_hooks(&target, &install::guarded_hook_command(&exe))
                })
                .await;
            this.update(cx, |this, cx| {
                this.global_hooks_changed(&path, "Installed", result, cx)
            });
        })
    }

    /// «Uninstall Claude Code hooks»: quita los hooks de Mergeon del
    /// `settings.json` del usuario (con copia previa).
    pub fn uninstall_global_claude_hooks(&mut self, cx: &mut Context<Self>) -> Task<()> {
        let Some(path) = self.agents.claude_user_settings.clone() else {
            self.notify_info("Could not find the Claude Code settings file.", cx);
            return Task::ready(());
        };
        flow(cx, async move |this, cx| {
            let target = path.clone();
            let result = cx
                .background_executor()
                .spawn(async move { install::uninstall_claude_hooks(&target) })
                .await;
            this.update(cx, |this, cx| {
                this.global_hooks_changed(&path, "Removed", result, cx)
            });
        })
    }

    fn global_hooks_changed(
        &mut self,
        path: &Path,
        verb: &str,
        result: std::io::Result<install::InstallOutcome>,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(outcome) => {
                self.agents.global_hooks = install::claude_hooks_installed(path);
                let mut message = if outcome.changed {
                    format!("{verb} the Claude Code hooks in {}.", path.display())
                } else if self.agents.global_hooks {
                    "The Claude Code hooks were already installed.".to_string()
                } else {
                    "The Claude Code hooks were not installed.".to_string()
                };
                if let Some(backup) = outcome.backup {
                    message.push_str(&format!(" Backup: {}", backup.display()));
                }
                self.notify_info(&message, cx);
                cx.notify();
            }
            Err(error) => {
                self.notify_error(&format!("Could not update {}: {error}", path.display()), cx);
            }
        }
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
        self.agents.terminal_repos.remove(terminal);
        self.agents_changed(before, cx);
    }

    /// Pide una pestaña en el panel de terminal del repositorio (lo abre si
    /// estaba oculto).
    pub fn request_terminal(
        &mut self,
        repo_path: &str,
        cwd: Option<String>,
        agent: Option<AgentKind>,
        cx: &mut Context<Self>,
    ) {
        self.push_terminal_request(repo_path, TerminalRequest::Open { cwd, agent }, cx);
    }

    /// Paleta: una pestaña con el agente en el repositorio activo.
    pub fn request_agent_terminal(&mut self, agent: AgentKind, cx: &mut Context<Self>) {
        let Some(path) = self.active_repository().map(|repo| repo.path.clone()) else {
            return;
        };
        self.request_terminal(&path, None, Some(agent), cx);
    }

    fn push_terminal_request(
        &mut self,
        repo_path: &str,
        request: TerminalRequest,
        cx: &mut Context<Self>,
    ) {
        self.agents
            .terminal_requests
            .entry(repo_path.to_string())
            .or_default()
            .push(request);
        self.agents.terminal_request_count += 1;
        if self.terminal_open(repo_path) {
            cx.notify();
        } else {
            self.set_terminal_open(repo_path, true, cx);
        }
    }

    /// Los pedidos pendientes del panel de un repositorio (se vacían).
    pub fn take_terminal_requests(&mut self, repo_path: &str) -> Vec<TerminalRequest> {
        self.agents
            .terminal_requests
            .remove(repo_path)
            .unwrap_or_default()
    }

    pub fn has_terminal_requests(&self, repo_path: &str) -> bool {
        self.agents
            .terminal_requests
            .get(repo_path)
            .is_some_and(|requests| !requests.is_empty())
    }

    pub fn terminal_request_count(&self) -> u64 {
        self.agents.terminal_request_count
    }

    /// La vista de un repositorio abrió una pestaña de terminal en su panel.
    pub fn register_agent_terminal(&mut self, terminal: &str, repo_path: &str) {
        self.agents
            .terminal_repos
            .insert(terminal.to_string(), repo_path.to_string());
    }

    /// El repositorio (ruta) al que cuenta una sesión: el del panel de su
    /// pestaña o, si no se sabe, el repositorio abierto que contiene su `cwd`.
    pub fn repository_path_for_agent(&self, record: &AgentRecord) -> Option<String> {
        if let Some(path) = record
            .terminal
            .as_deref()
            .and_then(|terminal| self.agents.terminal_repos.get(terminal))
        {
            return Some(path.clone());
        }
        let target = Path::new(&record.cwd);
        self.repositories
            .repositories
            .iter()
            .filter(|repository| target.starts_with(&repository.path))
            .max_by_key(|repository| repository.path.len())
            .map(|repository| repository.path.clone())
    }

    /// La sesión que más reclama atención: te necesita, o terminó o falló sin
    /// que nadie la viera.
    pub fn waiting_agent(&self) -> Option<AgentStatus> {
        self.agent_statuses()
            .into_iter()
            .filter(|status| status.record.state == AgentState::NeedsInput || status.unseen)
            .filter(|status| self.repository_path_for_agent(&status.record).is_some())
            .max_by_key(|status| (status.record.state.urgency(), status.record.ts))
    }

    /// Paleta y notificaciones: lleva al repositorio y a la pestaña de la
    /// sesión que espera. `false` si no hay ninguna.
    pub fn focus_waiting_agent(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(status) = self.waiting_agent() else {
            return false;
        };
        self.focus_agent_terminal(&status.record, cx)
    }

    fn focus_agent_terminal(&mut self, record: &AgentRecord, cx: &mut Context<Self>) -> bool {
        let (Some(terminal), Some(repo_path)) = (
            record.terminal.clone(),
            self.repository_path_for_agent(record),
        ) else {
            return false;
        };
        let repo_id = self
            .repositories
            .repositories
            .iter()
            .find(|repository| repository.path == repo_path)
            .map(|repository| repository.id.clone());
        let Some(repo_id) = repo_id else {
            return false;
        };
        self.select_repository_by_id(&repo_id, cx);
        self.push_terminal_request(&repo_path, TerminalRequest::Focus { terminal }, cx);
        true
    }

    /// Terminó un turno: lo que el agente cambió en disco se ve ya, sin
    /// esperar al vigilante (que solo mira el repositorio activo).
    fn refresh_after_agent_turn(&mut self, record: &AgentRecord, cx: &mut Context<Self>) {
        let Some(repo_path) = self.repository_path_for_agent(record) else {
            return;
        };
        let Some(repo_id) = self
            .repositories
            .repositories
            .iter()
            .find(|repository| repository.path == repo_path)
            .map(|repository| repository.id.clone())
        else {
            return;
        };
        let active = self
            .active_repository()
            .is_some_and(|repository| repository.id == repo_id);
        if active {
            // HEAD también: el agente pudo hacer commit o cambiar de rama.
            self.queue_active_repository_status_sync(StatusSyncReason::FsWatchHead, cx);
        } else {
            self.sync_repository_read_model(
                repo_id.as_str(),
                SyncRequest::new()
                    .status(true)
                    .changes_count(true)
                    .branches(true),
                cx,
            )
            .detach();
        }
        cx.emit(AppEvent::AgentTurnEnded {
            repo_id,
            cwd: record.cwd.clone(),
        });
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
            if previous.is_some_and(|state| state != record.state)
                && matches!(record.state, AgentState::Finished | AgentState::Error)
            {
                self.refresh_after_agent_turn(record, cx);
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
        self.agent_statuses()
            .into_iter()
            .filter(|status| {
                self.repository_path_for_agent(&status.record).as_deref() == Some(repository_path)
            })
            .max_by_key(|status| (status.unseen, status.record.state.urgency()))
    }

    /// Lo que se pinta de cada sesión fuera de su pestaña (Live Canvas).
    pub fn agent_marks(&self) -> Vec<AgentMark> {
        self.agent_statuses()
            .iter()
            .filter_map(|status| AgentMark::new(&status.record, status.unseen))
            .collect()
    }

    /// Para los worktrees de un repositorio (sidebar, Live Canvas): el
    /// estado más urgente de las sesiones de cada uno. Cada sesión cuenta para
    /// el worktree más interno que contiene su `cwd`.
    pub fn agent_attention_for_worktrees(
        &self,
        worktree_paths: &[String],
    ) -> HashMap<String, AgentStatus> {
        let mut marks: HashMap<String, AgentStatus> = HashMap::new();
        for status in self.agent_statuses() {
            let cwd = Path::new(&status.record.cwd);
            let Some(worktree) = worktree_paths
                .iter()
                .filter(|path| cwd.starts_with(path.as_str()))
                .max_by_key(|path| path.len())
            else {
                continue;
            };
            let key = |status: &AgentStatus| (status.unseen, status.record.state.urgency());
            if marks
                .get(worktree)
                .is_none_or(|current| key(&status) > key(current))
            {
                marks.insert(worktree.clone(), status);
            }
        }
        marks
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
