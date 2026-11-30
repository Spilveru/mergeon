//! Tailscale and loopback network boundary validation.
//!
//! Mergeon Remote Watch is strictly scoped to Tailscale (CGNAT `100.64.0.0/10`,
//! Tailscale ULA IPv6 `fd7a:115c:a1e0::/48`, `*.ts.net` MagicDNS) and local
//! loopback peers. Public internet / arbitrary LAN peers are rejected.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use anyhow::{Result, bail};
use url::Url;

/// Returns `true` if `ip` belongs to the Tailscale IPv4 CGNAT range
/// (`100.64.0.0/10`) or Tailscale IPv6 ULA prefix (`fd7a:115c:a1e0::/48`).
pub fn is_tailscale_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_tailscale_ipv4(v4),
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                is_tailscale_ipv4(mapped)
            } else {
                is_tailscale_ipv6(v6)
            }
        }
    }
}

fn is_tailscale_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, _, _] = ip.octets();
    a == 100 && (b & 0b1100_0000) == 64
}

fn is_tailscale_ipv6(ip: Ipv6Addr) -> bool {
    let [s0, s1, s2, ..] = ip.segments();
    s0 == 0xfd7a && s1 == 0x115c && s2 == 0xa1e0
}

/// Returns `true` if `ip` is a loopback address (`127.0.0.0/8`, `::1`, or
/// IPv4-mapped loopback).
pub fn is_loopback_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
    }
}

/// Returns `true` if `ip` is permitted to connect to a Mergeon Remote Watch host
/// (Tailscale or loopback).
pub fn is_allowed_peer_ip(ip: IpAddr) -> bool {
    is_tailscale_ip(ip) || is_loopback_ip(ip)
}

/// Returns `true` if `host` is a permitted target host for a Remote Watch URL:
/// loopback (`localhost`, `127.0.0.1`, `::1`), a Tailscale IP, or a `*.ts.net`
/// MagicDNS hostname.
pub fn is_allowed_tailscale_host(host: &str) -> bool {
    let trimmed = host.trim();
    if trimmed.is_empty() {
        return false;
    }

    // Strip optional IPv6 brackets from URL host representations (`[::1]`).
    let unbracketed = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);

    if unbracketed.eq_ignore_ascii_case("localhost") {
        return true;
    }

    if let Ok(ip) = unbracketed.parse::<IpAddr>() {
        return is_allowed_peer_ip(ip);
    }

    is_valid_ts_net_hostname(unbracketed)
}

fn is_valid_ts_net_hostname(host: &str) -> bool {
    let lower = host.trim_end_matches('.').to_ascii_lowercase();
    let Some(prefix) = lower.strip_suffix(".ts.net") else {
        return false;
    };
    if prefix.is_empty() {
        return false;
    }

    prefix.split('.').all(|label| {
        !label.is_empty()
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    })
}

/// Parses and validates a Remote Watch base URL.
///
/// Only `http` and `https` schemes targeting a Tailscale or loopback host are
/// permitted.
pub fn validate_tailscale_url(raw: &str) -> Result<Url> {
    let url = Url::parse(raw.trim()).map_err(|e| anyhow::anyhow!("Invalid remote URL: {e}"))?;
    match url.scheme() {
        "http" | "https" => {}
        other => bail!("Unsupported remote URL scheme '{other}' (expected http or https)"),
    }

    let Some(host) = url.host_str() else {
        bail!("Remote URL is missing a host");
    };

    if !is_allowed_tailscale_host(host) {
        bail!(
            "Remote host '{host}' is not a Tailscale (*.ts.net, 100.64.0.0/10, fd7a:115c:a1e0::/48) or loopback address"
        );
    }

    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_tailscale_ipv4_and_ipv6_ranges() {
        assert!(is_tailscale_ip("100.64.0.1".parse().unwrap()));
        assert!(is_tailscale_ip("100.100.100.100".parse().unwrap()));
        assert!(is_tailscale_ip("100.127.255.254".parse().unwrap()));
        assert!(!is_tailscale_ip("100.63.255.255".parse().unwrap()));
        assert!(!is_tailscale_ip("100.128.0.1".parse().unwrap()));
        assert!(!is_tailscale_ip("192.168.1.10".parse().unwrap()));
        assert!(!is_tailscale_ip("8.8.8.8".parse().unwrap()));

        assert!(is_tailscale_ip("fd7a:115c:a1e0::1".parse().unwrap()));
        assert!(is_tailscale_ip(
            "fd7a:115c:a1e0:ab12:4843:cd96:6251:1234".parse().unwrap()
        ));
        assert!(!is_tailscale_ip("fd7a:115c:a1e1::1".parse().unwrap()));
        assert!(!is_tailscale_ip("2001:4860:4860::8888".parse().unwrap()));
        assert!(is_tailscale_ip("::ffff:100.88.12.34".parse().unwrap()));
    }

    #[test]
    fn validates_loopback_and_allowed_peers() {
        assert!(is_loopback_ip("127.0.0.1".parse().unwrap()));
        assert!(is_loopback_ip("127.0.1.1".parse().unwrap()));
        assert!(is_loopback_ip("::1".parse().unwrap()));
        assert!(is_loopback_ip("::ffff:127.0.0.1".parse().unwrap()));
        assert!(!is_loopback_ip("100.64.0.1".parse().unwrap()));

        assert!(is_allowed_peer_ip("127.0.0.1".parse().unwrap()));
        assert!(is_allowed_peer_ip("::1".parse().unwrap()));
        assert!(is_allowed_peer_ip("100.101.102.103".parse().unwrap()));
        assert!(is_allowed_peer_ip("fd7a:115c:a1e0::42".parse().unwrap()));
        assert!(!is_allowed_peer_ip("10.0.0.5".parse().unwrap()));
        assert!(!is_allowed_peer_ip("192.168.0.1".parse().unwrap()));
    }

    #[test]
    fn validates_allowed_tailscale_hosts() {
        assert!(is_allowed_tailscale_host("localhost"));
        assert!(is_allowed_tailscale_host("LOCALHOST"));
        assert!(is_allowed_tailscale_host("127.0.0.1"));
        assert!(is_allowed_tailscale_host("::1"));
        assert!(is_allowed_tailscale_host("[::1]"));
        assert!(is_allowed_tailscale_host("100.90.1.5"));
        assert!(is_allowed_tailscale_host("[fd7a:115c:a1e0::1]"));
        assert!(is_allowed_tailscale_host("macbook.tail1234.ts.net"));
        assert!(is_allowed_tailscale_host("dev-box.tail-abc.ts.net."));

        assert!(!is_allowed_tailscale_host(""));
        assert!(!is_allowed_tailscale_host("ts.net"));
        assert!(!is_allowed_tailscale_host(".ts.net"));
        assert!(!is_allowed_tailscale_host("evil.ts.net.attacker.com"));
        assert!(!is_allowed_tailscale_host("-bad.ts.net"));
        assert!(!is_allowed_tailscale_host("a..b.ts.net"));
        assert!(!is_allowed_tailscale_host("192.168.1.5"));
        assert!(!is_allowed_tailscale_host("example.com"));
    }

    #[test]
    fn validates_tailscale_urls() {
        assert!(validate_tailscale_url("http://100.64.10.2:7420").is_ok());
        assert!(validate_tailscale_url("https://studio.tail99.ts.net:7420").is_ok());
        assert!(validate_tailscale_url("http://127.0.0.1:7420").is_ok());
        assert!(validate_tailscale_url("http://[::1]:7420").is_ok());
        assert!(validate_tailscale_url("http://[fd7a:115c:a1e0::5]:7420").is_ok());

        assert!(validate_tailscale_url("ftp://100.64.10.2:7420").is_err());
        assert!(validate_tailscale_url("http://192.168.1.20:7420").is_err());
        assert!(validate_tailscale_url("https://example.com:7420").is_err());
    }
}
