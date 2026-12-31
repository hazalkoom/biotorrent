-- Older path-only tasks never own their source, even if the path lies inside the cache.
ALTER TABLE torrent_selections ADD COLUMN metadata_identity TEXT;
-- Only sanitized display paths and lengths, in metadata order. The magnet stays in credentials.
ALTER TABLE torrent_selections ADD COLUMN magnet_files TEXT;
