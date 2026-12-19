//! Pure domain model for VPN kill-switch, network interface binding, and proxy privacy policy.
//!
//! All evaluation and validation functions here are synchronous, deterministic, and independent of
//! OS-specific APIs or network sockets so they can be unit-tested cleanly on any platform.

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
