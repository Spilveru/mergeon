//! Ed25519 proof-of-possession (DPoP) authentication, replay protection, and scopes.

use std::collections::HashMap;
use std::sync::Mutex;

use anyhow::{Result, bail};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ring::digest::{SHA256, digest};
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{ED25519, Ed25519KeyPair, KeyPair, UnparsedPublicKey};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Allowed clock skew window (in seconds) for DPoP `iat` validation.
pub const DPOP_CLOCK_SKEW_SECS: i64 = 120;

/// Default replay-guard retention window (in seconds).
pub const DEFAULT_REPLAY_TTL_SECS: i64 = 300;

/// Default maximum number of JTIs retained by a [`ReplayGuard`].
pub const DEFAULT_REPLAY_MAX_ENTRIES: usize = 8_192;

/// Computes raw SHA-256 digest bytes.
pub fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    let d = digest(&SHA256, data);
    let mut out = [0u8; 32];
    out.copy_from_slice(d.as_ref());
    out
}

/// Computes URL-safe base64 (no padding) SHA-256 digest.
pub fn sha256_b64url(data: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(sha256_bytes(data))
}

/// Computes lowercase hex SHA-256 digest.
pub fn sha256_hex(data: &[u8]) -> String {
    let bytes = sha256_bytes(data);
    let mut hex = String::with_capacity(64);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

/// Generates a URL-safe base64 random token of `byte_len` random bytes.
pub fn generate_random_token(byte_len: usize) -> Result<String> {
    let rng = SystemRandom::new();
    let mut buf = vec![0u8; byte_len];
    rng.fill(&mut buf)
        .map_err(|_| anyhow::anyhow!("Failed to generate cryptographic random bytes"))?;
    Ok(URL_SAFE_NO_PAD.encode(&buf))
}

/// Constant-time byte-slice equality check for fixed-length hashes/tokens.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    std::hint::black_box(diff) == 0
}

/// Persistent Ed25519 client identity keypair used to sign DPoP proofs.
pub struct ClientIdentityKey {
    pkcs8: Vec<u8>,
    key_pair: Ed25519KeyPair,
}

impl std::fmt::Debug for ClientIdentityKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClientIdentityKey")
            .field("thumbprint", &self.thumbprint())
            .finish()
    }
}

impl ClientIdentityKey {
    /// Generates a fresh Ed25519 identity keypair using OS randomness.
    pub fn generate() -> Result<Self> {
        let rng = SystemRandom::new();
        let doc = Ed25519KeyPair::generate_pkcs8(&rng)
            .map_err(|_| anyhow::anyhow!("Failed to generate Ed25519 keypair"))?;
        let pkcs8 = doc.as_ref().to_vec();
        let key_pair = Ed25519KeyPair::from_pkcs8(&pkcs8)
            .map_err(|e| anyhow::anyhow!("Generated Ed25519 PKCS#8 rejected: {e}"))?;
        Ok(Self { pkcs8, key_pair })
    }

    /// Loads an identity keypair from URL-safe base64 (no padding) PKCS#8 bytes.
    pub fn from_pkcs8_b64(encoded: &str) -> Result<Self> {
        let pkcs8 = URL_SAFE_NO_PAD
            .decode(encoded.trim())
            .map_err(|e| anyhow::anyhow!("Invalid base64url PKCS#8 key: {e}"))?;
        let key_pair = Ed25519KeyPair::from_pkcs8(&pkcs8)
            .map_err(|e| anyhow::anyhow!("Invalid Ed25519 PKCS#8 key: {e}"))?;
        Ok(Self { pkcs8, key_pair })
    }

    /// Serializes the private key in PKCS#8 format as URL-safe base64 (no padding).
    pub fn to_pkcs8_b64(&self) -> String {
        URL_SAFE_NO_PAD.encode(&self.pkcs8)
    }

    /// Returns the raw 32-byte Ed25519 public key encoded as URL-safe base64 (no padding).
    pub fn public_key_b64(&self) -> String {
        URL_SAFE_NO_PAD.encode(self.key_pair.public_key().as_ref())
    }

    /// Returns the key thumbprint: base64url(SHA-256(raw 32-byte Ed25519 public key)).
    pub fn thumbprint(&self) -> String {
        sha256_b64url(self.key_pair.public_key().as_ref())
    }

    fn sign(&self, message: &[u8]) -> Vec<u8> {
        self.key_pair.sign(message).as_ref().to_vec()
    }
}

/// Wire payload carried in the `DPoP` HTTP request header (base64url JSON).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DpopProof {
    pub jti: String,
    pub htm: String,
    pub htu: String,
    pub iat: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ath: Option<String>,
    pub pub_key: String,
    pub sig: String,
}

/// Verified details extracted from a valid DPoP proof.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedDpop {
    pub jti: String,
    pub thumbprint: String,
    pub public_key_b64: String,
    pub iat: i64,
}

fn canonical_dpop_message(htm: &str, htu: &str, iat: i64, jti: &str, ath: Option<&str>) -> String {
    format!("{htm}\n{htu}\n{iat}\n{jti}\n{}", ath.unwrap_or(""))
}

/// Signs a DPoP proof for a single HTTP request and returns the encoded header value.
pub fn sign_dpop_proof(
    key: &ClientIdentityKey,
    method: &str,
    path_and_query: &str,
    access_token: Option<&str>,
    now_secs: i64,
) -> Result<String> {
    let htm = method.trim().to_ascii_uppercase();
    if htm.is_empty() {
        bail!("DPoP HTTP method must not be empty");
    }
    if path_and_query.is_empty() || !path_and_query.starts_with('/') {
        bail!("DPoP target path_and_query must start with '/'");
    }

    let jti = Uuid::new_v4().to_string();
    let ath = access_token.map(|token| sha256_b64url(token.as_bytes()));
    let message = canonical_dpop_message(&htm, path_and_query, now_secs, &jti, ath.as_deref());
    let signature = key.sign(message.as_bytes());

    let proof = DpopProof {
        jti,
        htm,
        htu: path_and_query.to_string(),
        iat: now_secs,
        ath,
        pub_key: key.public_key_b64(),
        sig: URL_SAFE_NO_PAD.encode(signature),
    };

    let json = serde_json::to_vec(&proof)?;
    Ok(URL_SAFE_NO_PAD.encode(json))
}

/// Verifies a DPoP proof header value against request metadata, optional access
/// token hash (`ath`), optional bound key thumbprint, clock window, and replay guard.
pub fn verify_dpop_proof(
    header_value: &str,
    expected_method: &str,
    expected_path_and_query: &str,
    expected_access_token: Option<&str>,
    expected_thumbprint: Option<&str>,
    now_secs: i64,
    replay_guard: &ReplayGuard,
) -> Result<VerifiedDpop> {
    let raw_json = URL_SAFE_NO_PAD
        .decode(header_value.trim())
        .map_err(|e| anyhow::anyhow!("Invalid DPoP header encoding: {e}"))?;
    let proof: DpopProof = serde_json::from_slice(&raw_json)
        .map_err(|e| anyhow::anyhow!("Invalid DPoP proof payload: {e}"))?;

    if proof.jti.is_empty() || proof.jti.len() > 128 {
        bail!("Invalid DPoP jti");
    }

    let expected_htm = expected_method.trim().to_ascii_uppercase();
    if proof.htm != expected_htm {
        bail!(
            "DPoP method mismatch: expected '{expected_htm}', got '{}'",
            proof.htm
        );
    }

    if proof.htu != expected_path_and_query {
        bail!(
            "DPoP target mismatch: expected '{expected_path_and_query}', got '{}'",
            proof.htu
        );
    }

    let skew = (now_secs - proof.iat).abs();
    if skew > DPOP_CLOCK_SKEW_SECS {
        bail!("DPoP proof timestamp outside allowed ±{DPOP_CLOCK_SKEW_SECS}s window");
    }

    match (expected_access_token, proof.ath.as_deref()) {
        (Some(token), Some(provided_ath)) => {
            let expected_ath = sha256_b64url(token.as_bytes());
            if !constant_time_eq(expected_ath.as_bytes(), provided_ath.as_bytes()) {
                bail!("DPoP access token hash (ath) mismatch");
            }
        }
        (Some(_), None) => bail!("DPoP proof is missing required 'ath' claim"),
        (None, Some(_)) => bail!("Unexpected 'ath' claim on unauthenticated DPoP proof"),
        (None, None) => {}
    }

    let pub_key_bytes = URL_SAFE_NO_PAD
        .decode(proof.pub_key.trim())
        .map_err(|e| anyhow::anyhow!("Invalid DPoP public key encoding: {e}"))?;
    if pub_key_bytes.len() != 32 {
        bail!("Invalid Ed25519 public key length");
    }

    let thumbprint = sha256_b64url(&pub_key_bytes);
    if let Some(expected_tp) = expected_thumbprint
        && !constant_time_eq(thumbprint.as_bytes(), expected_tp.as_bytes())
    {
        bail!("DPoP key thumbprint does not match bound session key");
    }

    let sig_bytes = URL_SAFE_NO_PAD
        .decode(proof.sig.trim())
        .map_err(|e| anyhow::anyhow!("Invalid DPoP signature encoding: {e}"))?;
    if sig_bytes.len() != 64 {
        bail!("Invalid Ed25519 signature length");
    }

    let canonical = canonical_dpop_message(
        &proof.htm,
        &proof.htu,
        proof.iat,
        &proof.jti,
        proof.ath.as_deref(),
    );
    UnparsedPublicKey::new(&ED25519, &pub_key_bytes)
        .verify(canonical.as_bytes(), &sig_bytes)
        .map_err(|_| anyhow::anyhow!("DPoP Ed25519 signature verification failed"))?;

    // Only consume the JTI after all cryptographic & claim checks succeed.
    replay_guard.check_and_record(&proof.jti, now_secs)?;

    Ok(VerifiedDpop {
        jti: proof.jti,
        thumbprint,
        public_key_b64: proof.pub_key,
        iat: proof.iat,
    })
}

/// Thread-safe bounded replay cache rejecting duplicate DPoP `jti` values.
pub struct ReplayGuard {
    entries: Mutex<HashMap<String, i64>>,
    max_entries: usize,
    ttl_secs: i64,
}

impl Default for ReplayGuard {
    fn default() -> Self {
        Self::new(DEFAULT_REPLAY_MAX_ENTRIES, DEFAULT_REPLAY_TTL_SECS)
    }
}

impl ReplayGuard {
    /// Creates a replay guard retaining at most `max_entries` JTIs for `ttl_secs`.
    pub fn new(max_entries: usize, ttl_secs: i64) -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            max_entries: max_entries.max(1),
            ttl_secs: ttl_secs.max(1),
        }
    }

    /// Rejects `jti` if already seen and unexpired; otherwise records it.
    pub fn check_and_record(&self, jti: &str, now_secs: i64) -> Result<()> {
        let mut map = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        map.retain(|_, &mut expires_at| expires_at > now_secs);

        if map.contains_key(jti) {
            bail!("DPoP proof replay detected (duplicate jti)");
        }

        while map.len() >= self.max_entries {
            if let Some(oldest_key) = map
                .iter()
                .min_by_key(|(_, expires_at)| **expires_at)
                .map(|(k, _)| k.clone())
            {
                map.remove(&oldest_key);
            } else {
                break;
            }
        }

        map.insert(jti.to_string(), now_secs.saturating_add(self.ttl_secs));
        Ok(())
    }

    /// Number of currently tracked JTIs (useful for tests/diagnostics).
    pub fn len(&self) -> usize {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Read-only authorization scopes granted to a paired Remote Watch client.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ObserveScope {
    RepoCatalog,
    RepoObserve,
    RepoDiff,
}

impl ObserveScope {
    /// Returns the complete set of strictly read-only scopes.
    pub fn read_only_all() -> Vec<Self> {
        vec![Self::RepoCatalog, Self::RepoObserve, Self::RepoDiff]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_key_round_trips_pkcs8_and_thumbprint() {
        let key = ClientIdentityKey::generate().unwrap();
        let encoded = key.to_pkcs8_b64();
        let restored = ClientIdentityKey::from_pkcs8_b64(&encoded).unwrap();
        assert_eq!(key.public_key_b64(), restored.public_key_b64());
        assert_eq!(key.thumbprint(), restored.thumbprint());
        assert_eq!(key.thumbprint().len(), 43); // 32 bytes base64url no-pad
    }

    #[test]
    fn dpop_sign_verify_tamper_replay_and_expiry() {
        let key = ClientIdentityKey::generate().unwrap();
        let other_key = ClientIdentityKey::generate().unwrap();
        let guard = ReplayGuard::default();
        let now = 1_700_000_000i64;
        let token = "secret-access-token-123";

        let header = sign_dpop_proof(&key, "GET", "/v1/repos?limit=10", Some(token), now).unwrap();

        // Wrong method rejected without consuming jti.
        assert!(
            verify_dpop_proof(
                &header,
                "POST",
                "/v1/repos?limit=10",
                Some(token),
                Some(&key.thumbprint()),
                now,
                &guard,
            )
            .is_err()
        );

        // Wrong path rejected.
        assert!(
            verify_dpop_proof(
                &header,
                "GET",
                "/v1/repos",
                Some(token),
                Some(&key.thumbprint()),
                now,
                &guard,
            )
            .is_err()
        );

        // Wrong token rejected.
        assert!(
            verify_dpop_proof(
                &header,
                "GET",
                "/v1/repos?limit=10",
                Some("different-token"),
                Some(&key.thumbprint()),
                now,
                &guard,
            )
            .is_err()
        );

        // Wrong thumbprint rejected.
        assert!(
            verify_dpop_proof(
                &header,
                "GET",
                "/v1/repos?limit=10",
                Some(token),
                Some(&other_key.thumbprint()),
                now,
                &guard,
            )
            .is_err()
        );

        // Outside ±120s window rejected.
        assert!(
            verify_dpop_proof(
                &header,
                "GET",
                "/v1/repos?limit=10",
                Some(token),
                Some(&key.thumbprint()),
                now + DPOP_CLOCK_SKEW_SECS + 1,
                &guard,
            )
            .is_err()
        );

        // Tampered payload rejected.
        let mut tampered: DpopProof =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(&header).unwrap()).unwrap();
        tampered.iat += 1;
        let tampered_header = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&tampered).unwrap());
        assert!(
            verify_dpop_proof(
                &tampered_header,
                "GET",
                "/v1/repos?limit=10",
                Some(token),
                Some(&key.thumbprint()),
                now,
                &guard,
            )
            .is_err()
        );

        // Valid verification succeeds.
        let verified = verify_dpop_proof(
            &header,
            "GET",
            "/v1/repos?limit=10",
            Some(token),
            Some(&key.thumbprint()),
            now + 5,
            &guard,
        )
        .unwrap();
        assert_eq!(verified.thumbprint, key.thumbprint());

        // Replaying the exact same proof is rejected.
        assert!(
            verify_dpop_proof(
                &header,
                "GET",
                "/v1/repos?limit=10",
                Some(token),
                Some(&key.thumbprint()),
                now + 6,
                &guard,
            )
            .is_err()
        );
    }

    #[test]
    fn replay_guard_evicts_expired_and_bounds_size() {
        let guard = ReplayGuard::new(2, 10);
        guard.check_and_record("jti-1", 100).unwrap();
        guard.check_and_record("jti-2", 101).unwrap();
        assert_eq!(guard.len(), 2);

        // Duplicate rejected before expiry.
        assert!(guard.check_and_record("jti-1", 105).is_err());

        // Inserting a third evicts the oldest to maintain bound.
        guard.check_and_record("jti-3", 102).unwrap();
        assert_eq!(guard.len(), 2);

        // After expiry, old JTIs are evicted and space is freed.
        guard.check_and_record("jti-4", 200).unwrap();
        assert_eq!(guard.len(), 1);
    }
}
