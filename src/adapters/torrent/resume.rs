//! Bounded, disposable verified-piece checkpoints owned by the application profile.

use std::collections::HashSet;
use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use librqbit::TorrentMetadata;
use serde::{Deserialize, Serialize};

use crate::domain::DownloadId;

const MAX_CHECKPOINT_BYTES: usize = 8 * 1024 * 1024;
const MAX_CHECKPOINT_FILES: usize = 16_384;
const VERSION: u32 = 1;

#[derive(Clone)]
pub(super) struct ResumeCache {
    directory: PathBuf,
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
struct Checkpoint {
    version: u32,
    task_id: u64,
    info_hash: String,
    output_dir: PathBuf,
    info_bytes: Vec<u8>,
    piece_length: u32,
    piece_count: u32,
    files: Vec<CheckpointFile>,
    verified_pieces: Vec<u8>,
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
struct CheckpointFile {
    relative_path: PathBuf,
    offset: u64,
    length: u64,
    padding: bool,
    selected: bool,
    stamp: Option<FileStamp>,
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
struct FileStamp {
    modified_seconds: u64,
    modified_nanoseconds: u32,
    unix_identity: Option<[u64; 2]>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct LoadedCheckpoint {
    pub(super) verified_pieces: Vec<u8>,
    pub(super) validation: ResumeValidation,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ResumeValidation(Arc<Checkpoint>);

impl ResumeValidation {
    pub(super) fn validate_before_storage(
        &self,
        output: &Path,
        metadata: &TorrentMetadata,
    ) -> bool {
        let saved = &self.0;
        if std::fs::canonicalize(output).ok().as_ref() != Some(&saved.output_dir)
            || metadata.info_bytes.as_ref() != saved.info_bytes.as_slice()
            || metadata.file_infos.len() != saved.files.len()
        {
            return false;
        }
        saved
            .files
            .iter()
            .zip(metadata.file_infos.iter())
            .all(|(file, actual)| {
                file.relative_path == actual.relative_filename
                    && file.offset == actual.offset_in_torrent
                    && file.length == actual.len
                    && file.padding == actual.attrs.padding
                    && (!file.selected || file.padding || {
                        let current = file_stamp(
                            &saved.output_dir.join(&file.relative_path),
                            &saved.output_dir,
                            file.length,
                        );
                        current.is_some() && current == file.stamp
                    })
            })
    }
}

impl ResumeCache {
    pub(super) fn new(directory: PathBuf) -> Self {
        Self { directory }
    }

    fn path(&self, id: DownloadId) -> PathBuf {
        self.directory.join(format!("{}.json", id.as_u64()))
    }

    fn validate_directory(&self, create: bool) -> Result<bool, String> {
        if create {
            let mut builder = std::fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            if let Err(error) = builder.create(&self.directory)
                && error.kind() != std::io::ErrorKind::AlreadyExists
            {
                return Err(cache_error(error));
            }
        }
        match std::fs::symlink_metadata(&self.directory) {
            Ok(metadata) if metadata.is_dir() && !is_link(&metadata) => Ok(true),
            Ok(_) => Err(String::from(
                "Expected a private torrent resume checkpoint directory.",
            )),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(cache_error(error)),
        }
    }

    /// A synced truncation is the durable dirty marker. Keeping the empty inode
    /// avoids relying on directory-entry deletion durability before payload writes.
    pub(super) fn invalidate(&self, id: DownloadId) -> Result<(), String> {
        if !self.validate_directory(false)? {
            return Ok(());
        }
        let path = self.path(id);
        let Some(_) = regular_checkpoint_metadata(&path)? else {
            return Ok(());
        };
        let file = OpenOptions::new()
            .write(true)
            .open(path)
            .map_err(cache_error)?;
        file.set_len(0).map_err(cache_error)?;
        file.sync_all().map_err(cache_error)
    }

    pub(super) fn discard(&self, id: DownloadId) -> Result<(), String> {
        self.invalidate(id)?;
        match std::fs::remove_file(self.path(id)) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(cache_error(error)),
        }
    }

    pub(super) fn consume(
        &self,
        id: DownloadId,
        info_hash: &str,
        output_dir: &Path,
        selection: Option<&[usize]>,
    ) -> Result<Option<LoadedCheckpoint>, String> {
        if !self.validate_directory(false)? {
            return Ok(None);
        }
        let path = self.path(id);
        let Some(metadata) = regular_checkpoint_metadata(&path)? else {
            return Ok(None);
        };
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .map_err(cache_error)?;
        let mut bytes = Vec::new();
        if metadata.len() <= MAX_CHECKPOINT_BYTES as u64 {
            // The read remains bounded even if another process grows the file.
            (&mut file)
                .take(MAX_CHECKPOINT_BYTES as u64 + 1)
                .read_to_end(&mut bytes)
                .map_err(cache_error)?;
        }
        file.set_len(0).map_err(cache_error)?;
        file.sync_all().map_err(cache_error)?;
        if bytes.len() > MAX_CHECKPOINT_BYTES {
            return Ok(None);
        }
        let Ok(saved) = serde_json::from_slice::<Checkpoint>(&bytes) else {
            return Ok(None);
        };
        if !saved.matches(id, info_hash, output_dir, selection) {
            return Ok(None);
        }
        Ok(Some(LoadedCheckpoint {
            verified_pieces: saved.verified_pieces.clone(),
            validation: ResumeValidation(Arc::new(saved)),
        }))
    }

    pub(super) fn save(
        &self,
        id: DownloadId,
        info_hash: &str,
        output_dir: &Path,
        metadata: &TorrentMetadata,
        selection: Option<&[usize]>,
        mut verified_pieces: Vec<u8>,
    ) -> Result<(), String> {
        self.invalidate(id)?;
        let lengths = metadata.lengths();
        if metadata.file_infos.len() > MAX_CHECKPOINT_FILES
            || metadata.info_bytes.len() > super::MAX_TORRENT_BYTES
            || !valid_bitfield(&verified_pieces, lengths.total_pieces())
        {
            return Ok(());
        }
        let output_dir = std::fs::canonicalize(output_dir).map_err(cache_error)?;
        let selected = selection.map(|files| files.iter().copied().collect::<HashSet<_>>());
        let mut files = Vec::with_capacity(metadata.file_infos.len());
        for (index, file) in metadata.file_infos.iter().enumerate() {
            if !safe_relative_path(&file.relative_filename) {
                return Ok(());
            }
            let is_selected = selected.as_ref().is_none_or(|files| files.contains(&index));
            let stamp = if is_selected && !file.attrs.padding {
                let path = output_dir.join(&file.relative_filename);
                let Some(stamp) = file_stamp(&path, &output_dir, file.len) else {
                    return Ok(());
                };
                OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&path)
                    .map_err(cache_error)?
                    .sync_all()
                    .map_err(cache_error)?;
                Some(stamp)
            } else {
                if !file.attrs.padding {
                    // Skipped boundary bytes belong to the current storage instance.
                    // Even an old disk copy is never evidence for those RAM bytes.
                    clear_piece_range(
                        &mut verified_pieces,
                        file.piece_range.start,
                        file.piece_range.end,
                    );
                }
                None
            };
            files.push(CheckpointFile {
                relative_path: file.relative_filename.clone(),
                offset: file.offset_in_torrent,
                length: file.len,
                padding: file.attrs.padding,
                selected: is_selected,
                stamp,
            });
        }
        let checkpoint = Checkpoint {
            version: VERSION,
            task_id: id.as_u64(),
            info_hash: info_hash.to_owned(),
            output_dir,
            info_bytes: metadata.info_bytes.to_vec(),
            piece_length: lengths.default_piece_length(),
            piece_count: lengths.total_pieces(),
            files,
            verified_pieces,
        };
        let bytes = serde_json::to_vec(&checkpoint).map_err(cache_error)?;
        if bytes.len() > MAX_CHECKPOINT_BYTES {
            return Ok(());
        }
        self.validate_directory(true)?;
        let path = self.path(id);
        regular_checkpoint_metadata(&path)?;
        let mut options = OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(path).map_err(cache_error)?;
        // An interrupted write is either invalid JSON or a complete checkpoint
        // of data already synced after pause, both safe on the next startup.
        file.write_all(&bytes).map_err(cache_error)?;
        file.sync_all().map_err(cache_error)
    }
}

impl Checkpoint {
    fn matches(
        &self,
        id: DownloadId,
        info_hash: &str,
        output: &Path,
        selection: Option<&[usize]>,
    ) -> bool {
        if self.version != VERSION
            || self.task_id != id.as_u64()
            || self.info_hash != info_hash
            || self.files.len() > MAX_CHECKPOINT_FILES
            || self.info_bytes.len() > super::MAX_TORRENT_BYTES
            || !valid_bitfield(&self.verified_pieces, self.piece_count)
            || std::fs::canonicalize(output).ok().as_ref() != Some(&self.output_dir)
        {
            return false;
        }
        let mut torrent = Vec::with_capacity(self.info_bytes.len() + 8);
        torrent.extend_from_slice(b"d4:info");
        torrent.extend_from_slice(&self.info_bytes);
        torrent.push(b'e');
        let Ok(parsed) = super::torrent_from_bytes(&torrent) else {
            return false;
        };
        if parsed.info_hash.as_string() != self.info_hash {
            return false;
        }
        let Ok(info) = parsed.info.data.validate() else {
            return false;
        };
        let lengths = info.lengths();
        if self.piece_length != lengths.default_piece_length()
            || self.piece_count != lengths.total_pieces()
        {
            return false;
        }
        let requested = selection.map(|files| files.iter().copied().collect::<HashSet<_>>());
        if requested
            .as_ref()
            .is_some_and(|files| files.iter().any(|index| *index >= self.files.len()))
        {
            return false;
        }
        let mut actual = info.iter_file_details_ext();
        for (index, saved) in self.files.iter().enumerate() {
            let Some(file) = actual.next() else {
                return false;
            };
            if !safe_relative_path(&saved.relative_path)
                || saved.relative_path != file.details.filename.to_pathbuf()
                || saved.length != file.details.len
                || saved.offset != file.offset
                || saved.padding != file.details.attrs().padding
                || saved.selected
                    != requested
                        .as_ref()
                        .is_none_or(|files| files.contains(&index))
            {
                return false;
            }
            if saved.selected && !saved.padding {
                let current = file_stamp(
                    &self.output_dir.join(&saved.relative_path),
                    &self.output_dir,
                    saved.length,
                );
                if current.is_none() || current != saved.stamp {
                    return false;
                }
            } else if saved.stamp.is_some()
                || (!saved.padding
                    && piece_range_has_bits(
                        &self.verified_pieces,
                        file.pieces.start,
                        file.pieces.end,
                    ))
            {
                return false;
            }
        }
        actual.next().is_none()
    }
}

fn regular_checkpoint_metadata(path: &Path) -> Result<Option<std::fs::Metadata>, String> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() && !is_link(&metadata) => Ok(Some(metadata)),
        Ok(_) => Err(String::from(
            "Torrent resume checkpoint is not a regular file.",
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(cache_error(error)),
    }
}

fn is_link(metadata: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    metadata.is_symlink()
}

fn file_stamp(path: &Path, output: &Path, length: u64) -> Option<FileStamp> {
    let metadata = std::fs::symlink_metadata(path).ok()?;
    if !metadata.is_file()
        || is_link(&metadata)
        || metadata.len() != length
        || !std::fs::canonicalize(path).ok()?.starts_with(output)
    {
        return None;
    }
    let modified = metadata.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
    #[cfg(unix)]
    let unix_identity = {
        use std::os::unix::fs::MetadataExt;
        Some([metadata.dev(), metadata.ino()])
    };
    #[cfg(not(unix))]
    let unix_identity = None;
    Some(FileStamp {
        modified_seconds: modified.as_secs(),
        modified_nanoseconds: modified.subsec_nanos(),
        unix_identity,
    })
}

fn valid_bitfield(bytes: &[u8], pieces: u32) -> bool {
    if pieces == 0 || bytes.len() != (pieces as usize).div_ceil(8) {
        return false;
    }
    let remainder = pieces % 8;
    remainder == 0
        || bytes
            .last()
            .is_some_and(|last| last & ((1 << (8 - remainder)) - 1) == 0)
}

fn clear_piece_range(bits: &mut [u8], start: u32, end: u32) {
    for index in start..end {
        if let Some(byte) = bits.get_mut(index as usize / 8) {
            *byte &= !(0x80 >> (index % 8));
        }
    }
}

fn piece_range_has_bits(bits: &[u8], start: u32, end: u32) -> bool {
    (start..end).any(|index| {
        bits.get(index as usize / 8)
            .is_some_and(|byte| byte & (0x80 >> (index % 8)) != 0)
    })
}

fn safe_relative_path(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && path
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
}

fn cache_error(error: impl std::fmt::Display) -> String {
    format!("Torrent resume checkpoint failed: {error}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (PathBuf, ResumeCache, Checkpoint) {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let sequence = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "biotorrent-resume-unit-{}-{sequence}",
            std::process::id()
        ));
        let output = dir.join("out");
        std::fs::create_dir_all(&output).expect("output");
        let output = std::fs::canonicalize(output).expect("absolute output");
        std::fs::write(output.join("hello.txt"), b"hello world").expect("payload");
        let mut info = b"d6:lengthi11e4:name9:hello.txt12:piece lengthi16384e6:pieces20:".to_vec();
        info.extend_from_slice(&[
            0x2a, 0xae, 0x6c, 0x35, 0xc9, 0x4f, 0xcf, 0xb4, 0x15, 0xdb, 0xe9, 0x5f, 0x40, 0x8b,
            0x9c, 0xe9, 0x1e, 0xe8, 0x46, 0xed,
        ]);
        info.push(b'e');
        let mut metainfo = b"d4:info".to_vec();
        metainfo.extend_from_slice(&info);
        metainfo.push(b'e');
        let hash = crate::adapters::torrent::torrent_from_bytes(&metainfo)
            .expect("metadata")
            .info_hash
            .as_string();
        let cache = ResumeCache::new(dir.join("cache"));
        std::fs::create_dir_all(&cache.directory).expect("cache directory");
        let checkpoint = Checkpoint {
            version: VERSION,
            task_id: 63,
            info_hash: hash,
            output_dir: output.clone(),
            info_bytes: info,
            piece_length: 16_384,
            piece_count: 1,
            files: vec![CheckpointFile {
                relative_path: PathBuf::from("hello.txt"),
                offset: 0,
                length: 11,
                padding: false,
                selected: true,
                stamp: file_stamp(&output.join("hello.txt"), &output, 11),
            }],
            verified_pieces: vec![0x80],
        };
        (dir, cache, checkpoint)
    }

    #[test]
    fn valid_checkpoint_is_consumed_once_and_preserves_selected_payload() {
        let (dir, cache, checkpoint) = fixture();
        let id = DownloadId::new(63);
        std::fs::write(cache.path(id), serde_json::to_vec(&checkpoint).unwrap()).unwrap();
        assert_eq!(
            cache
                .consume(
                    id,
                    &checkpoint.info_hash,
                    &checkpoint.output_dir,
                    Some(&[0])
                )
                .unwrap()
                .map(|checkpoint| checkpoint.verified_pieces),
            Some(vec![0x80])
        );
        assert_eq!(
            cache
                .consume(
                    id,
                    &checkpoint.info_hash,
                    &checkpoint.output_dir,
                    Some(&[0])
                )
                .unwrap(),
            None
        );
        assert_eq!(
            std::fs::read(checkpoint.output_dir.join("hello.txt")).unwrap(),
            b"hello world"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn checkpoint_rejects_wrong_task_hash_output_selection_and_layout() {
        for case in [
            "task",
            "hash",
            "output",
            "selection",
            "length",
            "offset",
            "padding",
            "path",
            "info",
            "piece",
        ] {
            let (dir, cache, mut checkpoint) = fixture();
            let hash = checkpoint.info_hash.clone();
            let output = checkpoint.output_dir.clone();
            match case {
                "task" => checkpoint.task_id = 64,
                "hash" => checkpoint.info_hash = "0".repeat(40),
                "output" => checkpoint.output_dir = dir.clone(),
                "selection" => checkpoint.files[0].selected = false,
                "length" => checkpoint.files[0].length = 12,
                "offset" => checkpoint.files[0].offset = 1,
                "padding" => checkpoint.files[0].padding = true,
                "path" => checkpoint.files[0].relative_path = PathBuf::from("../hello.txt"),
                "info" => checkpoint.info_bytes[0] = b'x',
                "piece" => checkpoint.piece_length = 32_768,
                _ => unreachable!(),
            }
            let id = DownloadId::new(63);
            std::fs::write(cache.path(id), serde_json::to_vec(&checkpoint).unwrap()).unwrap();
            assert_eq!(
                cache.consume(id, &hash, &output, Some(&[0])).unwrap(),
                None,
                "{case}"
            );
            assert_eq!(std::fs::metadata(cache.path(id)).unwrap().len(), 0);
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn checkpoint_rejects_missing_wrong_type_length_and_timestamp_without_resizing() {
        for case in ["missing", "directory", "truncated", "enlarged", "timestamp"] {
            let (dir, cache, checkpoint) = fixture();
            let payload = checkpoint.output_dir.join("hello.txt");
            match case {
                "missing" => std::fs::remove_file(&payload).unwrap(),
                "directory" => {
                    std::fs::remove_file(&payload).unwrap();
                    std::fs::create_dir(&payload).unwrap();
                }
                "truncated" => std::fs::write(&payload, b"h").unwrap(),
                "enlarged" => std::fs::write(&payload, b"hello world!").unwrap(),
                "timestamp" => std::fs::File::options()
                    .write(true)
                    .open(&payload)
                    .unwrap()
                    .set_times(
                        std::fs::FileTimes::new()
                            .set_modified(UNIX_EPOCH + std::time::Duration::from_secs(1)),
                    )
                    .unwrap(),
                _ => unreachable!(),
            }
            let length_before = std::fs::metadata(&payload)
                .ok()
                .map(|metadata| metadata.len());
            let id = DownloadId::new(63);
            std::fs::write(cache.path(id), serde_json::to_vec(&checkpoint).unwrap()).unwrap();
            assert_eq!(
                cache
                    .consume(
                        id,
                        &checkpoint.info_hash,
                        &checkpoint.output_dir,
                        Some(&[0])
                    )
                    .unwrap(),
                None,
                "{case}"
            );
            assert_eq!(
                std::fs::metadata(&payload)
                    .ok()
                    .map(|metadata| metadata.len()),
                length_before
            );
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn oversized_checkpoint_is_invalidated_without_reading_all_bytes() {
        let (dir, cache, checkpoint) = fixture();
        let id = DownloadId::new(63);
        std::fs::File::create(cache.path(id))
            .unwrap()
            .set_len(MAX_CHECKPOINT_BYTES as u64 + 1)
            .unwrap();
        assert_eq!(
            cache
                .consume(id, &checkpoint.info_hash, &checkpoint.output_dir, None)
                .unwrap(),
            None
        );
        assert_eq!(std::fs::metadata(cache.path(id)).unwrap().len(), 0);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn failed_invalidation_is_an_explicit_error() {
        let (dir, cache, checkpoint) = fixture();
        let id = DownloadId::new(63);
        std::fs::create_dir(cache.path(id)).unwrap();
        assert!(cache.invalidate(id).is_err());
        assert!(
            cache
                .consume(id, &checkpoint.info_hash, &checkpoint.output_dir, None)
                .is_err()
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn linked_checkpoint_directory_preserves_external_files() {
        let (dir, _, checkpoint) = fixture();
        let outside = dir.join("outside");
        std::fs::create_dir(&outside).unwrap();
        let external = outside.join("63.json");
        std::fs::write(&external, b"preserve this external file").unwrap();
        let link = dir.join("linked");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        let cache = ResumeCache::new(link);
        let id = DownloadId::new(63);
        assert!(cache.invalidate(id).is_err());
        assert!(cache.discard(id).is_err());
        assert!(
            cache
                .consume(id, &checkpoint.info_hash, &checkpoint.output_dir, None)
                .is_err()
        );
        assert_eq!(
            std::fs::read(&external).unwrap(),
            b"preserve this external file"
        );
        assert!(cache.validate_directory(true).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn linked_checkpoint_leaf_preserves_external_files() {
        let (dir, cache, checkpoint) = fixture();
        let external = dir.join("external.json");
        std::fs::write(&external, b"external checkpoint").unwrap();
        let id = DownloadId::new(63);
        std::os::unix::fs::symlink(&external, cache.path(id)).unwrap();
        assert!(cache.invalidate(id).is_err());
        assert!(cache.discard(id).is_err());
        assert!(
            cache
                .consume(id, &checkpoint.info_hash, &checkpoint.output_dir, None)
                .is_err()
        );
        assert_eq!(std::fs::read(&external).unwrap(), b"external checkpoint");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn delayed_metadata_resolution_rejects_checkpoint_and_retries_strictly_once() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (dir, cache, checkpoint) = fixture();
        let id = DownloadId::new(63);
        std::fs::write(cache.path(id), serde_json::to_vec(&checkpoint).unwrap()).unwrap();
        let mut metainfo = b"d4:info".to_vec();
        metainfo.extend_from_slice(&checkpoint.info_bytes);
        metainfo.push(b'e');
        // A loopback metadata response models the same delay that a magnet can
        // spend discovering metadata, without contacting any external peer.
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/metadata.torrent", server.local_addr().unwrap());
        let (requested_tx, requested_rx) = tokio::sync::oneshot::channel();
        let (continue_tx, continue_rx) = tokio::sync::oneshot::channel();
        let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let server_requests = Arc::clone(&requests);
        let serving = tokio::spawn(async move {
            let mut requested_tx = Some(requested_tx);
            let mut continue_rx = Some(continue_rx);
            for attempt in 0..2 {
                let (mut stream, _) =
                    tokio::time::timeout(std::time::Duration::from_secs(5), server.accept())
                        .await
                        .unwrap()
                        .unwrap();
                let mut request = [0; 2048];
                stream.read(&mut request).await.unwrap();
                server_requests.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if attempt == 0 {
                    requested_tx.take().unwrap().send(()).unwrap();
                    continue_rx.take().unwrap().await.unwrap();
                }
                let headers = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    metainfo.len()
                );
                stream.write_all(headers.as_bytes()).await.unwrap();
                stream.write_all(&metainfo).await.unwrap();
                stream.shutdown().await.unwrap();
            }
        });
        let adapter = super::super::TorrentAdapter::new(checkpoint.output_dir.clone(), true)
            .await
            .unwrap()
            .with_resume_cache(cache.directory.clone());
        let other = adapter.clone();
        let hash = checkpoint.info_hash.clone();
        let adding = tokio::spawn(async move {
            let operation = other.reserve_operation(id).await?;
            other
                .add_inner(
                    id,
                    super::super::AddTorrent::from_url(url),
                    &hash,
                    None,
                    &operation,
                )
                .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), requested_rx)
            .await
            .unwrap()
            .unwrap();
        let payload = checkpoint.output_dir.join("hello.txt");
        std::fs::write(&payload, b"bad payload").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&payload)
            .unwrap()
            .set_times(
                std::fs::FileTimes::new()
                    .set_modified(UNIX_EPOCH + std::time::Duration::from_secs(1)),
            )
            .unwrap();
        continue_tx.send(()).unwrap();
        adding.await.unwrap().unwrap();
        serving.await.unwrap();
        assert_eq!(requests.load(std::sync::atomic::Ordering::Relaxed), 2);
        for _ in 0..200 {
            if adapter
                .stats_snapshot(id)
                .is_some_and(|snapshot| !snapshot.is_checking)
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let snapshot = adapter.stats_snapshot(id).unwrap();
        assert!(!snapshot.is_checking);
        assert!(!snapshot.finished);
        assert_eq!(snapshot.bytes_done, 0);
        assert_eq!(std::fs::metadata(cache.path(id)).unwrap().len(), 0);
        adapter.remove(id, false).await.unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn skipped_non_padding_files_clear_every_overlapping_piece() {
        let mut bits = vec![0xff, 0x80];
        clear_piece_range(&mut bits, 1, 8);
        assert_eq!(bits, [0x80, 0x80]);
        clear_piece_range(&mut bits, 8, 9);
        assert_eq!(bits, [0x80, 0]);
    }

    #[tokio::test]
    async fn saved_checkpoint_excludes_skipped_boundary_bytes_and_retains_padding() {
        for padding in [false, true] {
            let (dir, cache, original) = fixture();
            let output = original.output_dir;
            std::fs::write(output.join("a.bin"), [0; 8]).unwrap();
            let mut bytes = b"d4:infod5:filesld6:lengthi8e4:pathl5:a.bineed".to_vec();
            if padding {
                bytes.extend_from_slice(b"4:attr1:p");
            }
            bytes.extend_from_slice(
                b"6:lengthi8e4:pathl5:b.bineee4:name4:test12:piece lengthi16384e6:pieces20:",
            );
            bytes.extend_from_slice(&[0; 20]);
            bytes.extend_from_slice(b"ee");
            let path = dir.join("boundary.torrent");
            std::fs::write(&path, bytes).unwrap();
            let adapter = super::super::TorrentAdapter::new(output.clone(), true)
                .await
                .unwrap();
            let id = DownloadId::new(63);
            let metadata = adapter
                .add_torrent_file(id, &path, Some(vec![0]))
                .await
                .unwrap();
            for _ in 0..200 {
                if adapter
                    .stats_snapshot(id)
                    .is_some_and(|snapshot| !snapshot.is_checking)
                {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            adapter.pause(id).await.unwrap();
            let handle = adapter
                .session
                .get(adapter.lookup_id(id).unwrap().into())
                .unwrap();
            let engine_metadata = handle.with_metadata(std::sync::Arc::clone).unwrap();
            cache
                .save(
                    id,
                    &metadata.info_hash,
                    &output,
                    &engine_metadata,
                    Some(&[0]),
                    vec![0x80],
                )
                .unwrap();
            let stored: Checkpoint =
                serde_json::from_slice(&std::fs::read(cache.path(id)).unwrap()).unwrap();
            assert_eq!(stored.verified_pieces, [if padding { 0x80 } else { 0 }]);
            assert!(!output.join("b.bin").exists());
            assert!(stored.matches(id, &metadata.info_hash, &output, Some(&[0])));
            adapter.remove(id, false).await.unwrap();
            cache.discard(id).unwrap();
            assert!(!cache.path(id).exists());
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn checkpoint_bitfield_rejects_bad_length_and_nonzero_tail() {
        assert!(valid_bitfield(&[0x80], 1));
        assert!(valid_bitfield(&[0], 1));
        assert!(!valid_bitfield(&[], 1));
        assert!(!valid_bitfield(&[0x80, 0], 1));
        assert!(!valid_bitfield(&[0x81], 1));
        assert!(!valid_bitfield(&[], 0));
        assert!(valid_bitfield(&[0xff], 8));
    }

    #[test]
    fn checkpoint_paths_reject_escape_and_empty_components() {
        assert!(safe_relative_path(Path::new("nested/file.bin")));
        for path in ["", "../file.bin", "nested/../file.bin", "/file.bin", "."] {
            assert!(!safe_relative_path(Path::new(path)), "{path}");
        }
    }
}
