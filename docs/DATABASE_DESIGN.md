# Database design proposal

BioTorrent uses SQLite through [rusqlite](adr/0004-sqlite-rusqlite.md). The [migrations](../migrations/) define the current schema. Sections with suggested columns describe possible extensions.

## 1. Data principles

- Persist metadata and state, not downloaded file contents.
- Use stable UUID/ULID identifiers for application downloads; torrent info hash is a separate unique protocol identifier.
- Store byte counters as integer bytes (`INTEGER`/`u64` mapping), never float.
- Store timestamps as integer milliseconds since the Unix epoch. Schedule windows use local minutes since midnight.
- Do not persist volatile peer telemetry at high frequency.
- Avoid duplicating current state in several tables unless a transaction keeps it consistent.
- Schema changes are additive migrations where possible; destructive changes need a backup/recovery plan.

## 2. Core entities

### `downloads`

One row per user-visible transfer.

[Migration 0007](../migrations/0007_http_output.sql) adds two nullable text columns. The column `http_output` holds an absolute partial path until completion, then the exact promoted destination. A null value identifies tasks with no recorded output, including pre-migration rows. The migration leaves those files untouched. The column `http_file_identity` holds the completed file’s metadata key when available. An existing completed file without a matching key requires manual cleanup.

An HTTP checkpoint must match the original partial path. Once the row is complete, further writes must preserve the completed status, destination and identity. Removal checks the recorded output and identity. The desktop reads resume validators before starting a worker. Saving an active transfer clears the old validators, and the next pause can save new ones only while the same partial is still unfinished. A rejected write reports a storage error.

Suggested columns: `id`, `kind` (`http`/`torrent`), `name`, `status`, `priority`, `save_directory`, `final_path` (nullable), `bytes_total` (nullable), `bytes_done`, `created_at`, `updated_at`, `started_at`, `completed_at`, `last_error_code` (nullable), `last_error_message` (sanitized nullable), `queue_position`, `scheduled_at` (nullable), `deleted_at` (nullable if soft deletion is chosen).

Indexes: `(status, queue_position)`, `updated_at`, unique ID.

### `http_downloads`

One-to-one extension of `downloads`.

Suggested columns: `download_id` FK, `source_url`, `effective_url`, `etag`, `last_modified`, `accept_ranges`, `expected_length`, `partial_path`, `resume_validator_kind`, `response_filename`, `last_http_status`, `content_type`.

Security: URLs can contain credentials or signed query parameters. Restrict access to local DB, redact from logs and avoid including them in diagnostic exports by default.

### `torrent_selections`

[Migration 0008](../migrations/0008_torrent_metadata.sql) extends the existing selection row with two nullable columns. New desktop file imports use `downloads.source_url` for the managed `torrents/<task-id>.torrent` path and `metadata_identity` for its file identity, size and modification time. A background worker writes and syncs the preview bytes before the task, add event, initial selection and identity commit together. Write or transaction failures keep the preview choices available for retry. Tasks from earlier versions retain their original paths with no ownership claim.

Resolved magnets store a JSON array of sanitized display paths and byte lengths in `magnet_files`, ordered by file index. The listing, initial `selected_indices`, resolved title and selected byte count commit together. Later file edits update `selected_indices` without replacing the listing or ownership data. Removing the task cascades to the selection row.

The saved magnet listing supports offline display and selection restoration. Resume still obtains protocol metadata from peers. The worker waits for a successful metadata transaction acknowledgment before publishing progress or completion.

### Torrent resume checkpoint files

Verified-piece recovery uses disposable `torrent-resume/<task-id>.json` files under the profile, separate from SQLite. Each file is bounded to 8 MiB and 16,384 file entries. It binds verified piece bits to the task, info hash, canonical output directory, metainfo, selection, layout and selected payload file identities. A successful clean pause syncs selected files before saving a checkpoint. Loading consumes and durably invalidates it before payload storage initializes. Resume, selection edits and task removal also invalidate it. Missing or invalid checkpoint data uses regular engine verification, while checkpoint I/O errors stop the operation and surface an error.

Payload write failures prevent checkpoint publication. The next retry reconstructs the engine handle and storage and verifies existing files using the saved metadata and selection. SQLite progress counters do not authorize reuse of verified piece bits.

The database and filesystem do not share one atomic transaction. Abrupt process death after durable metainfo is written and before its ownership record commits can leave a `torrents/<task-id>.torrent` orphan. The temporary preview sweep only covers generated files under `torrent-imports`. A later task removal cleans up metadata only when the saved ownership identity matches.

### `torrents`

One-to-one extension of `downloads`.

Suggested columns: `download_id` FK, `info_hash` unique, `magnet_uri` (optional and sensitive), `torrent_source_path` (nullable), `save_root`, `seeding_enabled`, `seed_started_at`, `engine_metadata_version`, `private_torrent` (nullable/known flag).

Do not log or casually export magnet URIs or tracker URLs; some can embed passkeys.

### `torrent_files`

One row per file entry in torrent metadata.

Suggested columns: `id`, `download_id` FK, `file_index`, `relative_path`, `length_bytes`, `bytes_done`, `selected`, `priority`, `progress_state`.

Constraints: unique `(download_id, file_index)`. File paths are untrusted metadata and must be validated independently of database constraints.

### `torrent_trackers`

Optional persisted tracker configuration and last known state.

Suggested columns: `id`, `download_id` FK, `tracker_url`, `tier`, `enabled`, `last_status`, `last_error_code`, `last_announce_at`.

Avoid storing peer lists in this table. Consider whether tracker state is available from the selected torrent engine before implementing this table.

### `download_events`

Append-only user-visible history events, not per-chunk progress.

Suggested columns: `id`, `download_id` FK nullable for global events, `event_type`, `occurred_at`, `summary`, `details_json` (sanitized, schema versioned).

Examples: added, started, paused, resumed, completed, failed, removed, seeding-started, quota-paused.

### `quota_usage`

[Migration 0002](../migrations/0002_quota_usage.sql) stores a single row (`id = 1`) with `http_down_bytes`, `http_up_bytes`, `torrent_down_bytes`, `torrent_up_bytes` and `updated_at`. The monthly limit applies to the sum of all four counters. They accumulate across restarts until the user resets them. The timestamp records the last write and does not trigger a billing period rollover.

### `schedules`

[Migration 0003](../migrations/0003_schedules.sql) assigns each rule an increasing `id`. The store reloads rules in ascending ID order so the first enabled match retains precedence after restart. Each row has a `name`, an `enabled` flag and a `weekdays_mask` with Monday in bit 0 and Sunday in bit 6. The `start_minute` and `end_minute` fields range from 0 to 1439 in the computer's local time. The `action` is `Allow`, `Pause` or `Limited`. A limited rule can set `download_limit_bps` and `upload_limit_bps` in bytes per second. A null value leaves that direction uncapped by the rule.

### `settings`

The `settings` table stores text keys and values. The `ui.` keys hold the theme, save directory, automatic artwork preference and saved download and upload limits. Temporary schedule caps stay in memory. The `quota.` keys hold the monthly byte limit, warning percentage and auto-pause preference. The queue uses `queue.max_concurrent`. The upload permission (`conn.allow_upload_and_seeding`) is separate from the completion behavior (`seeding.policy`).

Do not store secrets as plain settings.

### `remote_credentials` (later)

Suggested columns: `id`, `label`, `token_verifier`, `permissions_json`, `created_at`, `last_used_at`, `revoked_at`. Tokens are shown only at creation and stored as a verifier, not retrievable plaintext.

## 3. Relationships

```text
downloads 1──0..1 http_downloads
downloads 1──0..1 torrents
downloads 1──0..N torrent_files
downloads 1──0..N torrent_trackers
downloads 1──0..N download_events
quota_usage (aggregate counters, not a child of a download)
schedules (global schedule rules)
settings (global preferences)
remote_credentials (later, optional)
```

## 4. Transaction boundaries

- Adding a task: insert the download row and protocol-specific row in one transaction.
- Removing a task: update/remove metadata and record the event in one transaction; file deletion is a separate filesystem operation with explicit user confirmation and recovery logging.
- Completing a transfer: persist final state and event; only set completed after output finalization checks pass.
- The store writes each group of related settings in one transaction. `AppService` applies a settings change, schedule edit or manual quota reset only after the write succeeds. A failed write leaves the previous value in effect and reports a storage error.
- A quota checkpoint upserts all four counters together. A failed checkpoint leaves measured usage in memory for the next save.
- Download IDs: allocated atomically from a durable `download_id_sequence` row (`UPDATE ... RETURNING`) so processes sharing one database never issue duplicate IDs.
- Migrations: run before engines start inside a `BEGIN IMMEDIATE` transaction so concurrent openers serialize; re-check each version inside the lock and fail closed with a recoverable diagnostic if migration cannot complete.

### Desktop ownership and recovery

The desktop takes an exclusive file lock for the data directory before opening the database for recovery. In one transaction, recovery moves interrupted `Checking` and `Downloading` rows to `Paused` and records one `recovered` event per affected task. It leaves queued tasks and saved progress intact. The desktop holds the lock through its final save.

Each store loads its own in-memory task list. A second launch or a browser request therefore goes directly to the running desktop so it can update both the queue and SQLite. If the desktop is closed, the native host holds the same lock while it opens a fresh auxiliary store and saves one request. The next desktop sees that task on startup. A host waiting for browser input holds no lock.

Both the offline host and the separate Remote API use `SqliteStore::open_auxiliary`. This still applies migrations and loads the queue, but skips recovery and its events. The Remote API maintains its own task list independently of the desktop.

## 5. Retention and maintenance

- User can clear history without deleting downloaded files.
- Old telemetry/history retention should be configurable or bounded.
- Run SQLite integrity checks as an optional diagnostics tool, not on every startup.
- WAL checkpoint and vacuum behavior should be measured; avoid frequent full VACUUM.
- Back up the database before migrations that rebuild tables.

## 6. Open design questions

- Soft delete vs immediate metadata deletion.
- Whether tracker URLs are persisted or re-derived from `.torrent`/magnet metadata.
- Whether the history is event-sourced enough for UI needs; do not build a full event-sourcing system without a requirement.
