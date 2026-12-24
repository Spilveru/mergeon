//! Shared HTTP and SSE wire data transfer objects for Mergeon Remote Watch.

use mergeon_git_query::{DiffOptions, FileChange};
use mergeon_observe::{ObserveDiffTarget, ObserveEvent};
use serde::{Deserialize, Serialize};

use crate::auth::ObserveScope;

/// Current wire protocol version.
///
/// - `1`: initial Remote Watch (snapshot, working tree/commit diffs, SSE).
/// - `2`: linked worktree inspection (`worktree` diff targeting, `/worktree/working-tree`)
///   and live net branch diff (`/branch-diff`, `BranchNetFile`).
/// - `3`: agent status (`ObserveSnapshot::agents`, `ObserveEvent::AgentsUpdated`).
///   A v2 client ignores the field and drops the event.
pub const PROTOCOL_VERSION: u32 = 3;

/// Minimum wire protocol version required for linked worktree inspection and
/// net branch diff endpoints/targets.
pub const WORKTREE_PROTOCOL_VERSION: u32 = 2;

/// Default TCP port for `mergeon-watch` and embedded Mergeon hosts.
pub const DEFAULT_PORT: u16 = 7420;

const fn default_root_max_depth() -> usize {
    3
}

/// Controls which local git repositories a Remote Watch host exposes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "camelCase")]
pub enum ExposureMode {
    /// Expose only repositories known to Mergeon (open + recent in `settings.json`).
    MergeonList,
    /// Recursively discover git repositories under configured root directories.
    RootDirectories {
        roots: Vec<String>,
        #[serde(default = "default_root_max_depth")]
        max_depth: usize,
    },
    /// Expose Mergeon's known repositories and allow clients to browse any valid git repo path.
    BrowseAll,
}

impl ExposureMode {
    /// Returns `true` if clients are allowed to call `POST /v1/repos/browse`.
    pub fn allows_browse(&self) -> bool {
        matches!(self, Self::BrowseAll)
    }
}

/// Response for `GET /v1/health`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostInfoResponse {
    pub protocol_version: u32,
    pub host_id: String,
    pub label: String,
    pub exposure_mode: ExposureMode,
    pub allows_browse: bool,
}

/// Request body for `POST /v1/auth/pair`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PairExchangeRequest {
    pub code: String,
    pub client_label: String,
}

/// Response body for `POST /v1/auth/pair`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PairExchangeResponse {
    pub session_id: String,
    pub access_token: String,
    pub access_token_expires_at: i64,
    pub session_expires_at: i64,
    pub host_id: String,
    pub host_label: String,
    pub scopes: Vec<ObserveScope>,
    pub allows_browse: bool,
}

/// Response body for `POST /v1/auth/renew`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RenewSessionResponse {
    pub access_token: String,
    pub access_token_expires_at: i64,
    pub session_expires_at: i64,
}

/// Optional request body for `POST /v1/auth/stream-ticket`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamTicketRequest {
    pub repo_id: String,
}

/// Response body for `POST /v1/auth/stream-ticket`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamTicketResponse {
    pub ticket: String,
    pub expires_at: i64,
}

/// Lightweight summary of a repository exposed by a Remote Watch host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteRepoDescriptor {
    pub id: String,
    pub name: String,
    pub path: String,
    pub current_branch: String,
    pub is_dirty: bool,
    pub last_commit_message: Option<String>,
    pub last_commit_date: Option<String>,
    pub additions: u64,
    pub deletions: u64,
}

/// Response body for `GET /v1/repos`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RepoListResponse {
    pub host_id: String,
    pub host_label: String,
    pub exposure_mode: ExposureMode,
    pub allows_browse: bool,
    pub repos: Vec<RemoteRepoDescriptor>,
}

/// Request body for `POST /v1/repos/browse`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowsePathRequest {
    pub path: String,
}

/// Response body for `POST /v1/repos/browse`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowsePathResponse {
    pub repo: RemoteRepoDescriptor,
}

/// Response body for `GET /v1/repos/{id}/commits/{sha}/files`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommitFilesResponse {
    pub files: Vec<FileChange>,
}

/// Request body for `POST /v1/repos/{id}/diff`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiffRequest {
    pub target: ObserveDiffTarget,
    pub options: DiffOptions,
}

/// Request body for `POST /v1/repos/{id}/worktree/working-tree`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorktreeWorkingTreeRequest {
    pub worktree: String,
}

/// Request body for `POST /v1/repos/{id}/branch-diff`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BranchNetDiffRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<String>,
}

/// Monotonically sequenced Server-Sent Event wrapper for live observation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SseEnvelope {
    pub id: u64,
    pub event: ObserveEvent,
}

/// Public summary of a paired client session for host management UI/CLI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PairedSessionSummary {
    pub session_id: String,
    pub client_label: String,
    pub created_at: i64,
    pub last_used_at: i64,
    pub expires_at: i64,
}

/// Structured JSON error body returned by the host on non-2xx responses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApiErrorResponse {
    pub code: String,
    pub error: String,
}
