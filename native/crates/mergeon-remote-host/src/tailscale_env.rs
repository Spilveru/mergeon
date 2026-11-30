//! Best-effort detection of the local Tailscale node identity via `tailscale status --json`.

use std::net::IpAddr;
use std::process::Command;

use mergeon_remote_protocol::is_tailscale_ip;
use serde::Deserialize;

/// Detected Tailscale network identity of the local machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TailscaleIdentity {
    pub ipv4: Option<String>,
    pub dns_name: Option<String>,
    pub host_name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TailscaleStatusJson {
    #[serde(rename = "Self")]
    self_node: Option<TailscaleSelfNode>,
}

#[derive(Debug, Deserialize)]
struct TailscaleSelfNode {
    #[serde(rename = "TailscaleIPs", default)]
    tailscale_ips: Vec<String>,
    #[serde(rename = "DNSName", default)]
    dns_name: String,
    #[serde(rename = "HostName", default)]
    host_name: String,
}

/// Attempts to query `tailscale status --json` to discover this host's Tailscale
/// IPv4 address, MagicDNS name, and hostname.
///
/// Returns `None` gracefully if the `tailscale` CLI is not installed, not running,
/// or returns unparseable output.
pub fn detect_tailscale_identity() -> Option<TailscaleIdentity> {
    let output = Command::new("tailscale")
        .args(["status", "--json"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_tailscale_status_json(&output.stdout)
}

fn parse_tailscale_status_json(bytes: &[u8]) -> Option<TailscaleIdentity> {
    let parsed: TailscaleStatusJson = serde_json::from_slice(bytes).ok()?;
    let node = parsed.self_node?;

    let ipv4 = node
        .tailscale_ips
        .iter()
        .find_map(|raw| match raw.trim().parse::<IpAddr>() {
            Ok(IpAddr::V4(v4)) if is_tailscale_ip(IpAddr::V4(v4)) => Some(v4.to_string()),
            _ => None,
        });

    let dns_name = {
        let trimmed = node.dns_name.trim().trim_end_matches('.');
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    };

    let host_name = {
        let trimmed = node.host_name.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    };

    if ipv4.is_none() && dns_name.is_none() && host_name.is_none() {
        return None;
    }

    Some(TailscaleIdentity {
        ipv4,
        dns_name,
        host_name,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tailscale_status_json() {
        let sample = br#"{
            "Self": {
                "HostName": "studio-mac",
                "DNSName": "studio-mac.tail1234.ts.net.",
                "TailscaleIPs": ["100.88.12.34", "fd7a:115c:a1e0::1"]
            }
        }"#;
        let id = parse_tailscale_status_json(sample).unwrap();
        assert_eq!(id.ipv4.as_deref(), Some("100.88.12.34"));
        assert_eq!(id.dns_name.as_deref(), Some("studio-mac.tail1234.ts.net"));
        assert_eq!(id.host_name.as_deref(), Some("studio-mac"));
    }

    #[test]
    fn returns_none_on_invalid_or_empty_json() {
        assert!(parse_tailscale_status_json(b"not json").is_none());
        assert!(parse_tailscale_status_json(b"{}").is_none());
    }
}
