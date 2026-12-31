# Product Requirements Document (PRD)

**Product:** BioTorrent (crate: `rustorrent`)  
**Status:** Draft baseline from product discovery  
**Last updated:** 2026-12-15

## 1. Vision

Rustorrent is a simple, lightweight desktop download manager for ordinary users who need both direct HTTP/HTTPS downloads and BitTorrent downloads. The main screen should be calm and understandable; advanced controls should be discoverable in a download's details rather than permanently crowding the main view.

## 2. Target users

- Primary: the project owner, learning Rust and using the application personally.
- Secondary: general desktop users who want a straightforward downloader.
- Not initially targeting: enterprise download orchestration, managed seedboxes, server farms or a browser-only product.

## 3. Product principles

1. Ease of use before feature density.
2. Low idle CPU, memory, disk and network overhead.
3. No hidden traffic: show and limit upload and download usage.
4. Safe persistence: interruption or crash must not silently corrupt or lose completed data.
5. Cross-platform behavior should be explicit and tested, not assumed from compiling.
6. Advanced settings are optional and have safe defaults.

## 4. Confirmed requirements

### 4.1 Platforms and installation

- First targets: Linux x86-64 and Windows x86-64.
- Later target: Linux and Windows ARM64, after the x86-64 release is stable.
- Linux desktop integration: `.torrent` file association, magnet URI handler, tray behavior and desktop notifications where the desktop environment supports them.
- Windows integration: `.torrent` association, magnet URI handler, tray behavior and notifications.
- Start-with-OS is a user-controlled option, not enabled silently.

### 4.2 Download types

- BitTorrent v1 support is the first compatibility baseline; BitTorrent v2/hybrid compatibility must be verified against the chosen engine before being promised.
- Direct HTTP and HTTPS downloads.
- FTP and SFTP are not in MVP. FTP is an older file-transfer protocol and is generally unencrypted; SFTP is file transfer over SSH, commonly used for server administration. They solve different use cases from downloading a public HTTP URL and can be added only if real user demand justifies their extra credentials, host-key and UI handling.

### 4.3 Ways to add a download

- Open a local `.torrent` file.
- Paste a magnet URI.
- Drag and drop `.torrent` files or supported URLs into the application.
- Paste a direct HTTP/HTTPS URL.
- Open a torrent or direct-download URL.
- Reuse the open desktop for the same data directory. A second launch sends files and links to the existing window without interrupting active transfers. Local torrent files require preview confirmation.
- Browser integration for Firefox and Chromium-family browsers (including Brave, subject to compatibility tests): an explicit “Download with BioTorrent” action. Automatic interception of every download is not required for the first extension release.
- Show accepted browser links in the open desktop queue. When the desktop is closed, save them for the next launch without opening a window or starting a transfer.

### 4.4 Core controls

- Pause and resume.
- Stop and restart.
- Remove a task, with explicit choice whether to keep or delete downloaded data.
- Queue ordering and multiple simultaneous downloads.
- Priority per task; selected torrent file priority.
- Global and per-task download/upload rate limits.
- Time-based schedules.
- Persist active tasks and restore their state after restart.

### 4.5 Torrent-specific behavior

- Show torrent metadata and total size before starting where metadata is available.
- Select individual files, skip unwanted files, set file priorities and request selected files first.
- Show progress, ETA estimate, download/upload speeds, peers, seeds, peer connection state and transfer rates.
- Show trackers and tracker status, piece availability/progress and protocol capabilities exposed by the engine.
- Support DHT, PEX, UDP/HTTP trackers and IPv4/IPv6 where the selected engine and network support them. UPnP/NAT-PMP and proxy support are candidates for later increments; each requires platform and security testing.
- Seeding policy: after completion, the default policy continues seeding until the user manually stops it. Actual uploading and seeding require the user to enable the separate upload permission in Settings, which is disabled by default. A global/per-torrent option can instead stop seeding when the download completes. Later versions may add ratio/time limits.
- Torrent creation is deferred until after the main downloader is useful and stable.
- No built-in media preview.

### 4.6 General download behavior

- Show name, source host, destination, size (known/unknown), progress, speed, ETA, status and timestamps.
- Support pause/resume when the server supports byte-range requests and validators permit safe continuation.
- If resume cannot be verified (for example, resource changed or range not honored), safely restart rather than append incompatible bytes.
- Handle redirects, unknown content length, server errors, low disk space, permission errors and interrupted connections.
- Single-stream resume is MVP. Parallel segmented downloads are a later, measured optimization.

### 4.7 Bandwidth and quota controls

- Global upload and download limits.
- Per-task upload/download limits where meaningful.
- Scheduled allowed windows and optional rate profiles.
- Track application payload bytes uploaded and downloaded, separated by HTTP and BitTorrent.
- User-configured daily/monthly quota budget, warning threshold, and optional automatic pause when the selected threshold is reached.
- Count both torrent upload and download because upload may also matter to a user's ISP plan.
- Allow reset date/time and timezone configuration for monthly accounting.
- Explain that application payload counters can differ from ISP meters due to protocol overhead, tracker/DHT traffic outside the accounting scope, retransmits and ISP accounting policy.

### 4.8 Interface

- Modern minimal visual style.
- Dark and light themes.
- English at first, with localization infrastructure ready (no hard-coded user-facing strings in the domain/application layer).
- Screens/views: dashboard, all downloads, active, completed, paused, failed/history, download details, torrent files, peers, trackers, settings, bandwidth/quota statistics and scheduling.
- Advanced diagnostics live in details/advanced sections, not the default overview.

### 4.9 Remote management

- User requested both LAN and internet remote control.
- Phase 1: authenticated LAN-only management endpoint and a simple remote UI/client.
- Later: secure internet access through user-controlled VPN/reverse proxy or a separately reviewed secure connectivity solution.
- No unauthenticated binding to `0.0.0.0`; local-only by default.
- No cloud relay in MVP. Reaching a desktop behind NAT from arbitrary internet networks is not automatic; without a VPN, port forwarding, reverse proxy or relay, inbound reachability may not exist.

## 5. Non-functional requirements

- Responsiveness: GUI remains interactive while downloads, hashing, database access and network requests run.
- Resource use: establish idle and active CPU/RAM baselines early; prevent idle polling and unbounded buffers/tasks.
- Disk safety: reserve/check available space where possible; write to temporary/incomplete paths and promote to final state only after verification; never overwrite an existing file without an explicit conflict policy.
- Reliability: clean shutdown, crash recovery, durable state, resumable HTTP downloads, torrent piece verification delegated to and tested with the engine.
- Portability: same product behavior across Linux/Windows x86-64, with OS-specific integration behind adapters.
- Security: see `SECURITY_PRIVACY.md`.
- Accessibility: keyboard navigation, meaningful labels and AccessKit support where applicable.
- Maintainability: modular architecture, migration discipline, repeatable tests and release automation.

## 6. MVP definition

MVP is a usable native desktop app with:

1. Add HTTP/HTTPS download and add `.torrent`/magnet.
2. Start, pause, resume, stop, remove and restore tasks after restart.
3. Display download list with progress, speed, size and status.
4. Torrent multi-file selection and file priorities if confirmed supported by engine prototype; otherwise clearly scope it to the next release.
5. Global and per-task download/upload speed limits.
6. Basic queue and a small number of simultaneous jobs.
7. HTTP resume with validator/range checks.
8. SQLite persistence and migrations.
9. Safe default save path, file-name/path validation and insufficient-disk-space handling.
10. Linux and Windows x86-64 CI builds and smoke tests.

Quota/scheduling UI, peer diagnostics, browser integration and remote control are planned follow-on increments, except the core data model should not block them.

## 7. Explicitly out of scope initially

- macOS, mobile, browser-only app.
- FTP/SFTP.
- Torrent creation.
- Media streaming/preview.
- Cloud accounts, cloud sync or vendor-operated relay service.
- Kubernetes, microservices or server-side job orchestration.
- Automatic downloading of torrent content from an untrusted third-party source without a user action.

## 8. User stories and acceptance criteria

### Add and download a direct URL

Given a valid HTTP/HTTPS URL, when the user adds it, the task appears in the queue with an understandable name and begins only according to queue/schedule/limits. The app displays byte progress and persists enough metadata to resume safely.

### Add and download a torrent

Given a valid `.torrent` file or magnet URI, when the user adds it, the app shows available metadata and file selection before downloading when possible. The user can start, pause, resume and stop it. Completion behavior follows the seeding preference.

### Respect a quota

Given a configured monthly budget and threshold, when application payload counters reach the threshold, the app warns or pauses according to the user's selected policy. Counters survive restart and are clearly identified as estimates.

### Recover after restart

Given active downloads, when the application closes or crashes and reopens, the app reconstructs tasks and only resumes transfers after validating file/server state. No incomplete file is represented as complete.

### Remote access

Given remote management is disabled, no remote listener is exposed. When explicitly enabled for LAN access, the user sees the bind address and authentication setup and only authenticated clients can issue allowed commands.

## 9. Product metrics to establish (not guessed)

- Idle and active RSS memory on reference Linux/Windows machines.
- Idle CPU usage over a 5-minute window.
- Download throughput vs same network using a known test server/fixture.
- Disk write amplification and recovery time after forced termination.
- Number of tasks and peers before UI becomes noticeably less responsive.
- Startup time and installed package size.
