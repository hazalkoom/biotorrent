//! Desktop torrent metainfo belongs to the task, independently of payload ownership.

use std::fs::{self, Metadata, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension, params};

use super::{SqliteStore, download_integer, now_epoch_ms};
use crate::adapters::torrent::MAX_TORRENT_BYTES;
use crate::application::LocalFileCleaner;
use crate::domain::{Download, DownloadId, TorrentFileEntry};

fn cache_path(dir: &Path, id: DownloadId) -> PathBuf {
    dir.join(format!("{}.torrent", id.as_u64()))
}

fn is_link(meta: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // Also reject directory junctions and other Windows reparse points.
        meta.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    meta.is_symlink()
}

fn prepare_cache(dir: &Path) -> Result<(), String> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    if let Err(e) = builder.create(dir)
        && e.kind() != ErrorKind::AlreadyExists
    {
        return Err(format!("Cannot create torrent cache: {e}"));
    }
    let meta =
        fs::symlink_metadata(dir).map_err(|e| format!("Cannot inspect torrent cache: {e}"))?;
    if !meta.is_dir() || is_link(&meta) {
        return Err(String::from("Expected a private torrent cache directory."));
    }
    Ok(())
}

fn identity(meta: &Metadata) -> Result<String, String> {
    LocalFileCleaner::metadata_identity(meta, meta.len())
        .map_err(|_| String::from("Cannot identify managed torrent metadata."))
}

impl SqliteStore {
    pub(super) fn insert_torrent(
        &mut self,
        download: Download,
        bytes: &[u8],
        indices: &[usize],
    ) -> Result<(), String> {
        if bytes.is_empty() || bytes.len() > MAX_TORRENT_BYTES || indices.is_empty() {
            return Err(String::from("Invalid torrent import."));
        }
        let id = download.id();
        let path = cache_path(&self.torrent_dir, id);
        if path.to_str().is_none() {
            return Err(String::from("Torrent cache path must be valid UTF-8."));
        }
        let mut managed = Download::with_torrent_file_named(id, &path, Some(download.name()))
            .map_err(|e| e.to_string())?;
        managed
            .update_selected_progress(None, download.bytes_total().ok_or("Missing torrent size.")?);
        prepare_cache(&self.torrent_dir)?;
        let mut options = OpenOptions::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        // Never overwrite an existing path, including a previous interrupted import.
        let mut file = options
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|e| format!("Cannot create managed torrent file: {e}"))?;
        let write = file.write_all(bytes).and_then(|()| file.sync_all());
        let stamp = identity(
            &file
                .metadata()
                .map_err(|e| format!("Cannot inspect torrent file: {e}"))?,
        )?;
        drop(file);
        let result = write
            .map_err(|e| format!("Cannot write managed torrent file: {e}"))
            .and_then(|()| self.insert_download(managed, Some((indices, &stamp))));
        if let Err(error) = result {
            remove_owned(&self.torrent_dir, id, &stamp).map_err(|e| format!("{error}. {e}"))?;
            return Err(error);
        }
        Ok(())
    }
}

pub(super) fn metadata_identity(
    conn: &Connection,
    id: DownloadId,
) -> Result<Option<String>, String> {
    conn.query_row(
        "SELECT metadata_identity FROM torrent_selections
         WHERE download_id = ?1 AND metadata_identity IS NOT NULL",
        [download_integer(id.as_u64())?],
        |row| row.get(0),
    )
    .optional()
    .map_err(|e| format!("Cannot read torrent cache ownership: {e}"))
}

pub(super) fn owned_path(
    dir: &Path,
    id: DownloadId,
    expected: &str,
) -> Result<Option<PathBuf>, String> {
    // Derive the only path we can own independently of the source and torrent names.
    let path = cache_path(dir, id);
    for target in [dir, path.as_path()] {
        let meta = match fs::symlink_metadata(target) {
            Ok(meta) => meta,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("Cannot inspect torrent cache: {e}")),
        };
        if is_link(&meta) {
            return Ok(None);
        }
        if target == dir && !meta.is_dir() {
            return Err(String::from(
                "Cannot inspect torrent cache. Expected a directory.",
            ));
        }
        if target != dir && (!meta.is_file() || identity(&meta)? != expected) {
            return Ok(None);
        }
    }
    Ok(Some(path))
}

pub(super) fn remove_owned(dir: &Path, id: DownloadId, expected: &str) -> Result<(), String> {
    let Some(path) = owned_path(dir, id, expected)? else {
        return Ok(());
    };
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("Cannot remove managed torrent metadata: {e}")),
    }
}

pub(super) fn save_magnet(
    conn: &mut Connection,
    download: &Download,
    files: &[TorrentFileEntry],
) -> Result<(), String> {
    let id = download_integer(download.id().as_u64())?;
    let total = download.bytes_total().map(download_integer).transpose()?;
    let listing: Vec<_> = files
        .iter()
        .map(|f| (&f.relative_path, f.length_bytes))
        .collect();
    let selected: Vec<_> = files
        .iter()
        .filter(|f| f.selected)
        .map(|f| f.index)
        .collect();
    let listing = serde_json::to_string(&listing).map_err(|e| e.to_string())?;
    let selected = serde_json::to_string(&selected).map_err(|e| e.to_string())?;
    let tx = conn.transaction().map_err(|e| e.to_string())?;
    let updated = tx
        .execute(
            "UPDATE downloads SET name = ?1, bytes_total = ?2, updated_at = ?3
             WHERE id = ?4 AND kind = 'Torrent'",
            params![download.name(), total, now_epoch_ms(), id],
        )
        .map_err(|e| format!("Cannot save resolved magnet: {e}"))?;
    let saved = tx
        .execute(
            "INSERT INTO torrent_selections (download_id, selected_indices, magnet_files)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(download_id) DO UPDATE SET magnet_files = excluded.magnet_files
             WHERE metadata_identity IS NULL",
            params![id, selected, listing],
        )
        .map_err(|e| format!("Cannot save magnet listing: {e}"))?;
    if updated != 1 || saved != 1 {
        return Err(String::from("Magnet metadata was not saved."));
    }
    tx.commit()
        .map_err(|e| format!("Cannot commit resolved magnet: {e}"))
}

pub(super) fn magnet_files(
    conn: &Connection,
    id: DownloadId,
) -> Result<Option<Vec<TorrentFileEntry>>, String> {
    let listing: Option<String> = conn
        .query_row(
            "SELECT magnet_files FROM torrent_selections
             WHERE download_id = ?1 AND magnet_files IS NOT NULL",
            [download_integer(id.as_u64())?],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| format!("Cannot read magnet listing: {e}"))?;
    let Some(listing) = listing else {
        return Ok(None);
    };
    let rows: Vec<(String, u64)> =
        serde_json::from_str(&listing).map_err(|e| format!("Invalid magnet listing: {e}"))?;
    Ok(Some(
        rows.into_iter()
            .enumerate()
            .map(|(index, (relative_path, length_bytes))| TorrentFileEntry {
                index,
                relative_path,
                length_bytes,
                selected: false,
            })
            .collect(),
    ))
}
