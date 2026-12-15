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
- Remote management must not become an unrestricted proxy or SSRF endpoint. Apply host/network policy to URLs submitted remotely; private/local addresses should be rejected or require an explicit user-approved policy.

## 4. Torrent safety

- Validate metadata size/depth/file count before allocating large structures where the engine permits.
- Verify that the chosen engine enforces safe relative paths; add our own post-validation boundary if needed.
- Bound peer connections, pending tasks, piece buffers and telemetry.
- Do not assume encryption or privacy features make a torrent anonymous.
- Peer IPs may appear in the advanced UI but must be redacted from normal logs and diagnostic exports by default.
- Support user controls for upload and download usage; do not promise that tracker/DHT traffic is zero.

## 5. Remote access controls

- Remote server disabled by default and binds to loopback by default.
- LAN exposure requires an explicit opt-in and authenticated token.
- Token displayed once; persist only a verifier or use OS credential storage.
- Revoke tokens, separate read-only vs control permissions, rate-limit login/token attempts and reject oversized requests.
- Use TLS on untrusted networks; preferred first internet-access path is a VPN or user-managed reverse proxy.
- Do not expose a public unauthenticated endpoint or build a cloud relay without a separate threat model and security review.
- CORS/origin policy is not authentication. Native local clients and browser clients still need explicit authorization.
- Never expose arbitrary shell execution, arbitrary path access or unbounded deletion operations.

## 6. Browser Native Messaging

- Exact browser extension IDs/origins are allowlisted in host manifests.
- Accept only a versioned JSON schema with a strict maximum frame size.
- Validate URL scheme, length and payload fields.
- Do not trust browser title/referrer; treat as display metadata.
- stdout is reserved for native messaging frames; logs go to stderr.
- Native Messaging itself is not a complete secure channel; the host must authenticate IPC with the running application and enforce command scope.
- Test Firefox and Chromium manifest differences. Check Firefox Snap/Flatpak confinement limitations.

## 7. Secrets and privacy

Sensitive data may include magnet links, tracker passkeys, signed URLs, proxy credentials, cookies, remote tokens and peer IP addresses.

- Structured logs must redact sensitive query parameters and tokens.
- Do not include full URLs by default; log scheme + host + sanitized path or a stable local task ID.
- Keep diagnostic export opt-in and previewable; redact paths/usernames/secrets by default.
- Do not upload telemetry by default. No account or cloud is required for local use.
- Store credentials in OS keychain/credential manager if/when proxy credentials are supported; avoid plain-text secrets in SQLite.

## 8. Dependency and build security

- Commit `Cargo.lock` for the desktop application.
- Run `cargo audit` and `cargo deny` in CI.
- Use Dependabot or equivalent for Cargo and GitHub Actions updates; review each update rather than auto-merging blindly.
- Use CodeQL for Rust code scanning where available.
- Pin GitHub Actions to verified full commit SHAs in the real repository; grant least-privilege workflow permissions; avoid `pull_request_target` with untrusted code.
- Do not run secrets-bearing release workflows for fork PRs.
- Generate checksums for release artifacts; add provenance/attestation after release process is stable.

## 9. Incident response

A security report should go through `SECURITY.md` contact instructions once a project contact address is established. Do not require reporters to open public issues for exploitable vulnerabilities. For a confirmed issue: reproduce privately, scope affected versions, prepare a fix/test, coordinate disclosure, release patched artifacts and publish an advisory.
