//! Host-side pairing grants, Ed25519 DPoP session store, and one-time SSE stream tickets.

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Result, anyhow, bail};
use chrono::Utc;
use mergeon_remote_protocol::{
    ObserveScope, PairedSessionSummary, RenewSessionResponse, ReplayGuard, StreamTicketResponse,
    constant_time_eq, generate_pairing_code, generate_random_token, normalize_pairing_code,
    sha256_b64url,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Access token lifetime: 1 hour.
pub const ACCESS_TOKEN_TTL_SECS: i64 = 60 * 60;

/// Sliding session lifetime: 30 days.
pub const SESSION_TTL_SECS: i64 = 30 * 24 * 60 * 60;

/// One-time SSE stream ticket lifetime: 60 seconds.
pub const STREAM_TICKET_TTL_SECS: i64 = 60;

/// Sliding window for pairing brute-force protection: 60 seconds.
pub const PAIR_RATE_LIMIT_WINDOW_SECS: i64 = 60;

/// Maximum failed pairing attempts allowed per peer IP within [`PAIR_RATE_LIMIT_WINDOW_SECS`].
pub const PAIR_MAX_FAILURES_PER_IP: usize = 5;

/// Maximum failed pairing attempts allowed globally within [`PAIR_RATE_LIMIT_WINDOW_SECS`].
pub const PAIR_MAX_GLOBAL_FAILURES: usize = 20;

const PAIR_MAX_TRACKED_IPS: usize = 1024;

#[derive(Default)]
struct PairRateLimiterInner {
    per_ip: HashMap<IpAddr, VecDeque<i64>>,
    global: VecDeque<i64>,
}

/// Lightweight in-memory sliding-window rate limiter protecting `/v1/auth/pair`
/// against brute-force guessing of pairing codes.
#[derive(Default)]
pub struct PairRateLimiter {
    inner: Mutex<PairRateLimiterInner>,
}

impl PairRateLimiter {
    pub fn new() -> Self {
        Self::default()
    }

    fn prune_queue(queue: &mut VecDeque<i64>, cutoff: i64) {
        while queue.front().is_some_and(|&ts| ts <= cutoff) {
            queue.pop_front();
        }
    }

    fn prune_all(inner: &mut PairRateLimiterInner, now_secs: i64) {
        let cutoff = now_secs.saturating_sub(PAIR_RATE_LIMIT_WINDOW_SECS);
        Self::prune_queue(&mut inner.global, cutoff);
        inner.per_ip.retain(|_, attempts| {
            Self::prune_queue(attempts, cutoff);
            !attempts.is_empty()
        });
    }

    /// Checks whether `ip` is currently allowed to attempt `/v1/auth/pair`.
    /// Returns `Err(retry_after_secs)` when rate-limited.
    pub fn check(&self, ip: IpAddr, now_secs: i64) -> std::result::Result<(), u64> {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        Self::prune_all(&mut inner, now_secs);

        let mut retry_after: Option<u64> = None;

        if let Some(attempts) = inner.per_ip.get(&ip)
            && attempts.len() >= PAIR_MAX_FAILURES_PER_IP
            && let Some(&oldest) = attempts.front()
        {
            let wait = oldest
                .saturating_add(PAIR_RATE_LIMIT_WINDOW_SECS)
                .saturating_sub(now_secs)
                .max(1) as u64;
            retry_after = Some(wait);
        }

        if inner.global.len() >= PAIR_MAX_GLOBAL_FAILURES
            && let Some(&oldest) = inner.global.front()
        {
            let wait = oldest
                .saturating_add(PAIR_RATE_LIMIT_WINDOW_SECS)
                .saturating_sub(now_secs)
                .max(1) as u64;
            retry_after = Some(retry_after.map_or(wait, |prev| prev.max(wait)));
        }

        match retry_after {
            Some(secs) => Err(secs),
            None => Ok(()),
        }
    }

    /// Records a failed pairing attempt from `ip`.
    pub fn record_failure(&self, ip: IpAddr, now_secs: i64) {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        Self::prune_all(&mut inner, now_secs);

        if !inner.per_ip.contains_key(&ip)
            && inner.per_ip.len() >= PAIR_MAX_TRACKED_IPS
            && let Some(evict_ip) = inner
                .per_ip
                .iter()
                .min_by_key(|(_, q)| q.back().copied().unwrap_or(i64::MIN))
                .map(|(k, _)| *k)
        {
            inner.per_ip.remove(&evict_ip);
        }

        inner.per_ip.entry(ip).or_default().push_back(now_secs);
        inner.global.push_back(now_secs);
    }

    /// Clears recorded failures for `ip` after a successful pairing exchange.
    pub fn record_success(&self, ip: IpAddr) {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.per_ip.remove(&ip);
    }
}

/// Returns current Unix epoch seconds.
pub fn now_unix_secs() -> i64 {
    Utc::now().timestamp()
}

#[derive(Debug, Clone)]
struct PairingGrant {
    #[allow(dead_code)]
    grant_id: String,
    code_hash: String,
    #[allow(dead_code)]
    label: Option<String>,
    expires_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredSession {
    session_id: String,
    client_label: String,
    token_hash: String,
    proof_key_thumbprint: String,
    scopes: Vec<ObserveScope>,
    created_at: i64,
    last_used_at: i64,
    expires_at: i64,
    token_expires_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PersistedAuthState {
    sessions: Vec<StoredSession>,
}

#[derive(Debug, Clone)]
struct StreamTicket {
    session_id: String,
    repo_id: String,
    expires_at: i64,
}

/// Newly minted session details returned after exchanging a pairing code.
#[derive(Debug, Clone)]
pub struct IssuedSession {
    pub session_id: String,
    pub access_token: String,
    pub access_token_expires_at: i64,
    pub session_expires_at: i64,
    pub scopes: Vec<ObserveScope>,
}

/// Verified session metadata for an authenticated request.
#[derive(Debug, Clone)]
pub struct VerifiedSession {
    pub session_id: String,
    pub client_label: String,
    pub proof_key_thumbprint: String,
    pub scopes: Vec<ObserveScope>,
}

struct StoreInner {
    grants: Vec<PairingGrant>,
    sessions: HashMap<String, StoredSession>,
    tickets: HashMap<String, StreamTicket>,
}

/// Thread-safe host authentication store managing pairing codes, bound sessions,
/// replay protection, and one-time SSE stream tickets.
pub struct HostAuthStore {
    inner: Mutex<StoreInner>,
    replay_guard: ReplayGuard,
    persistence_path: Option<PathBuf>,
}

impl HostAuthStore {
    /// Creates an in-memory or file-backed authentication store.
    ///
    /// If `persistence_path` is provided and already exists, existing unexpired
    /// sessions are loaded from disk.
    pub fn new(persistence_path: Option<PathBuf>) -> Result<Self> {
        let mut sessions = HashMap::new();
        if let Some(ref path) = persistence_path
            && path.exists()
        {
            let raw = fs::read_to_string(path)
                .map_err(|e| anyhow!("Failed to read auth store {}: {e}", path.display()))?;
            if !raw.trim().is_empty() {
                let parsed: PersistedAuthState = serde_json::from_str(&raw)
                    .map_err(|e| anyhow!("Failed to parse auth store {}: {e}", path.display()))?;
                let now = now_unix_secs();
                for session in parsed.sessions {
                    if session.expires_at > now {
                        sessions.insert(session.session_id.clone(), session);
                    }
                }
            }
        }

        Ok(Self {
            inner: Mutex::new(StoreInner {
                grants: Vec::new(),
                sessions,
                tickets: HashMap::new(),
            }),
            replay_guard: ReplayGuard::default(),
            persistence_path,
        })
    }

    /// Returns the shared DPoP replay guard for this host.
    pub fn replay_guard(&self) -> &ReplayGuard {
        &self.replay_guard
    }

    /// Creates a new one-time pairing code valid for `ttl_secs`.
    ///
    /// Returns `(grant_id, formatted_code, expires_at_unix_secs)`.
    pub fn create_pairing_code(
        &self,
        ttl_secs: i64,
        label: Option<String>,
    ) -> Result<(String, String, i64)> {
        let ttl = ttl_secs.clamp(30, 24 * 60 * 60);
        let code = generate_pairing_code()?;
        let grant_id = Uuid::new_v4().to_string();
        let now = now_unix_secs();
        let expires_at = now.saturating_add(ttl);
        let code_hash = sha256_b64url(code.as_bytes());

        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.grants.retain(|g| g.expires_at > now);
        inner.grants.push(PairingGrant {
            grant_id: grant_id.clone(),
            code_hash,
            label,
            expires_at,
        });

        Ok((grant_id, code, expires_at))
    }

    /// Atomically consumes a pairing code and issues a new Ed25519-bound session.
    pub fn exchange_pairing_code(
        &self,
        raw_code: &str,
        client_label: &str,
        proof_key_thumbprint: &str,
        now_secs: i64,
    ) -> Result<IssuedSession> {
        let normalized = normalize_pairing_code(raw_code)?;
        let candidate_hash = sha256_b64url(normalized.as_bytes());
        let label = sanitize_client_label(client_label);

        let access_token = generate_random_token(32)?;
        let token_hash = sha256_b64url(access_token.as_bytes());
        let session_id = Uuid::new_v4().to_string();
        let scopes = ObserveScope::read_only_all();
        let token_expires_at = now_secs.saturating_add(ACCESS_TOKEN_TTL_SECS);
        let session_expires_at = now_secs.saturating_add(SESSION_TTL_SECS);

        let snapshot_to_persist = {
            let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            inner.grants.retain(|g| g.expires_at > now_secs);

            let grant_idx = inner
                .grants
                .iter()
                .position(|g| constant_time_eq(g.code_hash.as_bytes(), candidate_hash.as_bytes()));

            let Some(idx) = grant_idx else {
                bail!("Invalid or expired pairing code");
            };
            // Consume atomically so the code can never be reused.
            inner.grants.remove(idx);

            inner.sessions.insert(
                session_id.clone(),
                StoredSession {
                    session_id: session_id.clone(),
                    client_label: label,
                    token_hash,
                    proof_key_thumbprint: proof_key_thumbprint.to_string(),
                    scopes: scopes.clone(),
                    created_at: now_secs,
                    last_used_at: now_secs,
                    expires_at: session_expires_at,
                    token_expires_at,
                },
            );

            self.snapshot_sessions(&inner)
        };

        self.persist(snapshot_to_persist)?;

        Ok(IssuedSession {
            session_id,
            access_token,
            access_token_expires_at: token_expires_at,
            session_expires_at,
            scopes,
        })
    }

    /// Validates an access token (including token expiry, session expiry, and
    /// scope) and returns the bound session metadata for DPoP thumbprint verification.
    pub fn verify_access_token(
        &self,
        access_token: &str,
        required_scope: ObserveScope,
        now_secs: i64,
    ) -> Result<VerifiedSession> {
        let candidate_hash = sha256_b64url(access_token.as_bytes());
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());

        let matched = inner
            .sessions
            .values_mut()
            .find(|s| constant_time_eq(s.token_hash.as_bytes(), candidate_hash.as_bytes()));

        let Some(session) = matched else {
            bail!("Unknown or revoked session token");
        };

        if session.expires_at <= now_secs {
            bail!("Session has expired; please pair again");
        }
        if session.token_expires_at <= now_secs {
            bail!("Access token has expired; renew session");
        }
        if !session.scopes.contains(&required_scope) {
            bail!("Session does not grant required scope");
        }

        session.last_used_at = now_secs;

        Ok(VerifiedSession {
            session_id: session.session_id.clone(),
            client_label: session.client_label.clone(),
            proof_key_thumbprint: session.proof_key_thumbprint.clone(),
            scopes: session.scopes.clone(),
        })
    }

    /// Looks up the bound Ed25519 key thumbprint for a session by its current
    /// access token, allowing an expired access token as long as the 30-day
    /// sliding session itself has not expired.
    pub fn lookup_session_thumbprint_for_renewal(
        &self,
        access_token: &str,
        now_secs: i64,
    ) -> Result<(String, String)> {
        let candidate_hash = sha256_b64url(access_token.as_bytes());
        let inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let matched = inner
            .sessions
            .values()
            .find(|s| constant_time_eq(s.token_hash.as_bytes(), candidate_hash.as_bytes()));

        let Some(session) = matched else {
            bail!("Unknown or revoked session token");
        };
        if session.expires_at <= now_secs {
            bail!("Session has expired; please pair again");
        }

        Ok((
            session.session_id.clone(),
            session.proof_key_thumbprint.clone(),
        ))
    }

    /// Rotates the access token and extends the 30-day sliding session expiry.
    pub fn renew_session(
        &self,
        session_id: &str,
        proof_key_thumbprint: &str,
        now_secs: i64,
    ) -> Result<RenewSessionResponse> {
        let new_token = generate_random_token(32)?;
        let new_token_hash = sha256_b64url(new_token.as_bytes());
        let new_token_expires = now_secs.saturating_add(ACCESS_TOKEN_TTL_SECS);
        let new_session_expires = now_secs.saturating_add(SESSION_TTL_SECS);

        let snapshot_to_persist = {
            let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            let Some(session) = inner.sessions.get_mut(session_id) else {
                bail!("Session not found or revoked");
            };
            if session.expires_at <= now_secs {
                bail!("Session has expired");
            }
            if !constant_time_eq(
                session.proof_key_thumbprint.as_bytes(),
                proof_key_thumbprint.as_bytes(),
            ) {
                bail!("DPoP proof key does not match session binding");
            }

            session.token_hash = new_token_hash;
            session.token_expires_at = new_token_expires;
            session.expires_at = new_session_expires;
            session.last_used_at = now_secs;

            self.snapshot_sessions(&inner)
        };

        self.persist(snapshot_to_persist)?;

        Ok(RenewSessionResponse {
            access_token: new_token,
            access_token_expires_at: new_token_expires,
            session_expires_at: new_session_expires,
        })
    }

    /// Lists all active paired sessions.
    pub fn list_sessions(&self) -> Vec<PairedSessionSummary> {
        let now = now_unix_secs();
        let inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let mut list: Vec<PairedSessionSummary> = inner
            .sessions
            .values()
            .filter(|s| s.expires_at > now)
            .map(|s| PairedSessionSummary {
                session_id: s.session_id.clone(),
                client_label: s.client_label.clone(),
                created_at: s.created_at,
                last_used_at: s.last_used_at,
                expires_at: s.expires_at,
            })
            .collect();
        list.sort_by_key(|s| s.created_at);
        list
    }

    /// Revokes a paired session and invalidates any outstanding stream tickets for it.
    pub fn revoke_session(&self, session_id: &str) -> Result<bool> {
        let (removed, snapshot_to_persist) = {
            let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            let removed = inner.sessions.remove(session_id).is_some();
            if removed {
                inner.tickets.retain(|_, t| t.session_id != session_id);
            }
            let snap = if removed {
                Some(self.snapshot_sessions(&inner))
            } else {
                None
            };
            (removed, snap)
        };

        if let Some(snap) = snapshot_to_persist {
            self.persist(snap)?;
        }

        Ok(removed)
    }

    /// Issues a 60-second one-time SSE stream ticket scoped to `(session_id, repo_id)`.
    pub fn issue_stream_ticket(
        &self,
        session_id: &str,
        repo_id: &str,
        now_secs: i64,
    ) -> Result<StreamTicketResponse> {
        let ticket = generate_random_token(32)?;
        let ticket_hash = sha256_b64url(ticket.as_bytes());
        let expires_at = now_secs.saturating_add(STREAM_TICKET_TTL_SECS);

        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.tickets.retain(|_, t| t.expires_at > now_secs);

        let Some(session) = inner.sessions.get(session_id) else {
            bail!("Session is no longer active");
        };
        if session.expires_at <= now_secs {
            bail!("Session has expired");
        }

        inner.tickets.insert(
            ticket_hash,
            StreamTicket {
                session_id: session_id.to_string(),
                repo_id: repo_id.to_string(),
                expires_at,
            },
        );

        Ok(StreamTicketResponse { ticket, expires_at })
    }

    /// Atomically validates and consumes a one-time SSE stream ticket for `expected_repo_id`.
    ///
    /// Returns the owning `session_id` on success.
    pub fn consume_stream_ticket(
        &self,
        ticket: &str,
        expected_repo_id: &str,
        now_secs: i64,
    ) -> Result<String> {
        let ticket_hash = sha256_b64url(ticket.as_bytes());
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.tickets.retain(|_, t| t.expires_at > now_secs);

        let Some(entry) = inner.tickets.remove(&ticket_hash) else {
            bail!("Invalid, expired, or already used stream ticket");
        };

        if entry.repo_id != expected_repo_id {
            bail!("Stream ticket does not match requested repository");
        }

        let Some(session) = inner.sessions.get(&entry.session_id) else {
            bail!("Owning session has been revoked");
        };
        if session.expires_at <= now_secs {
            bail!("Owning session has expired");
        }

        Ok(entry.session_id)
    }

    fn snapshot_sessions(&self, inner: &StoreInner) -> PersistedAuthState {
        PersistedAuthState {
            sessions: inner.sessions.values().cloned().collect(),
        }
    }

    fn persist(&self, state: PersistedAuthState) -> Result<()> {
        let Some(ref path) = self.persistence_path else {
            return Ok(());
        };
        write_private_json(path, &state)
    }
}

fn sanitize_client_label(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        "Mergeon Client".to_string()
    } else {
        trimmed.chars().take(80).collect()
    }
}

fn write_private_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }

    let bytes = serde_json::to_vec_pretty(value)?;
    let tmp_path = path.with_extension("json.tmp");
    fs::write(&tmp_path, &bytes)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600))?;
    }

    fs::rename(&tmp_path, path)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairing_session_renewal_tickets_revocation_and_persistence() {
        let dir = tempfile::tempdir().unwrap();
        let store_path = dir.path().join("sessions.json");
        let now = now_unix_secs();

        let store = HostAuthStore::new(Some(store_path.clone())).unwrap();
        let (_grant_id, code, _exp) = store
            .create_pairing_code(300, Some("Laptop".into()))
            .unwrap();

        let issued = store
            .exchange_pairing_code(&code, "MacBook Pro", "thumb-1", now)
            .unwrap();

        // Pairing code is strictly one-time.
        assert!(
            store
                .exchange_pairing_code(&code, "Other", "thumb-2", now)
                .is_err()
        );

        // Verify token works.
        let verified = store
            .verify_access_token(&issued.access_token, ObserveScope::RepoObserve, now + 10)
            .unwrap();
        assert_eq!(verified.session_id, issued.session_id);
        assert_eq!(verified.proof_key_thumbprint, "thumb-1");

        // Stream ticket is scoped and one-time.
        let ticket = store
            .issue_stream_ticket(&issued.session_id, "repo-1", now + 10)
            .unwrap();
        assert!(
            store
                .consume_stream_ticket(&ticket.ticket, "wrong-repo", now + 15)
                .is_err()
        );

        let ticket2 = store
            .issue_stream_ticket(&issued.session_id, "repo-1", now + 15)
            .unwrap();
        assert_eq!(
            store
                .consume_stream_ticket(&ticket2.ticket, "repo-1", now + 20)
                .unwrap(),
            issued.session_id
        );
        // Replay rejected.
        assert!(
            store
                .consume_stream_ticket(&ticket2.ticket, "repo-1", now + 21)
                .is_err()
        );

        // Renew rotates access token and invalidates the old one.
        let renewed = store
            .renew_session(&issued.session_id, "thumb-1", now + 3605)
            .unwrap();
        assert_ne!(renewed.access_token, issued.access_token);
        assert!(
            store
                .verify_access_token(&issued.access_token, ObserveScope::RepoObserve, now + 3606)
                .is_err()
        );
        assert!(
            store
                .verify_access_token(&renewed.access_token, ObserveScope::RepoObserve, now + 3606)
                .is_ok()
        );

        // Reloading from disk preserves active session.
        let reloaded = HostAuthStore::new(Some(store_path.clone())).unwrap();
        assert_eq!(reloaded.list_sessions().len(), 1);
        assert!(
            reloaded
                .verify_access_token(&renewed.access_token, ObserveScope::RepoDiff, now + 3610)
                .is_ok()
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&store_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        // Revoking removes session permanently.
        assert!(reloaded.revoke_session(&issued.session_id).unwrap());
        assert!(reloaded.list_sessions().is_empty());
        assert!(
            reloaded
                .verify_access_token(&renewed.access_token, ObserveScope::RepoObserve, now + 3615)
                .is_err()
        );
    }

    #[test]
    fn pair_rate_limiter_blocks_after_threshold_and_recovers() {
        let limiter = PairRateLimiter::new();
        let ip: IpAddr = "100.64.0.10".parse().unwrap();
        let other_ip: IpAddr = "100.64.0.11".parse().unwrap();
        let base = 1_700_000_000;

        for attempt in 0..PAIR_MAX_FAILURES_PER_IP {
            assert!(limiter.check(ip, base + attempt as i64).is_ok());
            limiter.record_failure(ip, base + attempt as i64);
        }

        let retry_after = limiter.check(ip, base + 10).unwrap_err();
        assert_eq!(retry_after, (PAIR_RATE_LIMIT_WINDOW_SECS - 10) as u64);

        // Another IP is still allowed while below the global limit.
        assert!(limiter.check(other_ip, base + 10).is_ok());

        // After the sliding window expires, the IP is unblocked.
        assert!(
            limiter
                .check(ip, base + PAIR_RATE_LIMIT_WINDOW_SECS + 1)
                .is_ok()
        );

        // Successful pair resets failures for that IP.
        for _ in 0..PAIR_MAX_FAILURES_PER_IP {
            limiter.record_failure(other_ip, base + 100);
        }
        assert!(limiter.check(other_ip, base + 101).is_err());
        limiter.record_success(other_ip);
        assert!(limiter.check(other_ip, base + 101).is_ok());
    }
}
