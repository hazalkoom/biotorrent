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
/// Remotely submitted targets must not be able to turn the downloader into an internal-network
/// probe (SSRF), so loopback, private, link-local, CGNAT, multicast, unspecified, broadcast,
/// documentation/benchmarking, and reserved ranges are rejected for both address families,
/// including IPv4-mapped IPv6 addresses. Purely numeric checks keep this deterministic and
/// dependency-free so it is safe to call from the Remote API request path.
pub fn is_disallowed_remote_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_disallowed_remote_ipv4(v4),
        IpAddr::V6(v6) => is_disallowed_remote_ipv6(v6),
    }
}

fn is_disallowed_remote_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    ip.is_loopback()
        || ip.is_private()
        // 169.254.0.0/16 link-local, which includes the 169.254.169.254 cloud metadata endpoint.
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_unspecified()
        || ip.is_multicast()
        // 100.64.0.0/10 carrier-grade NAT.
        || (a == 100 && (64..=127).contains(&b))
        // 192.0.0.0/24 IETF protocol assignments.
        || (a == 192 && b == 0 && c == 0)
        // 192.0.2.0/24, 198.51.100.0/24, 203.0.113.0/24 documentation ranges.
        || (a == 192 && b == 0 && c == 2)
        || (a == 198 && b == 51 && c == 100)
        || (a == 203 && b == 0 && c == 113)
        // 198.18.0.0/15 benchmarking.
        || (a == 198 && (18..=19).contains(&b))
        // 240.0.0.0/4 reserved.
        || a >= 240
}

fn is_disallowed_remote_ipv6(ip: Ipv6Addr) -> bool {
    // Collapse IPv4-mapped addresses (`::ffff:127.0.0.1`) onto the IPv4 policy.
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_disallowed_remote_ipv4(v4);
    }
    let seg0 = ip.segments()[0];
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        // fe80::/10 link-local.
        || (seg0 & 0xffc0) == 0xfe80
        // fc00::/7 unique-local.
        || (seg0 & 0xfe00) == 0xfc00
        // 2001:db8::/32 documentation.
        || (seg0 == 0x2001 && ip.segments()[1] == 0x0db8)
}

/// Rejects a resolved target whose address list contains a disallowed network address.
///
/// Split out from the asynchronous DNS lookup so the SSRF policy can be unit-tested
/// deterministically without performing network resolution. `host` is only used in the error
/// message.
///
/// # Errors
///
/// Returns a human-readable reason when any resolved address is disallowed.
pub fn screen_resolved_addrs(
    host: &str,
    addrs: impl IntoIterator<Item = IpAddr>,
) -> Result<(), String> {
    for ip in addrs {
        if is_disallowed_remote_ip(ip) {
            return Err(format!(
                "target host '{host}' resolves to a disallowed network address"
            ));
        }
    }
    Ok(())
}

/// Screens a remotely submitted HTTP(S) URL against the static host policy (no DNS).
///
/// Rejects non-`http`/`https` schemes, missing hosts, obvious local hostnames (`localhost`,
/// `*.localhost`, `*.local`, cloud metadata names), and IP literals in disallowed ranges. A
/// hostname that passes here must still be resolved and re-checked with
/// [`is_disallowed_remote_ip`] by the caller, because it may resolve to a private address.
///
/// # Errors
///
/// Returns a human-readable reason when the URL is malformed or targets a disallowed host.
pub fn screen_remote_http_url(raw: &str) -> Result<(), String> {
    let parsed = Url::parse(raw.trim()).map_err(|err| format!("invalid URL: {err}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(String::from(
            "remote targets must be http:// or https:// URLs",
        ));
    }
    let host = parsed
        .host_str()
        .map(str::trim)
        .filter(|h| !h.is_empty())
        .ok_or_else(|| String::from("target URL must include a host"))?;

    // `Url::host_str` already normalizes numeric IPv4 forms; strip IPv6 brackets for parsing.
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    let lower = bare.to_ascii_lowercase();
    if lower == "localhost"
        || lower.ends_with(".localhost")
        || lower.ends_with(".local")
        || lower == "metadata.google.internal"
    {
        return Err(format!(
            "target host '{host}' is not permitted by remote network policy"
        ));
    }
    if let Ok(ip) = bare.parse::<IpAddr>()
        && is_disallowed_remote_ip(ip)
    {
        return Err(format!(
            "target host '{host}' resolves to a disallowed network address"
        ));
    }
    Ok(())
}

/// Returns a secret-free form of a source URL suitable for UI snapshots and SQLite storage.
///
/// - `magnet:` URIs keep only the `xt` info-hash parameters; tracker URLs (`tr=`) frequently embed
///   private passkeys and are dropped along with every other query parameter.
/// - `http`/`https` URLs keep scheme, host, and path while dropping embedded credentials, the query
///   string (signed/download tokens), and the fragment.
/// - Local file paths (for example a `.torrent` path) and any other value are returned unchanged
///   because they carry no embedded credentials.
pub fn redact_source_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::from("<redacted>");
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("magnet:") {
        return redact_magnet_uri(trimmed);
    }
    if lower.starts_with("http://") || lower.starts_with("https://") {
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
    let mut out = String::from("magnet:?");
    let mut kept = false;
    for (key, value) in parsed.query_pairs() {
        if key == "xt" {
            if kept {
                out.push('&');
            }
            out.push_str("xt=");
            out.push_str(&value);
            kept = true;
        }
    }
    if kept {
        out
    } else {
        String::from("<redacted-magnet>")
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
