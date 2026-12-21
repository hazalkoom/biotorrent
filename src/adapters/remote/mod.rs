//! Authenticated LAN Remote Management HTTP API & minimal web UI.
//!
//! Security invariants:
//! - **Disabled by default**: [`RemoteConfig::default()`] has `enabled: false` and binds to
//!   `127.0.0.1:8787`. Calling [`start_remote_server`] when `enabled == false` returns an error.
//! - **Constant-time token comparison**: Bearer tokens are checked with [`subtle::ConstantTimeEq`]
//!   and raw token secrets are never logged or returned in API responses.
//! - **Scoped authorization**: [`TokenScope::ReadOnly`] can list downloads; mutating endpoints
//!   (`POST`, `DELETE`) require [`TokenScope::Control`].
//! - **Rate limiting**: A fixed-window per-caller limiter returns `429 Too Many Requests` when
//!   exceeded.
//! - **No locks across `.await`**: All `std::sync::Mutex` guards are dropped before any `.await`.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;
use tokio::net::TcpListener;
use tokio::sync::oneshot;

use url::Url;

use crate::application::{AppError, AppService, DownloadStore, RemoveMode};
use crate::domain::network::{screen_remote_http_url, screen_resolved_addrs};
use crate::domain::{DomainError, DownloadId};

/// Configuration for the opt-in LAN remote management server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteConfig {
    /// Must be explicitly `true` to bind a listening socket. Defaults to `false`.
    pub enabled: bool,
    /// Socket address to bind when enabled. Defaults to `127.0.0.1:8787`.
    pub bind_addr: SocketAddr,
    /// Maximum authenticated API requests per minute per caller. Defaults to `60`.
    pub rate_limit_per_minute: u32,
}

impl Default for RemoteConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8787),
            rate_limit_per_minute: 60,
        }
    }
}

/// Authorization scope attached to an API bearer token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TokenScope {
    /// Can read health and download status, but cannot add/control/delete downloads.
    ReadOnly,
    /// Full control: can read, add, start, pause, stop, and remove downloads.
    Control,
}

/// Registered API token entry. Secrets are never serialized or logged.
#[derive(Debug, Clone)]
pub struct ApiToken {
    pub id: String,
    pub label: String,
    pub scope: TokenScope,
    secret: String,
    pub revoked: bool,
}

/// In-memory bearer token registry with constant-time verification and revocation.
#[derive(Debug, Default)]
pub struct TokenRegistry {
    tokens: Vec<ApiToken>,
}

impl TokenRegistry {
    /// Registers a new token with an explicit secret.
    pub fn issue_token(
        &mut self,
        id: impl Into<String>,
        label: impl Into<String>,
        scope: TokenScope,
        secret: impl Into<String>,
    ) {
        self.tokens.push(ApiToken {
            id: id.into(),
            label: label.into(),
            scope,
            secret: secret.into(),
            revoked: false,
        });
    }

    /// Validates a raw bearer secret in constant time, returning `(token_id, scope)` if active.
    pub fn authenticate(&self, bearer: &str) -> Option<(String, TokenScope)> {
        let candidate = bearer.as_bytes();
        let mut matched: Option<(String, TokenScope)> = None;
        for entry in &self.tokens {
            let expected = entry.secret.as_bytes();
            let same_len = candidate.len() == expected.len();
            let eq = same_len && bool::from(candidate.ct_eq(expected));
            if eq && !entry.revoked {
                matched = Some((entry.id.clone(), entry.scope));
            }
        }
        matched
    }

    /// Revokes a token by `id`. Returns `true` if a matching token existed.
    pub fn revoke(&mut self, id: &str) -> bool {
        let mut found = false;
        for entry in &mut self.tokens {
            if entry.id == id {
                entry.revoked = true;
                found = true;
            }
        }
        found
    }
}

/// Fixed-window (60-second) per-caller rate limiter.
#[derive(Debug)]
pub struct FixedWindowRateLimiter {
    max_per_minute: u32,
    window: Duration,
    buckets: HashMap<String, (Instant, u32)>,
}

impl FixedWindowRateLimiter {
    /// Creates a limiter allowing `max_per_minute` requests per 60-second window.
    pub fn new(max_per_minute: u32) -> Self {
        Self {
            max_per_minute,
            window: Duration::from_secs(60),
            buckets: HashMap::new(),
        }
    }

    /// Records one request for `key` and returns `true` if allowed or `false` if rate-limited.
    pub fn check_and_increment(&mut self, key: &str, now: Instant) -> bool {
        if self.max_per_minute == 0 {
            return true;
        }
        let entry = self
            .buckets
            .entry(key.to_string())
            .or_insert_with(|| (now, 0));
        if now.duration_since(entry.0) >= self.window {
            *entry = (now, 0);
        }
        if entry.1 >= self.max_per_minute {
            return false;
        }
        entry.1 += 1;
        true
    }
}

/// Shared state for the LAN remote HTTP router.
pub struct RemoteState<S: DownloadStore + Send + 'static> {
    pub service: Mutex<AppService<S>>,
    pub tokens: Mutex<TokenRegistry>,
    pub limiter: Mutex<FixedWindowRateLimiter>,
}

impl<S: DownloadStore + Send + 'static> RemoteState<S> {
    /// Wraps an [`AppService`], [`TokenRegistry`], and rate-limit cap into [`RemoteState`].
    pub fn new(
        service: AppService<S>,
        tokens: TokenRegistry,
        rate_limit_per_minute: u32,
    ) -> Arc<Self> {
        Arc::new(Self {
            service: Mutex::new(service),
            tokens: Mutex::new(tokens),
            limiter: Mutex::new(FixedWindowRateLimiter::new(rate_limit_per_minute)),
        })
    }
}

/// Handle returned by [`start_remote_server`] for observing the bound port and shutting down.
pub struct RemoteServerHandle {
    pub local_addr: SocketAddr,
    shutdown_tx: Option<oneshot::Sender<()>>,
}

impl RemoteServerHandle {
    /// Signals the background HTTP server to shut down gracefully.
    pub fn shutdown(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }
}

impl Drop for RemoteServerHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[derive(Debug, Serialize)]
struct ApiErrorBody {
    error: String,
}

#[derive(Debug, Serialize)]
struct HealthResponse {
    status: &'static str,
}

#[derive(Debug, Serialize)]
struct DownloadDto {
    id: u64,
    name: String,
    kind: String,
    status: String,
    priority: String,
    bytes_done: u64,
    bytes_total: Option<u64>,
    speed_bytes_per_sec: u64,
}

#[derive(Debug, Deserialize)]
struct AddDownloadRequest {
    url: String,
    #[serde(default)]
    name: Option<String>,
}

#[derive(Debug, Serialize)]
struct AddDownloadResponse {
    id: u64,
}

#[derive(Debug, Serialize)]
struct ActionResponse {
    ok: bool,
    id: u64,
}

fn json_error(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(ApiErrorBody { error: msg.into() })).into_response()
}

fn extract_bearer(headers: &HeaderMap) -> Option<&str> {
    let raw = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let trimmed = raw.trim();
    trimmed
        .strip_prefix("Bearer ")
        .or_else(|| trimmed.strip_prefix("bearer "))
        .map(str::trim)
        .filter(|t| !t.is_empty())
}

fn authorize_and_limit<S: DownloadStore + Send + 'static>(
    state: &RemoteState<S>,
    headers: &HeaderMap,
    required: TokenScope,
) -> Result<(), Response> {
    let Some(bearer) = extract_bearer(headers) else {
        return Err(json_error(
            StatusCode::UNAUTHORIZED,
            "missing or malformed Bearer token",
        ));
    };

    let (token_id, scope) = {
        let Ok(guard) = state.tokens.lock() else {
            return Err(json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "token registry lock poisoned",
            ));
        };
        guard.authenticate(bearer).ok_or_else(|| {
            json_error(StatusCode::UNAUTHORIZED, "invalid or revoked Bearer token")
        })?
    };

    {
        let Ok(mut limiter) = state.limiter.lock() else {
            return Err(json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "rate limiter lock poisoned",
            ));
        };
        if !limiter.check_and_increment(&token_id, Instant::now()) {
            return Err(json_error(
                StatusCode::TOO_MANY_REQUESTS,
                "rate limit exceeded; retry later",
            ));
        }
    }

    if required == TokenScope::Control && scope != TokenScope::Control {
        return Err(json_error(
            StatusCode::FORBIDDEN,
            "control token required for this action",
        ));
    }
    Ok(())
}

fn domain_error_status(err: &DomainError) -> StatusCode {
    match err {
        DomainError::InvalidTransition { .. } => StatusCode::CONFLICT,
        _ => StatusCode::BAD_REQUEST,
    }
}

fn app_error_status(err: &AppError) -> StatusCode {
    match err {
        AppError::NotFound(_) => StatusCode::NOT_FOUND,
        AppError::Domain(inner) => domain_error_status(inner),
    }
}

/// Builds the Axum router for the LAN remote management API and minimal web UI.
pub fn build_router<S: DownloadStore + Send + 'static>(state: Arc<RemoteState<S>>) -> Router {
    Router::new()
        .route("/", get(serve_remote_ui))
        .route("/api/v1/health", get(health))
        .route(
            "/api/v1/downloads",
            get(list_downloads::<S>).post(add_download::<S>),
        )
        .route("/api/v1/downloads/{id}/start", post(start_download::<S>))
        .route("/api/v1/downloads/{id}/pause", post(pause_download::<S>))
        .route("/api/v1/downloads/{id}/stop", post(stop_download::<S>))
        .route("/api/v1/downloads/{id}", delete(remove_download::<S>))
        .with_state(state)
}

/// Starts the LAN remote HTTP server when `config.enabled == true`.
///
/// # Errors
///
/// Returns an error if `config.enabled` is `false` or binding `config.bind_addr` fails.
pub async fn start_remote_server<S: DownloadStore + Send + 'static>(
    config: &RemoteConfig,
    state: Arc<RemoteState<S>>,
) -> Result<RemoteServerHandle, String> {
    if !config.enabled {
        return Err(String::from("remote API is disabled by default"));
    }

    let listener = TcpListener::bind(config.bind_addr)
        .await
        .map_err(|err| format!("failed to bind remote API on {}: {err}", config.bind_addr))?;
    let local_addr = listener
        .local_addr()
        .map_err(|err| format!("failed to read bound remote address: {err}"))?;
    let router = build_router(state);
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();

    // budget-bounded: spawns one supervised server task cancelled by `shutdown_rx`.
    tokio::spawn(async move {
        let _ = axum::serve(listener, router)
            .with_graceful_shutdown(async move {
                let _ = shutdown_rx.await;
            })
            .await;
    });

    Ok(RemoteServerHandle {
        local_addr,
        shutdown_tx: Some(shutdown_tx),
    })
}

async fn health() -> Json<HealthResponse> {
    Json(HealthResponse { status: "ok" })
}

async fn list_downloads<S: DownloadStore + Send + 'static>(
    State(state): State<Arc<RemoteState<S>>>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = authorize_and_limit(&state, &headers, TokenScope::ReadOnly) {
        return resp;
    }

    let Ok(service) = state.service.lock() else {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "service lock poisoned");
    };
    let items: Vec<DownloadDto> = service
        .list_downloads()
        .iter()
        .map(|d| DownloadDto {
            id: d.id().as_u64(),
            name: d.name().to_string(),
            kind: d.kind().to_string(),
            status: d.status().to_string(),
            priority: d.priority().to_string(),
            bytes_done: d.bytes_done(),
            bytes_total: d.bytes_total(),
            speed_bytes_per_sec: d.speed_bytes_per_sec(),
        })
        .collect();
    (StatusCode::OK, Json(items)).into_response()
}

/// Screens a remote `http(s)` target for SSRF before it reaches the download engine.
///
/// First applies the synchronous static policy in
/// [`screen_remote_http_url`] (scheme, metadata hostnames, and IP literals), then resolves the
/// host and rejects any target that resolves to a loopback, private, link-local or otherwise
/// reserved address. Returns a human-readable reason when the target is not permitted.
async fn screen_remote_target(raw: &str) -> Result<(), String> {
    screen_remote_http_url(raw)?;
    let parsed = Url::parse(raw.trim()).map_err(|err| format!("invalid URL: {err}"))?;
    let host = parsed
        .host_str()
        .ok_or_else(|| String::from("target URL must include a host"))?;
    let port = parsed.port_or_known_default().unwrap_or(443);
    let addrs = tokio::net::lookup_host((host, port))
        .await
        .map_err(|err| format!("failed to resolve target host '{host}': {err}"))?
        .map(|addr| addr.ip());
    screen_resolved_addrs(host, addrs)
}

async fn add_download<S: DownloadStore + Send + 'static>(
    State(state): State<Arc<RemoteState<S>>>,
    headers: HeaderMap,
    Json(body): Json<AddDownloadRequest>,
) -> Response {
    if let Err(resp) = authorize_and_limit(&state, &headers, TokenScope::Control) {
        return resp;
    }

    let trimmed = body.url.trim();
    let lower = trimmed.to_ascii_lowercase();

    let is_http = lower.starts_with("http://") || lower.starts_with("https://");
    let is_magnet = lower.starts_with("magnet:?");

    if !is_http && !is_magnet {
        return json_error(
            StatusCode::BAD_REQUEST,
            "only http://, https://, and magnet:? targets are allowed",
        );
    }

    // Screen remote http(s) targets before acquiring the service lock so the lock is never held
    // across the DNS `.await` (issue #32).
    if is_http && let Err(reason) = screen_remote_target(trimmed).await {
        return json_error(StatusCode::BAD_REQUEST, reason);
    }

    let Ok(mut service) = state.service.lock() else {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "service lock poisoned");
    };

    let result = if is_http {
        service.add_http_download(trimmed, body.name.as_deref())
    } else {
        service.add_magnet_download(trimmed)
    };

    match result {
        Ok(id) => (
            StatusCode::CREATED,
            Json(AddDownloadResponse { id: id.as_u64() }),
        )
            .into_response(),
        Err(err) => json_error(domain_error_status(&err), err.to_string()),
    }
}

async fn start_download<S: DownloadStore + Send + 'static>(
    State(state): State<Arc<RemoteState<S>>>,
    headers: HeaderMap,
    Path(id): Path<u64>,
) -> Response {
    mutate_download(&state, &headers, id, |svc, did| svc.start_download(did))
}

async fn pause_download<S: DownloadStore + Send + 'static>(
    State(state): State<Arc<RemoteState<S>>>,
    headers: HeaderMap,
    Path(id): Path<u64>,
) -> Response {
    mutate_download(&state, &headers, id, |svc, did| svc.pause_download(did))
}

async fn stop_download<S: DownloadStore + Send + 'static>(
    State(state): State<Arc<RemoteState<S>>>,
    headers: HeaderMap,
    Path(id): Path<u64>,
) -> Response {
    mutate_download(&state, &headers, id, |svc, did| svc.stop_download(did))
}

async fn remove_download<S: DownloadStore + Send + 'static>(
    State(state): State<Arc<RemoteState<S>>>,
    headers: HeaderMap,
    Path(id): Path<u64>,
) -> Response {
    mutate_download(&state, &headers, id, |svc, did| {
        svc.remove_download(did, RemoveMode::KeepFiles).map(|_| ())
    })
}

fn mutate_download<S, F>(
    state: &RemoteState<S>,
    headers: &HeaderMap,
    raw_id: u64,
    op: F,
) -> Response
where
    S: DownloadStore + Send + 'static,
    F: FnOnce(&mut AppService<S>, DownloadId) -> Result<(), AppError>,
{
    if let Err(resp) = authorize_and_limit(state, headers, TokenScope::Control) {
        return resp;
    }

    let Ok(mut service) = state.service.lock() else {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "service lock poisoned");
    };
    let did = DownloadId::new(raw_id);
    match op(&mut service, did) {
        Ok(()) => (
            StatusCode::OK,
            Json(ActionResponse {
                ok: true,
                id: raw_id,
            }),
        )
            .into_response(),
        Err(err) => json_error(app_error_status(&err), err.to_string()),
    }
}

async fn serve_remote_ui() -> Html<&'static str> {
    Html(REMOTE_UI_HTML)
}

const REMOTE_UI_HTML: &str = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<title>Rustorrent Remote</title>
<style>
  body { font-family: system-ui, sans-serif; max-width: 780px; margin: 2rem auto; padding: 0 1rem; background: #121417; color: #e6edf3; }
  input, button { padding: 0.45rem 0.65rem; border-radius: 6px; border: 1px solid #30363d; background: #1b1f24; color: #e6edf3; }
  button { cursor: pointer; }
  .row { display: flex; gap: 0.5rem; margin-bottom: 0.75rem; flex-wrap: wrap; }
  table { width: 100%; border-collapse: collapse; margin-top: 1rem; }
  th, td { text-align: left; padding: 0.5rem; border-bottom: 1px solid #30363d; }
</style>
</head>
<body>
  <h1>Rustorrent LAN Remote</h1>
  <div class="row">
    <input id="token" type="password" placeholder="Paste Bearer token (kept in memory only)" style="flex:1">
    <button onclick="refresh()">Refresh</button>
  </div>
  <div class="row">
    <input id="url" type="text" placeholder="https://... or magnet:?..." style="flex:1">
    <button onclick="addDownload()">Add</button>
  </div>
  <p id="msg"></p>
  <table>
    <thead><tr><th>ID</th><th>Name</th><th>Kind</th><th>Status</th><th>Done</th><th>Actions</th></tr></thead>
    <tbody id="rows"></tbody>
  </table>
<script>
function authHeaders() {
  const tok = document.getElementById('token').value.trim();
  return { 'Authorization': 'Bearer ' + tok, 'Content-Type': 'application/json' };
}
async function refresh() {
  const res = await fetch('/api/v1/downloads', { headers: authHeaders() });
  const msg = document.getElementById('msg');
  if (!res.ok) { msg.textContent = 'Error ' + res.status; return; }
  msg.textContent = '';
  const items = await res.json();
  document.getElementById('rows').innerHTML = items.map(d =>
    `<tr><td>#${d.id}</td><td>${d.name}</td><td>${d.kind}</td><td>${d.status}</td><td>${d.bytes_done}</td>` +
    `<td><button onclick="act(${d.id},'start')">Start</button> ` +
    `<button onclick="act(${d.id},'pause')">Pause</button> ` +
    `<button onclick="act(${d.id},'stop')">Stop</button> ` +
    `<button onclick="del(${d.id})">Delete</button></td></tr>`
  ).join('');
}
async function addDownload() {
  const url = document.getElementById('url').value.trim();
  const res = await fetch('/api/v1/downloads', { method: 'POST', headers: authHeaders(), body: JSON.stringify({ url }) });
  document.getElementById('msg').textContent = res.ok ? 'Added!' : ('Error ' + res.status);
  if (res.ok) { document.getElementById('url').value = ''; refresh(); }
}
async function act(id, op) {
  await fetch(`/api/v1/downloads/${id}/${op}`, { method: 'POST', headers: authHeaders() });
  refresh();
}
async function del(id) {
  await fetch(`/api/v1/downloads/${id}`, { method: 'DELETE', headers: authHeaders() });
  refresh();
}
</script>
</body>
</html>
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::InMemoryStore;

    #[tokio::test]
    async fn remote_config_disabled_by_default_and_server_refuses_start() {
        let cfg = RemoteConfig::default();
        assert!(!cfg.enabled);
        assert_eq!(
            cfg.bind_addr,
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8787)
        );
        let state = RemoteState::new(
            AppService::new(InMemoryStore::new()),
            TokenRegistry::default(),
            60,
        );
        let err = start_remote_server(&cfg, state)
            .await
            .err()
            .expect("must refuse when disabled");
        assert!(err.contains("disabled"));
    }

    #[test]
    fn token_registry_constant_time_auth_and_revocation() {
        let mut reg = TokenRegistry::default();
        reg.issue_token("ro-1", "viewer", TokenScope::ReadOnly, "secret-read-123");
        reg.issue_token("rw-1", "admin", TokenScope::Control, "secret-ctrl-456");

        assert_eq!(
            reg.authenticate("secret-read-123"),
            Some(("ro-1".to_string(), TokenScope::ReadOnly))
        );
        assert_eq!(
            reg.authenticate("secret-ctrl-456"),
            Some(("rw-1".to_string(), TokenScope::Control))
        );
        assert_eq!(reg.authenticate("wrong-token"), None);

        assert!(reg.revoke("rw-1"));
        assert_eq!(reg.authenticate("secret-ctrl-456"), None);
        assert!(!reg.revoke("missing"));
    }

    #[test]
    fn fixed_window_rate_limiter_enforces_limit() {
        let mut limiter = FixedWindowRateLimiter::new(2);
        let t0 = Instant::now();
        assert!(limiter.check_and_increment("tok-1", t0));
        assert!(limiter.check_and_increment("tok-1", t0 + Duration::from_secs(1)));
        assert!(!limiter.check_and_increment("tok-1", t0 + Duration::from_secs(2)));
        assert!(limiter.check_and_increment("tok-1", t0 + Duration::from_secs(61)));
    }
}
