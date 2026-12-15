# Technical Design Document (TDD)

**Status:** Proposed architecture; update ADRs when prototypes validate or reject choices.

## 1. Architectural style

Use a modular monolith with explicit boundaries (domain + application/use cases + adapters). The UI and remote API call the same application services. HTTP and torrent engines remain separate adapters behind a unified download-management model.

Do not begin with microservices. The desktop process should work offline, own its local database and operate without a server account.

## 2. Proposed dependency direction

```text
                  ┌──────────────────────────┐
                  │      UI (egui/eframe)     │
                  └────────────┬─────────────┘
                               │ user intents / view snapshots
                  ┌────────────▼─────────────┐
                  │   Application services   │
                  │ queue, start, pause, ... │
                  └────────────┬─────────────┘
                               │ ports / domain commands
             ┌─────────────────┼───────────────────┐
             │                 │                   │
     ┌───────▼──────┐  ┌───────▼───────┐   ┌───────▼────────┐
     │ HTTP adapter │  │ Torrent       │   │ Persistence    │
     │ reqwest      │  │ librqbit       │   │ SQLite         │
     └──────────────┘  └───────────────┘   └────────────────┘
             │                 │                   │
             └─────────────────┼───────────────────┘
                               │ events / snapshots
                  ┌────────────▼─────────────┐
                  │ Download coordinator     │
                  │ limits, queue, scheduler │
                  └──────────────────────────┘

   Optional adapters: OS integration, browser native host, remote API.
```

The diagram is conceptual: the coordinator is an application service, not a third transfer engine. Network/file I/O runs on background workers and reports bounded events/snapshots to the application/UI.

## 3. Layer responsibilities

### Domain (`domain/`)

Pure types and rules:
- `DownloadId`, `DownloadKind`, `DownloadStatus`, `Priority`, `ByteCount`, `RateLimit`.
- State transition rules: queued → resolving → downloading → paused/completed/seeding/failed/stopped.
- Validation of user-level settings and quota arithmetic.
- No GUI, SQLite, reqwest or librqbit types.

### Application (`application/`)

Use cases and orchestration:
- `AddHttpDownload`, `AddTorrent`, `PauseDownload`, `ResumeDownload`, `StopDownload`, `RemoveDownload`, `SetPriority`, `SetLimits`, `SetSchedule`, `GetDownloadSnapshot`.
- Queue/scheduler policy and seeding policy.
- Port traits for engines, repository, filesystem capabilities, clock and notification/OS integration.
- Cancellation, idempotency and command result mapping.

### Adapters (`adapters/`)

- `http`: reqwest client, redirect policy, range resume, content metadata, stream-to-disk.
- `torrent`: librqbit session, metadata conversion, peer/tracker snapshots, selected files and seeding controls.
- `persistence`: SQLite repository and migrations.
- `filesystem`: safe path mapping, free-space checks, atomic metadata writes.
- `os`: file associations, URI handler, tray, notifications, autostart.
- `remote`: local/LAN API and authentication; later secure internet access.
- `browser`: Native Messaging host protocol and local IPC bridge.

### Presentation (`ui/`)

- Screens and widgets render immutable/small view models.
- UI sends intents to application services.
- UI never owns a reqwest client, SQLite connection pool or torrent engine.
- No blocking file/database/network operation on the UI thread.

## 4. Proposed source layout

This is a target shape, not a requirement to create every file at project start. Add modules only when their responsibility exists.

```text
rustorrent/
├── Cargo.toml
├── Cargo.lock
├── rust-toolchain.toml
├── rustfmt.toml
├── AGENTS.md
├── README.md
├── LICENSE
├── docs/
│   ├── PRODUCT_REQUIREMENTS.md
│   ├── TECHNICAL_DESIGN.md
│   ├── DATABASE_DESIGN.md
│   ├── SECURITY_PRIVACY.md
│   ├── TESTING_STRATEGY.md
│   ├── ROADMAP.md
│   └── adr/
├── migrations/
├── assets/
│   ├── icons/
│   └── i18n/
├── browser-extension/
│   ├── src/
│   ├── manifest.firefox.json
│   └── manifest.chromium.json
├── scripts/
├── templates/
├── src/
│   ├── main.rs
│   ├── app.rs
│   ├── bootstrap.rs
│   ├── config.rs
│   ├── domain/
│   ├── application/
│   ├── adapters/
│   │   ├── http/
│   │   ├── torrent/
│   │   ├── persistence/
│   │   ├── filesystem/
│   │   ├── os/
│   │   ├── remote/
│   │   └── browser/
│   └── ui/
│       ├── screens/
│       ├── components/
│       └── theme/
├── tests/
│   ├── fixtures/
│   ├── integration/
│   └── e2e/
└── benches/
```

If the project grows, split into Cargo workspace crates by dependency boundary (for example `rustorrent-core`, `rustorrent-engines`, `rustorrent-app`, `rustorrent-native-host`). Do not create multiple crates just for aesthetic layering at the beginning.

## 5. Concurrency and state flow

- One Tokio runtime is created during application bootstrap, not repeatedly from GUI callbacks.
- Network and disk operations run in bounded background workers.
- GUI submits commands through bounded channels or application handles; commands return IDs/results asynchronously.
- Transfer workers publish progress snapshots at a throttled interval (nominally 2–4 updates/second for visible tasks; tune after measurement), not on every packet or piece write.
- UI uses an event receiver and requests repaint when new relevant state arrives. Do not run a busy polling loop while idle.
- Use cancellation tokens or equivalent structured cancellation for pause/stop/shutdown.
- Never hold standard mutex guards across await points. Prefer task ownership, message passing, or short lock scopes.
- Backpressure is explicit: bounded queues, coalesced progress updates and drop/merge policy for replaceable telemetry.
- Database writes are batched/throttled; do not persist every network chunk. Persist state transitions and periodic checkpoints.

## 6. Unified download model

A `Download` is the user-facing task with common identity, display name, kind, state, priority, destination, progress, rate, timestamps and error summary. Protocol-specific metadata is stored in associated records and adapter state.

The UI should not pretend every metric applies to every transfer. For example, HTTP downloads have no peers or trackers; torrent uploads/seeding have protocol-specific fields. Capability-aware detail panels show only meaningful data.

## 7. HTTP engine design

1. Parse and validate only `http`/`https` URLs in MVP.
2. Resolve name and metadata with bounded timeout and redirect policy.
3. Derive a safe output name from Content-Disposition/URL, sanitize it and handle collisions.
4. Stream body chunks to a `.part` file; never buffer the full download in memory.
5. Persist URL, final URL, expected size, ETag/Last-Modified, current bytes and partial-file identity.
6. Resume with `Range` and `If-Range` (or equivalent validator check). Confirm response status and `Content-Range` before appending. If server ignores range, validator changes or response is inconsistent, restart safely.
7. Flush/checkpoint at controlled intervals. On success, verify expected length where known, flush and atomically promote to final path when possible.
8. Treat 404/403/429/5xx, timeout, TLS failure, disk full, permission denied and cancellation as distinct recoverable/error states.

MVP is one stream per HTTP task. Multi-connection segmentation is a later performance experiment, disabled by default until correctness and server compatibility are established.

## 8. Torrent adapter design

- A single owned session per application process unless library constraints require isolation.
- Adapter maps `librqbit` session/handle types into application-owned IDs, snapshots and commands.
- Validate info hash uniqueness and duplicate-add semantics.
- Preserve engine-managed piece verification and storage semantics; do not reimplement them in the app.
- File selections/priorities are translated at the adapter boundary.
- Peer and tracker updates are sampled/throttled; never persist large high-frequency peer snapshots.
- The application owns user seeding policy. Default: seed after completion until manually stopped; allow a setting to stop seeding automatically at completion.
- Do not expose peer IPs in logs. They may be shown in the advanced UI because the user explicitly requested advanced peer information.
- Ensure pause/resume/stop semantics match the UI words; verify whether “stop” means stop transfer but keep task, and whether remove preserves data.

## 9. SQLite and persistence

- SQLite in WAL mode is a candidate; choose and configure busy timeout and checkpoint behavior based on tests.
- Use versioned migrations and transactions.
- Keep downloaded payload data out of the database; store only metadata and local paths.
- Persist user settings, download metadata, HTTP resume metadata, torrent metadata/file choices, quota buckets and event/history records.
- Do not store raw remote-management tokens; store a salted/hashed token verifier or use OS credential storage for secrets.
- Keep database writes bounded and serialized through a repository layer.

See `DATABASE_DESIGN.md`.

## 10. Remote management

- Reuse application services; remote routes must not call engines directly.
- Start with localhost/LAN. Default bind address is loopback.
- Explicit opt-in to LAN binding, authenticated requests, per-token permissions, request size limits, rate limits and audit events.
- Use TLS when traversing untrusted networks; VPN/reverse proxy is the initial supported internet-access path.
- Do not implement a home-grown public relay or anonymous public endpoint in MVP.
- Strictly validate URL schemes and paths submitted remotely. Never expose arbitrary filesystem browsing, shell execution or unrestricted file deletion.

## 11. Browser-native host

- Extension offers an explicit context-menu/toolbar action and submits the URL/title/referrer only when user requests it.
- Native host accepts only a small versioned JSON schema with a maximum message size and strict URL validation.
- Native host communicates with the running GUI via local IPC; if the app is not running, define a user-visible launch/queue behavior.
- Browser extension IDs/origins are allowlisted in manifests. Do not accept arbitrary browser origins.
- Host protocol writes only protocol frames to stdout; diagnostics to stderr/log file.

## 12. Startup/shutdown and recovery

- Startup: resolve config/data directories, open DB, apply migrations, recover interrupted states, validate paths, start engines and UI.
- Shutdown: stop accepting new commands, persist final snapshots, cancel workers, await bounded graceful shutdown, close DB, flush tracing.
- A hard crash must not mark partial files complete. On next startup, validate the part file and resume validators before continuing.
- Migration failure must preserve the original database (backup/copy before risky migration where needed); fail with a clear recovery message.

## 13. Performance strategy

- Establish baseline first; define hard budgets only from measurement on the user's reference hardware and a CI runner.
- Bound active downloads, peer counts, worker tasks, per-task buffers, channel sizes and telemetry frequency.
- Avoid repeated full-list scans/rebuilds on every UI frame; cache view models and update dirty rows.
- Do not retain full piece maps, peer histories or HTTP response bodies if they are not needed.
- Keep logs rotating and bounded.
- Separate network throughput from UI refresh rate.
- Use release profile settings only after comparing binary size, startup and throughput; LTO/strip can increase build time and should be measured.

## 14. Architecture rules

- No protocol-specific library type in domain or UI modules.
- No blocking I/O on the UI thread.
- No database call from a widget.
- No remote request may bypass the application authorization and use-case layer.
- Every background task has an owner, cancellation path, bounded resources and error reporting.
- Any exception requires an ADR or a comment documenting the invariant and trade-off.
