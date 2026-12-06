//! Shared wire protocol, Tailscale validation, pairing URIs, and Ed25519 DPoP auth
//! for Mergeon Remote Watch.

pub mod auth;
pub mod dto;
pub mod pairing;
pub mod tailscale;

pub use auth::{
    ClientIdentityKey, DEFAULT_REPLAY_MAX_ENTRIES, DEFAULT_REPLAY_TTL_SECS, DPOP_CLOCK_SKEW_SECS,
    DpopProof, ObserveScope, ReplayGuard, VerifiedDpop, constant_time_eq, generate_random_token,
    sha256_b64url, sha256_bytes, sha256_hex, sign_dpop_proof, verify_dpop_proof,
};
pub use dto::{
    ApiErrorResponse, BranchNetDiffRequest, BrowsePathRequest, BrowsePathResponse,
    CommitFilesResponse, DEFAULT_PORT, DiffRequest, ExposureMode, HostInfoResponse,
    PROTOCOL_VERSION, PairExchangeRequest, PairExchangeResponse, PairedSessionSummary,
    RemoteRepoDescriptor, RenewSessionResponse, RepoListResponse, SseEnvelope, StreamTicketRequest,
    StreamTicketResponse, WORKTREE_PROTOCOL_VERSION, WorktreeWorkingTreeRequest,
};
pub use pairing::{PairingUri, generate_pairing_code, normalize_pairing_code};
pub use tailscale::{
    is_allowed_peer_ip, is_allowed_tailscale_host, is_loopback_ip, is_tailscale_ip,
    validate_tailscale_url,
};
