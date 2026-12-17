CREATE TABLE IF NOT EXISTS torrent_selections (
    download_id INTEGER PRIMARY KEY REFERENCES downloads(id) ON DELETE CASCADE,
    selected_indices TEXT NOT NULL
);
