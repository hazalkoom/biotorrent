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

use crate::application::DownloadStore;
use crate::domain::{Download, DownloadId};

/// In-memory [`DownloadStore`] used for the initial tracer-bullet skeleton and fast tests.
///
/// Later milestones will add a SQLite persistence adapter implementing [`DownloadStore`]
/// without changing the domain or application layers.
#[derive(Debug, Default)]
pub struct InMemoryStore {
    next_raw_id: u64,
    downloads: Vec<Download>,
}

impl InMemoryStore {
    /// Creates an empty [`InMemoryStore`] with IDs starting at `1`.
    pub fn new() -> Self {
        Self::default()
    }
}

impl DownloadStore for InMemoryStore {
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
        Ok(self
            .downloads
            .iter()
            .position(|d| d.id() == id)
            .map(|idx| self.downloads.remove(idx)))
    }
}
