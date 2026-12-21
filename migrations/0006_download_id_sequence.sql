-- Migration 6: durable, cross-process download ID allocation (issue #10).
--
-- IDs used to come from an in-memory `max(id) + 1` counter, so two processes sharing this
-- database could allocate the same ID. The sequence row is advanced with a single atomic
-- `UPDATE ... RETURNING`, which SQLite serializes across connections and processes.
--
-- Seeding from the current maximum keeps existing databases compatible; the row is only inserted
-- once so reopening an already-migrated database never rewinds the counter.
CREATE TABLE IF NOT EXISTS download_id_sequence (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    next_value INTEGER NOT NULL
);

INSERT INTO download_id_sequence (id, next_value)
SELECT 1, COALESCE(MAX(id), 0) FROM downloads
WHERE NOT EXISTS (SELECT 1 FROM download_id_sequence WHERE id = 1);
