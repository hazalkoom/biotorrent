//! Pure domain model for VPN kill-switch, network interface binding, and proxy privacy policy.
//!
//! All evaluation and validation functions here are synchronous, deterministic, and independent of
//! OS-specific APIs or network sockets so they can be unit-tested cleanly on any platform.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use url::Url;

const VPN_PREFIXES: &[&str] = &[
    "tun",
    "tap",
    "wg",
    "utun",
    "ppp",
    "tailscale",
    "mullvad",
    "proton",
    "nordlynx",
    "warp",
    "openvpn",
    "wireguard",
];

/// Operating-system network interface state snapshot inspected by the kill-switch evaluator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkInterfaceInfo {
    /// Interface identifier reported by the OS (for example `"wg0"`, `"tun0"`, or `"eth0"`).
    pub name: String,
    /// Whether the interface is currently administratively and operationally UP.
    pub is_up: bool,
    /// Whether the interface matches known VPN/tunnel naming conventions.
    pub is_vpn_like: bool,
}

/// User-configured privacy and routing policy applied to outgoing HTTP and BitTorrent transfers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkPolicy {
    /// Blocks new transfers and pauses active transfers whenever the required VPN/interface drops.
    pub kill_switch_enabled: bool,
    /// Optional specific interface name to require (for example `"wg0"` or `"ProtonVPN"`).
    /// When `None`, the kill-switch looks for any active VPN-like interface.
    pub required_interface: Option<String>,
    /// Optional validated proxy URL (`http://`, `https://`, `socks5://`, or `socks5h://`) without
    /// embedded credentials.
    pub proxy_url: Option<String>,
    /// Disables BitTorrent DHT UDP traffic whenever a proxy is active to prevent IP leaks.
    pub disable_dht_on_proxy: bool,
}

impl Default for NetworkPolicy {
    fn default() -> Self {
        Self {
            kill_switch_enabled: false,
            required_interface: None,
            proxy_url: None,
            disable_dht_on_proxy: true,
        }
    }
}

/// User-configurable transfer speed, connectivity, and quota-safety settings.
///
/// Uploading/seeding is **disabled by default** to protect metered internet quotas. Users on
/// unlimited connections can enable `allow_upload_and_seeding` in Settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConnectionConfig {
    /// Parallel HTTP `Range` connections for large files (`1..=8`, default `4`).
    pub http_connections: u8,
    /// Fixed TCP/uTP listening port for incoming BitTorrent peers (`0` disables fixed port).
    pub listen_port: u16,
    /// Opt-in UPnP/NAT-PMP router port forwarding (default `false`).
    pub enable_upnp: bool,
    /// Enables uTP alongside TCP when listening for incoming peers (default `true`).
    pub enable_utp: bool,
    /// Maximum peers per torrent (`10..=500`, default `100`).
    pub peer_limit: usize,
    /// Allows BitTorrent uploading and seeding (default `false` to save metered quota).
    pub allow_upload_and_seeding: bool,
}

impl Default for ConnectionConfig {
    fn default() -> Self {
        Self {
            http_connections: 4,
            listen_port: 51413,
            enable_upnp: false,
            enable_utp: true,
            peer_limit: 100,
            allow_upload_and_seeding: false,
        }
    }
}

impl ConnectionConfig {
    /// Clamps numeric bounds into safe operational ranges.
    pub const fn normalized(self) -> Self {
        let http_connections = if self.http_connections < 1 {
            1
        } else if self.http_connections > 8 {
            8
        } else {
            self.http_connections
        };
        let peer_limit = if self.peer_limit < 10 {
            10
        } else if self.peer_limit > 500 {
            500
        } else {
            self.peer_limit
        };
        Self {
            http_connections,
            listen_port: self.listen_port,
            enable_upnp: self.enable_upnp,
            enable_utp: self.enable_utp,
            peer_limit,
            allow_upload_and_seeding: self.allow_upload_and_seeding,
        }
    }
}

/// Result of evaluating a [`NetworkPolicy`] against the active OS interface list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KillSwitchDecision {
    /// Transfers may start and continue normally.
    Allow,
    /// Transfers must be blocked or paused because the VPN/interface requirement is unmet.
    Block {
        /// User-facing explanation suitable for status banners and error messages.
        reason: String,
    },
}

/// Returns `true` when `name` matches common VPN/tunnel interface naming conventions.
pub fn is_vpn_interface_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    VPN_PREFIXES.iter().any(|prefix| lower.starts_with(prefix))
}

/// Validates and normalizes an optional proxy URL (`http`, `https`, `socks5`, `socks5h`).
///
/// Rejects URLs without a host, unsupported schemes, and URLs containing embedded username or
/// password credentials so plain-text secrets are never stored in SQLite.
///
/// # Errors
///
/// Returns a descriptive error string when the URL is malformed, uses an unsupported scheme,
/// lacks a hostname, or embeds credentials.
pub fn validate_proxy_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let parsed = Url::parse(trimmed).map_err(|err| format!("invalid proxy URL: {err}"))?;
    if !matches!(parsed.scheme(), "http" | "https" | "socks5" | "socks5h") {
        return Err(String::from(
            "proxy URL scheme must be http, https, socks5, or socks5h",
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(String::from(
            "proxy credentials must not be embedded in the proxy URL",
        ));
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        return Err(String::from("proxy URL must include a hostname"));
    }
    Ok(trimmed.to_owned())
}

/// Masks any embedded credentials in a proxy URL before UI display or diagnostics.
pub fn redact_proxy_url(raw: &str) -> String {
    let trimmed = raw.trim();
    let Ok(mut parsed) = Url::parse(trimmed) else {
        return String::from("<invalid-proxy-url>");
    };
    if !parsed.username().is_empty() || parsed.password().is_some() {
        let _ = parsed.set_username("***");
        let _ = parsed.set_password(None);
    }
    parsed.into()
}

/// Returns `true` when `ip` must never be contacted by a remotely submitted download.
///
/// Remotely submitted targets must not turn the downloader into an internal-network probe (SSRF),
/// so loopback, private, link-local, CGNAT, multicast, unspecified, broadcast,
/// documentation/benchmarking and reserved ranges are rejected for both address families,
/// including IPv4-mapped IPv6 addresses.
pub fn is_disallowed_remote_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ipv4) => is_disallowed_remote_ipv4(ipv4),
        IpAddr::V6(ipv6) => is_disallowed_remote_ipv6(ipv6),
    }
}

fn is_disallowed_remote_ipv4(ip: Ipv4Addr) -> bool {
    let (first, second, third) = {
        let octets = ip.octets();
        (octets[0], octets[1], octets[2])
    };
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local() // 169.254.0.0/16, includes the cloud metadata endpoint.
        || ip.is_broadcast()
        || ip.is_unspecified()
        || ip.is_multicast()
        || (first == 100 && (64..=127).contains(&second)) // 100.64.0.0/10 CGNAT.
        || (first == 192 && second == 0 && third == 0) // 192.0.0.0/24 IETF assignments.
        || (first == 192 && second == 0 && third == 2) // 192.0.2.0/24 documentation.
        || (first == 198 && second == 51 && third == 100) // 198.51.100.0/24 documentation.
        || (first == 203 && second == 0 && third == 113) // 203.0.113.0/24 documentation.
        || (first == 198 && (18..=19).contains(&second)) // 198.18.0.0/15 benchmarking.
        || first >= 240 // 240.0.0.0/4 reserved.
}

fn is_disallowed_remote_ipv6(ip: Ipv6Addr) -> bool {
    // Collapse IPv4-mapped addresses (`::ffff:127.0.0.1`) onto the IPv4 policy.
    if let Some(ipv4) = ip.to_ipv4_mapped() {
        return is_disallowed_remote_ipv4(ipv4);
    }
    let segments = ip.segments();
    let first = segments[0];
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || (first & 0xffc0) == 0xfe80 // fe80::/10 link-local.
        || (first & 0xfe00) == 0xfc00 // fc00::/7 unique-local.
        || (first == 0x2001 && segments[1] == 0x0db8) // 2001:db8::/32 documentation.
}

/// Human-readable reason shared by the SSRF checks. `host` is only used in the message.
fn disallowed_address_reason(host: &str) -> String {
    format!("target host '{host}' resolves to a disallowed network address")
}

/// Rejects a host whose resolved address list contains a disallowed network address.
///
/// Split from the asynchronous DNS lookup so the SSRF policy is unit-testable without network
/// access.
///
/// # Errors
///
/// Returns a reason when any resolved address is disallowed.
pub fn screen_resolved_addrs(
    host: &str,
    addresses: impl IntoIterator<Item = IpAddr>,
) -> Result<(), String> {
    if addresses.into_iter().any(is_disallowed_remote_ip) {
        return Err(disallowed_address_reason(host));
    }
    Ok(())
}

/// Screens a remotely submitted HTTP(S) URL against the static host policy (no DNS).
///
/// Rejects non-`http`/`https` schemes, missing hosts, obvious local hostnames (`localhost`,
/// `*.localhost`, `*.local`, cloud metadata names) and IP literals in disallowed ranges. Returns
/// the parsed URL so callers can reuse the host and port; a hostname that passes here must still be
/// resolved and re-checked with [`screen_resolved_addrs`] because it may resolve to a private
/// address.
///
/// # Errors
///
/// Returns a reason when the URL is malformed or targets a disallowed host.
pub fn screen_remote_http_url(raw: &str) -> Result<Url, String> {
    let parsed = Url::parse(raw.trim()).map_err(|err| format!("invalid URL: {err}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(String::from(
            "remote targets must be http:// or https:// URLs",
        ));
    }
    let host = parsed
        .host_str()
        .map(str::trim)
        .filter(|host| !host.is_empty())
        .ok_or_else(|| String::from("target URL must include a host"))?;

    // `Url::host_str` already normalizes numeric IPv4 forms; strip IPv6 brackets for parsing.
    let literal = host.trim_start_matches('[').trim_end_matches(']');
    let lowercase = literal.to_ascii_lowercase();
    if lowercase == "localhost"
        || lowercase.ends_with(".localhost")
        || lowercase.ends_with(".local")
        || lowercase == "metadata.google.internal"
    {
        return Err(format!(
            "target host '{host}' is not permitted by remote network policy"
        ));
    }
    if let Ok(ip) = literal.parse::<IpAddr>()
        && is_disallowed_remote_ip(ip)
    {
        return Err(disallowed_address_reason(host));
    }
    Ok(parsed)
}

/// Returns a secret-free form of a source URL suitable for UI snapshots and SQLite storage.
///
/// `magnet:` URIs keep only `xt` info-hash parameters, because tracker (`tr=`) URLs frequently
/// embed private passkeys. `http`/`https` URLs keep scheme, host and path while dropping embedded
/// credentials, the query string (signed tokens) and the fragment. Local paths and any other value
/// carry no embedded credentials and are returned unchanged.
pub fn redact_source_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::from("<redacted>");
    }
    let lowercase = trimmed.to_ascii_lowercase();
    if lowercase.starts_with("magnet:") {
        return redact_magnet_uri(trimmed);
    }
    if lowercase.starts_with("http://") || lowercase.starts_with("https://") {
        let Ok(mut parsed) = Url::parse(trimmed) else {
            return String::from("<redacted>");
        };
        let _ = parsed.set_username("");
        let _ = parsed.set_password(None);
        parsed.set_query(None);
        parsed.set_fragment(None);
        return parsed.into();
    }
    trimmed.to_owned()
}

fn redact_magnet_uri(uri: &str) -> String {
    let Ok(parsed) = Url::parse(uri) else {
        return String::from("<redacted-magnet>");
    };
    let info_hashes: Vec<String> = parsed
        .query_pairs()
        .filter(|(key, _)| key == "xt")
        .map(|(_, value)| format!("xt={value}"))
        .collect();
    if info_hashes.is_empty() {
        String::from("<redacted-magnet>")
    } else {
        format!("magnet:?{}", info_hashes.join("&"))
    }
}

/// Evaluates whether transfers are permitted under `policy` given `interfaces`.
///
/// Zero I/O is performed; pass snapshots from the OS adapter or synthetic test fixtures.
pub fn evaluate_kill_switch(
    policy: &NetworkPolicy,
    interfaces: &[NetworkInterfaceInfo],
) -> KillSwitchDecision {
    if !policy.kill_switch_enabled {
        return KillSwitchDecision::Allow;
    }

    if let Some(required) = policy
        .required_interface
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let matched_up = interfaces
            .iter()
            .any(|iface| iface.is_up && iface.name.eq_ignore_ascii_case(required));
        return if matched_up {
            KillSwitchDecision::Allow
        } else {
            KillSwitchDecision::Block {
                reason: format!(
                    "VPN Kill-Switch active: required interface '{required}' is not UP"
                ),
            }
        };
    }

    let any_vpn_up = interfaces
        .iter()
        .any(|iface| iface.is_up && iface.is_vpn_like);
    if any_vpn_up {
        KillSwitchDecision::Allow
    } else {
        KillSwitchDecision::Block {
            reason: String::from("VPN Kill-Switch active: no active VPN interface detected"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn iface(name: &str, is_up: bool) -> NetworkInterfaceInfo {
        NetworkInterfaceInfo {
            name: String::from(name),
            is_up,
            is_vpn_like: is_vpn_interface_name(name),
        }
    }

    #[test]
    fn vpn_interface_name_recognizes_common_tunnels_and_skips_lan() {
        assert!(is_vpn_interface_name("wg0"));
        assert!(is_vpn_interface_name("tun0"));
        assert!(is_vpn_interface_name("utun4"));
        assert!(is_vpn_interface_name("ProtonVPN"));
        assert!(is_vpn_interface_name("NordLynx"));
        assert!(is_vpn_interface_name("tailscale0"));
        assert!(!is_vpn_interface_name("eth0"));
        assert!(!is_vpn_interface_name("wlan0"));
        assert!(!is_vpn_interface_name(""));
    }

    #[test]
    fn validate_proxy_url_allows_safe_schemes_and_rejects_credentials() {
        assert_eq!(
            validate_proxy_url("  socks5://127.0.0.1:1080  ").expect("valid socks5"),
            "socks5://127.0.0.1:1080"
        );
        assert!(validate_proxy_url("https://proxy.local:8443").is_ok());
        assert!(validate_proxy_url("ftp://proxy.local:21").is_err());
        assert!(validate_proxy_url("socks5://user:secret@127.0.0.1:1080").is_err());
        assert!(validate_proxy_url("http://user@127.0.0.1:8080").is_err());
    }

    #[test]
    fn redact_proxy_url_masks_credentials() {
        let masked = redact_proxy_url("socks5://alice:hunter2@127.0.0.1:1080");
        assert!(!masked.contains("alice"));
        assert!(!masked.contains("hunter2"));
        assert!(masked.contains("127.0.0.1:1080"));
    }

    #[test]
    fn disallowed_remote_ip_rejects_internal_ranges_and_allows_public() {
        for raw in [
            "127.0.0.1",
            "10.0.0.5",
            "172.16.0.1",
            "192.168.1.10",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "255.255.255.255",
            "224.0.0.1",
            "198.18.0.1",
            "240.0.0.1",
            "::1",
            "fe80::1",
            "fc00::1",
            "2001:db8::1",
            "::ffff:127.0.0.1",
        ] {
            let ip: IpAddr = raw.parse().expect("valid ip literal");
            assert!(is_disallowed_remote_ip(ip), "{raw} must be disallowed");
        }
        for raw in [
            "8.8.8.8",
            "1.1.1.1",
            "93.184.216.34",
            "2606:4700:4700::1111",
        ] {
            let ip: IpAddr = raw.parse().expect("valid ip literal");
            assert!(!is_disallowed_remote_ip(ip), "{raw} must be allowed");
        }
    }

    #[test]
    fn screen_resolved_addrs_rejects_private_dns_results() {
        let public: Vec<IpAddr> = vec![
            "93.184.216.34".parse().expect("v4"),
            "2606:4700:4700::1111".parse().expect("v6"),
        ];
        assert!(screen_resolved_addrs("example.test", public).is_ok());

        // A public name that rebinds to a private address must be rejected.
        let mixed: Vec<IpAddr> = vec![
            "93.184.216.34".parse().expect("v4"),
            "10.1.2.3".parse().expect("private"),
        ];
        assert!(screen_resolved_addrs("rebind.example", mixed).is_err());

        let loopback_v6: Vec<IpAddr> = vec!["::1".parse().expect("v6")];
        assert!(screen_resolved_addrs("localhost6.example", loopback_v6).is_err());
    }

    #[test]
    fn screen_remote_http_url_rejects_local_targets_and_allows_public() {
        for raw in [
            "http://127.0.0.1/secret",
            "https://192.168.0.10/admin",
            "http://169.254.169.254/latest/meta-data/",
            "http://[::1]/",
            "http://localhost/",
            "http://router.local/",
            "http://metadata.google.internal/",
            "ftp://example.com/file.iso",
            "file:///etc/passwd",
        ] {
            assert!(
                screen_remote_http_url(raw).is_err(),
                "{raw} must be rejected"
            );
        }
        assert!(screen_remote_http_url("https://93.184.216.34/file.iso").is_ok());
        assert!(screen_remote_http_url("http://8.8.8.8/").is_ok());
    }

    #[test]
    fn redact_source_url_strips_magnet_passkeys_and_signed_query_secrets() {
        assert_eq!(
            redact_source_url(
                "magnet:?xt=urn:btih:abcdef123456&tr=http://passkey.example/announce"
            ),
            "magnet:?xt=urn:btih:abcdef123456"
        );
        assert_eq!(
            redact_source_url("https://user:pass@cdn.example.com/file.iso?sig=secret#frag"),
            "https://cdn.example.com/file.iso"
        );
        assert_eq!(redact_source_url("/tmp/show.torrent"), "/tmp/show.torrent");
        assert_eq!(redact_source_url(""), "<redacted>");
    }

    #[test]
    fn kill_switch_enforces_auto_vpn_and_pinned_interface() {
        let off = NetworkPolicy::default();
        assert_eq!(evaluate_kill_switch(&off, &[]), KillSwitchDecision::Allow);

        let auto_on = NetworkPolicy {
            kill_switch_enabled: true,
            ..Default::default()
        };
        assert!(matches!(
            evaluate_kill_switch(&auto_on, &[iface("eth0", true), iface("wg0", false)]),
            KillSwitchDecision::Block { .. }
        ));
        assert_eq!(
            evaluate_kill_switch(&auto_on, &[iface("eth0", true), iface("wg0", true)]),
            KillSwitchDecision::Allow
        );

        let pinned = NetworkPolicy {
            kill_switch_enabled: true,
            required_interface: Some(String::from("ProtonVPN")),
            ..Default::default()
        };
        assert!(matches!(
            evaluate_kill_switch(&pinned, &[iface("wg0", true), iface("ProtonVPN", false)]),
            KillSwitchDecision::Block { .. }
        ));
        assert_eq!(
            evaluate_kill_switch(&pinned, &[iface("protonvpn", true)]),
            KillSwitchDecision::Allow
        );
    }

    #[test]
    fn connection_config_defaults_are_safe_and_normalized() {
        let def = ConnectionConfig::default();
        assert_eq!(def.http_connections, 4);
        assert!(!def.enable_upnp);
        assert!(def.enable_utp);
        assert!(!def.allow_upload_and_seeding);
        assert_eq!(def.peer_limit, 100);

        let clamped = ConnectionConfig {
            http_connections: 99,
            peer_limit: 2,
            ..def
        }
        .normalized();
        assert_eq!(clamped.http_connections, 8);
        assert_eq!(clamped.peer_limit, 10);
    }
}
