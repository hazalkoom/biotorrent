-- Persist resolved torrent file listings (e.g. for magnet links or when external
-- .torrent files are moved/removed) so Inspector trees restore offline across restarts.
CREATE TABLE IF NOT EXISTS torrent_files (
    download_id   INTEGER NOT NULL,
    file_index    INTEGER NOT NULL,
    relative_path TEXT    NOT NULL,
    length_bytes  INTEGER NOT NULL,
    PRIMARY KEY (download_id, file_index),
    FOREIGN KEY (download_id) REFERENCES downloads(id) ON DELETE CASCADE
);
