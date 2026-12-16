-- Migration 0003: user-defined time-based schedules and rate profiles.

CREATE TABLE IF NOT EXISTS schedules (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL,
    enabled INTEGER NOT NULL,
    weekdays_mask INTEGER NOT NULL,
    start_minute INTEGER NOT NULL,
    end_minute INTEGER NOT NULL,
    action TEXT NOT NULL,
    download_limit_bps INTEGER,
    upload_limit_bps INTEGER
);
