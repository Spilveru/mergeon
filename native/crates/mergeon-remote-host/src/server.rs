//! Hyper 1.x HTTP/1.1 + SSE server for Mergeon Remote Watch.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::thread::JoinHandle;

use anyhow::{Result, anyhow, bail};
use futures::Stream;
use http::{HeaderValue, Method, Request, Response, StatusCode, header};
use http_body_util::{BodyExt, Full, StreamBody, combinators::BoxBody};
use hyper::body::{Bytes, Frame, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use mergeon_observe::{
    DEFAULT_OBSERVE_COMMIT_LIMIT, LocalObserveSource, ObserveDiffTarget, ObserveSource,
    read_local_snapshot,
};
use mergeon_remote_protocol::{
    ApiErrorResponse, BrowsePathRequest, BrowsePathResponse, CommitFilesResponse, DiffRequest,
    ExposureMode, HostInfoResponse, ObserveScope, PROTOCOL_VERSION, PairExchangeRequest,
    PairExchangeResponse, PairedSessionSummary, PairingUri, RepoListResponse, SseEnvelope,
    StreamTicketRequest, constant_time_eq, generate_random_token, is_allowed_peer_ip,
    verify_dpop_proof,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::net::TcpListener;
use tokio::sync::{broadcast, mpsc, oneshot};

use crate::agents::attach_agents;
use crate::auth::{HostAuthStore, PairRateLimiter, VerifiedSession, now_unix_secs};
use crate::discovery::RepoCatalog;
use crate::watchers::RepoWatcherHub;

const MAX_REQUEST_BODY_BYTES: usize = 1024 * 1024; // 1 MiB
const MAX_SNAPSHOT_LIMIT: u32 = 500;

/// HTTP header carrying the local-only admin token for `mergeon-watch` CLI subcommands.
pub const ADMIN_TOKEN_HEADER: &str = "x-mergeon-admin-token";
/// Filename inside `state_dir` storing the running host's bind address and local admin token (`0600`).
pub const RUNTIME_FILE_NAME: &str = "runtime.json";

/// Runtime metadata persisted to `<state_dir>/runtime.json` while a host is running.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeInfo {
    pub pid: u32,
    pub bind_addr: String,
    pub advertise_host: String,
    pub host_id: String,
    pub label: String,
    pub admin_token: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdminStatusResponse {
    pub pid: u32,
    pub host_id: String,
    pub label: String,
    pub bind_addr: String,
    pub advertise_host: String,
    pub exposure_mode: ExposureMode,
    pub allows_browse: bool,
    pub sessions: Vec<PairedSessionSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdminPairRequest {
    pub ttl_secs: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdminPairResponse {
    pub pairing_uri: String,
    pub code: String,
    pub expires_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdminRevokeRequest {
    pub session_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdminRevokeResponse {
    pub revoked: bool,
}

type ResponseBody = BoxBody<Bytes, Infallible>;
type BoxedResponse = Box<Response<ResponseBody>>;

/// Configuration for starting a Mergeon Remote Watch host server.
#[derive(Debug, Clone)]
pub struct HostConfig {
    pub bind_addr: SocketAddr,
    pub advertise_host: String,
    pub host_id: String,
    pub label: String,
    pub exposure_mode: ExposureMode,
    pub state_dir: PathBuf,
    pub mergeon_settings_path: Option<PathBuf>,
    pub allow_non_tailscale_for_tests: bool,
    /// Spool de los hooks de agentes cuyo estado se manda a los clientes
    /// (protocolo v3); `None` no manda estado de agentes.
    pub agent_spool: Option<PathBuf>,
}

struct ServerState {
    host_id: String,
    label: String,
    bound_addr: SocketAddr,
    advertise_host: String,
    admin_token: String,
    catalog: RepoCatalog,
    auth: HostAuthStore,
    pair_rate_limiter: PairRateLimiter,
    watchers: Arc<RepoWatcherHub>,
    allow_non_tailscale_for_tests: bool,
    shutdown_broadcast: broadcast::Sender<()>,
}

/// Handle to a running Remote Watch host server.
///
/// Works seamlessly from both synchronous callers (e.g., GPUI desktop app) and
/// asynchronous Tokio contexts because it owns a dedicated background runtime thread.
pub struct RemoteHostHandle {
    bound_addr: SocketAddr,
    advertise_host: String,
    runtime_file: Option<PathBuf>,
    state: Arc<ServerState>,
    shutdown_tx: Mutex<Option<oneshot::Sender<()>>>,
    thread_handle: Mutex<Option<JoinHandle<()>>>,
}

impl RemoteHostHandle {
    /// Returns the actual socket address bound by the server (useful when binding `:0`).
    pub fn bound_addr(&self) -> SocketAddr {
        self.bound_addr
    }

    /// Returns the host's stable identifier.
    pub fn host_id(&self) -> &str {
        &self.state.host_id
    }

    /// Returns the host's human-readable label.
    pub fn label(&self) -> &str {
        &self.state.label
    }

    /// Returns the current exposure mode.
    pub fn exposure_mode(&self) -> ExposureMode {
        self.state.catalog.exposure_mode()
    }

    /// Generates a fresh one-time pairing code and formats a `mergeon://pair?...` URI.
    pub fn create_pairing_uri(&self, ttl_secs: i64) -> Result<PairingUri> {
        let (_grant_id, code, _expires_at) = self.state.auth.create_pairing_code(ttl_secs, None)?;
        Ok(PairingUri {
            scheme: "http".to_string(),
            host: self.advertise_host.clone(),
            port: self.bound_addr.port(),
            code,
            host_id: self.state.host_id.clone(),
            host_label: self.state.label.clone(),
        })
    }

    /// Lists all active paired client sessions.
    pub fn list_sessions(&self) -> Vec<PairedSessionSummary> {
        self.state.auth.list_sessions()
    }

    /// Revokes a paired client session immediately.
    pub fn revoke_session(&self, session_id: &str) -> Result<bool> {
        self.state.auth.revoke_session(session_id)
    }

    /// Updates the host's repository exposure mode at runtime.
    pub fn set_exposure_mode(&self, mode: ExposureMode) {
        self.state.catalog.set_exposure_mode(mode);
    }

    /// Gracefully stops the server, closes active SSE streams, and stops all watchers.
    pub fn shutdown(self) {
        self.stop_internal();
    }

    fn stop_internal(&self) {
        if let Some(path) = &self.runtime_file {
            let _ = std::fs::remove_file(path);
        }
        let _ = self.state.shutdown_broadcast.send(());
        self.state.watchers.shutdown_all();
        if let Some(tx) = self
            .shutdown_tx
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            let _ = tx.send(());
        }
        if let Some(handle) = self
            .thread_handle
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            let _ = handle.join();
        }
    }
}

impl Drop for RemoteHostHandle {
    fn drop(&mut self) {
        self.stop_internal();
    }
}

/// Starts the Mergeon Remote Watch read-only HTTP/SSE server on a dedicated
/// background Tokio runtime thread.
pub fn start_host(config: HostConfig) -> Result<RemoteHostHandle> {
    if !config.state_dir.as_os_str().is_empty() {
        std::fs::create_dir_all(&config.state_dir)?;
    }

    let sessions_path =
        (!config.state_dir.as_os_str().is_empty()).then(|| config.state_dir.join("sessions.json"));
    let auth = HostAuthStore::new(sessions_path)?;
    let catalog = RepoCatalog::new(config.exposure_mode.clone(), config.mergeon_settings_path);

    let (ready_tx, ready_rx) =
        std::sync::mpsc::channel::<Result<(SocketAddr, Arc<ServerState>, oneshot::Sender<()>)>>();

    let host_id = config.host_id.clone();
    let label = config.label.clone();
    let bind_addr = config.bind_addr;
    let configured_advertise = config.advertise_host.trim().to_string();
    let allow_non_tailscale = config.allow_non_tailscale_for_tests;
    let agent_spool = config.agent_spool.clone();
    let admin_token = generate_random_token(32)?;
    let admin_token_for_state = admin_token.clone();

    let thread_handle = std::thread::Builder::new()
        .name("mergeon-remote-host".to_string())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(err) => {
                    let _ =
                        ready_tx.send(Err(anyhow!("Failed to build host Tokio runtime: {err}")));
                    return;
                }
            };

            rt.block_on(async move {
                let listener = match TcpListener::bind(bind_addr).await {
                    Ok(listener) => listener,
                    Err(err) => {
                        let _ = ready_tx
                            .send(Err(anyhow!("Failed to bind host on {bind_addr}: {err}")));
                        return;
                    }
                };
                let bound_addr = match listener.local_addr() {
                    Ok(addr) => addr,
                    Err(err) => {
                        let _ = ready_tx
                            .send(Err(anyhow!("Failed to read bound socket address: {err}")));
                        return;
                    }
                };

                let advertise_host = if configured_advertise.is_empty() {
                    if bound_addr.ip().is_unspecified() {
                        "127.0.0.1".to_string()
                    } else {
                        bound_addr.ip().to_string()
                    }
                } else {
                    configured_advertise
                };

                let watchers = RepoWatcherHub::new(tokio::runtime::Handle::current(), agent_spool);
                let (shutdown_broadcast, _) = broadcast::channel::<()>(16);
                let state = Arc::new(ServerState {
                    host_id,
                    label,
                    bound_addr,
                    advertise_host,
                    admin_token: admin_token_for_state,
                    catalog,
                    auth,
                    pair_rate_limiter: PairRateLimiter::new(),
                    watchers,
                    allow_non_tailscale_for_tests: allow_non_tailscale,
                    shutdown_broadcast,
                });

                let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();
                if ready_tx
                    .send(Ok((bound_addr, Arc::clone(&state), shutdown_tx)))
                    .is_err()
                {
                    return;
                }

                loop {
                    tokio::select! {
                        _ = &mut shutdown_rx => {
                            break;
                        }
                        accepted = listener.accept() => {
                            let (stream, peer_addr) = match accepted {
                                Ok(pair) => pair,
                                Err(err) => {
                                    log::warn!("Remote Watch accept error: {err}");
                                    continue;
                                }
                            };

                            let conn_state = Arc::clone(&state);
                            tokio::spawn(async move {
                                let io = TokioIo::new(stream);
                                let service = service_fn(move |req| {
                                    let st = Arc::clone(&conn_state);
                                    async move {
                                        Ok::<Response<ResponseBody>, Infallible>(
                                            handle_request(st, peer_addr, req).await,
                                        )
                                    }
                                });

                                if let Err(err) = http1::Builder::new()
                                    .keep_alive(true)
                                    .serve_connection(io, service)
                                    .await
                                {
                                    log::debug!("HTTP connection from {peer_addr} closed: {err}");
                                }
                            });
                        }
                    }
                }

                state.watchers.shutdown_all();
            });
        })
        .map_err(|e| anyhow!("Failed to spawn Remote Watch host thread: {e}"))?;

    let (bound_addr, state, shutdown_tx) = ready_rx
        .recv()
        .map_err(|_| anyhow!("Remote Watch host thread terminated before startup completed"))??;

    let advertise_host = state.advertise_host.clone();
    let runtime_file = if !config.state_dir.as_os_str().is_empty() {
        let path = config.state_dir.join(RUNTIME_FILE_NAME);
        let info = RuntimeInfo {
            pid: std::process::id(),
            bind_addr: bound_addr.to_string(),
            advertise_host: advertise_host.clone(),
            host_id: state.host_id.clone(),
            label: state.label.clone(),
            admin_token,
        };
        write_runtime_info(&path, &info)?;
        Some(path)
    } else {
        None
    };

    Ok(RemoteHostHandle {
        bound_addr,
        advertise_host,
        runtime_file,
        state,
        shutdown_tx: Mutex::new(Some(shutdown_tx)),
        thread_handle: Mutex::new(Some(thread_handle)),
    })
}

fn write_runtime_info(path: &std::path::Path, info: &RuntimeInfo) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(info)?;
    let tmp = path.with_extension("json.tmp");
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(&bytes)?;
        f.sync_all()?;
    }
    #[cfg(not(unix))]
    {
        std::fs::write(&tmp, &bytes)?;
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

async fn handle_request(
    state: Arc<ServerState>,
    peer_addr: SocketAddr,
    req: Request<Incoming>,
) -> Response<ResponseBody> {
    if !state.allow_non_tailscale_for_tests && !is_allowed_peer_ip(peer_addr.ip()) {
        return error_response(
            StatusCode::FORBIDDEN,
            "TAILSCALE_ONLY",
            format!(
                "Peer IP {} is outside Tailscale/loopback range",
                peer_addr.ip()
            ),
        );
    }

    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let segments: Vec<&str> = path.split('/').collect();

    match (method, segments.as_slice()) {
        (Method::GET, ["", "v1", "health"]) => handle_health(&state),
        (Method::GET, ["", "v1", "admin", "status"]) => {
            handle_admin_status(&state, peer_addr, &req)
        }
        (Method::POST, ["", "v1", "admin", "pair"]) => {
            handle_admin_pair(state, peer_addr, req).await
        }
        (Method::POST, ["", "v1", "admin", "revoke"]) => {
            handle_admin_revoke(state, peer_addr, req).await
        }
        (Method::POST, ["", "v1", "auth", "pair"]) => handle_pair(state, peer_addr, req).await,
        (Method::POST, ["", "v1", "auth", "renew"]) => handle_renew(state, req).await,
        (Method::POST, ["", "v1", "auth", "stream-ticket"]) => {
            handle_stream_ticket(state, req).await
        }
        (Method::GET, ["", "v1", "repos"]) => handle_list_repos(state, req).await,
        (Method::POST, ["", "v1", "repos", "browse"]) => handle_browse_path(state, req).await,
        (Method::GET, ["", "v1", "repos", repo_id, "snapshot"]) => {
            handle_snapshot(state, req, percent_decode(repo_id)).await
        }
        (Method::GET, ["", "v1", "repos", repo_id, "commits", sha, "files"]) => {
            handle_commit_files(state, req, percent_decode(repo_id), percent_decode(sha)).await
        }
        (Method::POST, ["", "v1", "repos", repo_id, "diff"]) => {
            handle_diff(state, req, percent_decode(repo_id)).await
        }
        (Method::POST, ["", "v1", "repos", repo_id, "worktree", "working-tree"]) => {
            handle_worktree_working_tree(state, req, percent_decode(repo_id)).await
        }
        (Method::POST, ["", "v1", "repos", repo_id, "branch-diff"]) => {
            handle_branch_net_diff(state, req, percent_decode(repo_id)).await
        }
        (Method::GET, ["", "v1", "repos", repo_id, "events"]) => {
            handle_events(state, req, percent_decode(repo_id)).await
        }
        _ => error_response(StatusCode::NOT_FOUND, "NOT_FOUND", "Endpoint not found"),
    }
}

fn verify_local_admin(
    state: &ServerState,
    peer_addr: SocketAddr,
    req: &Request<Incoming>,
) -> Result<(), BoxedResponse> {
    let is_local_peer = peer_addr.ip().is_loopback() || peer_addr.ip() == state.bound_addr.ip();
    if !is_local_peer {
        return Err(Box::new(error_response(
            StatusCode::FORBIDDEN,
            "LOCAL_ADMIN_ONLY",
            "Admin endpoints are restricted to the local host",
        )));
    }
    let provided = req
        .headers()
        .get(ADMIN_TOKEN_HEADER)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    if !constant_time_eq(provided.as_bytes(), state.admin_token.as_bytes()) {
        return Err(Box::new(error_response(
            StatusCode::UNAUTHORIZED,
            "INVALID_ADMIN_TOKEN",
            "Invalid or missing local admin token",
        )));
    }
    Ok(())
}

fn handle_admin_status(
    state: &ServerState,
    peer_addr: SocketAddr,
    req: &Request<Incoming>,
) -> Response<ResponseBody> {
    if let Err(resp) = verify_local_admin(state, peer_addr, req) {
        return *resp;
    }
    let exposure_mode = state.catalog.exposure_mode();
    let allows_browse = exposure_mode.allows_browse();
    json_response(
        StatusCode::OK,
        &AdminStatusResponse {
            pid: std::process::id(),
            host_id: state.host_id.clone(),
            label: state.label.clone(),
            bind_addr: state.bound_addr.to_string(),
            advertise_host: state.advertise_host.clone(),
            exposure_mode,
            allows_browse,
            sessions: state.auth.list_sessions(),
        },
    )
}

async fn handle_admin_pair(
    state: Arc<ServerState>,
    peer_addr: SocketAddr,
    req: Request<Incoming>,
) -> Response<ResponseBody> {
    if let Err(resp) = verify_local_admin(&state, peer_addr, &req) {
        return *resp;
    }
    let body: AdminPairRequest = match read_json_body(req).await {
        Ok(b) => b,
        Err(resp) => return *resp,
    };
    let ttl = body.ttl_secs.clamp(30, 86_400);
    match state.auth.create_pairing_code(ttl, None) {
        Ok((_grant_id, code, expires_at)) => {
            let uri = PairingUri {
                scheme: "http".to_string(),
                host: state.advertise_host.clone(),
                port: state.bound_addr.port(),
                code: code.clone(),
                host_id: state.host_id.clone(),
                host_label: state.label.clone(),
            };
            json_response(
                StatusCode::OK,
                &AdminPairResponse {
                    pairing_uri: uri.to_uri_string(),
                    code,
                    expires_at,
                },
            )
        }
        Err(err) => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "PAIR_ERROR",
            err.to_string(),
        ),
    }
}

async fn handle_admin_revoke(
    state: Arc<ServerState>,
    peer_addr: SocketAddr,
    req: Request<Incoming>,
) -> Response<ResponseBody> {
    if let Err(resp) = verify_local_admin(&state, peer_addr, &req) {
        return *resp;
    }
    let body: AdminRevokeRequest = match read_json_body(req).await {
        Ok(b) => b,
        Err(resp) => return *resp,
    };
    match state.auth.revoke_session(&body.session_id) {
        Ok(revoked) => json_response(StatusCode::OK, &AdminRevokeResponse { revoked }),
        Err(err) => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "REVOKE_ERROR",
            err.to_string(),
        ),
    }
}

fn handle_health(state: &ServerState) -> Response<ResponseBody> {
    let exposure_mode = state.catalog.exposure_mode();
    let allows_browse = exposure_mode.allows_browse();
    json_response(
        StatusCode::OK,
        &HostInfoResponse {
            protocol_version: PROTOCOL_VERSION,
            host_id: state.host_id.clone(),
            label: state.label.clone(),
            exposure_mode,
            allows_browse,
        },
    )
}

async fn handle_pair(
    state: Arc<ServerState>,
    peer_addr: SocketAddr,
    req: Request<Incoming>,
) -> Response<ResponseBody> {
    let now = now_unix_secs();
    let peer_ip = peer_addr.ip();
    if let Err(retry_after) = state.pair_rate_limiter.check(peer_ip, now) {
        let mut resp = error_response(
            StatusCode::TOO_MANY_REQUESTS,
            "RATE_LIMITED",
            "Too many failed pairing attempts. Please try again later.",
        );
        if let Ok(value) = HeaderValue::from_str(&retry_after.to_string()) {
            resp.headers_mut().insert(header::RETRY_AFTER, value);
        }
        return resp;
    }

    let path_and_query = request_path_and_query(&req);
    let Some(dpop_header) = header_str(&req, "DPoP").map(str::to_string) else {
        state.pair_rate_limiter.record_failure(peer_ip, now);
        return error_response(
            StatusCode::UNAUTHORIZED,
            "MISSING_DPOP",
            "Missing DPoP header",
        );
    };

    let verified = match verify_dpop_proof(
        &dpop_header,
        "POST",
        &path_and_query,
        None,
        None,
        now,
        state.auth.replay_guard(),
    ) {
        Ok(v) => v,
        Err(err) => {
            state.pair_rate_limiter.record_failure(peer_ip, now);
            return error_response(
                StatusCode::UNAUTHORIZED,
                "INVALID_DPOP",
                format!("Invalid DPoP proof: {err}"),
            );
        }
    };

    let payload: PairExchangeRequest = match read_json_body(req).await {
        Ok(body) => body,
        Err(resp) => {
            state.pair_rate_limiter.record_failure(peer_ip, now);
            return *resp;
        }
    };

    let issued = match state.auth.exchange_pairing_code(
        &payload.code,
        &payload.client_label,
        &verified.thumbprint,
        now,
    ) {
        Ok(session) => session,
        Err(err) => {
            state.pair_rate_limiter.record_failure(peer_ip, now);
            return error_response(
                StatusCode::UNAUTHORIZED,
                "INVALID_PAIR_CODE",
                err.to_string(),
            );
        }
    };

    state.pair_rate_limiter.record_success(peer_ip);
    let allows_browse = state.catalog.exposure_mode().allows_browse();
    json_response(
        StatusCode::OK,
        &PairExchangeResponse {
            session_id: issued.session_id,
            access_token: issued.access_token,
            access_token_expires_at: issued.access_token_expires_at,
            session_expires_at: issued.session_expires_at,
            host_id: state.host_id.clone(),
            host_label: state.label.clone(),
            scopes: issued.scopes,
            allows_browse,
        },
    )
}

async fn handle_renew(state: Arc<ServerState>, req: Request<Incoming>) -> Response<ResponseBody> {
    let path_and_query = request_path_and_query(&req);
    let Some(token) = extract_dpop_bearer_token(&req) else {
        return error_response(
            StatusCode::UNAUTHORIZED,
            "MISSING_TOKEN",
            "Missing Authorization: DPoP <token> header",
        );
    };
    let Some(dpop_header) = header_str(&req, "DPoP").map(str::to_string) else {
        return error_response(
            StatusCode::UNAUTHORIZED,
            "MISSING_DPOP",
            "Missing DPoP header",
        );
    };

    let now = now_unix_secs();
    let (session_id, expected_thumbprint) = match state
        .auth
        .lookup_session_thumbprint_for_renewal(&token, now)
    {
        Ok(pair) => pair,
        Err(err) => {
            return error_response(StatusCode::UNAUTHORIZED, "INVALID_SESSION", err.to_string());
        }
    };

    let verified = match verify_dpop_proof(
        &dpop_header,
        "POST",
        &path_and_query,
        Some(&token),
        Some(&expected_thumbprint),
        now,
        state.auth.replay_guard(),
    ) {
        Ok(v) => v,
        Err(err) => {
            return error_response(
                StatusCode::UNAUTHORIZED,
                "INVALID_DPOP",
                format!("Invalid DPoP proof: {err}"),
            );
        }
    };

    match state
        .auth
        .renew_session(&session_id, &verified.thumbprint, now)
    {
        Ok(renewed) => json_response(StatusCode::OK, &renewed),
        Err(err) => error_response(StatusCode::UNAUTHORIZED, "RENEW_FAILED", err.to_string()),
    }
}

async fn handle_stream_ticket(
    state: Arc<ServerState>,
    req: Request<Incoming>,
) -> Response<ResponseBody> {
    let session = match authenticate_request(&state, &req, ObserveScope::RepoObserve) {
        Ok(session) => session,
        Err(resp) => return *resp,
    };

    let query_repo_id = query_param(&req, "repoId").or_else(|| query_param(&req, "repo_id"));
    let body_bytes = match read_limited_body(req).await {
        Ok(bytes) => bytes,
        Err(resp) => return *resp,
    };

    let repo_id = if !body_bytes.is_empty() {
        match serde_json::from_slice::<StreamTicketRequest>(&body_bytes) {
            Ok(parsed) => parsed.repo_id,
            Err(err) => {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    "INVALID_JSON",
                    format!("Invalid JSON payload: {err}"),
                );
            }
        }
    } else if let Some(id) = query_repo_id {
        id
    } else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "MISSING_REPO_ID",
            "Missing repoId in request body or query",
        );
    };

    if state.catalog.resolve_repo_path(&repo_id).is_none() {
        return error_response(
            StatusCode::NOT_FOUND,
            "REPO_NOT_FOUND",
            "Repository not found in host catalog",
        );
    }

    match state
        .auth
        .issue_stream_ticket(&session.session_id, &repo_id, now_unix_secs())
    {
        Ok(ticket) => json_response(StatusCode::OK, &ticket),
        Err(err) => error_response(StatusCode::UNAUTHORIZED, "TICKET_FAILED", err.to_string()),
    }
}

async fn handle_list_repos(
    state: Arc<ServerState>,
    req: Request<Incoming>,
) -> Response<ResponseBody> {
    if let Err(resp) = authenticate_request(&state, &req, ObserveScope::RepoCatalog) {
        return *resp;
    }

    let st = Arc::clone(&state);
    let repos = match tokio::task::spawn_blocking(move || st.catalog.list_repos()).await {
        Ok(repos) => repos,
        Err(err) => {
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "CATALOG_FAILED",
                format!("Failed to list repositories: {err}"),
            );
        }
    };

    let exposure_mode = state.catalog.exposure_mode();
    let allows_browse = exposure_mode.allows_browse();
    json_response(
        StatusCode::OK,
        &RepoListResponse {
            host_id: state.host_id.clone(),
            host_label: state.label.clone(),
            exposure_mode,
            allows_browse,
            repos,
        },
    )
}

async fn handle_browse_path(
    state: Arc<ServerState>,
    req: Request<Incoming>,
) -> Response<ResponseBody> {
    if let Err(resp) = authenticate_request(&state, &req, ObserveScope::RepoCatalog) {
        return *resp;
    }

    if !state.catalog.exposure_mode().allows_browse() {
        return error_response(
            StatusCode::FORBIDDEN,
            "BROWSE_DISABLED",
            "Host exposure mode does not permit browsing arbitrary repository paths",
        );
    }

    let payload: BrowsePathRequest = match read_json_body(req).await {
        Ok(body) => body,
        Err(resp) => return *resp,
    };

    let st = Arc::clone(&state);
    let path_str = payload.path;
    match tokio::task::spawn_blocking(move || st.catalog.browse_path(&path_str)).await {
        Ok(Ok(repo)) => json_response(StatusCode::OK, &BrowsePathResponse { repo }),
        Ok(Err(err)) => error_response(StatusCode::BAD_REQUEST, "BROWSE_FAILED", err.to_string()),
        Err(err) => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "BROWSE_FAILED",
            err.to_string(),
        ),
    }
}

async fn handle_snapshot(
    state: Arc<ServerState>,
    req: Request<Incoming>,
    repo_id: String,
) -> Response<ResponseBody> {
    if let Err(resp) = authenticate_request(&state, &req, ObserveScope::RepoObserve) {
        return *resp;
    }

    let limit = query_param(&req, "limit")
        .and_then(|s| s.parse::<u32>().ok())
        .map(|n| n.clamp(1, MAX_SNAPSHOT_LIMIT))
        .unwrap_or(DEFAULT_OBSERVE_COMMIT_LIMIT);

    let Some(repo_path) = state.catalog.resolve_repo_path(&repo_id) else {
        return error_response(
            StatusCode::NOT_FOUND,
            "REPO_NOT_FOUND",
            "Repository not found",
        );
    };

    let agent_spool = state.watchers.agent_spool().map(Path::to_path_buf);
    let read = move || {
        read_local_snapshot(&repo_path, limit).map(|mut snapshot| {
            attach_agents(&mut snapshot, agent_spool.as_deref(), &repo_path);
            snapshot
        })
    };
    match tokio::task::spawn_blocking(read).await {
        Ok(Ok(snapshot)) => json_response(StatusCode::OK, &snapshot),
        Ok(Err(err)) => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "SNAPSHOT_FAILED",
            err.to_string(),
        ),
        Err(err) => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "SNAPSHOT_FAILED",
            err.to_string(),
        ),
    }
}

fn is_valid_commit_sha(sha: &str) -> bool {
    (4..=64).contains(&sha.len()) && sha.bytes().all(|b| b.is_ascii_hexdigit())
}

async fn handle_commit_files(
    state: Arc<ServerState>,
    req: Request<Incoming>,
    repo_id: String,
    sha: String,
) -> Response<ResponseBody> {
    if let Err(resp) = authenticate_request(&state, &req, ObserveScope::RepoObserve) {
        return *resp;
    }

    let sha = sha.trim().to_string();
    if !is_valid_commit_sha(&sha) {
        return error_response(
            StatusCode::BAD_REQUEST,
            "INVALID_COMMIT_SHA",
            "Invalid commit hash",
        );
    }

    let Some(repo_path) = state.catalog.resolve_repo_path(&repo_id) else {
        return error_response(
            StatusCode::NOT_FOUND,
            "REPO_NOT_FOUND",
            "Repository not found",
        );
    };

    match tokio::task::spawn_blocking(move || LocalObserveSource::new(repo_path).commit_files(&sha))
        .await
    {
        Ok(Ok(files)) => json_response(StatusCode::OK, &CommitFilesResponse { files }),
        Ok(Err(err)) => error_response(
            StatusCode::BAD_REQUEST,
            "COMMIT_FILES_FAILED",
            err.to_string(),
        ),
        Err(err) => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "COMMIT_FILES_FAILED",
            err.to_string(),
        ),
    }
}

async fn handle_diff(
    state: Arc<ServerState>,
    req: Request<Incoming>,
    repo_id: String,
) -> Response<ResponseBody> {
    if let Err(resp) = authenticate_request(&state, &req, ObserveScope::RepoDiff) {
        return *resp;
    }

    let Some(repo_path) = state.catalog.resolve_repo_path(&repo_id) else {
        return error_response(
            StatusCode::NOT_FOUND,
            "REPO_NOT_FOUND",
            "Repository not found",
        );
    };

    let mut diff_req: DiffRequest = match read_json_body(req).await {
        Ok(body) => body,
        Err(resp) => return *resp,
    };

    if let ObserveDiffTarget::CommitFile { commit_hash, .. } = &mut diff_req.target {
        let trimmed = commit_hash.trim().to_string();
        if !is_valid_commit_sha(&trimmed) {
            return error_response(
                StatusCode::BAD_REQUEST,
                "INVALID_COMMIT_SHA",
                "Invalid commit hash",
            );
        }
        *commit_hash = trimmed;
    } else if let ObserveDiffTarget::BranchNetFile { base_ref, .. } = &mut diff_req.target {
        let trimmed = base_ref.trim().to_string();
        if !is_valid_base_ref(&trimmed) {
            return error_response(
                StatusCode::BAD_REQUEST,
                "INVALID_BASE_REF",
                "Invalid base branch reference",
            );
        }
        *base_ref = trimmed;
    }

    match tokio::task::spawn_blocking(move || {
        LocalObserveSource::new(repo_path).file_diff(&diff_req.target, &diff_req.options)
    })
    .await
    {
        Ok(Ok(payload)) => json_response(StatusCode::OK, &payload),
        Ok(Err(err)) => error_response(StatusCode::BAD_REQUEST, "DIFF_FAILED", err.to_string()),
        Err(err) => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "DIFF_FAILED",
            err.to_string(),
        ),
    }
}

fn is_valid_base_ref(base_ref: &str) -> bool {
    !base_ref.is_empty()
        && base_ref.len() <= 128
        && !base_ref.starts_with('-')
        && !base_ref.contains("..")
        && !base_ref.contains("@{")
        && !base_ref
            .chars()
            .any(|c| c.is_control() || c.is_whitespace())
}

async fn handle_worktree_working_tree(
    state: Arc<ServerState>,
    req: Request<Incoming>,
    repo_id: String,
) -> Response<ResponseBody> {
    if let Err(resp) = authenticate_request(&state, &req, ObserveScope::RepoObserve) {
        return *resp;
    }

    let Some(repo_path) = state.catalog.resolve_repo_path(&repo_id) else {
        return error_response(
            StatusCode::NOT_FOUND,
            "REPO_NOT_FOUND",
            "Repository not found",
        );
    };

    let wt_req: mergeon_remote_protocol::WorktreeWorkingTreeRequest =
        match read_json_body(req).await {
            Ok(body) => body,
            Err(resp) => return *resp,
        };
    let worktree = wt_req.worktree.trim().to_string();
    if worktree.is_empty() {
        return error_response(
            StatusCode::BAD_REQUEST,
            "INVALID_WORKTREE",
            "Worktree path is required",
        );
    }

    match tokio::task::spawn_blocking(move || {
        LocalObserveSource::new(repo_path).worktree_working_tree(&worktree)
    })
    .await
    {
        Ok(Ok(snapshot)) => json_response(StatusCode::OK, &snapshot),
        Ok(Err(err)) => error_response(
            StatusCode::BAD_REQUEST,
            "WORKTREE_INSPECT_FAILED",
            err.to_string(),
        ),
        Err(err) => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "WORKTREE_INSPECT_FAILED",
            err.to_string(),
        ),
    }
}

async fn handle_branch_net_diff(
    state: Arc<ServerState>,
    req: Request<Incoming>,
    repo_id: String,
) -> Response<ResponseBody> {
    if let Err(resp) = authenticate_request(&state, &req, ObserveScope::RepoObserve) {
        return *resp;
    }

    let Some(repo_path) = state.catalog.resolve_repo_path(&repo_id) else {
        return error_response(
            StatusCode::NOT_FOUND,
            "REPO_NOT_FOUND",
            "Repository not found",
        );
    };

    let diff_req: mergeon_remote_protocol::BranchNetDiffRequest = match read_json_body(req).await {
        Ok(body) => body,
        Err(resp) => return *resp,
    };
    let base_ref = match diff_req.base_ref {
        Some(raw) => {
            let trimmed = raw.trim().to_string();
            if !is_valid_base_ref(&trimmed) {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    "INVALID_BASE_REF",
                    "Invalid base branch reference",
                );
            }
            Some(trimmed)
        }
        None => None,
    };
    let worktree = diff_req
        .worktree
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    match tokio::task::spawn_blocking(move || {
        LocalObserveSource::new(repo_path).branch_net_diff(base_ref.as_deref(), worktree.as_deref())
    })
    .await
    {
        Ok(Ok(summary)) => json_response(StatusCode::OK, &summary),
        Ok(Err(err)) => error_response(
            StatusCode::BAD_REQUEST,
            "BRANCH_DIFF_FAILED",
            err.to_string(),
        ),
        Err(err) => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "BRANCH_DIFF_FAILED",
            err.to_string(),
        ),
    }
}

async fn handle_events(
    state: Arc<ServerState>,
    req: Request<Incoming>,
    repo_id: String,
) -> Response<ResponseBody> {
    let Some(ticket) = query_param(&req, "ticket") else {
        return error_response(
            StatusCode::UNAUTHORIZED,
            "MISSING_TICKET",
            "Missing stream ticket query parameter",
        );
    };

    if let Err(err) = state
        .auth
        .consume_stream_ticket(&ticket, &repo_id, now_unix_secs())
    {
        return error_response(StatusCode::UNAUTHORIZED, "INVALID_TICKET", err.to_string());
    }

    let Some(repo_path) = state.catalog.resolve_repo_path(&repo_id) else {
        return error_response(
            StatusCode::NOT_FOUND,
            "REPO_NOT_FOUND",
            "Repository not found",
        );
    };

    let (initial_envelope, mut subscription) =
        match state.watchers.subscribe(repo_id, repo_path).await {
            Ok(pair) => pair,
            Err(err) => {
                return error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "WATCH_START_FAILED",
                    format!("Failed to start live observer: {err}"),
                );
            }
        };

    let (chunk_tx, chunk_rx) = mpsc::channel::<Bytes>(32);
    let mut shutdown_rx = state.shutdown_broadcast.subscribe();

    tokio::spawn(async move {
        if let Ok(first_frame) = format_sse_envelope(&initial_envelope)
            && chunk_tx.send(first_frame).await.is_err()
        {
            return;
        }

        loop {
            tokio::select! {
                _ = shutdown_rx.recv() => {
                    break;
                }
                _ = chunk_tx.closed() => {
                    break;
                }
                received = subscription.recv() => {
                    match received {
                        Ok(envelope) => {
                            if let Ok(frame) = format_sse_envelope(&envelope)
                                && chunk_tx.send(frame).await.is_err()
                            {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            if let Ok(fresh) = subscription.fresh_snapshot_envelope().await
                                && let Ok(frame) = format_sse_envelope(&fresh)
                                && chunk_tx.send(frame).await.is_err()
                            {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Closed) => {
                            break;
                        }
                    }
                }
            }
        }
        // `subscription` drops here, decrementing ref-count and stopping idle watcher.
    });

    let stream = ReceiverFrameStream { rx: chunk_rx };
    let body = StreamBody::new(stream).boxed();

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-cache")
        .header(header::CONNECTION, "keep-alive")
        .header("X-Accel-Buffering", "no")
        .body(body)
        .expect("static SSE response headers must build")
}

fn format_sse_envelope(envelope: &SseEnvelope) -> Result<Bytes> {
    let json = serde_json::to_string(envelope)?;
    Ok(Bytes::from(format!(
        "id: {}\ndata: {}\n\n",
        envelope.id, json
    )))
}

struct ReceiverFrameStream {
    rx: mpsc::Receiver<Bytes>,
}

impl Stream for ReceiverFrameStream {
    type Item = Result<Frame<Bytes>, Infallible>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match self.rx.poll_recv(cx) {
            Poll::Ready(Some(bytes)) => Poll::Ready(Some(Ok(Frame::data(bytes)))),
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }
}

fn authenticate_request(
    state: &ServerState,
    req: &Request<Incoming>,
    scope: ObserveScope,
) -> Result<VerifiedSession, BoxedResponse> {
    let Some(token) = extract_dpop_bearer_token(req) else {
        return Err(Box::new(error_response(
            StatusCode::UNAUTHORIZED,
            "MISSING_TOKEN",
            "Missing Authorization: DPoP <token> header",
        )));
    };

    let Some(dpop_header) = header_str(req, "DPoP") else {
        return Err(Box::new(error_response(
            StatusCode::UNAUTHORIZED,
            "MISSING_DPOP",
            "Missing DPoP header",
        )));
    };

    let now = now_unix_secs();
    let session = state
        .auth
        .verify_access_token(&token, scope, now)
        .map_err(|err| {
            Box::new(error_response(
                StatusCode::UNAUTHORIZED,
                "INVALID_TOKEN",
                err.to_string(),
            ))
        })?;

    let path_and_query = request_path_and_query(req);
    verify_dpop_proof(
        dpop_header,
        req.method().as_str(),
        &path_and_query,
        Some(&token),
        Some(&session.proof_key_thumbprint),
        now,
        state.auth.replay_guard(),
    )
    .map_err(|err| {
        Box::new(error_response(
            StatusCode::UNAUTHORIZED,
            "INVALID_DPOP",
            format!("Invalid DPoP proof: {err}"),
        ))
    })?;

    Ok(session)
}

fn extract_dpop_bearer_token(req: &Request<Incoming>) -> Option<String> {
    let auth = req.headers().get(header::AUTHORIZATION)?.to_str().ok()?;
    let trimmed = auth.trim();
    let (scheme, token) = trimmed.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("DPoP") {
        return None;
    }
    let token = token.trim();
    (!token.is_empty()).then(|| token.to_string())
}

fn header_str<'a>(req: &'a Request<Incoming>, name: &str) -> Option<&'a str> {
    req.headers().get(name)?.to_str().ok()
}

fn request_path_and_query(req: &Request<Incoming>) -> String {
    req.uri()
        .path_and_query()
        .map(|pq| pq.as_str().to_string())
        .unwrap_or_else(|| req.uri().path().to_string())
}

fn query_param(req: &Request<Incoming>, key: &str) -> Option<String> {
    let query = req.uri().query()?;
    url::form_urlencoded::parse(query.as_bytes())
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.into_owned())
}

fn percent_decode(segment: &str) -> String {
    url::form_urlencoded::parse(format!("v={segment}").as_bytes())
        .next()
        .map(|(_, v)| v.into_owned())
        .unwrap_or_else(|| segment.to_string())
}

async fn read_limited_body(req: Request<Incoming>) -> Result<Bytes, BoxedResponse> {
    let mut body = req.into_body();
    let mut collected = Vec::new();
    while let Some(frame_res) = body.frame().await {
        let frame = frame_res.map_err(|err| {
            Box::new(error_response(
                StatusCode::BAD_REQUEST,
                "BODY_READ_ERROR",
                format!("Failed to read request body: {err}"),
            ))
        })?;
        if let Ok(data) = frame.into_data() {
            if collected.len().saturating_add(data.len()) > MAX_REQUEST_BODY_BYTES {
                return Err(Box::new(error_response(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "BODY_TOO_LARGE",
                    "Request payload exceeds 1 MiB limit",
                )));
            }
            collected.extend_from_slice(&data);
        }
    }
    Ok(Bytes::from(collected))
}

async fn read_json_body<T: DeserializeOwned>(req: Request<Incoming>) -> Result<T, BoxedResponse> {
    let bytes = read_limited_body(req).await?;
    serde_json::from_slice::<T>(&bytes).map_err(|err| {
        Box::new(error_response(
            StatusCode::BAD_REQUEST,
            "INVALID_JSON",
            format!("Invalid JSON payload: {err}"),
        ))
    })
}

fn json_response<T: Serialize>(status: StatusCode, value: &T) -> Response<ResponseBody> {
    let bytes = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
    let mut resp = Response::new(Full::new(Bytes::from(bytes)).boxed());
    *resp.status_mut() = status;
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    resp
}

fn error_response(
    status: StatusCode,
    code: &str,
    message: impl Into<String>,
) -> Response<ResponseBody> {
    json_response(
        status,
        &ApiErrorResponse {
            code: code.to_string(),
            error: message.into(),
        },
    )
}

/// Validates that a bind address is permitted (loopback or Tailscale IP, unless
/// explicitly overridden for tests).
pub fn validate_bind_addr(addr: SocketAddr, allow_non_tailscale: bool) -> Result<()> {
    if allow_non_tailscale || is_allowed_peer_ip(addr.ip()) {
        Ok(())
    } else {
        bail!(
            "Refusing to bind Remote Watch host to non-Tailscale/non-loopback address {}",
            addr.ip()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr};
    use std::process::Command;

    use mergeon_git_query::DiffOptions;
    use mergeon_remote_protocol::{ClientIdentityKey, sign_dpop_proof};

    use crate::auth::PAIR_MAX_FAILURES_PER_IP;

    fn init_demo_repo(dir: &std::path::Path) -> String {
        std::fs::create_dir_all(dir).unwrap();
        let run = |args: &[&str]| {
            let output = Command::new("git")
                .current_dir(dir)
                .args(args)
                .env("GIT_AUTHOR_NAME", "Test User")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_NAME", "Test User")
                .env("GIT_COMMITTER_EMAIL", "test@example.com")
                .output()
                .expect("git must run");
            assert!(
                output.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8_lossy(&output.stdout).trim().to_string()
        };
        run(&["init", "-b", "main"]);
        std::fs::write(dir.join("hello.txt"), "hello\n").unwrap();
        run(&["add", "--", "hello.txt"]);
        run(&["commit", "-m", "initial"]);
        run(&["rev-parse", "HEAD"])
    }

    fn test_http_agent() -> ureq::Agent {
        ureq::Agent::config_builder()
            .http_status_as_error(false)
            .build()
            .into()
    }

    fn read_json_resp<T: DeserializeOwned>(resp: &mut ureq::http::Response<ureq::Body>) -> T {
        let bytes = resp.body_mut().read_to_vec().unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[test]
    fn commit_sha_validation_accepts_hex_and_rejects_flags_or_non_hex() {
        assert!(is_valid_commit_sha("abcd"));
        assert!(is_valid_commit_sha(
            "0123456789abcdef0123456789abcdef01234567"
        ));
        assert!(is_valid_commit_sha("ABCDEF1234567890"));
        assert!(!is_valid_commit_sha("abc"));
        assert!(!is_valid_commit_sha("HEAD"));
        assert!(!is_valid_commit_sha("--output=/tmp/x"));
        assert!(!is_valid_commit_sha("-evil"));
        assert!(!is_valid_commit_sha(&"a".repeat(65)));
    }

    #[test]
    fn pair_endpoint_rate_limits_repeated_failures_with_429_and_retry_after() {
        let tmp = tempfile::tempdir().unwrap();
        let host = start_host(HostConfig {
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            advertise_host: "127.0.0.1".to_string(),
            host_id: "host-rate-limit".to_string(),
            label: "Rate Limit Test".to_string(),
            exposure_mode: ExposureMode::RootDirectories {
                roots: vec![tmp.path().to_string_lossy().to_string()],
                max_depth: 1,
            },
            state_dir: tmp.path().join("state"),
            mergeon_settings_path: None,
            allow_non_tailscale_for_tests: false,
            agent_spool: None,
        })
        .unwrap();

        let agent = test_http_agent();
        let key = ClientIdentityKey::generate().unwrap();
        let url = format!("http://{}/v1/auth/pair", host.bound_addr());
        let bad_payload = serde_json::to_vec(&PairExchangeRequest {
            code: "ZZZZ-ZZZZ".to_string(),
            client_label: "Brute".to_string(),
        })
        .unwrap();

        for _ in 0..PAIR_MAX_FAILURES_PER_IP {
            let proof =
                sign_dpop_proof(&key, "POST", "/v1/auth/pair", None, now_unix_secs()).unwrap();
            let mut resp = agent
                .post(&url)
                .header("Content-Type", "application/json")
                .header("DPoP", &proof)
                .send(bad_payload.as_slice())
                .unwrap();
            assert_eq!(resp.status(), 401);
            let err: ApiErrorResponse = read_json_resp(&mut resp);
            assert_eq!(err.code, "INVALID_PAIR_CODE");
        }

        let proof = sign_dpop_proof(&key, "POST", "/v1/auth/pair", None, now_unix_secs()).unwrap();
        let mut throttled = agent
            .post(&url)
            .header("Content-Type", "application/json")
            .header("DPoP", &proof)
            .send(bad_payload.as_slice())
            .unwrap();
        assert_eq!(throttled.status(), 429);
        let retry_after = throttled
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok())
            .expect("Retry-After header must be present and numeric");
        assert!(retry_after >= 1);
        let err: ApiErrorResponse = read_json_resp(&mut throttled);
        assert_eq!(err.code, "RATE_LIMITED");
    }

    #[test]
    fn diff_and_commit_files_reject_invalid_commit_sha_with_400() {
        let tmp = tempfile::tempdir().unwrap();
        let roots = tmp.path().join("roots");
        let repo_dir = roots.join("demo");
        let valid_sha = init_demo_repo(&repo_dir);

        let host = start_host(HostConfig {
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            advertise_host: "127.0.0.1".to_string(),
            host_id: "host-sha-check".to_string(),
            label: "SHA Check Test".to_string(),
            exposure_mode: ExposureMode::RootDirectories {
                roots: vec![roots.to_string_lossy().to_string()],
                max_depth: 2,
            },
            state_dir: tmp.path().join("state"),
            mergeon_settings_path: None,
            allow_non_tailscale_for_tests: false,
            agent_spool: None,
        })
        .unwrap();

        let agent = test_http_agent();
        let key = ClientIdentityKey::generate().unwrap();
        let pairing = host.create_pairing_uri(300).unwrap();

        // Pair client
        let pair_proof =
            sign_dpop_proof(&key, "POST", "/v1/auth/pair", None, now_unix_secs()).unwrap();
        let pair_body = serde_json::to_vec(&PairExchangeRequest {
            code: pairing.code,
            client_label: "Test Client".to_string(),
        })
        .unwrap();
        let mut pair_http = agent
            .post(format!("http://{}/v1/auth/pair", host.bound_addr()))
            .header("Content-Type", "application/json")
            .header("DPoP", &pair_proof)
            .send(pair_body.as_slice())
            .unwrap();
        assert_eq!(pair_http.status(), 200);
        let pair_resp: PairExchangeResponse = read_json_resp(&mut pair_http);

        // List repos to get repo_id
        let repos_proof = sign_dpop_proof(
            &key,
            "GET",
            "/v1/repos",
            Some(&pair_resp.access_token),
            now_unix_secs(),
        )
        .unwrap();
        let mut repos_http = agent
            .get(format!("http://{}/v1/repos", host.bound_addr()))
            .header("Authorization", format!("DPoP {}", pair_resp.access_token))
            .header("DPoP", &repos_proof)
            .call()
            .unwrap();
        assert_eq!(repos_http.status(), 200);
        let repo_list: RepoListResponse = read_json_resp(&mut repos_http);
        let repo_id = &repo_list.repos[0].id;

        // Invalid commit_hash in POST /v1/repos/{id}/diff
        let diff_path = format!("/v1/repos/{repo_id}/diff");
        let pwned_file = tmp.path().join("pwned-by-diff");
        for bad_sha in [
            format!("--output={}", pwned_file.display()),
            "-evil".to_string(),
            "HEAD".to_string(),
            "abc".to_string(),
        ] {
            let proof = sign_dpop_proof(
                &key,
                "POST",
                &diff_path,
                Some(&pair_resp.access_token),
                now_unix_secs(),
            )
            .unwrap();
            let diff_body = serde_json::to_vec(&DiffRequest {
                target: ObserveDiffTarget::CommitFile {
                    commit_hash: bad_sha,
                    path: "hello.txt".to_string(),
                },
                options: DiffOptions::default(),
            })
            .unwrap();
            let mut resp = agent
                .post(format!("http://{}{diff_path}", host.bound_addr()))
                .header("Content-Type", "application/json")
                .header("Authorization", format!("DPoP {}", pair_resp.access_token))
                .header("DPoP", &proof)
                .send(diff_body.as_slice())
                .unwrap();
            assert_eq!(resp.status(), 400);
            let err: ApiErrorResponse = read_json_resp(&mut resp);
            assert_eq!(err.code, "INVALID_COMMIT_SHA");
        }
        assert!(!pwned_file.exists());

        // Invalid non-hex sha in GET /v1/repos/{id}/commits/{sha}/files
        for bad_sha in ["HEAD", "-evil", "zzzz"] {
            let files_path = format!("/v1/repos/{repo_id}/commits/{bad_sha}/files");
            let proof = sign_dpop_proof(
                &key,
                "GET",
                &files_path,
                Some(&pair_resp.access_token),
                now_unix_secs(),
            )
            .unwrap();
            let mut resp = agent
                .get(format!("http://{}{files_path}", host.bound_addr()))
                .header("Authorization", format!("DPoP {}", pair_resp.access_token))
                .header("DPoP", &proof)
                .call()
                .unwrap();
            assert_eq!(resp.status(), 400);
            let err: ApiErrorResponse = read_json_resp(&mut resp);
            assert_eq!(err.code, "INVALID_COMMIT_SHA");
        }

        // Valid hex SHA still succeeds on diff
        let ok_proof = sign_dpop_proof(
            &key,
            "POST",
            &diff_path,
            Some(&pair_resp.access_token),
            now_unix_secs(),
        )
        .unwrap();
        let ok_body = serde_json::to_vec(&DiffRequest {
            target: ObserveDiffTarget::CommitFile {
                commit_hash: valid_sha,
                path: "hello.txt".to_string(),
            },
            options: DiffOptions::default(),
        })
        .unwrap();
        let ok_resp = agent
            .post(format!("http://{}{diff_path}", host.bound_addr()))
            .header("Content-Type", "application/json")
            .header("Authorization", format!("DPoP {}", pair_resp.access_token))
            .header("DPoP", &ok_proof)
            .send(ok_body.as_slice())
            .unwrap();
        assert_eq!(ok_resp.status(), 200);
    }
}
