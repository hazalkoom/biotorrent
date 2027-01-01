# Security and privacy plan

A download manager processes untrusted URLs, metadata, file names, peer information, browser messages and remote commands. Security must be designed into the boundaries from the beginning.

## 1. Threat model

Protect against:
- Malicious `.torrent` metadata or magnet input.
- Torrent file paths attempting to escape the selected download directory.
- Malicious HTTP redirects, misleading filenames, truncated or changed resources.
- Remote API callers who are not authorized.
- Browser messages from an untrusted extension/origin or malformed native-messaging frames.
- Secrets leaking through logs, crash reports, screenshots or exported diagnostics.
- Dependency compromise or known vulnerable dependencies.
- Resource exhaustion through huge metadata, peer counts, queues, response bodies or message sizes.

Out of scope for MVP: defending against a fully compromised local OS/user account or a malicious kernel.

## 2. Download-path safety

- Treat every path from torrent metadata and Content-Disposition as untrusted.
- Reject absolute paths, parent traversal, drive/UNC roots, invalid components and platform-reserved names.
- Canonicalize/check containment under the selected root, accounting for symlink/race behavior; avoid following attacker-controlled symlinks during writes.
- Use safe temporary files and exclusive creation where possible.
- Detect case-insensitive collisions on Windows and equivalent Unicode-normalized names where relevant.
- Never silently overwrite a file. Present a clear conflict policy.
- Test Windows and Linux path rules separately.

## 3. HTTP safety

- MVP accepts only `http` and `https` URL schemes.
- Enforce timeouts, maximum redirect count, bounded headers, bounded concurrency and stream-to-disk.
- Do not trust Content-Length; handle missing, inconsistent and extremely large values.
- Resume only after validating `206 Partial Content`, Content-Range and a stable validator (ETag/Last-Modified). Restart safely when validation fails.
- Sanitize remote filenames and content types; do not execute downloaded files.
- Surface TLS/certificate errors rather than disabling verification.
- Remote management must not become an unrestricted proxy or SSRF endpoint. Apply host/network policy to URLs submitted remotely; reject loopback, private, link-local, CGNAT, broadcast, reserved and cloud-metadata addresses (IPv4 and IPv6, including IPv4-mapped) and re-check the policy after DNS resolution and on every HTTP redirect hop.

## 4. Torrent safety

- All local torrent imports and direct metadata inspection share an 8 MiB raw metainfo limit. Confirmation writes and syncs `torrents/<task-id>.torrent` next to the database on a background worker before committing the task, selection and ownership record. This copy may contain tracker passkeys. Treat it as private and exclude it from diagnostic exports. On Unix, BioTorrent creates the directory with mode `0700` and files with mode `0600`.
- Metadata cleanup derives the filename from the task ID. It skips links, replaced or modified files and tasks without an ownership record. File identity checks are best effort because timestamps can have limited resolution and inspection and deletion are separate operations. Abrupt process death between writing the copy and committing ownership can leave an orphaned file. The next-import sweep only reclaims temporary preview files in `torrent-imports`, so it does not remove that durable orphan.
- Verified-piece checkpoints under `torrent-resume` are bounded to 8 MiB and 16,384 file entries. The adapter validates task identity, metainfo, output path, selection and selected regular-file identities before passing piece bits to the engine. It truncates and syncs a consumed checkpoint before payload initialization and refuses startup if invalidation fails. Selection changes and removal invalidate it too.
- The engine validates bitmap shape and sampled piece checksums, falling back to full verification on a mismatch or read error. Unsampled pieces rely on file lengths, timestamps and Unix device/inode identities where available. These checks provide best-effort recovery and do not establish the integrity of every file. Pieces touching skipped non-padding files are excluded because their boundary bytes only existed in memory.
- Supplied verified bits are consumed once. Interrupted fallback checks cannot retry rejected bits, and sampled validation and result publication preserve a concurrent Pause request. A payload write failure invalidates checkpoint evidence and forces engine and storage reconstruction with full verification on retry.
- Validate metadata size/depth/file count before allocating large structures where the engine permits.
- Verify that the chosen engine enforces safe relative paths; add our own post-validation boundary if needed.
- Bound peer connections, pending tasks, piece buffers and telemetry.
- Do not assume encryption or privacy features make a torrent anonymous.
- Peer IPs may appear in the advanced UI but must be redacted from normal logs and diagnostic exports by default.
- Support user controls for upload and download usage; do not promise that tracker/DHT traffic is zero.

## 5. Remote access controls

- Remote server disabled by default and binds to loopback by default.
- LAN exposure requires an explicit opt-in and authenticated token.
- Remote API bearer tokens are generated once and stored solely in an owner-only (`0600`) credential file next to the database so tokens survive restarts; raw tokens and credential file paths are never printed to stdout/stderr logs. An OS-keychain-backed credential store is the intended upgrade path.
- Revoke tokens, separate read-only vs control permissions, rate-limit login/token attempts and reject oversized requests.
- Use TLS on untrusted networks; preferred first internet-access path is a VPN or user-managed reverse proxy.
- Do not expose a public unauthenticated endpoint or build a cloud relay without a separate threat model and security review.
- CORS/origin policy is not authentication. Native local clients and browser clients still need explicit authorization.
- Never expose arbitrary shell execution, arbitrary path access or unbounded deletion operations.

## 6. Browser Native Messaging

- Exact browser extension IDs/origins are allowlisted in host manifests.
- Accept only a versioned JSON schema with a strict maximum frame size.
- Validate URL scheme, length and payload fields.
- The extension sends only the chosen link, protocol version and `add` action. The host accepts an optional HTTP filename and treats it as untrusted input.
- stdout is reserved for native messaging frames; logs go to stderr.
- Browser launch arguments select stdio mode. Only the browser enforces the extension allowlist. A Native Messaging request can add an HTTP, HTTPS or magnet link and cannot open a local file or issue arbitrary desktop commands.
- Test Firefox and Chromium manifest differences. Check Firefox Snap/Flatpak confinement limitations.

### Local desktop handoff

The desktop accepts bounded local requests over a Unix domain socket or a Windows named pipe. It authenticates requests with a 32-byte random secret for the user profile. Keep the profile private and exclude the secret, raw requests and source links from diagnostics. Processes that can read the secret are within the trust boundary. Handoff opens no TCP port and works with the Remote API disabled.

The profile lock controls who can run desktop recovery. If another process owns it and forwarding fails, the caller reports an error. The native host may write directly to the queue only while it holds the lock. This avoids retrying a potentially successful submission through a second path.

## 7. Secrets and privacy

Sensitive data may include magnet links, tracker passkeys, signed URLs, proxy credentials, cookies, remote tokens and peer IP addresses.

- Structured logs must redact sensitive query parameters and tokens.
- Do not include full URLs by default; log scheme + host + sanitized path or a stable local task ID.
- Keep diagnostic export opt-in and previewable; redact paths/usernames/secrets by default.
- Do not upload telemetry by default. No account or cloud is required for local use.
- Raw magnet URIs and signed HTTP source URLs are never stored in plaintext SQLite: only a redacted display form (scheme + host + path, or the magnet `xt` infohash) is persisted, while the raw value needed for authenticated resume is kept in the owner-only credential file. Existing plaintext rows are migrated on open (migration `0005`).
- The TMDB API token lives in the owner-only credential file rather than the SQLite `settings` table.
- Routine UI snapshots never contain raw source URLs or magnets; the value is revealed only in a single audited response to an explicit "Copy Source Link" request.
- Keep the handoff secret and application credentials out of SQLite and routine snapshots. Use the OS keychain or credential manager if support for proxy credentials is added.

### Dropped desktop input

Desktop drops use the same validated application flow as opened links. The frontend submits one representation of a drop and prevents WebView navigation. Unsupported schemes, remote file hosts, malformed file URIs and multiple inputs are rejected. HTTP(S) and magnet links retain the existing queue and network policy.

Torrent metadata is bounded to 8 MiB before reading, after reading and during IPC byte deserialization. Text input is bounded to 16 KiB, with an additional encoded IPC-body limit. Imports run one at a time on a background worker. Temporary preview filenames are random, use exclusive creation and ignore untrusted filenames. Unix imports use private directory and file permissions. Confirmation prepares the separate durable task copy from the retained preview bytes. Cancellation, disconnected previews and failed commits clean up unowned copies when possible.

Drop errors use fixed messages and never echo input URLs, filenames or parser payloads into diagnostics. The user still sees the parsed torrent's name and file list in the explicit preview. No new network request occurs for file inspection.

## 8. Dependency and build security

- The local `librqbit` 9.1.0 Cargo patch adds an in-process verified-piece input and engine validation without enabling automatic session restoration. Preserve its upstream attribution, Apache-2.0 license and recorded provenance when updating it. The [patch notes](../vendor/librqbit/BIOTORRENT_PATCH.md) and [source audit](../scripts/test_librqbit_patch.py) describe the bounded changes.
- Commit `Cargo.lock` for the desktop application.
- Run `cargo audit` and `cargo deny` in CI.
- Use Dependabot or equivalent for Cargo and GitHub Actions updates; review each update rather than auto-merging blindly.
- Use CodeQL for Rust code scanning where available.
- Pin GitHub Actions to verified full commit SHAs in the real repository; grant least-privilege workflow permissions; avoid `pull_request_target` with untrusted code.
- Do not run secrets-bearing release workflows for fork PRs.
- Generate checksums for release artifacts; add provenance/attestation after release process is stable.

## 9. Incident response

A security report should go through `SECURITY.md` contact instructions once a project contact address is established. Do not require reporters to open public issues for exploitable vulnerabilities. For a confirmed issue: reproduce privately, scope affected versions, prepare a fix/test, coordinate disclosure, release patched artifacts and publish an advisory.
