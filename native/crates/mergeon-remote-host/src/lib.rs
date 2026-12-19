//! Read-only Tailscale remote watch server for Mergeon.
//!
//! By design, this crate NEVER depends on `mergeon-git-ops` and exposes strictly
//! read-only observation endpoints authenticated via Tailscale + Ed25519 DPoP.

pub mod agents;
pub mod auth;
pub mod discovery;
pub mod server;
pub mod tailscale_env;
pub mod watchers;

pub use auth::{
    ACCESS_TOKEN_TTL_SECS, HostAuthStore, IssuedSession, SESSION_TTL_SECS, STREAM_TICKET_TTL_SECS,
    VerifiedSession, now_unix_secs,
};
pub use discovery::{
    RepoCatalog, default_mergeon_settings_path, describe_repository, read_mergeon_settings_repos,
    repo_id_for_path,
};
pub use server::{
    ADMIN_TOKEN_HEADER, AdminPairRequest, AdminPairResponse, AdminRevokeRequest,
    AdminRevokeResponse, AdminStatusResponse, HostConfig, RUNTIME_FILE_NAME, RemoteHostHandle,
    RuntimeInfo, start_host, validate_bind_addr,
};
pub use tailscale_env::{TailscaleIdentity, detect_tailscale_identity};
pub use watchers::{RepoSubscription, RepoWatcherHub};
