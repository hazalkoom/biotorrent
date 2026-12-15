//! Application use cases and port traits.
//!
//! This layer orchestrates domain entities through abstract traits ("ports") such as
//! [`DownloadStore`]. Because the application layer depends only on traits—not on SQLite,
//! `reqwest`, or `librqbit`—we can swap storage or transfer engines without rewriting use cases.

use crate::domain::{DomainError, Download, DownloadId, DownloadKind};

/// Persistence port for storing and retrieving download tasks.
///
/// Adapters (such as an in-memory store for tracer-bullet/tests or SQLite in production)
/// implement this trait.
pub trait DownloadStore {
    /// Allocates the next unique [`DownloadId`].
    fn next_id(&mut self) -> DownloadId;

    /// Persists a newly created or updated [`Download`].
    fn save(&mut self, download: Download);

    /// Returns a borrowed slice of all stored downloads.
    fn list(&self) -> &[Download];
}

/// Coordinates user-facing download operations using a [`DownloadStore`] implementation.
///
/// Generic over `S: DownloadStore` so callers can plug in any concrete store at startup
/// (static dispatch with zero heap boxing overhead).
pub struct AppService<S: DownloadStore> {
    store: S,
}

impl<S: DownloadStore> AppService<S> {
    /// Creates a new [`AppService`] owning the given `store`.
    pub fn new(store: S) -> Self {
        Self { store }
    }

    /// Validates and registers a new download task, returning its assigned [`DownloadId`].
    ///
    /// Note the order: we validate via [`Download::new`] *before* saving so invalid tasks
    /// never enter the store.
    ///
    /// # Errors
    ///
    /// Propagates [`DomainError`] if domain validation fails (for example, an empty name).
    pub fn add_download(
        &mut self,
        name: impl Into<String>,
        kind: DownloadKind,
    ) -> Result<DownloadId, DomainError> {
        let id = self.store.next_id();
        // The `?` operator returns early with `Err(e)` if `Download::new` fails.
        let download = Download::new(id, name, kind)?;
        self.store.save(download);
        Ok(id)
    }

    /// Returns all registered downloads as an immutable slice.
    pub fn list_downloads(&self) -> &[Download] {
        self.store.list()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Minimal fake store used purely to test [`AppService`] in isolation.
    #[derive(Default)]
    struct TestStore {
        counter: u64,
        items: Vec<Download>,
    }

    impl DownloadStore for TestStore {
        fn next_id(&mut self) -> DownloadId {
            self.counter += 1;
            DownloadId::new(self.counter)
        }

        fn save(&mut self, download: Download) {
            self.items.push(download);
        }

        fn list(&self) -> &[Download] {
            &self.items
        }
    }

    #[test]
    fn add_download_persists_task_and_increments_id() {
        let mut service = AppService::new(TestStore::default());

        let first = service
            .add_download("debian.iso", DownloadKind::Http)
            .expect("first download should succeed");
        let second = service
            .add_download("linux.torrent", DownloadKind::Torrent)
            .expect("second download should succeed");

        assert_eq!(first, DownloadId::new(1));
        assert_eq!(second, DownloadId::new(2));
        assert_eq!(service.list_downloads().len(), 2);
    }

    #[test]
    fn invalid_download_is_not_saved() {
        let mut service = AppService::new(TestStore::default());
        let result = service.add_download("   ", DownloadKind::Http);

        assert_eq!(result, Err(DomainError::EmptyName));
        assert!(service.list_downloads().is_empty());
    }
}
