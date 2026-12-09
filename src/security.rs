use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use sha2::{Digest, Sha256};
use url::Url;

use crate::error::{Result, SyndicrateError};

/// Compute a short, non-reversible SHA-256 hex digest for privacy-safe identifiers and cache keys.
pub fn hash_identifier(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(16);
    for byte in &digest[..8] {
        use std::fmt::Write;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Produce a privacy-preserving log token for a URL.
/// Never exposes domains, paths, tokens, or query parameters.
pub fn redact_url(raw: &str) -> String {
    format!("url#{}", hash_identifier(raw))
}

/// Validate a feed URL's syntax, scheme, and host against SSRF rules.
pub fn validate_feed_url(raw: &str, enforce_ssrf: bool) -> Result<Url> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(SyndicrateError::InvalidInput(
            "URL must not be empty".into(),
        ));
    }

    let url = Url::parse(trimmed)
        .map_err(|e| SyndicrateError::InvalidInput(format!("invalid URL: {e}")))?;

    match url.scheme() {
        "http" | "https" => {}
        scheme => {
            return Err(SyndicrateError::UnsafeUrl(format!(
                "scheme '{scheme}' is not allowed; only http and https are permitted"
            )));
        }
    }

    let host_str = url
        .host_str()
        .ok_or_else(|| SyndicrateError::UnsafeUrl("URL is missing a host".into()))?;

    if !enforce_ssrf {
        return Ok(url);
    }

    let lower = host_str.to_ascii_lowercase();
    if lower == "localhost"
        || lower.ends_with(".localhost")
        || lower.ends_with(".local")
        || lower.ends_with(".internal")
    {
        return Err(SyndicrateError::UnsafeUrl(
            "local or internal hostnames are not permitted".into(),
        ));
    }

    if let Ok(ip) = host_str
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<IpAddr>()
    {
        check_ip_allowed(ip)?;
    }

    Ok(url)
}

/// Resolve a URL's host and verify that every returned IP is publicly routable when `enforce_ssrf` is true.
pub async fn resolve_and_validate_host(url: &Url, enforce_ssrf: bool) -> Result<()> {
    if !enforce_ssrf {
        return Ok(());
    }

    let host = url
        .host_str()
        .ok_or_else(|| SyndicrateError::UnsafeUrl("URL is missing a host".into()))?;
    let port = url.port_or_known_default().unwrap_or(80);

    // If host is already an IP literal, check directly.
    if let Ok(ip) = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<IpAddr>()
    {
        return check_ip_allowed(ip);
    }

    let addrs = tokio::net::lookup_host((host, port))
        .await
        .map_err(|e| SyndicrateError::Network(format!("DNS resolution failed: {e}")))?;

    let mut saw_any = false;
    for addr in addrs {
        saw_any = true;
        check_ip_allowed(addr.ip())?;
    }
    if !saw_any {
        return Err(SyndicrateError::Network(
            "DNS resolution returned no addresses".into(),
        ));
    }
    Ok(())
}

/// Verify an IP address is not loopback, private, link-local, CGNAT, multicast, or unspecified.
pub fn check_ip_allowed(ip: IpAddr) -> Result<()> {
    let blocked = match ip {
        IpAddr::V4(v4) => is_disallowed_ipv4(v4),
        IpAddr::V6(v6) => is_disallowed_ipv6(v6),
    };
    if blocked {
        Err(SyndicrateError::UnsafeUrl(
            "target IP address is in a disallowed private, loopback, or reserved range".into(),
        ))
    } else {
        Ok(())
    }
}

fn is_disallowed_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, _, _] = ip.octets();
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_multicast()
        || ip.is_unspecified()
        // Shared address space / CGNAT (100.64.0.0/10)
        || (a == 100 && (64..=127).contains(&b))
        // Benchmarking (198.18.0.0/15)
        || (a == 198 && (b == 18 || b == 19))
        // Reserved (240.0.0.0/4)
        || a >= 240
}

fn is_disallowed_ipv6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_disallowed_ipv4(v4);
    }
    let seg0 = ip.segments()[0];
    ip.is_loopback()
        || ip.is_multicast()
        || ip.is_unspecified()
        // Unique local (fc00::/7)
        || (seg0 & 0xfe00) == 0xfc00
        // Link-local unicast (fe80::/10)
        || (seg0 & 0xffc0) == 0xfe80
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_disallowed_schemes_and_private_targets() {
        assert!(validate_feed_url("file:///etc/passwd", true).is_err());
        assert!(validate_feed_url("ftp://example.com/feed.xml", true).is_err());
        assert!(validate_feed_url("http://localhost:8080/rss", true).is_err());
        assert!(validate_feed_url("http://127.0.0.1/rss", true).is_err());
        assert!(validate_feed_url("http://169.254.169.254/latest/meta-data/", true).is_err());
        assert!(validate_feed_url("http://10.0.0.5/rss", true).is_err());
        assert!(validate_feed_url("http://192.168.1.10/rss", true).is_err());
        assert!(validate_feed_url("http://172.16.0.1/rss", true).is_err());
        assert!(validate_feed_url("http://100.64.0.1/rss", true).is_err());
        assert!(validate_feed_url("http://[::1]/rss", true).is_err());
        assert!(validate_feed_url("http://[::ffff:127.0.0.1]/rss", true).is_err());
        assert!(validate_feed_url("http://[fe80::1]/rss", true).is_err());
        assert!(validate_feed_url("http://[fc00::1]/rss", true).is_err());
        assert!(validate_feed_url("http://my-service.internal/feed", true).is_err());
    }

    #[test]
    fn allows_public_https_and_local_when_guard_disabled() {
        assert!(validate_feed_url("https://blog.rust-lang.org/feed.xml", true).is_ok());
        assert!(validate_feed_url("http://127.0.0.1:9999/feed.xml", false).is_ok());
    }

    #[test]
    fn redact_url_never_leaks_source_info() {
        let secret_url = "https://private.patreon.com/rss/user?auth=super-secret-token-123";
        let redacted = redact_url(secret_url);
        assert!(redacted.starts_with("url#"));
        assert!(!redacted.contains("patreon"));
        assert!(!redacted.contains("super-secret"));
        assert_eq!(redacted, redact_url(secret_url));
    }
}
