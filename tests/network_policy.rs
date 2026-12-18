use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use rustorrent::adapters::http::HttpDownloader;
use rustorrent::adapters::os::{parse_ifconfig_interfaces, parse_netsh_interfaces};
use rustorrent::adapters::persistence::SqliteStore;
use rustorrent::application::AppService;
use rustorrent::domain::network::{
    KillSwitchDecision, NetworkInterfaceInfo, NetworkPolicy, evaluate_kill_switch,
};

fn temp_db_path(label: &str) -> (PathBuf, PathBuf) {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "biotorrent-netpolicy-{label}-{}-{nonce}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let db = dir.join("biotorrent.db");
    (dir, db)
}

#[test]
fn sqlite_persists_network_policy_and_preserves_on_invalid_update() {
    let (dir, db_path) = temp_db_path("persist");

    {
        let store = SqliteStore::open(&db_path).expect("open db");
        let mut service = AppService::new(store);
        service
            .set_network_policy(NetworkPolicy {
                kill_switch_enabled: true,
                required_interface: Some(String::from("  wg0  ")),
                proxy_url: Some(String::from("socks5://127.0.0.1:1080")),
                disable_dht_on_proxy: true,
            })
            .expect("valid policy");

        let err = service
            .set_network_policy(NetworkPolicy {
                kill_switch_enabled: false,
                required_interface: None,
                proxy_url: Some(String::from("http://user:pass@127.0.0.1:8080")),
                disable_dht_on_proxy: false,
            })
            .expect_err("embedded credentials must be rejected");
        assert!(err.contains("credentials"));
    }

    {
        let store = SqliteStore::open(&db_path).expect("reopen db");
        let service = AppService::new(store);
        let loaded = service.network_policy();
        assert!(loaded.kill_switch_enabled);
        assert_eq!(loaded.required_interface.as_deref(), Some("wg0"));
        assert_eq!(loaded.proxy_url.as_deref(), Some("socks5://127.0.0.1:1080"));
        assert!(loaded.disable_dht_on_proxy);
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn kill_switch_and_os_parsers_enforce_vpn_and_pinned_interfaces() {
    let netsh = "\
Admin State    State          Type             Interface Name
-------------------------------------------------------------------------
Enabled        Connected      Dedicated        Ethernet
Enabled        Connected      Dedicated        ProtonVPN TUN
";
    let win = parse_netsh_interfaces(netsh);
    assert_eq!(win.len(), 2);

    let policy = NetworkPolicy {
        kill_switch_enabled: true,
        required_interface: Some(String::from("ProtonVPN TUN")),
        ..Default::default()
    };
    assert_eq!(
        evaluate_kill_switch(&policy, &win),
        KillSwitchDecision::Allow
    );

    let mac = parse_ifconfig_interfaces("lo0 en0 utun3");
    assert_eq!(mac.len(), 2);
    assert!(matches!(
        evaluate_kill_switch(&policy, &mac),
        KillSwitchDecision::Block { .. }
    ));

    let auto_policy = NetworkPolicy {
        kill_switch_enabled: true,
        ..Default::default()
    };
    assert_eq!(
        evaluate_kill_switch(&auto_policy, &mac),
        KillSwitchDecision::Allow
    );
    assert!(matches!(
        evaluate_kill_switch(
            &auto_policy,
            &[NetworkInterfaceInfo {
                name: String::from("eth0"),
                is_up: true,
                is_vpn_like: false,
            }],
        ),
        KillSwitchDecision::Block { .. }
    ));
}

#[test]
fn http_downloader_with_proxy_fails_closed_on_socks5_and_accepts_http() {
    let socks_err = HttpDownloader::with_proxy(Some("socks5://127.0.0.1:1080"))
        .err()
        .expect("socks5 proxy must fail closed on HTTP client");
    assert!(socks_err.contains("SOCKS5"));

    assert!(HttpDownloader::with_proxy(Some("http://127.0.0.1:8080")).is_ok());
    assert!(HttpDownloader::with_proxy(None).is_ok());
}
