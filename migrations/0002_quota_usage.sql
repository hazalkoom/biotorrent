-- Migration 0002: aggregate application payload quota counters.
-- Stored as exact INTEGER bytes (u64 mapping), never floating point.

CREATE TABLE IF NOT EXISTS quota_usage (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    http_down_bytes INTEGER NOT NULL,
    http_up_bytes INTEGER NOT NULL,
    torrent_down_bytes INTEGER NOT NULL,
    torrent_up_bytes INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);
