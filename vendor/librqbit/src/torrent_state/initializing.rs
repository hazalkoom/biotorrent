// Modified for BioTorrent issue #63. See BIOTORRENT_PATCH.md in this crate.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Instant,
};

use anyhow::Context;
use parking_lot::Mutex;

use rand::{RngExt, seq::IteratorRandom};
use size_format::SizeFormatterBinary as SF;
use tracing::{info, trace, warn};

use crate::{
    api::TorrentIdOrHash,
    bitv::BitV,
    bitv_factory::BitVFactory,
    chunk_tracker::{ChunkTracker, compute_selected_pieces},
    file_ops::FileOps,
    type_aliases::{BF, FileStorage},
};

const MAX_FASTRESUME_CHECKS: usize = 64;

use super::{ManagedTorrentShared, TorrentMetadata, paused::TorrentStatePaused};

pub struct TorrentStateInitializing {
    pub(crate) files: FileStorage,
    pub(crate) shared: Arc<ManagedTorrentShared>,
    pub(crate) metadata: Arc<TorrentMetadata>,
    pub(crate) only_files: Option<Vec<usize>>,
    pub(crate) checked_bytes: AtomicU64,
    pause_requested: AtomicBool,
    check_running: AtomicBool,
    previously_errored: bool,
    initial_verified_pieces: Mutex<Option<Vec<u8>>>,
}

impl TorrentStateInitializing {
    pub fn new(
        shared: Arc<ManagedTorrentShared>,
        metadata: Arc<TorrentMetadata>,
        only_files: Option<Vec<usize>>,
        files: FileStorage,
        previously_errored: bool,
        initial_verified_pieces: Option<Vec<u8>>,
    ) -> Self {
        Self {
            shared,
            metadata,
            only_files,
            files,
            checked_bytes: AtomicU64::new(0),
            pause_requested: AtomicBool::new(false),
            check_running: AtomicBool::new(false),
            previously_errored,
            initial_verified_pieces: Mutex::new(initial_verified_pieces),
        }
    }

    pub fn get_checked_bytes(&self) -> u64 {
        self.checked_bytes
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    pub(crate) fn request_pause(&self) {
        self.pause_requested.store(true, Ordering::Relaxed);
    }

    pub(crate) fn clear_pause_request(&self) {
        self.pause_requested.store(false, Ordering::Relaxed);
    }

    pub(crate) fn is_pause_requested(&self) -> bool {
        self.pause_requested.load(Ordering::Relaxed)
    }

    pub(crate) fn try_start_check(&self) -> bool {
        self.check_running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    pub(crate) fn finish_check(&self) {
        self.check_running.store(false, Ordering::Release);
    }

    async fn validate_fastresume(
        &self,
        bitv_factory: &dyn BitVFactory,
        have_pieces: Option<Box<dyn BitV>>,
    ) -> Option<Box<dyn BitV>> {
        let hp = have_pieces?;
        if self.is_pause_requested() {
            return None;
        }
        let actual = hp.as_bytes().len();
        let expected = self.metadata.lengths().piece_bitfield_bytes();
        if actual != expected {
            warn!(
                actual,
                expected,
                "the bitfield loaded isn't of correct length, ignoring it, will do full check"
            );
            return None;
        }
        if hp
            .as_slice()
            .get(self.metadata.lengths().total_pieces() as usize..)
            .is_none_or(|padding| padding.any())
        {
            warn!("the bitfield has invalid padding, ignoring it, will do full check");
            return None;
        }

        let is_broken = self
            .shared
            .spawner
            .block_in_place_with_semaphore(|| {
                if self.is_pause_requested() {
                    return false;
                }
                let fo = crate::file_ops::FileOps::new(
                    &self.metadata.info,
                    &self.files,
                    &self.metadata.file_infos,
                );

                let mut to_validate = BF::from_boxed_slice(
                    vec![0u8; self.metadata.lengths().piece_bitfield_bytes()].into_boxed_slice(),
                );
                let mut queue = hp.as_slice().to_owned();

                // Validate at least one piece from each file, if we claim we have it.
                for fi in self.metadata.file_infos.iter() {
                    let prange = fi.piece_range_usize();
                    let offset = prange.start;
                    for piece_id in hp
                        .as_slice()
                        .get(fi.piece_range_usize())
                        .into_iter()
                        .flat_map(|s| s.iter_ones())
                        .map(|pid| pid + offset)
                        .take(1)
                    {
                        to_validate.set(piece_id, true);
                        queue.set(piece_id, false);
                    }
                }

                // For all the remaining pieces we claim we have, validate them with decreasing probability.
                let queue = queue
                    .iter_ones()
                    .sample(&mut rand::rng(), MAX_FASTRESUME_CHECKS);

                for (tmp_id, piece_id) in queue.into_iter().enumerate() {
                    let denom: u32 = (tmp_id + 1).min(50).try_into().unwrap();
                    if rand::rng().random_ratio(1, denom) {
                        to_validate.set(piece_id, true);
                    }
                }

                let to_validate_count = to_validate.count_ones();
                for (id, piece_id) in to_validate
                    .iter_ones()
                    .filter_map(|id| {
                        self.metadata
                            .lengths()
                            .validate_piece_index(id.try_into().ok()?)
                    })
                    .enumerate()
                {
                    if self.is_pause_requested() {
                        return false;
                    }
                    let verified = fo.check_piece(piece_id);
                    if self.is_pause_requested() {
                        return false;
                    }
                    if !matches!(verified, Ok(true)) {
                        return true;
                    }

                    #[allow(clippy::cast_possible_truncation)]
                    let progress = (self.metadata.lengths().total_length() as f64
                        / to_validate_count as f64
                        * (id + 1) as f64) as u64;
                    let progress = progress.min(self.metadata.lengths().total_length());
                    self.checked_bytes.store(progress, Ordering::Relaxed);
                }

                false
            })
            .await;

        if self.is_pause_requested() {
            return None;
        }
        if is_broken {
            warn!(
                id = ?self.shared.id,
                info_hash = ?self.shared.info_hash,
                "data corrupted, ignoring fastresume data"
            );
            if let Err(e) = bitv_factory.clear(self.shared.id.into()).await {
                warn!(id=?self.shared.id, info_hash = ?self.shared.info_hash, "error clearing bitfield: {e:#}");
            }
            self.checked_bytes.store(0, Ordering::Relaxed);
            return None;
        }

        Some(hp)
    }

    pub async fn check(&self) -> anyhow::Result<TorrentStatePaused> {
        anyhow::ensure!(!self.is_pause_requested(), "initial check paused");
        let id: TorrentIdOrHash = self.shared.info_hash.into();
        let bitv_factory = self
            .shared
            .session
            .upgrade()
            .context("session is dead")?
            .bitv_factory
            .clone();
        // A rejected bitmap must never be sampled again after an interrupted fallback.
        let initial_verified_pieces = self.initial_verified_pieces.lock().take();
        let have_pieces = if self.previously_errored {
            if let Err(e) = bitv_factory.clear(id).await {
                warn!(id=?self.shared.id, info_hash = ?self.shared.info_hash, error=?e, "error clearing bitfield");
            }
            None
        } else if let Some(bytes) = initial_verified_pieces {
            if bytes.len() == self.metadata.lengths().piece_bitfield_bytes() {
                Some(BF::from_boxed_slice(bytes.into_boxed_slice()).into_dyn())
            } else {
                warn!(
                    "the supplied bitfield isn't of correct length, ignoring it, will do full check"
                );
                None
            }
        } else {
            bitv_factory
                .load(id)
                .await
                .context("error loading have_pieces")?
        };

        let have_pieces = self.validate_fastresume(&*bitv_factory, have_pieces).await;
        anyhow::ensure!(!self.is_pause_requested(), "initial check paused");

        let have_pieces = match have_pieces {
            Some(h) => h,
            None => {
                info!("Doing initial checksum validation, this might take a while...");
                let have_pieces = self
                    .shared
                    .spawner
                    .block_in_place_with_semaphore(|| {
                        FileOps::new(&self.metadata.info, &self.files, &self.metadata.file_infos)
                            .initial_check(&self.checked_bytes, &self.pause_requested)
                    })
                    .await?;
                bitv_factory
                    .store_initial_check(id, have_pieces)
                    .await
                    .context("error storing initial check bitfield")?
            }
        };

        let selected_pieces = compute_selected_pieces(
            self.metadata.lengths(),
            |idx| {
                self.only_files
                    .as_ref()
                    .map(|o| o.contains(&idx))
                    .unwrap_or(true)
            },
            &self.metadata.file_infos,
        );

        let chunk_tracker = ChunkTracker::new(
            have_pieces.into_dyn(),
            selected_pieces,
            *self.metadata.lengths(),
            &self.metadata.file_infos,
        )
        .context("error creating chunk tracker")?;

        let hns = chunk_tracker.get_hns();

        info!(
            torrent=?self.shared.id,
            "Initial check results: have {}, needed {}, total selected {}",
            SF::new(hns.have_bytes),
            SF::new(hns.needed_bytes),
            SF::new(hns.selected_bytes)
        );

        // Ensure file lengths are correct, and reopen read-only.
        self.shared
            .spawner
            .block_in_place_with_semaphore(|| {
                for (idx, fi) in self.metadata.file_infos.iter().enumerate() {
                    anyhow::ensure!(!self.is_pause_requested(), "initial check paused");
                    if self
                        .only_files
                        .as_ref()
                        .map(|v| v.contains(&idx))
                        .unwrap_or(true)
                    {
                        let now = Instant::now();
                        if fi.attrs.padding {
                            continue;
                        }
                        if let Err(err) = self.files.ensure_file_length(idx, fi.len) {
                            warn!(
                                id=?self.shared.id, info_hash = ?self.shared.info_hash,
                                "Error setting length for file {:?} to {}: {:#?}",
                                fi.relative_filename, fi.len, err
                            );
                        } else {
                            trace!(
                                "Set length for file {:?} to {} in {:?}",
                                fi.relative_filename,
                                SF::new(fi.len),
                                now.elapsed()
                            );
                        }
                    }
                }
                Ok::<_, anyhow::Error>(())
            })
            .await?;
        anyhow::ensure!(!self.is_pause_requested(), "initial check paused");

        let paused = TorrentStatePaused {
            shared: self.shared.clone(),
            metadata: self.metadata.clone(),
            files: self.files.take()?,
            chunk_tracker,
            streams: Arc::new(Default::default()),
        };
        Ok(paused)
    }
}

#[cfg(test)]
mod verified_piece_resume_tests {
    use std::{
        net::SocketAddr,
        path::Path,
        sync::{
            Arc,
            atomic::{AtomicBool, AtomicUsize, Ordering},
            mpsc::{Receiver, SyncSender, sync_channel},
        },
        task::Poll,
        time::Duration,
    };

    use anyhow::Context;
    use bytes::Bytes;
    use parking_lot::Mutex;
    use sha1w::{ISha1, Sha1};
    use tempfile::TempDir;
    use tokio::sync::Notify;

    use super::TorrentStateInitializing;
    use crate::{
        AddTorrent, AddTorrentOptions, ManagedTorrentState, Session, SessionOptions,
        bitv::BitV,
        bitv_factory::NonPersistentBitVFactory,
        storage::TorrentStorage,
        torrent_state::{ManagedTorrentShared, TorrentMetadata},
        type_aliases::BF,
    };

    const PIECE_LENGTH: usize = 1024;

    async fn fixture() -> anyhow::Result<(TempDir, Arc<Session>, TorrentStateInitializing)> {
        fixture_with_initial(None).await
    }

    async fn fixture_with_initial(
        initial_verified_pieces: Option<Vec<u8>>,
    ) -> anyhow::Result<(TempDir, Arc<Session>, TorrentStateInitializing)> {
        let directory = TempDir::new()?;
        let payload = vec![0x41; PIECE_LENGTH * 2];
        std::fs::write(directory.path().join("payload.bin"), &payload)?;
        let mut pieces = Vec::new();
        for piece in payload.chunks(PIECE_LENGTH) {
            let mut hash = Sha1::new();
            hash.update(piece);
            pieces.extend_from_slice(&hash.finish());
        }
        let mut metainfo = format!(
            "d4:infod6:lengthi{}e4:name11:payload.bin12:piece lengthi{}e6:pieces{}:",
            payload.len(),
            PIECE_LENGTH,
            pieces.len()
        )
        .into_bytes();
        metainfo.extend_from_slice(&pieces);
        metainfo.extend_from_slice(b"ee");
        let session = Session::new_with_opts(
            directory.path().to_owned(),
            SessionOptions {
                dht: None,
                listen: None,
                persistence: None,
                disable_trackers: true,
                disable_local_service_discovery: true,
                ..Default::default()
            },
        )
        .await?;
        let handle = session
            .add_torrent(
                AddTorrent::TorrentFileBytes(Bytes::from(metainfo)),
                Some(AddTorrentOptions {
                    paused: true,
                    overwrite: true,
                    initial_verified_pieces,
                    output_folder: Some(
                        directory
                            .path()
                            .to_str()
                            .context("UTF-8 fixture path")?
                            .to_owned(),
                    ),
                    ..Default::default()
                }),
            )
            .await?
            .into_handle()
            .context("torrent handle")?;
        tokio::time::timeout(Duration::from_secs(10), handle.wait_until_initialized()).await??;
        let metadata = handle.metadata.load_full().context("torrent metadata")?;
        let files = handle
            .shared
            .storage_factory
            .create_and_init(&handle.shared, &metadata)?;
        let initializing = TorrentStateInitializing::new(
            handle.shared.clone(),
            metadata,
            None,
            files,
            false,
            None,
        );
        Ok((directory, session, initializing))
    }

    fn bitmap(bytes: &[u8]) -> Option<Box<dyn BitV>> {
        Some(BF::from_boxed_slice(bytes.to_vec().into_boxed_slice()).into_dyn())
    }

    struct GatedStorage {
        inner: Box<dyn TorrentStorage>,
        reads: AtomicUsize,
        block_on_read: usize,
        fail_first_read: bool,
        entered: Arc<Notify>,
        finalizing: Arc<Notify>,
        release: Mutex<Receiver<()>>,
    }

    impl TorrentStorage for GatedStorage {
        fn init(
            &mut self,
            shared: &ManagedTorrentShared,
            metadata: &TorrentMetadata,
        ) -> anyhow::Result<()> {
            self.inner.init(shared, metadata)
        }

        fn pread_exact(&self, file_id: usize, offset: u64, buf: &mut [u8]) -> anyhow::Result<()> {
            let read = self.reads.fetch_add(1, Ordering::SeqCst) + 1;
            if self.fail_first_read && read == 1 {
                anyhow::bail!("injected sample read failure");
            }
            if read == self.block_on_read {
                self.entered.notify_one();
                self.release.lock().recv_timeout(Duration::from_secs(10))?;
            }
            self.inner.pread_exact(file_id, offset, buf)
        }

        fn pwrite_all(&self, file_id: usize, offset: u64, buf: &[u8]) -> anyhow::Result<()> {
            self.inner.pwrite_all(file_id, offset, buf)
        }

        fn remove_file(&self, file_id: usize, filename: &Path) -> anyhow::Result<()> {
            self.inner.remove_file(file_id, filename)
        }

        fn remove_directory_if_empty(&self, path: &Path) -> anyhow::Result<()> {
            self.inner.remove_directory_if_empty(path)
        }

        fn ensure_file_length(&self, file_id: usize, length: u64) -> anyhow::Result<()> {
            self.inner.ensure_file_length(file_id, length)
        }

        fn take(&self) -> anyhow::Result<Box<dyn TorrentStorage>> {
            let files = self.inner.take()?;
            self.finalizing.notify_one();
            Ok(files)
        }
    }

    fn gate_read(
        initializing: &mut TorrentStateInitializing,
        block_on_read: usize,
        fail_first_read: bool,
    ) -> anyhow::Result<(Arc<Notify>, SyncSender<()>, Arc<Notify>)> {
        let entered = Arc::new(Notify::new());
        let finalizing = Arc::new(Notify::new());
        let (release_tx, release_rx) = sync_channel(1);
        initializing.files = Box::new(GatedStorage {
            inner: initializing.files.take()?,
            reads: AtomicUsize::new(0),
            block_on_read,
            fail_first_read,
            entered: entered.clone(),
            finalizing: finalizing.clone(),
            release: Mutex::new(release_rx),
        });
        Ok((entered, release_tx, finalizing))
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pause_during_sample_never_starts_live_state_or_peer_stream() -> anyhow::Result<()> {
        let (_directory, session, mut initializing) = fixture().await?;
        *initializing.initial_verified_pieces.get_mut() = Some(vec![0x80]);
        let (entered, release, _) = gate_read(&mut initializing, 1, false)?;
        let initializing = Arc::new(initializing);
        let handle = session
            .get(initializing.shared.id.into())
            .context("torrent handle")?;
        handle.with_state_mut(|state| {
            *state = ManagedTorrentState::Initializing(initializing.clone())
        });
        let peer_stream_polled = Arc::new(AtomicBool::new(false));
        let polled = peer_stream_polled.clone();
        let peers = futures::stream::poll_fn(move |_| {
            polled.store(true, Ordering::SeqCst);
            Poll::Ready(None::<SocketAddr>)
        });
        handle.start(Some(Box::pin(peers)), false)?;
        tokio::time::timeout(Duration::from_secs(10), entered.notified()).await?;
        session.pause(&handle).await?;
        let finished = handle.state_change_notify.notified();
        tokio::pin!(finished);
        finished.as_mut().enable();
        release.send(())?;
        tokio::time::timeout(Duration::from_secs(10), finished).await?;
        assert!(handle.is_paused());
        assert!(
            handle.live().is_none(),
            "pause must survive sampled validation"
        );
        assert!(!peer_stream_polled.load(Ordering::SeqCst));
        assert!(!initializing.check_running.load(Ordering::Acquire));
        session.unpause(&handle).await?;
        tokio::time::timeout(Duration::from_secs(10), handle.wait_until_initialized()).await??;
        assert!(
            handle.live().is_some(),
            "an explicit resume must still work"
        );
        session.pause(&handle).await?;
        session.stop().await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn interrupted_full_fallback_never_reuses_rejected_supplied_bitmap() -> anyhow::Result<()>
    {
        let (_directory, session, mut initializing) = fixture().await?;
        *initializing.initial_verified_pieces.get_mut() = Some(vec![0x80]);
        let (entered, release, _) = gate_read(&mut initializing, 2, true)?;
        let initializing = Arc::new(initializing);
        let first_check = {
            let initializing = initializing.clone();
            tokio::spawn(async move { initializing.check().await })
        };
        tokio::time::timeout(Duration::from_secs(10), entered.notified()).await?;
        initializing.request_pause();
        release.send(())?;
        let result = tokio::time::timeout(Duration::from_secs(10), first_check).await??;
        assert!(result.is_err(), "pause must interrupt the full fallback");
        initializing.clear_pause_request();
        let paused = initializing.check().await?;
        // The rejected bitmap omitted the second piece, which the full check finds.
        assert_eq!(paused.chunk_tracker.get_have_pieces().as_bytes(), &[0xc0]);
        session.stop().await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn initialization_owns_running_flag_until_result_is_published() -> anyhow::Result<()> {
        let (_directory, session, mut initializing) = fixture().await?;
        *initializing.initial_verified_pieces.get_mut() = Some(vec![0x80]);
        let (entered, release_read, finalizing) = gate_read(&mut initializing, 1, false)?;
        let initializing = Arc::new(initializing);
        let handle = session
            .get(initializing.shared.id.into())
            .context("torrent handle")?;
        handle.with_state_mut(|state| {
            *state = ManagedTorrentState::Initializing(initializing.clone())
        });
        handle.start(None, false)?;
        tokio::time::timeout(Duration::from_secs(10), entered.notified()).await?;

        let (locked_tx, locked_rx) = sync_channel(1);
        let (release_state, release_state_rx) = sync_channel(1);
        let owner = handle.clone();
        let state_lock = std::thread::spawn(move || -> anyhow::Result<()> {
            let _guard = owner.locked.write();
            locked_tx.send(())?;
            release_state_rx.recv_timeout(Duration::from_secs(10))?;
            Ok(())
        });
        locked_rx.recv_timeout(Duration::from_secs(10))?;
        release_read.send(())?;
        tokio::time::timeout(Duration::from_secs(10), finalizing.notified()).await?;

        // Result publication is held behind the state lock. A second resume must
        // never observe a released running flag while the old storage is taken.
        let released_before_publication = tokio::time::timeout(Duration::from_millis(100), async {
            while initializing.check_running.load(Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .is_ok();
        let finished = handle.state_change_notify.notified();
        tokio::pin!(finished);
        finished.as_mut().enable();
        release_state.send(())?;
        state_lock
            .join()
            .map_err(|_| anyhow::anyhow!("state lock thread panicked"))??;
        tokio::time::timeout(Duration::from_secs(10), finished).await?;
        assert!(handle.live().is_some());
        session.pause(&handle).await?;
        session.stop().await;
        assert!(
            !released_before_publication,
            "initialization released its ownership before publishing its result"
        );
        Ok(())
    }

    #[test]
    fn initial_bitmap_is_neither_serialized_nor_deserialized() -> anyhow::Result<()> {
        let options = AddTorrentOptions {
            initial_verified_pieces: Some(vec![0x80]),
            ..Default::default()
        };
        let serialized = serde_json::to_value(options)?;
        assert!(serialized.get("initial_verified_pieces").is_none());
        let parsed: AddTorrentOptions = serde_json::from_value(serde_json::json!({
            "initial_verified_pieces": [128]
        }))?;
        assert!(parsed.initial_verified_pieces.is_none());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn supplied_bitmap_reaches_initialization_without_a_full_check() -> anyhow::Result<()> {
        let (_directory, session, initializing) = fixture_with_initial(Some(vec![0x80])).await?;
        let handle = session
            .get(initializing.shared.id.into())
            .context("torrent handle")?;
        let actual =
            handle.with_chunk_tracker(|tracker| tracker.get_have_pieces().as_bytes().to_vec())?;
        // Both pieces exist, so a full check would also discover the second one.
        assert_eq!(actual, [0x80]);
        session.stop().await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn prior_error_ignores_supplied_bitmap_and_checks_all_pieces() -> anyhow::Result<()> {
        let (_directory, session, mut initializing) = fixture().await?;
        initializing.previously_errored = true;
        *initializing.initial_verified_pieces.get_mut() = Some(vec![0x80]);
        let paused = initializing.check().await?;
        assert_eq!(paused.chunk_tracker.get_have_pieces().as_bytes(), &[0xc0]);
        session.stop().await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn invalid_supplied_shape_runs_the_full_checker() -> anyhow::Result<()> {
        for bytes in [vec![], vec![0x80, 0], vec![0x81]] {
            let (_directory, session, mut initializing) = fixture().await?;
            *initializing.initial_verified_pieces.get_mut() = Some(bytes);
            let paused = initializing.check().await?;
            assert_eq!(paused.chunk_tracker.get_have_pieces().as_bytes(), &[0xc0]);
            session.stop().await;
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn corrupted_supplied_sample_runs_the_full_checker() -> anyhow::Result<()> {
        let (directory, session, mut initializing) = fixture().await?;
        let mut payload = vec![0x41; PIECE_LENGTH * 2];
        payload[..PIECE_LENGTH].fill(0x42);
        std::fs::write(directory.path().join("payload.bin"), payload)?;
        *initializing.initial_verified_pieces.get_mut() = Some(vec![0xc0]);
        let paused = initializing.check().await?;
        assert_eq!(paused.chunk_tracker.get_have_pieces().as_bytes(), &[0x40]);
        session.stop().await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn accepts_valid_verified_bitmap() -> anyhow::Result<()> {
        let (_directory, session, initializing) = fixture().await?;
        let accepted = initializing
            .validate_fastresume(&NonPersistentBitVFactory {}, bitmap(&[0x80]))
            .await;
        assert_eq!(accepted.context("accepted bitmap")?.as_bytes(), &[0x80]);
        session.stop().await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rejects_sampled_checksum_mismatch() -> anyhow::Result<()> {
        let (directory, session, initializing) = fixture().await?;
        std::fs::write(
            directory.path().join("payload.bin"),
            vec![0x42; PIECE_LENGTH * 2],
        )?;
        let accepted = initializing
            .validate_fastresume(&NonPersistentBitVFactory {}, bitmap(&[0xc0]))
            .await;
        assert!(
            accepted.is_none(),
            "a checksum mismatch must require a full check"
        );
        assert_eq!(initializing.get_checked_bytes(), 0);
        session.stop().await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rejects_nonzero_padding() -> anyhow::Result<()> {
        let (_directory, session, initializing) = fixture().await?;
        let accepted = initializing
            .validate_fastresume(&NonPersistentBitVFactory {}, bitmap(&[0xc1]))
            .await;
        assert!(
            accepted.is_none(),
            "padding bits do not identify torrent pieces"
        );
        session.stop().await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rejects_incorrect_bitmap_length() -> anyhow::Result<()> {
        let (_directory, session, initializing) = fixture().await?;
        for bytes in [&[][..], &[0x80, 0x00][..]] {
            let accepted = initializing
                .validate_fastresume(&NonPersistentBitVFactory {}, bitmap(bytes))
                .await;
            assert!(
                accepted.is_none(),
                "bitmap length must match the piece count"
            );
        }
        session.stop().await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rejects_sampled_storage_error() -> anyhow::Result<()> {
        let (directory, session, initializing) = fixture().await?;
        std::fs::write(directory.path().join("payload.bin"), [])?;
        let accepted = initializing
            .validate_fastresume(&NonPersistentBitVFactory {}, bitmap(&[0x80]))
            .await;
        assert!(
            accepted.is_none(),
            "unreadable claimed pieces must require a full check"
        );
        session.stop().await;
        Ok(())
    }
}
