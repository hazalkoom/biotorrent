# Technical Design Document (TDD)

**Status:** Proposed architecture; update ADRs when prototypes validate or reject choices.

## 1. Architectural style

Use a modular monolith with explicit boundaries (domain + application/use cases + adapters). The UI and remote API call the same application services. HTTP and torrent engines remain separate adapters behind a unified download-management model.

Do not begin with microservices. The desktop process should work offline, own its local database and operate without a server account.

## 2. Proposed dependency direction

```text
                  ┌──────────────────────────┐
                  │       UI (tao/wry)       │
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

### Desktop schedules and speed limits

The desktop checks enabled schedules at startup, after each successful edit, before starting or resuming a transfer, and every 30 seconds even when idle. Disabling the last rule turns off the timer. The desktop supplies the local weekday and minute to the domain. The first enabled match in creation order wins. Windows include the start minute and exclude the end minute. The portion after midnight belongs to the day the window started. If the local time cannot be converted, the desktop reports an invalid local time and leaves the previously evaluated schedule action in effect.

`Allow` and the absence of a match leave the user's limits in effect. `Limited` takes the lower of the saved and scheduled caps for each direction. Zero and missing caps mean unlimited, including when restoring preferences. Edits update the saved preference and recalculate the effective cap. Leaving the window restores the latest saved limits. `Pause` suspends active transfers and prevents starts. The user resumes paused downloads manually once the restriction ends.

The desktop displays the effective global download cap. It recalculates shares on worker registration, cancellation, terminal events, worker exits and limit changes. Each active HTTP task counts once across all its segments and claims a share only after client setup succeeds. All active torrents, including those checking files, count as one session. Queued tasks and completed seeders take no download share.

The torrent adapter requires a minimum positive rate of 16,384 B/s because a full 16 KiB block must fit in one second of the engine's budget. With `N` active HTTP tasks, a positive download cap below `16,384 + N` B/s pauses downloading, checking and queued torrents. The desktop reports the shortfall and gives the HTTP tasks the entire cap.

When torrents are downloading or checking files, the desktop divides the cap into `N + 1` equal shares. If the session's share would fall below 16,384 B/s, the desktop reserves exactly 16,384 B/s for torrents and divides the remainder equally among HTTP tasks. Without active torrent downloads, HTTP tasks split the full cap equally. Shares round down to whole bytes per second. Each HTTP task gets at least 1 B/s because zero would disable throttling. This can exceed a positive cap smaller than `N` B/s. Slow or stalled workers keep their share, so other downloads may leave some capacity unused.

The desktop checks rates before assigning queue slots and on manual starts and resumes. It uses the saved upload permission for new starts and the current session's permission for live transfers. When a limit blocks a running torrent, the desktop signals cancellation before publishing the new rates. A worker rechecks cancellation and its assigned limits after session initialization. A canceled startup exits cleanly so it cannot discard a later resume request. Paused torrents require a manual resume once the limits allow it.

## 7. HTTP engine design

1. Parse and validate only `http`/`https` URLs in MVP.
2. Resolve name and metadata with bounded timeout and redirect policy.
3. Derive a safe output name from Content-Disposition/URL, sanitize it and handle collisions.
4. Stream body chunks to a `.part` file; never buffer the full download in memory.
5. Persist URL, final URL, expected size, ETag/Last-Modified, current bytes and partial-file identity.
6. Resume with `Range` and `If-Range` (or equivalent validator check). Confirm response status and `Content-Range` before appending. If server ignores range, validator changes or response is inconsistent, restart safely.
7. Flush/checkpoint at controlled intervals. On success, verify expected length where known, flush and atomically promote to final path when possible.
8. Treat 404/403/429/5xx, timeout, TLS failure, disk full, permission denied and cancellation as distinct recoverable/error states.

At startup and after connection or proxy changes, the desktop builds the HTTP downloader from the saved proxy and HTTP connection count. These settings apply to new HTTP workers. The connection count ranges from one to eight and defaults to four.

## 8. Torrent adapter design

- A single owned session per application process unless library constraints require isolation.
- Adapter maps `librqbit` session/handle types into application-owned IDs, snapshots and commands.
- Validate info hash uniqueness and duplicate-add semantics.
- Preserve engine-managed piece verification and storage semantics; do not reimplement them in the app.
- File selections/priorities are translated at the adapter boundary.
- Peer and tracker updates are sampled/throttled; never persist large high-frequency peer snapshots.
- Torrent uploading and seeding require explicit permission. With permission, `SeedUntilStopped` keeps a worker active after completion and `StopOnCompletion` pauses the torrent when the selected files finish. Only live seeders appear in the seeding count. Stop commands, Pause All, scheduled pauses, the VPN kill switch and quota auto-pause can end seeding while preserving the completed download.
- The separate upload cap applies to the whole torrent session when uploading is enabled. A positive upload cap below 16,384 B/s blocks torrent starts, pauses active torrent downloads and stops seeders while preserving `Completed` status. A low download cap alone leaves seeders running.
- Changes to session settings such as proxy, binding and upload permission take effect in the next session. The desktop waits for the old session's torrent workers to exit before retiring it. HTTP workers can continue independently.
- Do not expose peer IPs in logs. They may be shown in the advanced UI because the user explicitly requested advanced peer information.
- `Delete Files` delegates torrent cleanup to the adapter managing that torrent. It preserves the shared output directory. Without a managed handle the desktop refuses deletion and keeps the task, since a display name alone cannot identify the payload. `Keep Files` can remove the task offline.

### Payload quota

The desktop adds HTTP payload deltas and changes in the torrent session's cumulative fetched and uploaded byte counters. Those counters include uploads while seeding and survive individual torrent pauses, resumes and removals. A missed telemetry update does not lose bytes because the next sample includes the intervening traffic. Verifying existing files on disk adds no network usage. The total is an estimate because it excludes protocol overhead.

The desktop samples the session before a manual quota reset so it counts only new traffic afterward. Replacing a session resets its sampling baseline while preserving the accumulated quota. With auto-pause enabled, reaching the limit pauses active transfers and blocks both queued and manual starts.

## 9. SQLite and persistence

- The SQLite adapter enables WAL mode and sets a five-second busy timeout.
- Use versioned migrations and transactions.
- Keep downloaded payload data out of the database; store only metadata and local paths.
- Persist user settings, download metadata, HTTP resume metadata, torrent file choices, aggregate quota counters, schedule rules and event history.
- On a settings or schedule read error, `AppService` uses defaults for the affected group and reports the error to the desktop. A failed settings write or schedule edit leaves the previous runtime policy in effect.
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
