//! End-to-end authorization, revocation, and rate-limit tests for the LAN remote API.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use reqwest::StatusCode;
use rustorrent::adapters::InMemoryStore;
use rustorrent::adapters::remote::{
    RemoteConfig, RemoteState, TokenRegistry, TokenScope, start_remote_server,
};
use rustorrent::application::AppService;

fn loopback_config(rate_limit_per_minute: u32) -> RemoteConfig {
    RemoteConfig {
        enabled: true,
        bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        rate_limit_per_minute,
    }
}

#[tokio::test]
async fn remote_api_is_disabled_by_default() {
    let cfg = RemoteConfig::default();
    assert!(!cfg.enabled);
    let state = RemoteState::new(
        AppService::new(InMemoryStore::new()),
        TokenRegistry::default(),
        60,
    );
    assert!(start_remote_server(&cfg, state).await.is_err());
}

#[tokio::test]
async fn unauthenticated_and_revoked_tokens_return_401() {
    let mut tokens = TokenRegistry::default();
    tokens.issue_token("t1", "admin", TokenScope::Control, "tok-admin-1");
    let state = RemoteState::new(AppService::new(InMemoryStore::new()), tokens, 60);
    let mut server = start_remote_server(&loopback_config(60), state.clone())
        .await
        .expect("start remote server");
    let base = format!("http://{}", server.local_addr);
    let client = reqwest::Client::new();

    // Health endpoint is public; downloads endpoint requires Bearer auth.
    let health = client
        .get(format!("{base}/api/v1/health"))
        .send()
        .await
        .expect("health");
    assert_eq!(health.status(), StatusCode::OK);

    let no_auth = client
        .get(format!("{base}/api/v1/downloads"))
        .send()
        .await
        .expect("no auth");
    assert_eq!(no_auth.status(), StatusCode::UNAUTHORIZED);

    let valid = client
        .get(format!("{base}/api/v1/downloads"))
        .bearer_auth("tok-admin-1")
        .send()
        .await
        .expect("valid auth");
    assert_eq!(valid.status(), StatusCode::OK);

    // Revoke token and verify immediate 401 rejection.
    {
        let mut reg = state.tokens.lock().expect("lock tokens");
        assert!(reg.revoke("t1"));
    }
    let revoked = client
        .get(format!("{base}/api/v1/downloads"))
        .bearer_auth("tok-admin-1")
        .send()
        .await
        .expect("revoked auth");
    assert_eq!(revoked.status(), StatusCode::UNAUTHORIZED);

    server.shutdown();
}

#[tokio::test]
async fn readonly_token_can_list_but_cannot_mutate_returns_403() {
    let mut tokens = TokenRegistry::default();
    tokens.issue_token("ro", "viewer", TokenScope::ReadOnly, "tok-read-1");
    let state = RemoteState::new(AppService::new(InMemoryStore::new()), tokens, 60);
    let mut server = start_remote_server(&loopback_config(60), state)
        .await
        .expect("start remote server");
    let base = format!("http://{}", server.local_addr);
    let client = reqwest::Client::new();

    let list = client
        .get(format!("{base}/api/v1/downloads"))
        .bearer_auth("tok-read-1")
        .send()
        .await
        .expect("list");
    assert_eq!(list.status(), StatusCode::OK);

    let add = client
        .post(format!("{base}/api/v1/downloads"))
        .bearer_auth("tok-read-1")
        .json(&serde_json::json!({ "url": "https://example.com/file.iso" }))
        .send()
        .await
        .expect("add");
    assert_eq!(add.status(), StatusCode::FORBIDDEN);

    let del = client
        .delete(format!("{base}/api/v1/downloads/1"))
        .bearer_auth("tok-read-1")
        .send()
        .await
        .expect("delete");
    assert_eq!(del.status(), StatusCode::FORBIDDEN);

    server.shutdown();
}

#[tokio::test]
async fn control_token_can_add_pause_start_stop_and_delete_downloads() {
    let mut tokens = TokenRegistry::default();
    tokens.issue_token("rw", "controller", TokenScope::Control, "tok-ctrl-1");
    let state = RemoteState::new(AppService::new(InMemoryStore::new()), tokens, 60);
    let mut server = start_remote_server(&loopback_config(60), state)
        .await
        .expect("start remote server");
    let base = format!("http://{}", server.local_addr);
    let client = reqwest::Client::new();

    let add = client
        .post(format!("{base}/api/v1/downloads"))
        .bearer_auth("tok-ctrl-1")
        .json(&serde_json::json!({ "url": "https://93.184.216.34/ubuntu.iso" }))
        .send()
        .await
        .expect("add");
    assert_eq!(add.status(), StatusCode::CREATED);
    let added: serde_json::Value = add.json().await.expect("parse id");
    let id = added["id"].as_u64().expect("u64 id");

    let start = client
        .post(format!("{base}/api/v1/downloads/{id}/start"))
        .bearer_auth("tok-ctrl-1")
        .send()
        .await
        .expect("start");
    assert_eq!(start.status(), StatusCode::OK);

    let pause = client
        .post(format!("{base}/api/v1/downloads/{id}/pause"))
        .bearer_auth("tok-ctrl-1")
        .send()
        .await
        .expect("pause");
    assert_eq!(pause.status(), StatusCode::OK);

    let stop = client
        .post(format!("{base}/api/v1/downloads/{id}/stop"))
        .bearer_auth("tok-ctrl-1")
        .send()
        .await
        .expect("stop");
    assert_eq!(stop.status(), StatusCode::OK);

    let del = client
        .delete(format!("{base}/api/v1/downloads/{id}"))
        .bearer_auth("tok-ctrl-1")
        .send()
        .await
        .expect("delete");
    assert_eq!(del.status(), StatusCode::OK);

    let list: serde_json::Value = client
        .get(format!("{base}/api/v1/downloads"))
        .bearer_auth("tok-ctrl-1")
        .send()
        .await
        .expect("list")
        .json()
        .await
        .expect("json list");
    assert_eq!(list.as_array().map(Vec::len), Some(0));

    server.shutdown();
}

#[tokio::test]
async fn rate_limiter_enforces_429_when_limit_exceeded() {
    let mut tokens = TokenRegistry::default();
    tokens.issue_token("rl", "limited", TokenScope::ReadOnly, "tok-rl-1");
    let state = RemoteState::new(AppService::new(InMemoryStore::new()), tokens, 2);
    let mut server = start_remote_server(&loopback_config(2), state)
        .await
        .expect("start remote server");
    let base = format!("http://{}", server.local_addr);
    let client = reqwest::Client::new();

    for _ in 0..2 {
        let res = client
            .get(format!("{base}/api/v1/downloads"))
            .bearer_auth("tok-rl-1")
            .send()
            .await
            .expect("allowed");
        assert_eq!(res.status(), StatusCode::OK);
    }

    let blocked = client
        .get(format!("{base}/api/v1/downloads"))
        .bearer_auth("tok-rl-1")
        .send()
        .await
        .expect("rate limited");
    assert_eq!(blocked.status(), StatusCode::TOO_MANY_REQUESTS);

    server.shutdown();
}

/// SSRF policy: private, loopback, link-local and metadata IPs must be rejected (issue #32).
#[tokio::test]
async fn ssrf_policy_rejects_private_loopback_linklocal_and_metadata_targets() {
    let mut tokens = TokenRegistry::default();
    tokens.issue_token("rw", "controller", TokenScope::Control, "tok-ctrl-ssrf");
    let state = RemoteState::new(AppService::new(InMemoryStore::new()), tokens, 60);
    let mut server = start_remote_server(&loopback_config(60), state)
        .await
        .expect("start remote server");
    let base = format!("http://{}", server.local_addr);
    let client = reqwest::Client::new();

    let blocked = [
        "http://127.0.0.1/file.iso",                           // IPv4 loopback
        "http://10.0.0.5/file.iso",                            // private (RFC1918)
        "http://192.168.1.10/file.iso",                        // private (RFC1918)
        "http://172.16.0.9/file.iso",                          // private (RFC1918)
        "http://169.254.169.254/latest/meta-data/",            // link-local cloud metadata
        "http://100.64.0.1/file.iso",                          // CGNAT / shared address space
        "http://localhost/file.iso",                           // loopback hostname
        "http://[::1]/file.iso",                               // IPv6 loopback
        "http://[fe80::1]/file.iso",                           // IPv6 link-local
        "http://metadata.google.internal/computeMetadata/v1/", // metadata hostname
    ];

    for target in blocked {
        let res = client
            .post(format!("{base}/api/v1/downloads"))
            .bearer_auth("tok-ctrl-ssrf")
            .json(&serde_json::json!({ "url": target }))
            .send()
            .await
            .expect("request");
        assert_eq!(
            res.status(),
            StatusCode::BAD_REQUEST,
            "target {target} must be rejected before reaching the download engine"
        );
    }

    // A public numeric target is permitted (numeric literal avoids any DNS dependency).
    let allowed = client
        .post(format!("{base}/api/v1/downloads"))
        .bearer_auth("tok-ctrl-ssrf")
        .json(&serde_json::json!({ "url": "https://93.184.216.34/file.iso" }))
        .send()
        .await
        .expect("request");
    assert_eq!(allowed.status(), StatusCode::CREATED);

    server.shutdown();
}
