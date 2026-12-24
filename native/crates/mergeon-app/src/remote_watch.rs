//! Remote Watch state and flows on [`AppModel`].
//!
//! Manages:
//! - The optional local Tailscale read-only watch host (`RemoteHostHandle`).
//! - Paired remote Tailscale machines persisted via `mergeon-store` (`KeychainCipher`).
//! - Cached remote repository catalogs per host.
//! - Open read-only remote repository tabs displayed in the titlebar.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Result, anyhow};
use gpui_kit::{AppContext as _, Context, Task};
use mergeon_agent::{AgentMark, AgentRecord};
use mergeon_remote_client::{
    PairedHostCredentials, RemoteHostClient, RemoteObserveSource, pair_with_uri,
};
use mergeon_remote_host::{
    HostConfig, RemoteHostHandle, TailscaleIdentity, default_mergeon_settings_path,
    detect_tailscale_identity, start_host,
};
use mergeon_remote_protocol::{
    ExposureMode, PairedSessionSummary, PairingUri, RemoteRepoDescriptor, RepoListResponse,
};
use mergeon_store::{PairedRemoteHost, RemoteExposureMode, RemoteWatchHostSettings};

use crate::AppModel;
use crate::tasks::flow;

/// Default TTL (10 minutes) for generated one-time pairing links.
pub const DEFAULT_PAIRING_TTL_SECS: i64 = 600;

/// Loading state of a paired host's repository catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteCatalogState {
    Idle,
    Loading,
    Ready(RepoListResponse),
    Error(String),
}

/// An open read-only remote repository tab in the titlebar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenRemoteRepoTab {
    pub tab_id: String,
    pub host_id: String,
    pub host_label: String,
    pub repo_id: String,
    pub repo_name: String,
    pub repo_path: String,
    pub current_branch: String,
    pub is_dirty: bool,
    /// Sesiones de agente en el repositorio del host (protocolo v3; vacío
    /// con un host v2).
    pub agents: Vec<AgentRecord>,
}

impl OpenRemoteRepoTab {
    pub fn make_id(host_id: &str, repo_id: &str) -> String {
        format!("remote:{host_id}:{repo_id}")
    }

    /// Lo que la pestaña muestra del agente más urgente. En un host remoto
    /// no hay "visto": un fin se muestra hasta que la sesión cambie.
    pub fn agent_mark(&self) -> Option<AgentMark> {
        self.agents
            .iter()
            .filter_map(|record| AgentMark::new(record, true))
            .max_by_key(|mark| mark.state.urgency())
    }
}

/// Global Remote Watch state owned by [`AppModel`].
#[derive(Default)]
pub(crate) struct RemoteWatchState {
    pub host_settings: RemoteWatchHostSettings,
    pub host_handle: Option<Arc<RemoteHostHandle>>,
    pub host_error: Option<String>,
    pub tailscale: Option<TailscaleIdentity>,
    pub latest_pairing_uri: Option<String>,
    pub paired_hosts: Vec<PairedRemoteHost>,
    pub catalogs: HashMap<String, RemoteCatalogState>,
    pub open_remote_tabs: Vec<OpenRemoteRepoTab>,
    pub active_remote_tab_id: Option<String>,
}

fn to_protocol_exposure(settings: &RemoteWatchHostSettings) -> ExposureMode {
    match settings.exposure_mode {
        RemoteExposureMode::MergeonList => ExposureMode::MergeonList,
        RemoteExposureMode::RootDirectories => ExposureMode::RootDirectories {
            roots: settings.root_directories.clone(),
            max_depth: settings.max_depth.clamp(1, 12),
        },
        RemoteExposureMode::BrowseAll => ExposureMode::BrowseAll,
    }
}

fn default_machine_label() -> String {
    if let Ok(host) = std::env::var("HOSTNAME").or_else(|_| std::env::var("COMPUTERNAME")) {
        let trimmed = host.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    if let Ok(content) = std::fs::read_to_string("/etc/hostname") {
        let trimmed = content.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    "mergeon-desktop".to_string()
}

fn remote_host_state_dir(settings_path: &std::path::Path) -> PathBuf {
    settings_path
        .parent()
        .map(|dir| dir.join("remote-watch"))
        .unwrap_or_else(|| PathBuf::from(".mergeon-remote-watch"))
}

fn host_id_for_state_dir(state_dir: &std::path::Path) -> String {
    let id_file = state_dir.join("host-id.txt");
    if let Ok(existing) = std::fs::read_to_string(&id_file) {
        let trimmed = existing.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    let generated = format!("host-{}", mergeon_observe::now_timestamp_ms());
    let _ = std::fs::create_dir_all(state_dir);
    let _ = std::fs::write(&id_file, &generated);
    generated
}

fn credentials_from_store(host: &PairedRemoteHost) -> PairedHostCredentials {
    let expires_at = host.session_expires_at.parse::<i64>().unwrap_or(0);
    PairedHostCredentials {
        host_id: host.host_id.clone(),
        label: host.label.clone(),
        base_url: host.base_url.clone(),
        session_id: host.session_id.clone(),
        access_token: host.access_token.clone(),
        client_key_pkcs8_b64: host.client_key_pkcs8_b64.clone(),
        session_expires_at: expires_at,
        allows_browse: host.allows_browse,
    }
}

fn store_from_credentials(
    creds: &PairedHostCredentials,
    pinned_repos: Vec<String>,
) -> PairedRemoteHost {
    PairedRemoteHost {
        host_id: creds.host_id.clone(),
        label: creds.label.clone(),
        base_url: creds.base_url.clone(),
        session_id: creds.session_id.clone(),
        access_token: creds.access_token.clone(),
        client_key_pkcs8_b64: creds.client_key_pkcs8_b64.clone(),
        session_expires_at: creds.session_expires_at.to_string(),
        allows_browse: creds.allows_browse,
        pinned_repos,
    }
}

impl AppModel {
    // ------------------------------------------------------------------
    // Startup & Persistence
    // ------------------------------------------------------------------

    /// Loads Remote Watch host settings and paired machines from storage,
    /// detects Tailscale identity, and starts the local host if enabled.
    pub fn initialize_remote_watch(&mut self, cx: &mut Context<Self>) -> Task<()> {
        let backend = self.backend.clone();
        flow(cx, async move |this, cx| {
            let (host_settings, paired_hosts, tailscale) = cx
                .background_executor()
                .spawn(async move {
                    let host_settings = backend.storage().get_remote_watch_host_settings();
                    let paired_hosts = backend
                        .storage()
                        .get_paired_remote_hosts()
                        .unwrap_or_default();
                    let tailscale = detect_tailscale_identity();
                    (host_settings, paired_hosts, tailscale)
                })
                .await;

            let auto_start = host_settings.enabled;
            let host_ids: Vec<String> = paired_hosts.iter().map(|h| h.host_id.clone()).collect();
            this.update(cx, |this, cx| {
                this.remote_watch.host_settings = host_settings;
                this.remote_watch.paired_hosts = paired_hosts;
                this.remote_watch.tailscale = tailscale;
                cx.notify();
            });

            if auto_start {
                this.update(cx, |this, cx| {
                    this.start_remote_watch_host(cx).detach();
                });
            }

            for host_id in host_ids {
                this.update(cx, |this, cx| {
                    this.refresh_remote_host_repos(&host_id, cx).detach();
                });
            }
        })
    }

    // ------------------------------------------------------------------
    // Read Accessors
    // ------------------------------------------------------------------

    pub fn remote_watch_settings(&self) -> &RemoteWatchHostSettings {
        &self.remote_watch.host_settings
    }

    pub fn remote_host_running(&self) -> bool {
        self.remote_watch.host_handle.is_some()
    }

    pub fn remote_host_bound_addr(&self) -> Option<SocketAddr> {
        self.remote_watch
            .host_handle
            .as_ref()
            .map(|h| h.bound_addr())
    }

    pub fn remote_host_error(&self) -> Option<&str> {
        self.remote_watch.host_error.as_deref()
    }

    pub fn tailscale_identity(&self) -> Option<&TailscaleIdentity> {
        self.remote_watch.tailscale.as_ref()
    }

    pub fn latest_remote_pairing_uri(&self) -> Option<&str> {
        self.remote_watch.latest_pairing_uri.as_deref()
    }

    pub fn remote_host_sessions(&self) -> Vec<PairedSessionSummary> {
        self.remote_watch
            .host_handle
            .as_ref()
            .map(|h| h.list_sessions())
            .unwrap_or_default()
    }

    pub fn paired_remote_hosts(&self) -> &[PairedRemoteHost] {
        &self.remote_watch.paired_hosts
    }

    pub fn remote_catalog(&self, host_id: &str) -> RemoteCatalogState {
        self.remote_watch
            .catalogs
            .get(host_id)
            .cloned()
            .unwrap_or(RemoteCatalogState::Idle)
    }

    pub fn open_remote_tabs(&self) -> &[OpenRemoteRepoTab] {
        &self.remote_watch.open_remote_tabs
    }

    pub fn active_remote_tab_id(&self) -> Option<&str> {
        self.remote_watch.active_remote_tab_id.as_deref()
    }

    pub fn active_remote_tab(&self) -> Option<&OpenRemoteRepoTab> {
        let active_id = self.remote_watch.active_remote_tab_id.as_deref()?;
        self.remote_watch
            .open_remote_tabs
            .iter()
            .find(|t| t.tab_id == active_id)
    }

    pub fn remote_client_for_host(&self, host_id: &str) -> Result<RemoteHostClient> {
        let host = self
            .remote_watch
            .paired_hosts
            .iter()
            .find(|h| h.host_id == host_id)
            .ok_or_else(|| anyhow!("Paired host '{host_id}' not found"))?;
        RemoteHostClient::new(credentials_from_store(host))
    }

    pub fn remote_observe_source_for_tab(
        &self,
        tab: &OpenRemoteRepoTab,
    ) -> Result<RemoteObserveSource> {
        let client = self.remote_client_for_host(&tab.host_id)?;
        Ok(RemoteObserveSource::new(client, tab.repo_id.clone()))
    }

    // ------------------------------------------------------------------
    // Local Host Control (Tailscale Read-Only Watch Host)
    // ------------------------------------------------------------------

    pub fn update_remote_watch_settings(
        &mut self,
        settings: RemoteWatchHostSettings,
        cx: &mut Context<Self>,
    ) -> Task<()> {
        let normalized = settings.normalized();
        let was_enabled = self.remote_watch.host_settings.enabled;
        let port_changed = self.remote_watch.host_settings.port != normalized.port;
        let label_changed = self.remote_watch.host_settings.label != normalized.label;
        self.remote_watch.host_settings = normalized.clone();

        if let Some(handle) = &self.remote_watch.host_handle {
            handle.set_exposure_mode(to_protocol_exposure(&normalized));
        }

        let backend = self.backend.clone();
        let should_start = normalized.enabled && (!was_enabled || port_changed || label_changed);
        let should_stop = !normalized.enabled && was_enabled;
        cx.notify();

        flow(cx, async move |this, cx| {
            let saved = cx
                .background_executor()
                .spawn(async move {
                    backend
                        .storage()
                        .set_remote_watch_host_settings(&normalized)
                })
                .await;
            if let Err(err) = saved {
                this.update(cx, |this, cx| {
                    this.notify_error(&format!("Failed to save Remote Watch settings: {err}"), cx);
                });
                return;
            }
            if should_stop {
                this.update(cx, |this, cx| this.stop_remote_watch_host(cx));
            } else if should_start {
                this.update(cx, |this, cx| {
                    this.stop_remote_watch_host(cx);
                    this.start_remote_watch_host(cx).detach();
                });
            }
        })
    }

    pub fn start_remote_watch_host(&mut self, cx: &mut Context<Self>) -> Task<()> {
        if self.remote_watch.host_handle.is_some() {
            return Task::ready(());
        }
        let settings = self.remote_watch.host_settings.clone();
        let known_ts = self.remote_watch.tailscale.clone();
        let settings_path = default_mergeon_settings_path();
        // Los terminales de la app escriben aquí: el host embebido muestra a
        // los clientes las sesiones de los repositorios que expone.
        let agent_spool = self.agent_spool_dir().map(PathBuf::from);
        self.remote_watch.host_error = None;
        cx.notify();

        flow(cx, async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let ts = known_ts.or_else(detect_tailscale_identity);
                    let (bind_ip, advertise_host, fallback_label) = match &ts {
                        Some(identity) => {
                            let parsed_ip = identity
                                .ipv4
                                .as_deref()
                                .and_then(|s| s.parse::<IpAddr>().ok())
                                .unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST));
                            let advertise = identity
                                .dns_name
                                .clone()
                                .filter(|s| !s.is_empty())
                                .or_else(|| identity.ipv4.clone().filter(|s| !s.is_empty()))
                                .unwrap_or_else(|| parsed_ip.to_string());
                            let host_label = identity
                                .host_name
                                .clone()
                                .filter(|s| !s.is_empty())
                                .unwrap_or_else(default_machine_label);
                            (parsed_ip, advertise, host_label)
                        }
                        None => (
                            IpAddr::V4(Ipv4Addr::LOCALHOST),
                            "127.0.0.1".to_string(),
                            default_machine_label(),
                        ),
                    };

                    let label = if settings.label.trim().is_empty() {
                        fallback_label
                    } else {
                        settings.label.trim().to_string()
                    };

                    let state_dir = settings_path
                        .as_deref()
                        .map(remote_host_state_dir)
                        .unwrap_or_else(|| PathBuf::from(".mergeon-remote-watch"));
                    let host_id = host_id_for_state_dir(&state_dir);
                    let config = HostConfig {
                        bind_addr: SocketAddr::new(bind_ip, settings.port),
                        advertise_host,
                        host_id,
                        label,
                        exposure_mode: to_protocol_exposure(&settings),
                        state_dir,
                        mergeon_settings_path: settings_path,
                        allow_non_tailscale_for_tests: false,
                        agent_spool,
                    };
                    let handle = start_host(config)?;
                    Ok::<_, anyhow::Error>((Arc::new(handle), ts))
                })
                .await;

            this.update(cx, |this, cx| match result {
                Ok((handle, ts)) => {
                    this.remote_watch.tailscale = ts;
                    this.remote_watch.host_handle = Some(handle);
                    this.remote_watch.host_error = None;
                    cx.notify();
                }
                Err(err) => {
                    let message = err.to_string();
                    this.remote_watch.host_error = Some(message.clone());
                    this.notify_error(&format!("Failed to start Remote Watch host: {message}"), cx);
                    cx.notify();
                }
            });
        })
    }

    pub fn stop_remote_watch_host(&mut self, cx: &mut Context<Self>) {
        if let Some(handle) = self.remote_watch.host_handle.take() {
            // Drop/shutdown on a background thread so UI never blocks joining the host thread.
            cx.background_spawn(async move {
                if let Ok(owned) = Arc::try_unwrap(handle) {
                    owned.shutdown();
                }
            })
            .detach();
            self.remote_watch.latest_pairing_uri = None;
            cx.notify();
        }
    }

    pub fn create_remote_pairing_uri(
        &mut self,
        ttl_secs: i64,
        cx: &mut Context<Self>,
    ) -> Result<PairingUri> {
        let handle = self
            .remote_watch
            .host_handle
            .as_ref()
            .ok_or_else(|| anyhow!("Remote Watch host is not running"))?;
        let uri = handle.create_pairing_uri(ttl_secs)?;
        self.remote_watch.latest_pairing_uri = Some(uri.to_uri_string());
        cx.notify();
        Ok(uri)
    }

    pub fn revoke_remote_session(&mut self, session_id: &str, cx: &mut Context<Self>) {
        if let Some(handle) = &self.remote_watch.host_handle {
            match handle.revoke_session(session_id) {
                Ok(true) => {
                    self.notify_success("Remote device session revoked", cx);
                    cx.notify();
                }
                Ok(false) => {
                    self.notify_warning("Session already revoked", cx);
                }
                Err(err) => {
                    self.notify_error(&format!("Failed to revoke session: {err}"), cx);
                }
            }
        }
    }

    // ------------------------------------------------------------------
    // Paired Remote Machines & Catalogs
    // ------------------------------------------------------------------

    pub fn pair_remote_host(
        &mut self,
        uri_str: String,
        cx: &mut Context<Self>,
    ) -> Task<Result<PairedRemoteHost>> {
        let client_label = default_machine_label();

        flow(cx, async move |this, cx| {
            let trimmed = uri_str.trim().to_string();
            let creds_result = cx
                .background_executor()
                .spawn(async move { pair_with_uri(&trimmed, &client_label) })
                .await;

            match creds_result {
                Ok(creds) => {
                    let stored = this.read_with(cx, |this, _| {
                        let existing_pinned = this
                            .remote_watch
                            .paired_hosts
                            .iter()
                            .find(|h| h.host_id == creds.host_id)
                            .map(|h| h.pinned_repos.clone())
                            .unwrap_or_default();
                        store_from_credentials(&creds, existing_pinned)
                    });
                    let to_save = stored.clone();
                    let save_result = this
                        .update(cx, |this, cx| {
                            this.storage(cx, move |store| {
                                match store.upsert_paired_remote_host(&to_save) {
                                    Ok(saved) => Ok::<_, anyhow::Error>((saved, true)),
                                    Err(mergeon_store::StoreError::KeyringUnavailable) => {
                                        Ok((to_save, false))
                                    }
                                    Err(err) => Err(anyhow!("{err}")),
                                }
                            })
                        })
                        .await;
                    let (host, persisted) = match save_result {
                        Ok(result) => result,
                        Err(err) => {
                            let msg = err.to_string();
                            this.update(cx, |this, cx| {
                                this.notify_error(&format!("Pairing failed: {msg}"), cx);
                            });
                            return Err(err);
                        }
                    };
                    let host_id = host.host_id.clone();
                    let label = host.label.clone();
                    this.update(cx, |this, cx| {
                        if let Some(existing) = this
                            .remote_watch
                            .paired_hosts
                            .iter_mut()
                            .find(|h| h.host_id == host.host_id)
                        {
                            *existing = host.clone();
                        } else {
                            this.remote_watch.paired_hosts.push(host.clone());
                        }
                        if persisted {
                            this.notify_success(&format!("Paired with {label} over Tailscale"), cx);
                        } else {
                            this.notify_warning(
                                &format!(
                                    "Paired with {label} for this session (system keyring unavailable; credentials were not written to disk)"
                                ),
                                cx,
                            );
                        }
                        this.refresh_remote_host_repos(&host_id, cx).detach();
                        cx.notify();
                    });
                    Ok(host)
                }
                Err(err) => {
                    let msg = err.to_string();
                    this.update(cx, |this, cx| {
                        this.notify_error(&format!("Pairing failed: {msg}"), cx);
                    });
                    Err(err)
                }
            }
        })
    }

    pub fn remove_paired_remote_host(&mut self, host_id: &str, cx: &mut Context<Self>) -> Task<()> {
        let host_id = host_id.to_string();

        // Close any open remote tabs belonging to this host.
        self.remote_watch
            .open_remote_tabs
            .retain(|tab| tab.host_id != host_id);
        if let Some(active) = &self.remote_watch.active_remote_tab_id
            && !self
                .remote_watch
                .open_remote_tabs
                .iter()
                .any(|t| t.tab_id == *active)
        {
            self.remote_watch.active_remote_tab_id = None;
        }
        self.remote_watch
            .paired_hosts
            .retain(|h| h.host_id != host_id);
        self.remote_watch.catalogs.remove(&host_id);
        cx.notify();

        let remove = self.storage(cx, move |store| store.remove_paired_remote_host(&host_id));
        flow(cx, async move |this, cx| {
            let res = remove.await;
            if let Err(err) = res {
                this.update(cx, |this, cx| {
                    this.notify_error(&format!("Failed to remove paired machine: {err}"), cx);
                });
            }
        })
    }

    pub fn refresh_remote_host_repos(&mut self, host_id: &str, cx: &mut Context<Self>) -> Task<()> {
        let host_id = host_id.to_string();
        let Ok(client) = self.remote_client_for_host(&host_id) else {
            return Task::ready(());
        };
        self.remote_watch
            .catalogs
            .insert(host_id.clone(), RemoteCatalogState::Loading);
        cx.notify();

        flow(cx, async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let list = client.list_repos()?;
                    let updated_creds = client.credentials();
                    Ok::<_, anyhow::Error>((list, updated_creds))
                })
                .await;

            // Comprobar en el hilo principal que el host sigue emparejado antes
            // de actualizar `paired_hosts`, insertar en `catalogs` o persistir
            // en disco (evita resucitar un host eliminado durante el refresh y
            // preserva `pinned_repos`).
            let persist_task = this.update(cx, |this, cx| {
                let stored = this
                    .remote_watch
                    .paired_hosts
                    .iter_mut()
                    .find(|h| h.host_id == host_id)?;
                match result {
                    Ok((list, updated_creds)) => {
                        stored.access_token = updated_creds.access_token;
                        stored.session_expires_at = updated_creds.session_expires_at.to_string();
                        stored.allows_browse = list.allows_browse;
                        stored.label = list.host_label.clone();
                        let updated_host = stored.clone();
                        this.remote_watch
                            .catalogs
                            .insert(host_id, RemoteCatalogState::Ready(list));
                        cx.notify();
                        Some(this.storage(cx, move |store| {
                            let _ = store.upsert_paired_remote_host(&updated_host);
                        }))
                    }
                    Err(err) => {
                        this.remote_watch
                            .catalogs
                            .insert(host_id, RemoteCatalogState::Error(err.to_string()));
                        cx.notify();
                        None
                    }
                }
            });

            if let Some(persist) = persist_task {
                persist.await;
            }
        })
    }

    pub fn browse_remote_repo_path(
        &mut self,
        host_id: &str,
        remote_path: String,
        cx: &mut Context<Self>,
    ) -> Task<Result<RemoteRepoDescriptor>> {
        let host_id = host_id.to_string();
        let client = match self.remote_client_for_host(&host_id) {
            Ok(client) => client,
            Err(err) => return Task::ready(Err(err)),
        };

        flow(cx, async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { client.browse_path(&remote_path) })
                .await;
            match res {
                Ok(resp) => {
                    let repo = resp.repo.clone();
                    this.update(cx, |this, cx| {
                        this.open_remote_repository(&host_id, repo.clone(), cx);
                        this.refresh_remote_host_repos(&host_id, cx).detach();
                    });
                    Ok(repo)
                }
                Err(err) => {
                    let msg = err.to_string();
                    this.update(cx, |this, cx| {
                        this.notify_error(&format!("Failed to open remote repository: {msg}"), cx);
                    });
                    Err(err)
                }
            }
        })
    }

    // ------------------------------------------------------------------
    // Open Read-Only Remote Repository Tabs
    // ------------------------------------------------------------------

    pub fn open_remote_repository(
        &mut self,
        host_id: &str,
        repo: RemoteRepoDescriptor,
        cx: &mut Context<Self>,
    ) {
        let host_label = self
            .remote_watch
            .paired_hosts
            .iter()
            .find(|h| h.host_id == host_id)
            .map(|h| h.label.clone())
            .unwrap_or_else(|| host_id.to_string());
        let tab_id = OpenRemoteRepoTab::make_id(host_id, &repo.id);
        if let Some(existing) = self
            .remote_watch
            .open_remote_tabs
            .iter_mut()
            .find(|t| t.tab_id == tab_id)
        {
            existing.repo_name = repo.name;
            existing.repo_path = repo.path;
            existing.current_branch = repo.current_branch;
            existing.is_dirty = repo.is_dirty;
            existing.host_label = host_label;
        } else {
            self.remote_watch.open_remote_tabs.push(OpenRemoteRepoTab {
                tab_id: tab_id.clone(),
                host_id: host_id.to_string(),
                host_label,
                repo_id: repo.id,
                repo_name: repo.name,
                repo_path: repo.path,
                current_branch: repo.current_branch,
                is_dirty: repo.is_dirty,
                agents: Vec::new(),
            });
        }
        self.select_remote_tab(&tab_id, cx);
    }

    pub fn select_remote_tab(&mut self, tab_id: &str, cx: &mut Context<Self>) {
        if !self
            .remote_watch
            .open_remote_tabs
            .iter()
            .any(|t| t.tab_id == tab_id)
        {
            return;
        }
        self.shell.show_preferences = false;
        self.set_active_repository(None, cx);
        self.remote_watch.active_remote_tab_id = Some(tab_id.to_string());
        cx.notify();
    }

    pub fn close_remote_tab(&mut self, tab_id: &str, cx: &mut Context<Self>) {
        let Some(pos) = self
            .remote_watch
            .open_remote_tabs
            .iter()
            .position(|t| t.tab_id == tab_id)
        else {
            return;
        };
        let was_active = self.remote_watch.active_remote_tab_id.as_deref() == Some(tab_id);
        self.remote_watch.open_remote_tabs.remove(pos);
        if was_active {
            let next = self
                .remote_watch
                .open_remote_tabs
                .get(pos)
                .or_else(|| {
                    pos.checked_sub(1)
                        .and_then(|i| self.remote_watch.open_remote_tabs.get(i))
                })
                .map(|t| t.tab_id.clone());
            self.remote_watch.active_remote_tab_id = next;
        }
        cx.notify();
    }

    pub fn update_remote_tab_status(
        &mut self,
        tab_id: &str,
        current_branch: Option<String>,
        is_dirty: bool,
        cx: &mut Context<Self>,
    ) {
        if let Some(tab) = self
            .remote_watch
            .open_remote_tabs
            .iter_mut()
            .find(|t| t.tab_id == tab_id)
        {
            let mut changed = false;
            if let Some(branch) = current_branch
                && tab.current_branch != branch
            {
                tab.current_branch = branch;
                changed = true;
            }
            if tab.is_dirty != is_dirty {
                tab.is_dirty = is_dirty;
                changed = true;
            }
            if changed {
                cx.notify();
            }
        }
    }

    /// Reemplaza las sesiones de agente de una pestaña remota con las que
    /// mandó el host, y avisa (con la ventana sin foco) de cada sesión que
    /// pasó a pedir atención.
    pub fn update_remote_tab_agents(
        &mut self,
        tab_id: &str,
        agents: Vec<AgentRecord>,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self
            .remote_watch
            .open_remote_tabs
            .iter_mut()
            .find(|t| t.tab_id == tab_id)
        else {
            return;
        };
        if tab.agents == agents {
            return;
        }
        let place = format!("{} ({})", tab.repo_name, tab.host_label);
        let changed: Vec<AgentRecord> = agents
            .iter()
            .filter(|record| {
                record.state.wants_attention()
                    && !tab
                        .agents
                        .iter()
                        .any(|old| old.session == record.session && old.state == record.state)
            })
            .cloned()
            .collect();
        tab.agents = agents;
        if !self.shell.window_focused && self.settings.desktop_notifications {
            for record in &changed {
                if let Some((title, body)) = crate::agents::agent_notification_text(record, &place)
                {
                    cx.show_system_notification(gpui_kit::SystemNotification {
                        tag: format!("mergeon-remote-agent-{}", record.session).into(),
                        title: title.into(),
                        body: body.into(),
                        actions: Vec::new(),
                    });
                }
            }
        }
        cx.notify();
    }

    /// Clears the active remote tab (called when switching to Home or a local repo).
    pub(crate) fn clear_active_remote_tab(&mut self) {
        self.remote_watch.active_remote_tab_id = None;
    }
}
