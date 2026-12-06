//! Authenticated Tailscale Remote Watch HTTP client with Ed25519 DPoP & auto-renewal.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Result, anyhow, bail};
use mergeon_git_query::{DiffOptions, DiffPayload, FileChange};
use mergeon_observe::{
    NetBranchDiff, ObserveConnectionState, ObserveDiffTarget, ObserveSnapshot, WorkingTreeSnapshot,
};
use mergeon_remote_protocol::{
    ApiErrorResponse, BranchNetDiffRequest, BrowsePathRequest, BrowsePathResponse,
    ClientIdentityKey, CommitFilesResponse, DiffRequest, HostInfoResponse, PairExchangeRequest,
    PairExchangeResponse, PairingUri, RenewSessionResponse, RepoListResponse, SseEnvelope,
    StreamTicketRequest, StreamTicketResponse, WORKTREE_PROTOCOL_VERSION,
    WorktreeWorkingTreeRequest, sign_dpop_proof, validate_tailscale_url,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use url::Url;

use crate::sse::{EventSubscription, spawn_sse_subscription};

const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const HTTP_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Persisted credentials for a paired Mergeon Remote Watch host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PairedHostCredentials {
    pub host_id: String,
    pub label: String,
    pub base_url: String,
    pub session_id: String,
    pub access_token: String,
    pub client_key_pkcs8_b64: String,
    pub session_expires_at: i64,
    pub allows_browse: bool,
}

fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub(crate) fn build_rpc_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_connect(Some(HTTP_CONNECT_TIMEOUT))
        .timeout_global(Some(HTTP_REQUEST_TIMEOUT))
        .build()
        .into()
}

pub(crate) fn build_stream_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_connect(Some(HTTP_CONNECT_TIMEOUT))
        .timeout_recv_response(Some(HTTP_REQUEST_TIMEOUT))
        .timeout_global(None)
        .build()
        .into()
}

/// Pairs with a Remote Watch host using a `mergeon://pair?...` URI.
///
/// Validates that the target host is a Tailscale or loopback address, generates
/// a fresh Ed25519 client identity keypair, exchanges the one-time pairing code
/// with a DPoP proof, and returns the resulting [`PairedHostCredentials`].
pub fn pair_with_uri(uri_str: &str, client_label: &str) -> Result<PairedHostCredentials> {
    let parsed = PairingUri::parse(uri_str)?;
    let base_url = parsed.base_url()?;
    let identity = ClientIdentityKey::generate()?;
    let agent = build_rpc_agent();

    let path_and_query = "/v1/auth/pair";
    let dpop = sign_dpop_proof(&identity, "POST", path_and_query, None, now_unix_secs())?;
    let full_url = join_base_and_path(&base_url, path_and_query)?;

    let body = serde_json::to_vec(&PairExchangeRequest {
        code: parsed.code,
        client_label: client_label.trim().to_string(),
    })?;

    let mut resp = agent
        .post(&full_url)
        .header("Content-Type", "application/json")
        .header("DPoP", &dpop)
        .send(&body)
        .map_err(|e| anyhow!("Failed to contact remote host at {full_url}: {e}"))?;

    let status = resp.status().as_u16();
    let resp_bytes = resp
        .body_mut()
        .read_to_vec()
        .map_err(|e| anyhow!("Failed to read pair response body: {e}"))?;

    if status != 200 {
        bail!(
            "Pairing failed (HTTP {status}): {}",
            extract_error_message(&resp_bytes)
        );
    }

    let exchange: PairExchangeResponse = serde_json::from_slice(&resp_bytes)
        .map_err(|e| anyhow!("Invalid pair response JSON: {e}"))?;

    let normalized_base = normalize_base_url(&base_url);
    Ok(PairedHostCredentials {
        host_id: exchange.host_id,
        label: if exchange.host_label.is_empty() {
            parsed.host_label
        } else {
            exchange.host_label
        },
        base_url: normalized_base,
        session_id: exchange.session_id,
        access_token: exchange.access_token,
        client_key_pkcs8_b64: identity.to_pkcs8_b64(),
        session_expires_at: exchange.session_expires_at,
        allows_browse: exchange.allows_browse,
    })
}

struct ClientInner {
    base_url: Url,
    identity: ClientIdentityKey,
    credentials: Mutex<PairedHostCredentials>,
    host_protocol_version: AtomicU32,
    agent: ureq::Agent,
    stream_agent: ureq::Agent,
}

/// Thread-safe, clonable client for communicating with a paired Mergeon Remote Watch host.
#[derive(Clone)]
pub struct RemoteHostClient {
    inner: Arc<ClientInner>,
}

impl std::fmt::Debug for RemoteHostClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let creds = self.credentials();
        f.debug_struct("RemoteHostClient")
            .field("host_id", &creds.host_id)
            .field("label", &creds.label)
            .field("base_url", &creds.base_url)
            .finish()
    }
}

impl RemoteHostClient {
    /// Creates a client from existing [`PairedHostCredentials`].
    ///
    /// Validates the Tailscale/loopback URL and parses the Ed25519 identity key.
    pub fn new(credentials: PairedHostCredentials) -> Result<Self> {
        let base_url = validate_tailscale_url(&credentials.base_url)?;
        let identity = ClientIdentityKey::from_pkcs8_b64(&credentials.client_key_pkcs8_b64)?;

        Ok(Self {
            inner: Arc::new(ClientInner {
                base_url,
                identity,
                credentials: Mutex::new(credentials),
                host_protocol_version: AtomicU32::new(0),
                agent: build_rpc_agent(),
                stream_agent: build_stream_agent(),
            }),
        })
    }

    /// Returns a snapshot of the current credentials (including any renewed access token).
    pub fn credentials(&self) -> PairedHostCredentials {
        self.inner
            .credentials
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// Calls `GET /v1/health` (unauthenticated health & capability probe).
    pub fn health(&self) -> Result<HostInfoResponse> {
        let full_url = join_base_and_path(&self.inner.base_url, "/v1/health")?;
        let mut resp = self
            .inner
            .agent
            .get(&full_url)
            .call()
            .map_err(|e| anyhow!("Health check failed for {full_url}: {e}"))?;

        let status = resp.status().as_u16();
        let bytes = resp
            .body_mut()
            .read_to_vec()
            .map_err(|e| anyhow!("Failed to read health response: {e}"))?;

        if status != 200 {
            bail!(
                "Health check failed (HTTP {status}): {}",
                extract_error_message(&bytes)
            );
        }

        let info: HostInfoResponse =
            serde_json::from_slice(&bytes).map_err(|e| anyhow!("Invalid health JSON: {e}"))?;
        self.inner
            .host_protocol_version
            .store(info.protocol_version, Ordering::Relaxed);
        Ok(info)
    }

    fn require_protocol_version(&self, min_version: u32, feature: &str) -> Result<()> {
        let mut version = self.inner.host_protocol_version.load(Ordering::Relaxed);
        if version == 0 {
            version = self.health()?.protocol_version;
        }
        if version < min_version {
            let label = self.credentials().label;
            bail!(
                "Remote host '{label}' runs protocol v{version}, which does not support {feature} (requires v{min_version}). Update `mergeon-watch` on the host."
            );
        }
        Ok(())
    }

    /// Explicitly renews the session access token via `POST /v1/auth/renew`.
    pub fn renew(&self) -> Result<RenewSessionResponse> {
        let current_token = self.current_access_token();
        let path_and_query = "/v1/auth/renew";
        let dpop = sign_dpop_proof(
            &self.inner.identity,
            "POST",
            path_and_query,
            Some(&current_token),
            now_unix_secs(),
        )?;
        let full_url = join_base_and_path(&self.inner.base_url, path_and_query)?;

        let mut resp = self
            .inner
            .agent
            .post(&full_url)
            .header("Authorization", &format!("DPoP {current_token}"))
            .header("DPoP", &dpop)
            .send(&[][..])
            .map_err(|e| anyhow!("Session renewal failed: {e}"))?;

        let status = resp.status().as_u16();
        let bytes = resp
            .body_mut()
            .read_to_vec()
            .map_err(|e| anyhow!("Failed to read renew response: {e}"))?;

        if status != 200 {
            bail!(
                "Session renewal rejected (HTTP {status}): {}",
                extract_error_message(&bytes)
            );
        }

        let renewed: RenewSessionResponse =
            serde_json::from_slice(&bytes).map_err(|e| anyhow!("Invalid renew JSON: {e}"))?;

        {
            let mut creds = self
                .inner
                .credentials
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            creds.access_token = renewed.access_token.clone();
            creds.session_expires_at = renewed.session_expires_at;
        }

        Ok(renewed)
    }

    /// Lists exposed repositories via `GET /v1/repos`.
    pub fn list_repos(&self) -> Result<RepoListResponse> {
        let resp: RepoListResponse = self.authed_json_request("GET", "/v1/repos", None)?;
        {
            let mut creds = self
                .inner
                .credentials
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            creds.allows_browse = resp.allows_browse;
        }
        Ok(resp)
    }

    /// Requests the host to open an arbitrary repository path via `POST /v1/repos/browse`.
    pub fn browse_path(&self, path: &str) -> Result<BrowsePathResponse> {
        let body = serde_json::to_vec(&BrowsePathRequest {
            path: path.to_string(),
        })?;
        self.authed_json_request("POST", "/v1/repos/browse", Some(&body))
    }

    /// Fetches a full read-only `ObserveSnapshot` via `GET /v1/repos/{id}/snapshot?limit=...`.
    pub fn snapshot(&self, repo_id: &str, limit: u32) -> Result<ObserveSnapshot> {
        let encoded_id = encode_path_segment(repo_id);
        let path_and_query = format!("/v1/repos/{encoded_id}/snapshot?limit={limit}");
        self.authed_json_request("GET", &path_and_query, None)
    }

    /// Fetches changed files for a commit via `GET /v1/repos/{id}/commits/{sha}/files`.
    pub fn commit_files(&self, repo_id: &str, sha: &str) -> Result<Vec<FileChange>> {
        let encoded_id = encode_path_segment(repo_id);
        let encoded_sha = encode_path_segment(sha);
        let path_and_query = format!("/v1/repos/{encoded_id}/commits/{encoded_sha}/files");
        let resp: CommitFilesResponse = self.authed_json_request("GET", &path_and_query, None)?;
        Ok(resp.files)
    }

    /// Fetches a read-only file diff via `POST /v1/repos/{id}/diff`.
    pub fn file_diff(
        &self,
        repo_id: &str,
        target: &ObserveDiffTarget,
        options: &DiffOptions,
    ) -> Result<DiffPayload> {
        match target {
            ObserveDiffTarget::WorkingTree {
                worktree: Some(_), ..
            } => {
                self.require_protocol_version(
                    WORKTREE_PROTOCOL_VERSION,
                    "linked worktree inspection",
                )?;
            }
            ObserveDiffTarget::BranchNetFile { .. } => {
                self.require_protocol_version(WORKTREE_PROTOCOL_VERSION, "net branch diff")?;
            }
            _ => {}
        }
        let encoded_id = encode_path_segment(repo_id);
        let path_and_query = format!("/v1/repos/{encoded_id}/diff");
        let body = serde_json::to_vec(&DiffRequest {
            target: target.clone(),
            options: *options,
        })?;
        self.authed_json_request("POST", &path_and_query, Some(&body))
    }

    /// Fetches the live working tree of a registered linked worktree via
    /// `POST /v1/repos/{id}/worktree/working-tree`.
    pub fn worktree_working_tree(
        &self,
        repo_id: &str,
        worktree: &str,
    ) -> Result<WorkingTreeSnapshot> {
        self.require_protocol_version(WORKTREE_PROTOCOL_VERSION, "linked worktree inspection")?;
        let encoded_id = encode_path_segment(repo_id);
        let path_and_query = format!("/v1/repos/{encoded_id}/worktree/working-tree");
        let body = serde_json::to_vec(&WorktreeWorkingTreeRequest {
            worktree: worktree.to_string(),
        })?;
        self.authed_json_request("POST", &path_and_query, Some(&body))
    }

    /// Fetches the consolidated live net branch diff (`merge-base(base, HEAD)` →
    /// working tree) via `POST /v1/repos/{id}/branch-diff`.
    pub fn branch_net_diff(
        &self,
        repo_id: &str,
        base_ref: Option<&str>,
        worktree: Option<&str>,
    ) -> Result<NetBranchDiff> {
        self.require_protocol_version(WORKTREE_PROTOCOL_VERSION, "net branch diff")?;
        let encoded_id = encode_path_segment(repo_id);
        let path_and_query = format!("/v1/repos/{encoded_id}/branch-diff");
        let body = serde_json::to_vec(&BranchNetDiffRequest {
            base_ref: base_ref.map(str::to_string),
            worktree: worktree.map(str::to_string),
        })?;
        self.authed_json_request("POST", &path_and_query, Some(&body))
    }

    /// Requests a short-lived one-time SSE stream ticket via `POST /v1/auth/stream-ticket`.
    pub fn request_stream_ticket(&self, repo_id: &str) -> Result<StreamTicketResponse> {
        let body = serde_json::to_vec(&StreamTicketRequest {
            repo_id: repo_id.to_string(),
        })?;
        self.authed_json_request("POST", "/v1/auth/stream-ticket", Some(&body))
    }

    /// Subscribes to live Server-Sent Events for `repo_id`.
    ///
    /// Automatically obtains a one-time stream ticket, streams [`SseEnvelope`]
    /// updates to `on_event`, reports connection transitions to `on_state`,
    /// reconnects with backoff on transient drops, and stops cleanly when the
    /// returned [`EventSubscription`] is dropped.
    pub fn subscribe_events<FE, FS>(
        &self,
        repo_id: &str,
        on_event: FE,
        on_state: FS,
    ) -> EventSubscription
    where
        FE: FnMut(SseEnvelope) + Send + 'static,
        FS: FnMut(ObserveConnectionState) + Send + 'static,
    {
        spawn_sse_subscription(self.clone(), repo_id.to_string(), on_event, on_state)
    }

    pub(crate) fn stream_agent(&self) -> &ureq::Agent {
        &self.inner.stream_agent
    }

    pub(crate) fn events_url(&self, repo_id: &str, ticket: &str) -> Result<String> {
        let encoded_id = encode_path_segment(repo_id);
        let query: String = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("ticket", ticket)
            .finish();
        join_base_and_path(
            &self.inner.base_url,
            &format!("/v1/repos/{encoded_id}/events?{query}"),
        )
    }

    fn current_access_token(&self) -> String {
        self.inner
            .credentials
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .access_token
            .clone()
    }

    fn authed_json_request<T: DeserializeOwned>(
        &self,
        method: &str,
        path_and_query: &str,
        json_body: Option<&[u8]>,
    ) -> Result<T> {
        let (status, bytes) = self.execute_authed_once(method, path_and_query, json_body)?;
        if status == 401 {
            // Try a single automatic renewal and replay the request once.
            self.renew().map_err(|renew_err| {
                anyhow!(
                    "HTTP 401 ({}); automatic session renewal failed: {renew_err}",
                    extract_error_message(&bytes)
                )
            })?;
            let (retry_status, retry_bytes) =
                self.execute_authed_once(method, path_and_query, json_body)?;
            if retry_status != 200 {
                bail!(
                    "Remote request {method} {path_and_query} failed after renewal (HTTP {retry_status}): {}",
                    extract_error_message(&retry_bytes)
                );
            }
            return serde_json::from_slice(&retry_bytes)
                .map_err(|e| anyhow!("Invalid JSON response from {path_and_query}: {e}"));
        }

        if status != 200 {
            bail!(
                "Remote request {method} {path_and_query} failed (HTTP {status}): {}",
                extract_error_message(&bytes)
            );
        }

        serde_json::from_slice(&bytes)
            .map_err(|e| anyhow!("Invalid JSON response from {path_and_query}: {e}"))
    }

    fn execute_authed_once(
        &self,
        method: &str,
        path_and_query: &str,
        json_body: Option<&[u8]>,
    ) -> Result<(u16, Vec<u8>)> {
        let token = self.current_access_token();
        let dpop = sign_dpop_proof(
            &self.inner.identity,
            method,
            path_and_query,
            Some(&token),
            now_unix_secs(),
        )?;
        let full_url = join_base_and_path(&self.inner.base_url, path_and_query)?;
        let auth_header = format!("DPoP {token}");

        let mut resp = match method {
            "GET" => self
                .inner
                .agent
                .get(&full_url)
                .header("Authorization", &auth_header)
                .header("DPoP", &dpop)
                .call()
                .map_err(|e| anyhow!("HTTP GET {full_url} failed: {e}"))?,
            "POST" => {
                let payload = json_body.unwrap_or(&[]);
                self.inner
                    .agent
                    .post(&full_url)
                    .header("Authorization", &auth_header)
                    .header("DPoP", &dpop)
                    .header("Content-Type", "application/json")
                    .send(payload)
                    .map_err(|e| anyhow!("HTTP POST {full_url} failed: {e}"))?
            }
            other => bail!("Unsupported HTTP method '{other}'"),
        };

        let status = resp.status().as_u16();
        let bytes = resp
            .body_mut()
            .read_to_vec()
            .map_err(|e| anyhow!("Failed to read HTTP response body: {e}"))?;
        Ok((status, bytes))
    }
}

fn normalize_base_url(url: &Url) -> String {
    url.as_str().trim_end_matches('/').to_string()
}

fn join_base_and_path(base: &Url, path_and_query: &str) -> Result<String> {
    let base_trimmed = normalize_base_url(base);
    Ok(format!("{base_trimmed}{path_and_query}"))
}

fn encode_path_segment(segment: &str) -> String {
    url::form_urlencoded::byte_serialize(segment.as_bytes()).collect()
}

fn extract_error_message(body: &[u8]) -> String {
    if let Ok(parsed) = serde_json::from_slice::<ApiErrorResponse>(body) {
        return format!("{}: {}", parsed.code, parsed.error);
    }
    let text = String::from_utf8_lossy(body);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        "empty error response".to_string()
    } else {
        trimmed.chars().take(240).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    #[test]
    fn rejects_worktree_and_branch_diff_calls_against_v1_daemon() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                let body = r#"{"protocolVersion":1,"hostId":"old-host","label":"Old Daemon","exposureMode":{"mode":"mergeonList"},"allowsBrowse":false}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let identity = ClientIdentityKey::generate().unwrap();
        let client = RemoteHostClient::new(PairedHostCredentials {
            host_id: "old-host".into(),
            label: "Old Daemon".into(),
            base_url: format!("http://{addr}"),
            session_id: "sess-1".into(),
            access_token: "tok-1".into(),
            client_key_pkcs8_b64: identity.to_pkcs8_b64(),
            session_expires_at: now_unix_secs() + 3600,
            allows_browse: false,
        })
        .unwrap();

        let err1 = client
            .file_diff(
                "repo-1",
                &ObserveDiffTarget::WorkingTree {
                    path: "a.txt".into(),
                    staged: false,
                    untracked: false,
                    worktree: Some("/tmp/wt".into()),
                },
                &DiffOptions::default(),
            )
            .unwrap_err();
        assert!(err1.to_string().contains("protocol v1"), "{err1}");
        assert!(err1.to_string().contains("mergeon-watch"), "{err1}");

        // Cached protocol version rejects subsequent v2 calls without hitting the server again.
        let err2 = client
            .worktree_working_tree("repo-1", "/tmp/wt")
            .unwrap_err();
        assert!(err2.to_string().contains("protocol v1"), "{err2}");

        let err3 = client.branch_net_diff("repo-1", None, None).unwrap_err();
        assert!(err3.to_string().contains("protocol v1"), "{err3}");

        let err4 = client
            .file_diff(
                "repo-1",
                &ObserveDiffTarget::BranchNetFile {
                    base_ref: "main".into(),
                    path: "a.txt".into(),
                    untracked: false,
                    worktree: None,
                },
                &DiffOptions::default(),
            )
            .unwrap_err();
        assert!(err4.to_string().contains("protocol v1"), "{err4}");

        server.join().unwrap();
    }
}
