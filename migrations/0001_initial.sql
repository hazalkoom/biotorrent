-- Initial Rustorrent SQLite schema (version 1).
-- Byte counters are stored as INTEGER (never REAL/FLOAT).
-- Timestamps are UTC Unix epoch milliseconds (INTEGER).

CREATE TABLE IF NOT EXISTS schema_migrations (
    version INTEGER PRIMARY KEY,
    applied_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS downloads (
    id INTEGER PRIMARY KEY,
    kind TEXT NOT NULL,
    name TEXT NOT NULL,
    status TEXT NOT NULL,
    priority TEXT NOT NULL,
    source_url TEXT,
    bytes_done INTEGER NOT NULL,
    bytes_total INTEGER,
    last_error TEXT,
    etag TEXT,
    last_modified TEXT,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_downloads_status_id
    ON downloads (status, id);

CREATE TABLE IF NOT EXISTS download_events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    download_id INTEGER,
    event_type TEXT NOT NULL,
    occurred_at INTEGER NOT NULL,
    summary TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS settings (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
