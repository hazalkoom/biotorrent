# Logging and observability

## 1. Library and format

Use `tracing` with `tracing-subscriber` for structured events. Output human-readable text locally at first; JSON log output can be an opt-in diagnostics mode. Do not invent a separate metrics server for the desktop app.

## 2. Event fields

Useful fields:
- `event` / message name.
- `download_id` (local opaque ID).
- `download_kind` (`http`/`torrent`).
- `operation` and `result`.
- `duration_ms`.
- `bytes` and `rate_bytes_per_sec` as numeric values.
- `retry_count`.
- `error_code` and sanitized context.
- `component` / tracing span.

Avoid high-cardinality fields such as full URLs or peer IPs as metric labels.

## 3. Redaction rules

Never log:
- Full magnet URI.
- Tracker query strings/passkeys.
- Proxy credentials, cookies, auth tokens or remote management credentials.
- Full signed download URLs by default.
- Full local paths when they include a username and are not essential.
- Peer IP addresses in default logs.

Use a local task ID and sanitized host/path. Advanced peer IP information is displayed only in the explicit UI view, not normal log output.

## 4. Log levels

- `ERROR`: operation failed and user action or recovery is needed.
- `WARN`: recoverable issue, retry or degraded feature.
- `INFO`: lifecycle and user-visible state transitions (task added/completed, app started/shutdown).
- `DEBUG`: decision details useful to diagnose behavior.
- `TRACE`: high-frequency protocol detail; disabled by default and never contains secrets.

## 5. Resource limits

- Rotate logs by size and age; cap total retained size.
- Avoid per-packet/per-piece info logs.
- Throttle repeated identical errors.
- Keep peer/tracker telemetry ephemeral unless the user explicitly exports diagnostics.
- Crash reports/diagnostic bundles are opt-in and previewable.

## 6. Metrics to expose in the UI

- Current download/upload speed (overall and per task).
- Bytes transferred since application start and quota window.
- Active/queued/completed/failed task counts.
- Peer/seeder counts and piece availability for torrent tasks when engine exposes them.
- Disk free space for selected destination.
- Queue/scheduler state and quota threshold status.

Use byte counters internally; format units in UI. Label average/instantaneous speeds clearly.
