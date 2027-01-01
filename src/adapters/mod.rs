//! Concrete adapter implementations for application ports.
//!
//! Adapters translate between external technologies (memory, SQLite, HTTP, BitTorrent, OS)
//! and the traits defined in [`crate::application`].

pub mod artwork;
pub mod browser;
pub mod handoff;
pub mod http;
pub mod os;
pub mod persistence;
pub mod remote;
pub mod secrets;
pub mod torrent;

use std::collections::HashMap;

use crate::application::{
    DownloadRepository, QuotaRepository, ScheduleRepository, SettingsRepository,
};
use crate::domain::{Download, DownloadId, TorrentFileEntry};

/// In-memory [`crate::application::DownloadStore`] used for the initial tracer-bullet skeleton and fast tests.
///
/// Later milestones will add a SQLite persistence adapter implementing [`crate::application::DownloadStore`]
/// without changing the domain or application layers.
#[derive(Debug, Default)]
pub struct InMemoryStore {
    next_raw_id: u64,
    downloads: Vec<Download>,
    torrent_selections: HashMap<DownloadId, Vec<usize>>,
    torrent_files: HashMap<DownloadId, Vec<TorrentFileEntry>>,
}

impl InMemoryStore {
    /// Creates an empty [`InMemoryStore`] with IDs starting at `1`.
    pub fn new() -> Self {
        Self::default()
    }
}

impl DownloadRepository for InMemoryStore {
    fn next_id(&mut self) -> Result<DownloadId, String> {
        self.next_raw_id += 1;
        Ok(DownloadId::new(self.next_raw_id))
    }

    fn save(&mut self, download: Download) -> Result<(), String> {
        self.downloads.push(download);
        Ok(())
    }

    fn list(&self) -> &[Download] {
        &self.downloads
    }

    fn get_mut(&mut self, id: DownloadId) -> Option<&mut Download> {
        self.downloads.iter_mut().find(|d| d.id() == id)
    }

    fn remove(&mut self, id: DownloadId) -> Result<Option<Download>, String> {
        self.torrent_selections.remove(&id);
        self.torrent_files.remove(&id);
        Ok(self
            .downloads
            .iter()
            .position(|d| d.id() == id)
            .map(|idx| self.downloads.remove(idx)))
    }

    fn save_torrent_selection(&mut self, id: DownloadId, indices: &[usize]) -> Result<(), String> {
        self.torrent_selections.insert(id, indices.to_vec());
        Ok(())
    }

    fn load_torrent_selection(&self, id: DownloadId) -> Result<Option<Vec<usize>>, String> {
        Ok(self.torrent_selections.get(&id).cloned())
    }

    fn save_torrent_files(
        &mut self,
        id: DownloadId,
        files: &[TorrentFileEntry],
    ) -> Result<(), String> {
        self.torrent_files.insert(id, files.to_vec());
        Ok(())
    }

    fn load_torrent_files(&self, id: DownloadId) -> Result<Option<Vec<TorrentFileEntry>>, String> {
        Ok(self.torrent_files.get(&id).cloned())
    }
}

impl QuotaRepository for InMemoryStore {}
impl SettingsRepository for InMemoryStore {}
impl ScheduleRepository for InMemoryStore {}
