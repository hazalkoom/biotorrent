#![cfg(test)]

//! Shared unit-test utilities (`#[cfg(test)]` only).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::adapters::InMemoryStore;
use crate::application::{
    DownloadRepository, QuotaRepository, ScheduleRepository, SettingsRepository,
};
use crate::domain::{Download, DownloadId, TorrentFileEntry};

static NEXT_TEST_DIR: AtomicU64 = AtomicU64::new(0);

/// RAII temporary directory removed automatically when dropped, even on panic.
pub(crate) struct TestDir(PathBuf);

impl TestDir {
    /// Creates a unique directory under `std::env::temp_dir()` using `prefix`.
    pub(crate) fn new(prefix: &str) -> Self {
        let seq = NEXT_TEST_DIR.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock after unix epoch")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "biotorrent-{prefix}-{}-{nanos}-{seq}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("create temp test dir");
        Self(path)
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }

    pub(crate) fn join(&self, rel: impl AsRef<Path>) -> PathBuf {
        self.0.join(rel)
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Fault-injecting wrapper around [`InMemoryStore`] for unit tests.
pub(crate) struct FakeStore {
    inner: InMemoryStore,
    fail_save: Option<String>,
    fail_torrent_files: Option<String>,
    fail_torrent_selection: Option<String>,
}

impl FakeStore {
    pub(crate) fn failing_save(message: impl Into<String>) -> Self {
        Self {
            inner: InMemoryStore::new(),
            fail_save: Some(message.into()),
            fail_torrent_files: None,
            fail_torrent_selection: None,
        }
    }

    pub(crate) fn failing_torrent_files(message: impl Into<String>) -> Self {
        Self {
            inner: InMemoryStore::new(),
            fail_save: None,
            fail_torrent_files: Some(message.into()),
            fail_torrent_selection: None,
        }
    }

    pub(crate) fn failing_torrent_selection(message: impl Into<String>) -> Self {
        Self {
            inner: InMemoryStore::new(),
            fail_save: None,
            fail_torrent_files: None,
            fail_torrent_selection: Some(message.into()),
        }
    }
}

impl DownloadRepository for FakeStore {
    fn next_id(&mut self) -> Result<DownloadId, String> {
        self.inner.next_id()
    }

    fn save(&mut self, download: Download) -> Result<(), String> {
        if let Some(err) = &self.fail_save {
            return Err(err.clone());
        }
        self.inner.save(download)
    }

    fn list(&self) -> &[Download] {
        self.inner.list()
    }

    fn get_mut(&mut self, id: DownloadId) -> Option<&mut Download> {
        self.inner.get_mut(id)
    }

    fn remove(&mut self, id: DownloadId) -> Result<Option<Download>, String> {
        self.inner.remove(id)
    }

    fn save_torrent_files(
        &mut self,
        id: DownloadId,
        files: &[TorrentFileEntry],
    ) -> Result<(), String> {
        self.inner.save_torrent_files(id, files)
    }

    fn load_torrent_files(&self, id: DownloadId) -> Result<Option<Vec<TorrentFileEntry>>, String> {
        if let Some(err) = &self.fail_torrent_files {
            return Err(err.clone());
        }
        self.inner.load_torrent_files(id)
    }

    fn save_torrent_selection(&mut self, id: DownloadId, selected: &[usize]) -> Result<(), String> {
        self.inner.save_torrent_selection(id, selected)
    }

    fn load_torrent_selection(&self, id: DownloadId) -> Result<Option<Vec<usize>>, String> {
        if let Some(err) = &self.fail_torrent_selection {
            return Err(err.clone());
        }
        self.inner.load_torrent_selection(id)
    }
}

impl QuotaRepository for FakeStore {}
impl SettingsRepository for FakeStore {}
impl ScheduleRepository for FakeStore {}
