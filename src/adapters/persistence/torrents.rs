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

/// Ownership captured on the worker after exclusively creating and syncing metainfo.
#[derive(Clone, Debug)]
pub(crate) struct PreparedTorrentFile {
    path: PathBuf,
    identity: String,
}

impl PreparedTorrentFile {
    pub(crate) fn identity(&self) -> &str {
        &self.identity
    }

    pub(crate) fn discard(&self) -> Result<(), String> {
        let directory = self
            .path
            .parent()
            .ok_or("Missing torrent cache directory.")?;
        remove_owned_path(directory, &self.path, &self.identity)
    }
}

fn prepared_from_closed_file(path: &Path, guard: &fs::File) -> Result<PreparedTorrentFile, String> {
    let metadata = guard.metadata().map_err(|error| {
        format!("Cannot inspect closed managed torrent file: {error}. The file was left in place.")
    })?;
    let stamp =
        identity(&metadata).map_err(|error| format!("{error} The file was left in place."))?;
    let directory = path.parent().ok_or("Missing torrent cache directory.")?;
    if owned_file_path(directory, path, &stamp)?.is_none() {
        return Err(String::from(
            "Managed torrent file changed while closing. Ownership could not be established, so the file was left in place.",
        ));
    }
    Ok(PreparedTorrentFile {
        path: path.to_owned(),
        identity: stamp,
    })
}

fn close_torrent_file(path: &Path, writer: fs::File) -> Result<PreparedTorrentFile, String> {
    let ownership_error = |error| {
        format!(
            "Cannot establish managed torrent file ownership: {error}. The file was left in place."
        )
    };
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // The guard permits the creator's existing write access and pins the
        // path against deletion while its final modification time is captured.
        const FILE_SHARE_READ_AND_WRITE: u32 = 0x1 | 0x2;
        options.share_mode(FILE_SHARE_READ_AND_WRITE);
    }
    let guard = options.open(path).map_err(ownership_error)?;
    let created = writer.metadata().map_err(ownership_error)?;
    let opened = guard.metadata().map_err(ownership_error)?;
    if identity(&created)? != identity(&opened)? {
        return Err(String::from(
            "Managed torrent file changed before closing. Ownership could not be established, so the file was left in place.",
        ));
    }
    // Windows may finalize last-write time only after every writing handle is
    // closed. A separately opened read-only guard keeps the created file alive.
    drop(writer);
    prepared_from_closed_file(path, &guard)
}

/// Prepares bytes independently of SQLite so the desktop can commit without payload I/O.
pub(crate) fn prepare_torrent_file(
    path: &Path,
    bytes: &[u8],
) -> Result<PreparedTorrentFile, String> {
    if bytes.is_empty() || bytes.len() > MAX_TORRENT_BYTES {
        return Err("Invalid torrent import.".into());
    }
    let directory = path.parent().ok_or("Missing torrent cache directory.")?;
    prepare_cache(directory)?;
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // Permit the read-only ownership guard while excluding other writers
        // and deletion or replacement until that guard has opened.
        const FILE_SHARE_READ: u32 = 0x1;
        options.share_mode(FILE_SHARE_READ);
    }
    let mut file = options
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|error| format!("Cannot create managed torrent file: {error}"))?;
    let write = file.write_all(bytes).and_then(|()| file.sync_all());
    let prepared = close_torrent_file(path, file).map_err(|ownership| match &write {
        Ok(()) => ownership,
        Err(error) => format!("Cannot write managed torrent file: {error}. {ownership}"),
    })?;
    if let Err(error) = write {
        prepared
            .discard()
            .map_err(|cleanup| format!("{error}. {cleanup}"))?;
        return Err(format!("Cannot write managed torrent file: {error}"));
    }
    Ok(prepared)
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
        let prepared = prepare_torrent_file(&path, bytes)?;
        if let Err(error) = self.insert_download(managed, Some((indices, prepared.identity()))) {
            prepared.discard().map_err(|e| format!("{error}. {e}"))?;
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
    let path = cache_path(dir, id);
    owned_file_path(dir, &path, expected)
}

fn owned_file_path(dir: &Path, path: &Path, expected: &str) -> Result<Option<PathBuf>, String> {
    for target in [dir, path] {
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
    Ok(Some(path.to_owned()))
}

pub(super) fn remove_owned(dir: &Path, id: DownloadId, expected: &str) -> Result<(), String> {
    remove_owned_path(dir, &cache_path(dir, id), expected)
}

fn remove_owned_path(dir: &Path, path: &Path, expected: &str) -> Result<(), String> {
    let Some(path) = owned_file_path(dir, path, expected)? else {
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

#[cfg(test)]
mod tests {
    use super::{identity, prepare_torrent_file, prepared_from_closed_file};
    use std::path::PathBuf;

    fn directory(label: &str) -> PathBuf {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let directory = std::env::temp_dir().join(format!(
            "biotorrent-prepared-{label}-{}-{nonce}",
            std::process::id()
        ));
        std::fs::create_dir(&directory).unwrap();
        directory
    }

    #[test]
    fn prepared_torrent_identity_matches_closed_file_and_discards_owned_file() {
        let directory = directory("closed-identity");
        let path = directory.join("prepared.torrent");
        let prepared = prepare_torrent_file(&path, b"synthetic metadata").unwrap();
        let metadata = std::fs::symlink_metadata(&path).unwrap();
        assert_eq!(prepared.identity(), identity(&metadata).unwrap());
        assert_eq!(std::fs::read(&path).unwrap(), b"synthetic metadata");
        prepared.discard().unwrap();
        assert!(!path.exists());
        std::fs::remove_dir(directory).unwrap();
    }

    #[test]
    fn prepared_torrent_rejects_existing_file_without_changing_it() {
        let directory = directory("existing");
        let path = directory.join("prepared.torrent");
        std::fs::write(&path, b"existing metadata").unwrap();
        let error = prepare_torrent_file(&path, b"synthetic metadata").unwrap_err();
        assert!(error.contains("Cannot create managed torrent file"));
        assert_eq!(std::fs::read(&path).unwrap(), b"existing metadata");
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(directory).unwrap();
    }

    #[test]
    fn prepared_torrent_discard_preserves_same_size_replacement() {
        let directory = directory("replacement");
        let path = directory.join("prepared.torrent");
        let original = directory.join("original.torrent");
        let prepared = prepare_torrent_file(&path, b"synthetic metadata").unwrap();
        std::fs::rename(&path, &original).unwrap();
        std::fs::write(&path, b"replacement bytes!").unwrap();
        prepared.discard().unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"replacement bytes!");
        assert_eq!(std::fs::read(&original).unwrap(), b"synthetic metadata");
        std::fs::remove_file(path).unwrap();
        std::fs::remove_file(original).unwrap();
        std::fs::remove_dir(directory).unwrap();
    }

    #[test]
    fn prepared_torrent_final_identity_uses_post_close_modification_time() {
        let directory = directory("final-modification-time");
        let path = directory.join("prepared.torrent");
        let prepared = prepare_torrent_file(&path, b"synthetic metadata").unwrap();
        let guard = std::fs::File::open(&path).unwrap();
        let finalized = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
        let writer = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        writer
            .set_times(std::fs::FileTimes::new().set_modified(finalized))
            .unwrap();
        drop(writer);
        let final_identity = prepared_from_closed_file(&path, &guard).unwrap();
        assert_ne!(prepared.identity(), final_identity.identity());
        assert_eq!(
            final_identity.identity(),
            identity(&std::fs::symlink_metadata(&path).unwrap()).unwrap()
        );
        drop(guard);
        final_identity.discard().unwrap();
        assert!(!path.exists());
        std::fs::remove_dir(directory).unwrap();
    }

    #[test]
    fn prepared_torrent_final_identity_rejects_replacement_and_leaves_files() {
        let directory = directory("final-identity-replacement");
        let path = directory.join("prepared.torrent");
        let original = directory.join("original.torrent");
        prepare_torrent_file(&path, b"synthetic metadata").unwrap();
        let guard = std::fs::File::open(&path).unwrap();
        std::fs::rename(&path, &original).unwrap();
        std::fs::write(&path, b"replacement bytes!").unwrap();
        let error = prepared_from_closed_file(&path, &guard).unwrap_err();
        assert!(error.contains("Ownership could not be established"));
        assert!(error.contains("left in place"));
        assert_eq!(std::fs::read(&path).unwrap(), b"replacement bytes!");
        assert_eq!(std::fs::read(&original).unwrap(), b"synthetic metadata");
        drop(guard);
        std::fs::remove_file(path).unwrap();
        std::fs::remove_file(original).unwrap();
        std::fs::remove_dir(directory).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn prepared_torrent_discard_preserves_symlink_and_target() {
        let directory = directory("symlink");
        let path = directory.join("prepared.torrent");
        let original = directory.join("original.torrent");
        let prepared = prepare_torrent_file(&path, b"synthetic metadata").unwrap();
        std::fs::rename(&path, &original).unwrap();
        std::os::unix::fs::symlink(&original, &path).unwrap();
        prepared.discard().unwrap();
        assert!(std::fs::symlink_metadata(&path).unwrap().is_symlink());
        assert_eq!(std::fs::read(&original).unwrap(), b"synthetic metadata");
        std::fs::remove_file(path).unwrap();
        std::fs::remove_file(original).unwrap();
        std::fs::remove_dir(directory).unwrap();
    }
}
