//! Human-friendly pairing codes and `mergeon://pair?...` URI parsing.

use std::net::IpAddr;

use anyhow::{Result, bail};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use url::Url;

use crate::dto::DEFAULT_PORT;
use crate::tailscale::{is_allowed_tailscale_host, validate_tailscale_url};

/// Unambiguous pairing alphabet (excludes `0`, `O`, `1`, `I`, `L`).
const PAIRING_ALPHABET: &[u8] = b"ABCDEFGHJKMNPQRSTUVWXYZ23456789";
const PAIRING_CODE_RAW_LEN: usize = 12;

/// Generates a cryptographically random, human-friendly 12-character pairing code
/// formatted as `XXXX-YYYY-ZZZZ` (excluding ambiguous `0/O/1/I/L`).
pub fn generate_pairing_code() -> Result<String> {
    let rng = SystemRandom::new();
    let alphabet_len = PAIRING_ALPHABET.len();
    // Largest multiple of alphabet_len fitting in u8 for unbiased rejection sampling.
    let limit = (256 / alphabet_len) * alphabet_len;

    let mut chars = Vec::with_capacity(PAIRING_CODE_RAW_LEN);
    let mut buf = [0u8; 32];

    while chars.len() < PAIRING_CODE_RAW_LEN {
        rng.fill(&mut buf)
            .map_err(|_| anyhow::anyhow!("Failed to generate system randomness"))?;
        for &byte in &buf {
            if (byte as usize) < limit {
                chars.push(PAIRING_ALPHABET[(byte as usize) % alphabet_len] as char);
                if chars.len() == PAIRING_CODE_RAW_LEN {
                    break;
                }
            }
        }
    }

    Ok(format!(
        "{}-{}-{}",
        chars[0..4].iter().collect::<String>(),
        chars[4..8].iter().collect::<String>(),
        chars[8..12].iter().collect::<String>(),
    ))
}

/// Normalizes a user-entered pairing code (ignoring whitespace/hyphens and case)
/// into the canonical `XXXX-YYYY-ZZZZ` representation.
pub fn normalize_pairing_code(raw: &str) -> Result<String> {
    let cleaned: String = raw
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .map(|c| c.to_ascii_uppercase())
        .collect();

    if cleaned.len() != PAIRING_CODE_RAW_LEN {
        bail!(
            "Invalid pairing code length: expected {PAIRING_CODE_RAW_LEN} characters, got {}",
            cleaned.len()
        );
    }

    for byte in cleaned.bytes() {
        if !PAIRING_ALPHABET.contains(&byte) {
            bail!("Invalid character '{}' in pairing code", byte as char);
        }
    }

    Ok(format!(
        "{}-{}-{}",
        &cleaned[0..4],
        &cleaned[4..8],
        &cleaned[8..12]
    ))
}

/// Parsed representation of a `mergeon://pair?...` invite link.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PairingUri {
    pub scheme: String,
    pub host: String,
    pub port: u16,
    pub code: String,
    pub host_id: String,
    pub host_label: String,
}

impl PairingUri {
    /// Formats this pairing descriptor as a `mergeon://pair?...` URI string.
    pub fn to_uri_string(&self) -> String {
        let mut url = Url::parse("mergeon://pair").expect("static pairing URL must parse");
        {
            let mut pairs = url.query_pairs_mut();
            pairs.append_pair("host", &self.host);
            pairs.append_pair("port", &self.port.to_string());
            pairs.append_pair("scheme", &self.scheme);
            pairs.append_pair("code", &self.code);
            pairs.append_pair("id", &self.host_id);
            pairs.append_pair("label", &self.host_label);
        }
        url.into()
    }

    /// Builds and validates the HTTP(S) base URL corresponding to this pairing URI.
    pub fn base_url(&self) -> Result<Url> {
        let formatted_host = match self.host.trim().parse::<IpAddr>() {
            Ok(IpAddr::V6(v6)) => format!("[{v6}]"),
            _ => self.host.trim().to_string(),
        };
        let raw = format!("{}://{}:{}", self.scheme, formatted_host, self.port);
        validate_tailscale_url(&raw)
    }

    /// Parses and validates a `mergeon://pair?...` URI string.
    pub fn parse(input: &str) -> Result<Self> {
        let url =
            Url::parse(input.trim()).map_err(|e| anyhow::anyhow!("Invalid pairing URI: {e}"))?;

        if url.scheme() != "mergeon" {
            bail!(
                "Invalid pairing URI scheme '{}' (expected 'mergeon')",
                url.scheme()
            );
        }

        if url.host_str() != Some("pair") {
            bail!("Invalid pairing URI authority (expected 'mergeon://pair?...')");
        }

        let mut scheme = "http".to_string();
        let mut host: Option<String> = None;
        let mut port: u16 = DEFAULT_PORT;
        let mut code: Option<String> = None;
        let mut host_id = String::new();
        let mut host_label = String::new();

        for (key, value) in url.query_pairs() {
            match key.as_ref() {
                "scheme" => scheme = value.trim().to_ascii_lowercase(),
                "host" => host = Some(value.trim().to_string()),
                "port" => {
                    port = value
                        .trim()
                        .parse::<u16>()
                        .map_err(|_| anyhow::anyhow!("Invalid port '{value}' in pairing URI"))?;
                }
                "code" => code = Some(value.into_owned()),
                "id" => host_id = value.trim().to_string(),
                "label" => host_label = value.trim().to_string(),
                _ => {}
            }
        }

        if scheme != "http" && scheme != "https" {
            bail!("Invalid target scheme '{scheme}' in pairing URI (expected http or https)");
        }

        let host = host
            .filter(|h| !h.is_empty())
            .ok_or_else(|| anyhow::anyhow!("Pairing URI is missing 'host' parameter"))?;

        let host_clean = host
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(&host)
            .to_string();

        if !is_allowed_tailscale_host(&host_clean) {
            bail!("Pairing URI host '{host_clean}' is not a Tailscale or loopback address");
        }

        if port == 0 {
            bail!("Pairing URI port must be non-zero");
        }

        let raw_code = code
            .filter(|c| !c.trim().is_empty())
            .ok_or_else(|| anyhow::anyhow!("Pairing URI is missing 'code' parameter"))?;
        let normalized_code = normalize_pairing_code(&raw_code)?;

        if host_label.is_empty() {
            host_label = host_clean.clone();
        }

        let parsed = Self {
            scheme,
            host: host_clean,
            port,
            code: normalized_code,
            host_id,
            host_label,
        };
        // Double-check the resulting HTTP(S) base URL.
        let _ = parsed.base_url()?;
        Ok(parsed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_valid_unambiguous_pairing_codes() {
        for _ in 0..50 {
            let code = generate_pairing_code().unwrap();
            assert_eq!(code.len(), 14);
            assert_eq!(&code[4..5], "-");
            assert_eq!(&code[9..10], "-");
            for ch in code.chars() {
                assert!(!matches!(ch, '0' | 'O' | '1' | 'I' | 'L'));
            }
            assert_eq!(normalize_pairing_code(&code).unwrap(), code);
        }
    }

    #[test]
    fn normalizes_and_rejects_ambiguous_codes() {
        assert_eq!(
            normalize_pairing_code("abcd efgh jkmn").unwrap(),
            "ABCD-EFGH-JKMN"
        );
        assert!(normalize_pairing_code("ABCD-0FGH-JKMN").is_err());
        assert!(normalize_pairing_code("ABCD-OFGH-JKMN").is_err());
        assert!(normalize_pairing_code("ABCD-1FGH-JKMN").is_err());
        assert!(normalize_pairing_code("ABCD-IFGH-JKMN").is_err());
        assert!(normalize_pairing_code("ABCD-LFGH-JKMN").is_err());
        assert!(normalize_pairing_code("SHORT").is_err());
    }

    #[test]
    fn pairing_uri_round_trips_and_validates_host() {
        let code = generate_pairing_code().unwrap();
        let uri = PairingUri {
            scheme: "http".into(),
            host: "dev-box.tail42.ts.net".into(),
            port: 7420,
            code: code.clone(),
            host_id: "host-abc".into(),
            host_label: "Studio Mac (Office)".into(),
        };

        let encoded = uri.to_uri_string();
        assert!(encoded.starts_with("mergeon://pair?"));

        let decoded = PairingUri::parse(&encoded).unwrap();
        assert_eq!(decoded, uri);
        assert_eq!(
            decoded.base_url().unwrap().as_str(),
            "http://dev-box.tail42.ts.net:7420/"
        );

        let ipv6_uri = PairingUri {
            scheme: "http".into(),
            host: "fd7a:115c:a1e0::1".into(),
            port: 7420,
            code: code.clone(),
            host_id: "host-v6".into(),
            host_label: "IPv6 Box".into(),
        };
        let ipv6_parsed = PairingUri::parse(&ipv6_uri.to_uri_string()).unwrap();
        assert_eq!(
            ipv6_parsed.base_url().unwrap().as_str(),
            "http://[fd7a:115c:a1e0::1]:7420/"
        );

        let bad = format!(
            "mergeon://pair?host=192.168.1.50&port=7420&scheme=http&code={code}&id=x&label=Bad"
        );
        assert!(PairingUri::parse(&bad).is_err());

        let bad_scheme = format!(
            "https://pair?host=100.64.0.1&port=7420&scheme=http&code={code}&id=x&label=Bad"
        );
        assert!(PairingUri::parse(&bad_scheme).is_err());
    }
}
