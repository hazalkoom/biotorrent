# Incremental roadmap

The goal is many small releases and meaningful commits. Each milestone is a vertical slice; avoid implementing every subsystem before having a running application.

## 0.0.1 — Repository and engineering foundation

- Create GitHub repository and protect `main`.
- Initialize Rust workspace, toolchain file, lockfile, license, README and docs.
- Add formatting, Clippy, tests, basic CI and dependency policy.
- Add a minimal eframe window and smoke test.
- Record baseline binary size, startup, idle CPU/RAM on Linux.

**Exit:** clean Linux/Windows x86-64 builds; CI green; first window launches.

## 0.0.2 — UI shell and domain model

- Sidebar, empty download list, details panel and add-download dialog.
- Theme tokens, dark/light toggle, keyboard focus/accessibility.
- Domain `Download` IDs, states, priority and tests.
- Fake/mock engine for UI development.

**Exit:** UI is navigable and all state transitions are testable without network.

## 0.0.3 — HTTP single-stream download

- Add HTTP/HTTPS URL.
- Stream to temporary file; progress/speed; cancel/pause/resume.
- Safe filename/path handling, no overwrite by default.
- Local HTTP fixture tests for redirects, errors, unknown length and Range behavior.

**Exit:** small/large test payload can download, pause, resume and verify hash.

## 0.0.4 — SQLite persistence and recovery

- Migrations and repository.
- Persist queue, HTTP validators, partial paths, preferences and events.
- Restart recovery and incomplete-download handling.

**Exit:** kill/reopen test restores a task without falsely marking partial data complete.

## 0.0.5 — Torrent engine spike and integration

- Prototype librqbit API and feature matrix.
- Add `.torrent` and magnet.
- Metadata display, file selection/priority, progress, pause/resume, seeding policy.
- Local deterministic torrent integration test.

**Exit:** chosen engine satisfies required lifecycle, file selection and resource behavior; capability gaps documented.

## 0.0.6 — Unified queue, speed and quota controls

- Unified task list, queue order, max concurrent tasks.
- Global/per-task upload/download limits.
- Usage counters by transfer type/direction.
- Quota threshold warning and optional auto-pause.

**Exit:** controlled fixture proves configured limits and quota policy within a documented tolerance.

## 0.0.7 — Scheduling and advanced torrent details

- Time windows/rate profiles.
- Peers, trackers, detailed transfer metrics and piece availability where engine exposes them.
- Seeding enabled by default with opt-out to stop at completion.

**Exit:** schedule timezone edge cases tested; UI remains responsive with large metadata/peer lists.

## 0.0.8 — OS integration and packaging

- File associations, magnet handler, tray, notifications and startup option.
- Linux and Windows installers/portable builds.
- Install/upgrade/uninstall/data preservation smoke tests.

**Exit:** clean-machine installation and removal tested on both OSes.

## 0.0.9 — Browser extension

- WebExtension with explicit “Download with BioTorrent” action.
- Native Messaging host, browser-specific manifests and secure local IPC.
- Firefox, Chrome/Chromium, Brave and Edge compatibility tests where available.

**Exit:** extension can safely submit one direct URL/magnet without allowing arbitrary commands.

## 0.1.0 — LAN remote management

- Authenticated local/LAN API.
- Read-only and control tokens; revocation; rate limits.
- Minimal remote UI and E2E authorization tests.

**Exit:** disabled by default; only authenticated clients can control tasks.

## 0.2.x — Secure internet remote access and polish

- User-controlled VPN/reverse-proxy guidance and hardened remote configuration.
- Do not introduce a managed relay unless separately designed, costed and threat-modeled.
- Localization extraction infrastructure (English strings initially).
- Accessibility, settings polish, diagnostics export, release signing and ARM64 feasibility.

## Later / optional

- Torrent creation.
- Ratio/time-based seeding policies.
- Parallel segmented HTTP downloads after profiling.
- FTP/SFTP only with a concrete use case.
- ARM64 builds after x86-64 release quality is stable.

## Release discipline

Every version should have a changelog entry, tests, docs changes, a tagged build and a known-limitations section. Use small PRs and commits; do not batch unrelated milestones into one mega-PR.
