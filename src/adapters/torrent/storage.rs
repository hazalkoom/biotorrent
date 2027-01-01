//! Selective filesystem storage backend for `librqbit` torrents.

use std::collections::{HashMap, HashSet};
use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use librqbit::storage::{BoxStorageFactory, StorageFactory, StorageFactoryExt, TorrentStorage};
use librqbit::{ManagedTorrentShared, TorrentMetadata as RqbitTorrentMetadata};

use super::SharedSelectedFiles;

#[derive(Clone)]
pub(super) struct SelectiveFilesystemStorageFactory {
    output_folder: PathBuf,
    selected_files: SharedSelectedFiles,
}

impl SelectiveFilesystemStorageFactory {
    pub(super) fn new(output_folder: PathBuf, selected_files: SharedSelectedFiles) -> Self {
        Self {
            output_folder,
            selected_files,
        }
    }
}

impl StorageFactory for SelectiveFilesystemStorageFactory {
    type Storage = SelectiveFilesystemStorage;

    fn create(
        &self,
        _shared: &ManagedTorrentShared,
        _metadata: &RqbitTorrentMetadata,
    ) -> anyhow::Result<Self::Storage> {
        Ok(SelectiveFilesystemStorage {
            output_folder: self.output_folder.clone(),
            selected_files: Arc::clone(&self.selected_files),
            file_paths: Mutex::new(Vec::new()),
            slots: Mutex::new(Vec::new()),
        })
    }

    fn clone_box(&self) -> BoxStorageFactory {
        self.clone().boxed()
    }
}

pub(super) const MAX_SKIPPED_BOUNDARY_BYTES: usize = 2 * 1024 * 1024;
pub(super) const MAX_SKIPPED_BOUNDARY_ENTRIES: usize = 64;

pub(super) enum FileSlot {
    Disk {
        file: Arc<std::fs::File>,
    },
    Skipped {
        boundary: HashMap<u64, Vec<u8>>,
        cached_bytes: usize,
    },
}

#[cfg(unix)]
fn read_exact_at(file: &std::fs::File, offset: u64, buf: &mut [u8]) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt;
    file.read_exact_at(buf, offset)
}

#[cfg(windows)]
fn read_exact_at(file: &std::fs::File, mut offset: u64, mut buf: &mut [u8]) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let n = file.seek_read(buf, offset)?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "failed to fill whole buffer",
            ));
        }
        offset = offset.saturating_add(n as u64);
        buf = &mut buf[n..];
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn read_exact_at(_file: &std::fs::File, _offset: u64, _buf: &mut [u8]) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "positional read is unsupported on this platform",
    ))
}

#[cfg(unix)]
fn write_all_at(file: &std::fs::File, offset: u64, buf: &[u8]) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt;
    file.write_all_at(buf, offset)
}

#[cfg(windows)]
fn write_all_at(file: &std::fs::File, mut offset: u64, mut buf: &[u8]) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let n = file.seek_write(buf, offset)?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "failed to write whole buffer",
            ));
        }
        offset = offset.saturating_add(n as u64);
        buf = &buf[n..];
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn write_all_at(_file: &std::fs::File, _offset: u64, _buf: &[u8]) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "positional write is unsupported on this platform",
    ))
}

/// Copies `[offset, offset + buf.len())` from cached skipped-boundary chunks into `buf`
/// only when the cached chunks contiguously cover the entire requested range.
fn read_covered_boundary(boundary: &HashMap<u64, Vec<u8>>, offset: u64, buf: &mut [u8]) -> bool {
    if buf.is_empty() {
        return true;
    }
    if boundary.is_empty() {
        return false;
    }
    let req_end = offset.saturating_add(buf.len() as u64);
    let mut intervals: Vec<(u64, u64)> = boundary
        .iter()
        .filter_map(|(&chunk_off, chunk_data)| {
            let chunk_end = chunk_off.saturating_add(chunk_data.len() as u64);
            let start = offset.max(chunk_off);
            let end = req_end.min(chunk_end);
            (start < end).then_some((start, end))
        })
        .collect();
    if intervals.is_empty() {
        return false;
    }
    intervals.sort_unstable_by_key(|&(start, _)| start);
    let mut covered_until = offset;
    for (start, end) in intervals {
        if start > covered_until {
            return false;
        }
        covered_until = covered_until.max(end);
        if covered_until >= req_end {
            break;
        }
    }
    if covered_until < req_end {
        return false;
    }
    for (&chunk_off, chunk_data) in boundary {
        let chunk_end = chunk_off.saturating_add(chunk_data.len() as u64);
        let overlap_start = offset.max(chunk_off);
        let overlap_end = req_end.min(chunk_end);
        if overlap_start < overlap_end {
            let dst_start = (overlap_start - offset) as usize;
            let src_start = (overlap_start - chunk_off) as usize;
            let len = (overlap_end - overlap_start) as usize;
            buf[dst_start..dst_start + len]
                .copy_from_slice(&chunk_data[src_start..src_start + len]);
        }
    }
    true
}

pub(super) struct SelectiveFilesystemStorage {
    pub(super) output_folder: PathBuf,
    pub(super) selected_files: SharedSelectedFiles,
    pub(super) file_paths: Mutex<Vec<Option<PathBuf>>>,
    pub(super) slots: Mutex<Vec<FileSlot>>,
}

/// Builds one selected slot and one skipped slot for the positional I/O benchmark.
/// The caller provides a scratch file opened for reading and writing. The returned
/// operation overwrites a block at offset 16 KiB and checks both skipped read paths.
#[doc(hidden)]
pub fn selective_storage_benchmark_fixture(
    directory: &Path,
    file: std::fs::File,
) -> impl Fn(&[u8; 16_384], &mut [u8; 16_384], &mut [u8; 16_384]) -> anyhow::Result<()> {
    let storage = SelectiveFilesystemStorage {
        output_folder: directory.to_owned(),
        selected_files: Arc::new(Mutex::new(Some(HashSet::from([0])))),
        file_paths: Mutex::new(vec![
            Some(directory.join("selected.bin")),
            Some(directory.join("skipped.bin")),
        ]),
        slots: Mutex::new(vec![
            FileSlot::Disk {
                file: Arc::new(file),
            },
            FileSlot::Skipped {
                boundary: HashMap::new(),
                cached_bytes: 0,
            },
        ]),
    };
    move |block, disk, skipped| {
        storage.pwrite_all(0, 16_384, block)?;
        storage.pread_exact(0, 16_384, disk)?;
        let (left, right) = block.split_at(block.len() / 2);
        storage.pwrite_all(1, 0, left)?;
        storage.pwrite_all(1, left.len() as u64, right)?;
        storage.pread_exact(1, 0, skipped)?;
        // A one-byte overrun must fail even when both adjacent chunks are cached.
        match storage.pread_exact(1, 1, skipped) {
            Err(err)
                if err
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::UnexpectedEof) =>
            {
                Ok(())
            }
            Err(err) => Err(err),
            Ok(()) => Err(anyhow::anyhow!("skipped read crossed an uncached byte")),
        }
    }
}

impl SelectiveFilesystemStorage {
    fn is_file_selected(&self, file_id: usize) -> bool {
        self.selected_files
            .lock()
            .ok()
            .is_none_or(|guard| guard.as_ref().is_none_or(|set| set.contains(&file_id)))
    }

    fn file_path_for(&self, file_id: usize) -> Option<PathBuf> {
        self.file_paths
            .lock()
            .ok()
            .and_then(|guard| guard.get(file_id).cloned().flatten())
    }

    pub(super) fn open_disk_file(path: &Path) -> anyhow::Result<std::fs::File> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        Ok(OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path)?)
    }

    fn promote_slot(slot: &mut FileSlot, full_path: &Path) -> anyhow::Result<Arc<std::fs::File>> {
        if let FileSlot::Disk { file } = slot {
            return Ok(Arc::clone(file));
        }
        let file = Arc::new(Self::open_disk_file(full_path)?);
        if let FileSlot::Skipped { boundary, .. } = slot {
            for (&off, data) in boundary.iter() {
                write_all_at(&file, off, data)?;
            }
        }
        *slot = FileSlot::Disk {
            file: Arc::clone(&file),
        };
        Ok(file)
    }
}

impl TorrentStorage for SelectiveFilesystemStorage {
    fn init(
        &mut self,
        _shared: &ManagedTorrentShared,
        metadata: &RqbitTorrentMetadata,
    ) -> anyhow::Result<()> {
        let mut next_slots = Vec::with_capacity(metadata.file_infos.len());
        let mut next_paths = Vec::with_capacity(metadata.file_infos.len());
        for (file_id, file_details) in metadata.file_infos.iter().enumerate() {
            if file_details.attrs.padding {
                next_paths.push(None);
                next_slots.push(FileSlot::Skipped {
                    boundary: HashMap::new(),
                    cached_bytes: 0,
                });
                continue;
            }

            let full_path = self.output_folder.join(&file_details.relative_filename);
            let is_selected = self.is_file_selected(file_id);
            next_paths.push(Some(full_path.clone()));
            if !is_selected {
                next_slots.push(FileSlot::Skipped {
                    boundary: HashMap::new(),
                    cached_bytes: 0,
                });
                continue;
            }

            let file = Arc::new(Self::open_disk_file(&full_path)?);
            next_slots.push(FileSlot::Disk { file });
        }

        if let Ok(mut paths_guard) = self.file_paths.lock() {
            *paths_guard = next_paths;
        }
        let mut guard = self
            .slots
            .lock()
            .map_err(|_| anyhow::anyhow!("selective storage lock poisoned"))?;
        *guard = next_slots;
        Ok(())
    }

    fn pread_exact(&self, file_id: usize, offset: u64, buf: &mut [u8]) -> anyhow::Result<()> {
        let selected_and_path = if self.is_file_selected(file_id) {
            self.file_path_for(file_id)
        } else {
            None
        };
        let disk_file = {
            let mut guard = self
                .slots
                .lock()
                .map_err(|_| anyhow::anyhow!("selective storage lock poisoned"))?;
            let slot = guard
                .get_mut(file_id)
                .ok_or_else(|| anyhow::anyhow!("missing file slot {file_id}"))?;
            if let Some(full_path) = selected_and_path {
                Some(Self::promote_slot(slot, &full_path)?)
            } else {
                match slot {
                    FileSlot::Disk { file } => Some(Arc::clone(file)),
                    FileSlot::Skipped { boundary, .. } => {
                        if !read_covered_boundary(boundary, offset, buf) {
                            return Err(std::io::Error::new(
                                std::io::ErrorKind::UnexpectedEof,
                                "skipped file not present on disk",
                            )
                            .into());
                        }
                        None
                    }
                }
            }
        };
        if let Some(file) = disk_file {
            read_exact_at(&file, offset, buf)?;
        }
        Ok(())
    }

    fn pwrite_all(&self, file_id: usize, offset: u64, buf: &[u8]) -> anyhow::Result<()> {
        let selected_and_path = if self.is_file_selected(file_id) {
            self.file_path_for(file_id)
        } else {
            None
        };
        let disk_file = {
            let mut guard = self
                .slots
                .lock()
                .map_err(|_| anyhow::anyhow!("selective storage lock poisoned"))?;
            let slot = guard
                .get_mut(file_id)
                .ok_or_else(|| anyhow::anyhow!("missing file slot {file_id}"))?;
            if matches!(slot, FileSlot::Skipped { .. }) && selected_and_path.is_some() {
                drop(guard);
                // Re-check and promote cleanly using single helper without nested locks.
                return self.promote_and_write(file_id, offset, buf);
            }
            match slot {
                FileSlot::Disk { file } => Some(Arc::clone(file)),
                FileSlot::Skipped {
                    boundary,
                    cached_bytes,
                } => {
                    if buf.len() > MAX_SKIPPED_BOUNDARY_BYTES {
                        return Ok(());
                    }
                    if let Some(prev) = boundary.remove(&offset) {
                        *cached_bytes = cached_bytes.saturating_sub(prev.len());
                    }
                    while boundary.len() >= MAX_SKIPPED_BOUNDARY_ENTRIES
                        || cached_bytes.saturating_add(buf.len()) > MAX_SKIPPED_BOUNDARY_BYTES
                    {
                        let Some(&evict_key) = boundary.keys().min() else {
                            break;
                        };
                        if let Some(evicted) = boundary.remove(&evict_key) {
                            *cached_bytes = cached_bytes.saturating_sub(evicted.len());
                        }
                    }
                    *cached_bytes = cached_bytes.saturating_add(buf.len());
                    boundary.insert(offset, buf.to_vec());
                    None
                }
            }
        };
        if let Some(file) = disk_file {
            write_all_at(&file, offset, buf)?;
        }
        Ok(())
    }

    fn remove_file(&self, file_id: usize, filename: &Path) -> anyhow::Result<()> {
        let mut guard = self
            .slots
            .lock()
            .map_err(|_| anyhow::anyhow!("selective storage lock poisoned"))?;
        if let Some(slot) = guard.get_mut(file_id) {
            match slot {
                FileSlot::Disk { .. } => {
                    let full_path = self.output_folder.join(filename);
                    if let Err(err) = std::fs::remove_file(&full_path)
                        && err.kind() != std::io::ErrorKind::NotFound
                    {
                        return Err(err.into());
                    }
                }
                FileSlot::Skipped {
                    boundary,
                    cached_bytes,
                } => {
                    boundary.clear();
                    *cached_bytes = 0;
                }
            }
        }
        Ok(())
    }

    fn remove_directory_if_empty(&self, path: &Path) -> anyhow::Result<()> {
        // librqbit passes an empty path for a torrent's own root, but our storage
        // writes directly into the user's shared download directory.
        if path.as_os_str().is_empty() {
            return Ok(());
        }
        let full_path = self.output_folder.join(path);
        if let Err(err) = std::fs::remove_dir(full_path)
            && !matches!(
                err.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::DirectoryNotEmpty
            )
        {
            return Err(err.into());
        }
        Ok(())
    }

    fn ensure_file_length(&self, file_id: usize, length: u64) -> anyhow::Result<()> {
        let selected_and_path = if self.is_file_selected(file_id) {
            self.file_path_for(file_id)
        } else {
            None
        };
        let mut guard = self
            .slots
            .lock()
            .map_err(|_| anyhow::anyhow!("selective storage lock poisoned"))?;
        let slot = guard
            .get_mut(file_id)
            .ok_or_else(|| anyhow::anyhow!("missing file slot {file_id}"))?;
        if let Some(full_path) = selected_and_path {
            Self::promote_slot(slot, &full_path)?;
        }
        if let FileSlot::Disk { file } = slot {
            file.set_len(length)?;
        }
        Ok(())
    }

    fn take(&self) -> anyhow::Result<Box<dyn TorrentStorage>> {
        let taken_paths = self
            .file_paths
            .lock()
            .map(|mut p| std::mem::take(&mut *p))
            .unwrap_or_default();
        let mut guard = self
            .slots
            .lock()
            .map_err(|_| anyhow::anyhow!("selective storage lock poisoned"))?;
        let taken = std::mem::take(&mut *guard);
        Ok(Box::new(Self {
            output_folder: self.output_folder.clone(),
            selected_files: Arc::clone(&self.selected_files),
            file_paths: Mutex::new(taken_paths),
            slots: Mutex::new(taken),
        }))
    }
}

impl SelectiveFilesystemStorage {
    fn promote_and_write(&self, file_id: usize, offset: u64, buf: &[u8]) -> anyhow::Result<()> {
        let Some(full_path) = self.file_path_for(file_id) else {
            return Ok(());
        };
        let disk_file = {
            let mut guard = self
                .slots
                .lock()
                .map_err(|_| anyhow::anyhow!("selective storage lock poisoned"))?;
            let slot = guard
                .get_mut(file_id)
                .ok_or_else(|| anyhow::anyhow!("missing file slot {file_id}"))?;
            Self::promote_slot(slot, &full_path)?
        };
        write_all_at(&disk_file, offset, buf)?;
        Ok(())
    }
}
