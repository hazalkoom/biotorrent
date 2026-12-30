-- Null for legacy tasks and HTTP downloads that have never started.
-- Save the promoted path and file identity together with the completed status.
ALTER TABLE downloads ADD COLUMN http_output TEXT;
ALTER TABLE downloads ADD COLUMN http_file_identity TEXT;
