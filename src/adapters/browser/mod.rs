//! Browser Native Messaging adapter and host manifest generators.
//!
//! Browsers launch the registered executable with browser-specific arguments and exchange 4-byte
//! little-endian length-prefixed JSON frames over `stdin` and `stdout`.
//! Every frame is treated as untrusted input: we bound allocations before
//! reading, enforce `version == 1`, and allow only `http://`, `https://`,
//! and `magnet:?` targets before handing off to [`AppService`].

use std::io::{ErrorKind, Read, Write};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::application::{AppService, DownloadStore};

pub mod hosts;

/// Maximum Native Messaging frame payload accepted by the host (64 KiB).
///
/// Checked against the 4-byte length prefix *before* allocating `Vec<u8>` so
/// a malformed or malicious peer cannot trigger unbounded memory allocation.
pub const MAX_FRAME_BYTES: usize = 64 * 1024;

/// Supported Native Messaging protocol version.
pub const PROTOCOL_VERSION: u32 = 1;

/// Registered Native Messaging host identifier shared by Firefox and Chromium.
pub const NATIVE_HOST_NAME: &str = "com.rustorrent.host";

/// Recognizes the arguments browsers supply to the registered executable, excluding `argv[0]`.
///
/// The browser enforces the manifest allowlist. Argument checks only select
/// stdio mode, so they must never be used to authenticate a caller.
pub fn is_browser_host_launch(args: &[String]) -> bool {
    match args {
        [origin] => is_chromium_origin(origin),
        [origin, window] if is_chromium_origin(origin) => window
            .strip_prefix("--parent-window=")
            .is_some_and(|handle| !handle.starts_with('+') && handle.parse::<isize>().is_ok()),
        [manifest, extension_id] => {
            let path = Path::new(manifest);
            path.is_absolute()
                && path
                    .file_stem()
                    .is_some_and(|name| name == NATIVE_HOST_NAME)
                && path.extension().is_some_and(|ext| ext == "json")
                && is_firefox_extension_id(extension_id)
        }
        _ => false,
    }
}

fn is_chromium_origin(origin: &str) -> bool {
    origin
        .strip_prefix("chrome-extension://")
        .and_then(|rest| rest.strip_suffix('/'))
        .is_some_and(|id| id.len() == 32 && id.bytes().all(|b| (b'a'..=b'p').contains(&b)))
}

// Firefox's ExtensionID schema allows email-style IDs (including @name) and braced GUIDs.
fn is_firefox_extension_id(id: &str) -> bool {
    if let Some((name, domain)) = id.split_once('@') {
        return !domain.is_empty()
            && name
                .bytes()
                .chain(domain.bytes())
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_'));
    }
    let Some(guid) = id.strip_prefix('{').and_then(|rest| rest.strip_suffix('}')) else {
        return false;
    };
    guid.len() == 36
        && guid.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

/// Request payload sent by the WebExtension to the BioTorrent native host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeRequest {
    pub version: u32,
    pub action: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub filename: Option<String>,
}

/// Returns `true` when `request` is a supported `ping` liveness probe.
pub fn is_ping_request(request: &NativeRequest) -> bool {
    request.version == PROTOCOL_VERSION && request.action.trim().eq_ignore_ascii_case("ping")
}

/// Response payload written back to the browser on `stdout`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeResponse {
    pub ok: bool,
    pub id: Option<u64>,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desktop_running: Option<bool>,
}

impl NativeResponse {
    /// Builds a successful response for a queued download ID.
    pub fn ok(id: u64, message: impl Into<String>) -> Self {
        Self {
            ok: true,
            id: Some(id),
            message: message.into(),
            desktop_running: None,
        }
    }

    /// Builds a successful response that is not tied to a download ID.
    pub fn accepted(message: impl Into<String>) -> Self {
        Self {
            ok: true,
            id: None,
            message: message.into(),
            desktop_running: None,
        }
    }

    /// Builds a failed response with a sanitized user-facing message.
    pub fn err(message: impl Into<String>) -> Self {
        Self {
            ok: false,
            id: None,
            message: message.into(),
            desktop_running: None,
        }
    }

    /// Builds a response to a `ping` request indicating whether the desktop window is live.
    pub fn pong(desktop_running: bool) -> Self {
        Self {
            ok: true,
            id: None,
            message: if desktop_running {
                "desktop running".to_string()
            } else {
                "desktop not running".to_string()
            },
            desktop_running: Some(desktop_running),
        }
    }
}

/// Reads one Native Messaging frame from `reader`.
///
/// Returns `Ok(None)` on clean EOF at a frame boundary (when 0 bytes remain),
/// and `Err` on truncated headers, oversized frames (`> MAX_FRAME_BYTES`),
/// truncated bodies, or invalid JSON.
pub fn read_frame<R: Read>(reader: &mut R) -> Result<Option<NativeRequest>, String> {
    let mut len_buf = [0u8; 4];
    let mut read_so_far = 0usize;
    while read_so_far < 4 {
        match reader.read(&mut len_buf[read_so_far..]) {
            Ok(0) if read_so_far == 0 => return Ok(None),
            Ok(0) => {
                return Err("truncated native messaging frame header".to_string());
            }
            Ok(n) => read_so_far += n,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return Err(format!("failed to read frame length: {err}")),
        }
    }

    let len = u32::from_le_bytes(len_buf) as usize;
    if len == 0 {
        return Err("native messaging frame length must be greater than zero".to_string());
    }
    if len > MAX_FRAME_BYTES {
        return Err(format!(
            "native messaging frame exceeds {MAX_FRAME_BYTES} byte limit ({len} bytes)"
        ));
    }

    let mut payload = vec![0u8; len];
    reader
        .read_exact(&mut payload)
        .map_err(|err| format!("failed to read native messaging payload: {err}"))?;

    serde_json::from_slice::<NativeRequest>(&payload)
        .map(Some)
        .map_err(|err| format!("invalid native messaging JSON: {err}"))
}

/// Serializes `response` and writes it as a 4-byte little-endian length-prefixed frame.
///
/// Flushes `writer` immediately because browsers wait on `stdout` for each
/// request-response round trip.
pub fn write_frame<W: Write>(writer: &mut W, response: &NativeResponse) -> Result<(), String> {
    let payload = serde_json::to_vec(response)
        .map_err(|err| format!("failed to serialize native messaging response: {err}"))?;
    if payload.len() > MAX_FRAME_BYTES {
        return Err(format!(
            "native messaging response exceeds {MAX_FRAME_BYTES} byte limit"
        ));
    }
    let len = u32::try_from(payload.len())
        .map_err(|_| "native messaging response length overflow".to_string())?;
    writer
        .write_all(&len.to_le_bytes())
        .map_err(|err| format!("failed to write frame length: {err}"))?;
    writer
        .write_all(&payload)
        .map_err(|err| format!("failed to write frame payload: {err}"))?;
    writer
        .flush()
        .map_err(|err| format!("failed to flush native messaging frame: {err}"))
}

/// Validates and dispatches one [`NativeRequest`] into [`AppService`].
///
/// Only `version == 1`, `action == "add"`, and `http://`, `https://`, or
/// `magnet:?` URLs are accepted. Never echoes raw magnet URIs in errors.
pub fn handle_request<S: DownloadStore>(
    service: &mut AppService<S>,
    request: NativeRequest,
) -> NativeResponse {
    if request.version != PROTOCOL_VERSION {
        return NativeResponse::err(format!(
            "unsupported protocol version {}; expected {}",
            request.version, PROTOCOL_VERSION
        ));
    }
    if is_ping_request(&request) {
        return NativeResponse::pong(false);
    }
    if request.action != "add" {
        return NativeResponse::err(format!("unsupported action '{}'", request.action));
    }

    let trimmed = request.url.trim();
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        let name_override = request
            .filename
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        match service.add_http_download(trimmed, name_override) {
            Ok(id) => NativeResponse::ok(id.as_u64(), "queued http download"),
            Err(err) => NativeResponse::err(format!("rejected http download: {err}")),
        }
    } else if lower.starts_with("magnet:?") {
        match service.add_magnet_download(trimmed) {
            Ok(id) => NativeResponse::ok(id.as_u64(), "queued magnet download"),
            Err(err) => NativeResponse::err(format!("rejected magnet download: {err}")),
        }
    } else {
        NativeResponse::err("unsupported URL scheme: only http, https, and magnet are allowed")
    }
}

/// Renders the Firefox Native Messaging host manifest JSON.
///
/// Accepts a single email-style add-on ID (e.g. `rustorrent@example.org`) or braced GUID.
pub fn render_firefox_host_manifest(
    executable_path: &str,
    extension_id: &str,
) -> Result<String, String> {
    let exe = executable_path.trim();
    let ext = extension_id.trim();
    if exe.is_empty() {
        return Err("executable path must not be empty".to_string());
    }
    if !is_firefox_extension_id(ext) {
        return Err(
            "firefox extension_id must be an email-style add-on ID or braced GUID".to_string(),
        );
    }

    let manifest = serde_json::json!({
        "name": NATIVE_HOST_NAME,
        "description": "Rustorrent Native Messaging host",
        "path": exe,
        "type": "stdio",
        "allowed_extensions": [ext]
    });
    serde_json::to_string_pretty(&manifest)
        .map_err(|err| format!("failed to render firefox manifest: {err}"))
}

/// Renders a Chromium-family (Chrome, Brave, Edge, Chromium) Native Messaging manifest
/// allowing one or more exact `chrome-extension://<id>/` origins.
pub fn render_chromium_manifest_for_origins(
    executable_path: &str,
    extension_origins: &[String],
) -> Result<String, String> {
    let exe = executable_path.trim();
    if exe.is_empty() {
        return Err("executable path must not be empty".to_string());
    }
    if extension_origins.is_empty() {
        return Err("at least one chromium extension_origin is required".to_string());
    }
    let mut normalized = Vec::with_capacity(extension_origins.len());
    for raw in extension_origins {
        let origin = raw.trim();
        if !is_chromium_origin(origin) {
            return Err(
                "chromium extension_origin must be an exact chrome-extension://<id>/ origin"
                    .to_string(),
            );
        }
        if !normalized.iter().any(|existing| existing == origin) {
            normalized.push(origin.to_string());
        }
    }

    let manifest = serde_json::json!({
        "name": NATIVE_HOST_NAME,
        "description": "Rustorrent Native Messaging host",
        "path": exe,
        "type": "stdio",
        "allowed_origins": normalized
    });
    serde_json::to_string_pretty(&manifest)
        .map_err(|err| format!("failed to render chromium manifest: {err}"))
}

/// Renders the Chromium/Chrome Native Messaging host manifest JSON.
///
/// `extension_origin` must be an exact `chrome-extension://<id>/` origin
/// with a 32-character ID made of lowercase letters a through p.
pub fn render_chromium_host_manifest(
    executable_path: &str,
    extension_origin: &str,
) -> Result<String, String> {
    render_chromium_manifest_for_origins(executable_path, &[extension_origin.to_string()])
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;
    use crate::adapters::InMemoryStore;

    fn frame_bytes(json: &[u8]) -> Vec<u8> {
        let mut buf = (json.len() as u32).to_le_bytes().to_vec();
        buf.extend_from_slice(json);
        buf
    }

    #[test]
    fn frame_round_trip_and_eof() {
        let req = NativeRequest {
            version: 1,
            action: "add".to_string(),
            url: "https://example.com/archive.tar.gz".to_string(),
            filename: Some("archive.tar.gz".to_string()),
        };
        let raw = frame_bytes(&serde_json::to_vec(&req).expect("serialize req"));
        let mut cursor = Cursor::new(raw);
        let parsed = read_frame(&mut cursor).expect("read frame");
        assert_eq!(parsed, Some(req));
        assert_eq!(read_frame(&mut cursor).expect("clean eof"), None);

        let mut out = Vec::new();
        let resp = NativeResponse::ok(7, "queued http download");
        write_frame(&mut out, &resp).expect("write frame");
        let len = u32::from_le_bytes([out[0], out[1], out[2], out[3]]) as usize;
        let decoded: NativeResponse =
            serde_json::from_slice(&out[4..4 + len]).expect("decode response");
        assert_eq!(decoded, resp);
    }

    #[test]
    fn rejects_oversized_or_zero_frames() {
        let oversized = ((MAX_FRAME_BYTES as u32) + 1).to_le_bytes();
        let mut cursor = Cursor::new(oversized);
        let err = read_frame(&mut cursor).expect_err("must reject >64KiB");
        assert!(err.contains("exceeds"));

        let zero = 0u32.to_le_bytes();
        let mut cursor = Cursor::new(zero);
        let err = read_frame(&mut cursor).expect_err("must reject 0-byte frame");
        assert!(err.contains("greater than zero"));
    }

    #[test]
    fn handles_http_magnet_and_rejects_bad_schemes() {
        let mut service = AppService::new(InMemoryStore::default());

        let http_resp = handle_request(
            &mut service,
            NativeRequest {
                version: 1,
                action: "add".to_string(),
                url: "https://example.com/file.iso".to_string(),
                filename: None,
            },
        );
        assert!(http_resp.ok);
        assert_eq!(http_resp.id, Some(1));

        let magnet_resp = handle_request(
            &mut service,
            NativeRequest {
                version: 1,
                action: "add".to_string(),
                url: "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567".to_string(),
                filename: None,
            },
        );
        assert!(magnet_resp.ok);
        assert_eq!(magnet_resp.id, Some(2));

        let bad_scheme = handle_request(
            &mut service,
            NativeRequest {
                version: 1,
                action: "add".to_string(),
                url: "file:///etc/passwd".to_string(),
                filename: None,
            },
        );
        assert!(!bad_scheme.ok);
        assert_eq!(bad_scheme.id, None);
    }

    #[test]
    fn manifests_reject_wildcards_and_render_exact_ids() {
        assert!(render_firefox_host_manifest("/usr/bin/rustorrent", "*").is_err());
        assert!(
            render_chromium_host_manifest("/usr/bin/rustorrent", "chrome-extension://*/").is_err()
        );

        let ff = render_firefox_host_manifest("/usr/bin/rustorrent", "rustorrent@example.org")
            .expect("firefox manifest");
        assert!(ff.contains("\"allowed_extensions\""));
        assert!(ff.contains("rustorrent@example.org"));

        let cr = render_chromium_host_manifest(
            "/usr/bin/rustorrent",
            "chrome-extension://abcdefghijklmnopabcdefghijklmnop/",
        )
        .expect("chromium manifest");
        assert!(cr.contains("\"allowed_origins\""));
        assert!(cr.contains("chrome-extension://abcdefghijklmnopabcdefghijklmnop/"));
    }

    #[test]
    fn ping_round_trip_and_multi_origin_manifest_validation() {
        let mut cursor = Cursor::new(frame_bytes(br#"{"version":1,"action":"ping"}"#));
        let parsed = read_frame(&mut cursor)
            .expect("read ping frame")
            .expect("some ping");
        assert!(is_ping_request(&parsed));
        assert_eq!(parsed.url, "");

        let mut service = AppService::new(InMemoryStore::new());
        let pong = handle_request(&mut service, parsed);
        assert!(pong.ok);
        assert_eq!(pong.id, None);
        assert_eq!(pong.desktop_running, Some(false));
        assert!(service.list_downloads().is_empty());

        let o1 = String::from("chrome-extension://abcdefghijklmnopabcdefghijklmnop/");
        let o2 = String::from("chrome-extension://ponmlkjihgfedcbaponmlkjihgfedcba/");
        let manifest = render_chromium_manifest_for_origins(
            "/usr/bin/biotorrent",
            &[o1.clone(), o2.clone(), o1.clone()],
        )
        .expect("multi-origin manifest");
        let value: serde_json::Value = serde_json::from_str(&manifest).expect("valid json");
        assert_eq!(value["allowed_origins"], serde_json::json!([o1, o2]));
        assert!(render_chromium_manifest_for_origins("/usr/bin/biotorrent", &[]).is_err());
    }
}
