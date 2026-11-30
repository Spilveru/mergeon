//! Tailscale remote watch client for Mergeon.
//!
//! Provides pairing over `mergeon://pair?...` URIs, Ed25519 DPoP authenticated
//! read-only queries, automatic session renewal, streaming SSE subscriptions,
//! and a [`RemoteObserveSource`] implementing [`mergeon_observe::ObserveSource`].

pub mod client;
pub mod observe;
pub mod sse;

pub use client::{PairedHostCredentials, RemoteHostClient, pair_with_uri};
pub use observe::RemoteObserveSource;
pub use sse::EventSubscription;
