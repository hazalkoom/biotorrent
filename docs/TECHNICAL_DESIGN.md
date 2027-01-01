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
  On desktop launch, a native `.torrent` path or a local `file:` URI opens the file-selection preview. The OS adapter decodes the URI once and leaves literal percent signs in native paths unchanged. It ignores file URIs with malformed percent escapes, remote hosts, queries, fragments or paths the preview cannot represent as UTF-8.
- `remote`: local/LAN API and authentication; later secure internet access.
- `browser`: Native Messaging framing, manifest generation and validation of add requests.
- `handoff`: per-profile desktop ownership and bounded, authenticated local requests over a Unix domain socket or a Windows named pipe.

The Linux installer and Settings use `biotorrent.desktop` for the application launcher and MIME defaults. Opt-in autostart uses the same filename in the separate XDG autostart directory. Updating an entry removes a matching generated `rustorrent.desktop` in that directory only after writing its replacement. Disabling autostart removes generated login entries under either name. BioTorrent preserves customized entries and symlinks.

Migration recognizes an exact historical template with an executable named `biotorrent` or `rustorrent`. Added fields, wrapper commands and symlinks are preserved. A path change to another executable with the same name remains indistinguishable from a previous installation location.

The Windows installer and portable registry generator both use the `BioTorrent.TorrentFile` ProgID for `.torrent` files and the `magnet` protocol key for links.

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
│   │   ├── handoff/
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

The desktop cover art picker owns one search worker. Starting another search, closing the picker, selecting a different download, removing the picker’s download or shutting down cancels that worker. Adding a download selects it and closes the previous picker. Reselecting the picker’s download, selecting a missing row or failing to add a download preserves the edited query.

A completion may already be in the event queue, so the controller accepts results only once for the current request. Each search gets a fresh identity even when the download, query and category are unchanged. Local image dialog results use the same identity. The WebView receives only the picker’s display state.

## 6. Unified download model

A `Download` is the user-facing task with common identity, display name, kind, state, priority, destination, progress, rate, timestamps and error summary. Protocol-specific metadata is stored in associated records and adapter state.

The UI should not pretend every metric applies to every transfer. For example, HTTP downloads have no peers or trackers; torrent uploads/seeding have protocol-specific fields. Capability-aware detail panels show only meaningful data.

### Desktop Resume All

Resume All checks the schedule, quota and VPN policy before returning paused downloads to the queue. Each change is persisted separately. A failed write leaves that download paused and reports the error. The queue fills available slots by priority, then by increasing task ID, and starts waiting downloads as slots open. A download keeps its place while its previous worker exits. If a live torrent or seeder delays a settings change, eligible HTTP downloads can proceed while new torrent starts wait.

An HTTP restart waits for the previous worker's terminal event. Its pause acknowledgment records flushed bytes, resume validators and remaining payload usage while preserving a queued restart. If that worker fails during cancellation, the desktop reports the error, preserves the last checkpoint and saves usage already reported. Pending manual and queued restarts still follow the start policies. If the worker finishes the file before cancellation takes effect, the desktop records completion and drops the redundant restart. A subsequent stop or removal cancels a pending restart. The controller still checks the queue when the old worker exits.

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
4. Stream body chunks to a `.part` file; never buffer the full download in memory. Segment workers apply the speed limit to each full chunk they receive, even when only part of it fits in the assigned range.
5. Persist URL, final URL, expected size, ETag/Last-Modified, current bytes and partial-file identity.
6. Resume with `Range` and `If-Range` (or equivalent validator check). Confirm response status and `Content-Range` before appending. If server ignores range, validator changes or response is inconsistent, restart safely.
7. Flush buffered payloads periodically and before pausing, retrying an interrupted stream or completing a transfer. Segment workers advance their checkpoint offsets only after a successful flush. If a flush fails, the adapter reports a failure even when another worker pauses or requests a single-stream fallback. On success, verify expected length where known, flush and atomically promote to final path when possible.
8. Treat 404/403/429/5xx, timeout, TLS failure, disk full, permission denied and cancellation as distinct recoverable/error states. A sibling worker can still trigger a single-stream fallback after a segment exhausts its network retries. Without a fallback or pause, the adapter reports the network error.

An HTTP worker can pause after receiving response headers and before sending its first progress update. When the application accepts the pause, it records the expected size alongside the flushed byte count. A successful SQLite resume metadata write also updates the cached download so later checkpoints preserve the size across restarts. A missing length leaves the last known total unchanged.

Segmented downloads preallocate the `.part` file, so its length can include unwritten gaps. An early pause counts only bytes recorded in a valid `.part.segs` checkpoint for a full-size partial. Temporary `.segs.tmp` files never supply offsets. Resume also requires the server’s size and validators to match the checkpoint. If the partial is missing or has the wrong length, the worker saves fresh offsets before preallocation and downloads every segment again. When falling back to one connection, it preserves the partial and checkpoint until it receives `200 OK` and opens the file to restart from byte zero.

The desktop saves an absolute, task-specific partial path before starting each HTTP worker. Resume uses that directory even if the default changes. The worker captures file metadata during promotion. Completion saves the actual destination, including any collision suffix, and the available file identity together with the completed status. A legacy task without a recorded path starts fresh on resume. CLI downloads retain their filename-based partial paths.

The scheduler excludes malformed saved partial paths before assigning slots. The desktop tries to pause each affected queued task and shows the first storage error if a pause fails. Valid tasks can still start. If a cancelling HTTP worker reports a disk error, the desktop surfaces that failure and preserves the last saved progress. A requested restart waits for the previous worker to finish.

**Delete Files** waits for a cancelling worker's terminal event. A pause updates the resume validators before cleanup so a failed deletion can be retried or the transfer resumed. If promotion won the race, the desktop must save the completed output before cleanup. It checks the current regular file against the recorded size, modification time and either device and inode on Unix or creation time on other platforms. Missing files count as already removed. Unverifiable files stay on disk. This is a best-effort check because timestamps can have limited resolution and file inspection and removal are separate operations. For unfinished transfers, cleanup targets only the recorded task-specific partial and its two segment sidecars. **Keep Files** cancels a pending deletion.

At startup and after connection or proxy changes, the desktop builds the HTTP downloader from the saved proxy and HTTP connection count. These settings apply to new HTTP workers. The connection count ranges from one to eight and defaults to four.

Each HTTP download paces its own reads against the live download cap. Parallel range workers for the same file share one pacing window. When the cap changes, waiting workers account for elapsed time at the previous rate and pace any remaining bytes at the new rate. Removing the cap releases the wait. A repeated value leaves the original deadline intact. Closing the settings channel preserves its last value, and cancellation can still interrupt the wait.

## 8. Torrent adapter design

- Dropped, pasted and opened local torrent files share one background importer and the same 8 MiB metadata limit. The worker retains the exact preview bytes outside WebView state. On confirmation it writes and syncs `torrents/<task-id>.torrent` next to the database, then the desktop commits the task, selection and ownership record together. A failed write or transaction restores the preview choices for retry and cleans up the prepared copy when possible. After committing a removal, the adapter independently attempts to delete the owned copy and any stored credential. The desktop clears the inspector and reports cleanup failures as a warning.
- The torrent worker sends the resolved magnet title and file listing once through the bounded telemetry channel. It waits for the desktop to confirm the save before reporting progress or completion. A failed save stops the worker so Resume can retry. Saved choices override the magnet’s initial `so` selection in both the engine and selective storage. Restoring the listing starts no network activity. The application queue and network policy still control when a worker can obtain metadata from peers.
- The desktop enables verified-piece checkpoints under `torrent-resume` in its profile. Display metadata and saved selections alone provide no evidence that a piece is intact. Checkpoint validation and engine verification govern reuse.
- A single owned session per application process unless library constraints require isolation.
- Adapter maps `librqbit` session/handle types into application-owned IDs, snapshots and commands.
- Each managed torrent has one task ID and one info hash per session. The adapter supplies the task ID as the engine's preferred ID so concurrent adds compete under the same lock for both identifiers. A conflicting add fails without resuming the owner or changing its files. Retrying the same pair resumes a paused torrent and keeps its existing storage selection. Removing the owner frees the hash for a new task.
- Preserve engine-managed piece verification and storage semantics; do not reimplement them in the app.
- File selections/priorities are translated at the adapter boundary.
- The desktop blocks individual and bulk file edits once a starting worker captures the selection, even before the session registers a handle. If startup is canceled before registration, edits resume when the worker exits. Otherwise, the desktop preserves the displayed selection and SQLite record until initial verification finishes, even while paused. On resume during verification, the adapter accepts the saved selection without updating the engine only when it matches both the engine and selective storage. A changed selection is rejected before any skipped file can be opened.
- Peer and tracker updates are sampled/throttled; never persist large high-frequency peer snapshots.
- Torrent uploading and seeding require explicit permission. With permission, `SeedUntilStopped` keeps a worker active after completion and `StopOnCompletion` pauses the torrent when the selected files finish. Only live seeders appear in the seeding count. Stop commands, Pause All, scheduled pauses, the VPN kill switch and quota auto-pause can end seeding while preserving the completed download.
- The separate upload cap applies to the whole torrent session when uploading is enabled. A positive upload cap below 16,384 B/s blocks torrent starts, pauses active torrent downloads and stops seeders while preserving `Completed` status. A low download cap alone leaves seeders running.
- Changes to session settings such as proxy, binding and upload permission take effect in the next session. The desktop waits for the old session's torrent workers to exit before retiring it. HTTP workers can continue independently.
- Do not expose peer IPs in logs. They may be shown in the advanced UI because the user explicitly requested advanced peer information.
- `Delete Files` delegates torrent cleanup to the adapter managing that torrent. It preserves the shared output directory. Without a managed handle the desktop refuses deletion and keeps the task, since a display name alone cannot identify the payload. `Keep Files` can remove the task offline.

### Verified piece checkpoints

A successful pause can save `torrent-resume/<task-id>.json` after the engine reaches its paused state and selected payload files are synced. An unfinished initial check or a prior payload write error leaves no reusable checkpoint. Each checkpoint is bounded to 8 MiB and 16,384 file entries. Exceeding either bound leaves regular verification available.

Before payload storage initializes, the adapter validates the checkpoint version, task ID, info hash, canonical output directory, metainfo, piece layout and selected file indices. Selected payloads must remain regular files within that directory with the exact lengths, modification times and Unix device/inode identity where available. Consumption truncates and syncs the checkpoint before any payload initialization. Resume, selection changes and removal also invalidate it. A missing, malformed or mismatched checkpoint uses the engine's full checker. Failure to read or durably invalidate an existing checkpoint returns an error before payload writes.

The adapter clears every verified piece that touches an unselected non-padding file. Selective storage keeps skipped boundary bytes in memory, and those bytes do not survive a new storage instance. Remaining verified bits go through the engine's sampled checksum validation. A corrupt sample, read error, malformed bitmap or prior initialization error selects the full checker. Supplied bits are consumed once, so interrupting a fallback cannot reuse rejected bits. Sample reads honor Pause, and result publication preserves the latest pause intent under the engine state lock. Unsampled pieces rely on the file identity checks, so checkpoints remain a best-effort recovery optimization.

A payload write failure invalidates any checkpoint and prevents publication of a clean checkpoint. The next resume or duplicate add reconstructs the engine handle and storage from retained metadata and the existing selection, then runs full verification. Reusing the paused tracker's old verified bits could trust bytes from an unsuccessful write.

The root Cargo patch selects the local Apache-2.0 `librqbit` 9.1.0 package in `vendor/librqbit`. Its in-process add options accept a verified-piece bitmap, with shape and checksum validation implemented in the engine. The field is excluded from serialization. Automatic engine session persistence and restoration remain disabled, preserving application queue, quota, schedule and network-policy control. The [engine ADR](adr/0005-torrent-librqbit.md) records the extension decision, and the [patch notes](../vendor/librqbit/BIOTORRENT_PATCH.md) describe its three source changes and provenance.

### Payload quota

HTTP workers count response body chunks as they read them, before writing to disk. Repeated bytes from retries and discarded ranges count toward the quota. Existing partial files, preallocated space and unread probe bodies contribute nothing. A worker carries any bytes it could not report in a progress update through retries and single-stream fallback. The desktop saves the remaining delta with each accepted completion, pause or failure. It ignores stale failures to avoid counting the same traffic twice.

The desktop also adds changes in the torrent session's cumulative fetched and uploaded byte counters. Those counters include uploads while seeding and survive individual torrent pauses, resumes and removals. A missed telemetry update does not lose bytes because the next sample includes the intervening traffic. Verifying existing files on disk adds no network usage. The total is an estimate because it excludes protocol overhead.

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

The opt-in `--remote-api` process has its own application service and view of stored tasks. It skips desktop recovery. Remote commands can change persisted task state, but they do not control desktop workers or refresh an open window.

- Reuse application services; remote routes must not call engines directly.
- Start with localhost/LAN. Default bind address is loopback.
- Explicit opt-in to LAN binding, authenticated requests, per-token permissions, request size limits, rate limits and audit events.
- Use TLS when traversing untrusted networks; VPN/reverse proxy is the initial supported internet-access path.
- Do not implement a home-grown public relay or anonymous public endpoint in MVP.
- Strictly validate URL schemes and paths submitted remotely. Never expose arbitrary filesystem browsing, shell execution or unrestricted file deletion.

## 11. Browser-native host

- The extension sends the selected HTTPS or magnet link only when the user chooses **Download with BioTorrent**. The host accepts version 1 `add` requests for HTTP, HTTPS and magnet links with an optional HTTP filename. Each Native Messaging payload is limited to 64 KiB.
- The generated manifests point to the BioTorrent executable. Firefox supplies the absolute `com.rustorrent.host.json` path and add-on ID. Chromium supplies the extension origin and an optional Windows parent window handle. These argument forms and `--native-host` select the same stdio loop before GUI startup.
- The browser enforces the manifest's exact extension ID or origin. Command-line arguments select the process mode and cannot authenticate the caller.
- For each request, the host checks desktop ownership. It forwards the request to a running desktop and returns the desktop's response, including the task ID on success. With the desktop closed, the host acquires the profile lock, opens a fresh auxiliary store and queues the task without starting workers. It releases the lock before waiting for another frame.
- Host protocol writes only protocol frames to stdout; diagnostics to stderr/log file.

## 12. Startup/shutdown and recovery

The first desktop process takes an exclusive file lock in its data directory before opening SQLite for [crash recovery](DATABASE_DESIGN.md#desktop-ownership-and-recovery). A second desktop launch forwards files and links to the owner, or requests focus if launched without arguments. If forwarding fails, the caller reports the error without opening SQLite. A timeout can occur after the owner has accepted the request, so users should check the queue before retrying.

[ADR 0006](adr/0006-desktop-ownership.md) records ownership and delivery guarantees. The listener retains a single queue slot in each outstanding GUI request, including an expired event, so a stalled GUI cannot accumulate requests indefinitely.

The desktop controller handles startup arguments and incoming requests through the same command path. A local torrent opens a preview and requires confirmation before adding the task. A second file cannot replace a pending preview. HTTP and HTTPS URLs, including those ending in `.torrent`, create HTTP tasks. Magnet links create torrent tasks.

When a link is accepted, the controller selects the new task, clears the search filter and runs the usual queue, schedule, quota and VPN checks. A successful reply acknowledges registration even if the transfer must wait.

On shutdown the desktop rejects new requests, cancels workers, drains events for a bounded time and saves final state before releasing the lock.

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

### Desktop progress delivery

Background transfer ticks send current totals, rate limits, listener status, changed card summaries and changed file progress. Full snapshots remain the command and structural-change path. A WebView baseline records visible IDs and ordering, the selection, scalar card progress and cached torrent sizes. It contains no copied filenames or file lists. Changing the visible list, order, search or selection falls back to a full snapshot.

The controller retains the first replaced file-progress vector for each torrent during a drain and compares it with the final sample. This coalesces intermediate telemetry without copying paths. A nonempty shorter vector resets missing entries consistently with a full snapshot. An empty vector preserves the last sample. Old samples are released on the next drain, and the telemetry channel bounds how many replacements can be retained at once.

The frontend indexes cards by download ID and files by metadata index. Compact updates retain each file's name, size and selection. They patch mounted controls, progress, metrics and graphs without rebuilding form or modal contents. Unchanged artwork URLs are not assigned again. Clean Settings and Quota controls synchronize saved changes while local drafts stay mounted. An unchanged proxy input is omitted from network-policy IPC, null or omission preserves the saved policy, and explicit clearing sends an empty string. Existing proxy validation continues to reject credentials.

The baseline acknowledges only scalar values contained in the submitted snapshot or patch. Worker completion during injection remains visible to the next update. Unknown future status strings discard the baseline and require full delivery.

A failed serialization or WebView injection invalidates the baseline. Delivery retries with a full snapshot, with at most three attempts while idle. Later user commands or transfer events can try again. Routine progress excludes the one-shot source URL. Native WebView evaluation acknowledges submission, so platform smoke tests remain necessary to detect JavaScript execution or layout failures.

Routine updates still scan the download collection for membership and totals. File comparisons scale with newly sampled file vectors, and compact JSON excludes unchanged file metadata and static settings.

Two [benchmark workloads](TESTING_STRATEGY.md#runtime-benchmark-budgets) measure full snapshots. `serialize_desktop_snapshot` isolates JSON serialization of four prebuilt torrent cards with 512 file entries. `desktop_snapshot_json` calls the headless controller to build and serialize 50 cards with 1,280 file entries, schedules and live telemetry. Neither workload measures the compact progress update or WebView rendering.

### Desktop drag and drop

The embedded frontend handles HTML5 drag events on every platform. It prevents drop navigation, displays a static overlay and sends one file or URI through IPC. A File object takes precedence over the URI-list representation of the same drop. URI lists ignore comments and empty lines. HTTP and HTTPS classification precedes any filename extension check, so a web link ending in `.torrent` follows the HTTP flow.

The Wry native drop handler is deliberately left unset. Wry 0.58.2 replaces WebView2 drop targets when that handler is installed and disables HTML5 drops on Windows regardless of its return value. A single DOM intake avoids duplicate native and DOM previews while retaining GTK's existing WebView container.

Torrent imports accept at most 8 MiB of raw metadata. Text inputs accept at most 16 KiB. The IPC body has a separate limit accounting for JSON byte-array expansion, and deserialization independently bounds the byte vector. Local file URIs reuse the launch parser's decoding and local-host restrictions.

One blocking worker reads, inspects and stages any local torrent import under the profile's `torrent-imports` directory. The original filename never determines the managed path. Capacity-one event and decision channels coordinate preview, durable preparation, commit and retry. No transfer starts before confirmation and a successful task commit. On success the worker removes the temporary preview copy. Cancellation or controller disconnection removes unconfirmed staged and prepared copies when possible. A canceled result cannot reopen the preview. The worker wakes the event loop, which sleeps while waiting for the user's decision.

The next accepted import sweeps unreferenced preview files in `torrent-imports` before staging. Only regular files with the generated 32-hex filename shape qualify. Saved source basenames and the incoming source are retained conservatively across profile path aliases. The worker resolves saved and incoming path aliases before cleanup to preserve managed targets reached through differently named symlinks. An unavailable saved external source does not block unrelated imports. Unrelated entries and symlinks remain untouched, and a symlinked import directory is rejected. This sweep does not reclaim a durable `torrents/<task-id>.torrent` left by abrupt process death before its SQLite ownership record commits. Cleanup errors are surfaced. Ordinary filesystem stalls can delay completion despite cancellation.

File drops carry a request identifier bounded to 64 UTF-8 bytes. Full snapshots acknowledge that identifier, including rejected imports, so an older snapshot or unrelated link command cannot release the frontend's current import guard. Full snapshots also expose whether an import is pending. A change to that flag or the pending preview hash invalidates compact progress delivery. This ensures that a background tick consuming a worker event still delivers the preview, rejection or cancellation even if it precedes the explicit wake event.
