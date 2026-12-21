-- Migration 5: stop keeping secrets in general-purpose storage (issues #27, #29, #31).
--
-- The optional TMDB token is now stored by the file-backed credential store instead of the
-- `settings` key/value table, so any previously persisted plaintext value is removed here.
--
-- Secret-bearing `downloads.source_url` values (magnet passkeys, signed query parameters) are moved
-- into the credential store and redacted to their display form by the Rust scrub pass that runs
-- immediately after migrations; that logic cannot be expressed in plain SQL.
DELETE FROM settings WHERE key = 'artwork.tmdb_token';
