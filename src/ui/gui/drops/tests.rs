#![cfg(test)]

use std::sync::atomic::{AtomicU64, Ordering};

use super::super::tests::{make_synthetic_multifile_torrent, manual_runtime};
use super::*;
use crate::adapters::InMemoryStore;
use crate::adapters::persistence::SqliteStore;

static NEXT_FIXTURE: AtomicU64 = AtomicU64::new(0);

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let number = NEXT_FIXTURE.fetch_add(1, Ordering::Relaxed);
        let directory =
            std::env::temp_dir().join(format!("biotorrent-drop-{}-{number}", std::process::id()));
        std::fs::create_dir(&directory).expect("new fixture directory");
        Self(directory)
    }

    fn files(&self) -> Vec<PathBuf> {
        match std::fs::read_dir(self.0.join("torrent-imports")) {
            Ok(entries) => entries.map(|entry| entry.expect("entry").path()).collect(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => panic!("read imports: {error}"),
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn synthetic() -> Vec<u8> {
    make_synthetic_multifile_torrent("sample", &[("one.bin", 8), ("two.bin", 8)])
}

fn app(fixture: &Fixture) -> DesktopApp<InMemoryStore> {
    let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
    app.auto_fetch_artwork = false;
    app.runtime = Some(manual_runtime());
    app.os_paths.data_dir = fixture.0.clone();
    app.save_dir = fixture.0.to_string_lossy().into_owned();
    app
}

fn poll_until<S: DownloadStore>(
    app: &mut DesktopApp<S>,
    complete: impl Fn(&DesktopApp<S>) -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        app.tick_background();
        if complete(app) {
            return;
        }
        assert!(Instant::now() < deadline, "timed out: {:?}", app.last_error);
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn validates_file_extensions_empty_and_size_boundaries() {
    assert_eq!(validate_drop_bytes("sample.ToRrEnT", &synthetic()), Ok(()));
    assert_eq!(
        validate_drop_bytes("sample.txt", &synthetic()),
        Err(DropReason::Unsupported)
    );
    assert_eq!(
        validate_drop_bytes("sample.torrent", &[]),
        Err(DropReason::Unsupported)
    );
    assert_eq!(
        validate_drop_bytes("sample.torrent", &vec![0; MAX_TORRENT_BYTES]),
        Ok(())
    );
    assert_eq!(
        validate_drop_bytes("sample.torrent", &vec![0; MAX_TORRENT_BYTES + 1]),
        Err(DropReason::TooLarge)
    );
}

#[test]
fn validates_single_links_and_preserves_http_metadata_classification() {
    for url in [
        "http://example.invalid/file",
        "https://example.invalid/file.torrent",
    ] {
        assert_eq!(
            classify_drop_input(url),
            Ok(LaunchIntent::OpenHttpUrl(url.into()))
        );
    }
    let magnet = format!("magnet:?xt=urn:btih:{}", "ab".repeat(20));
    assert_eq!(
        classify_drop_input(&magnet),
        Ok(LaunchIntent::OpenMagnet(magnet))
    );
    for invalid in [
        "",
        "magnet:?dn=secret-passkey",
        "ftp://host/a.torrent",
        "javascript:secret-passkey",
        "file://remote/a.torrent",
        "file:///a.txt",
        "file:///broken%2.torrent",
    ] {
        assert_eq!(
            classify_drop_input(invalid),
            Err(DropReason::Unsupported),
            "{invalid}"
        );
    }
    assert_eq!(
        classify_drop_input("https://host/a\nhttps://host/b"),
        Err(DropReason::TooMany)
    );
    assert_eq!(
        classify_drop_input(&"x".repeat(MAX_DROP_TEXT_BYTES + 1)),
        Err(DropReason::TooLarge)
    );
}

#[test]
fn stages_unique_managed_files_without_using_the_untrusted_name() {
    let fixture = Fixture::new();
    let bytes = synthetic();
    let request = || ImportRequest::Bytes {
        name: "../../outside.ToRrEnT".into(),
        bytes: bytes.clone(),
    };
    let (first, metadata) = stage_import(&fixture.0, request()).expect("first import");
    let (second, _) = stage_import(&fixture.0, request()).expect("second import");
    assert_ne!(first, second);
    assert_eq!(
        first.parent(),
        Some(fixture.0.join("torrent-imports").as_path())
    );
    assert_eq!(std::fs::read(&first).expect("managed bytes"), bytes);
    assert_eq!(metadata.name, "sample");
    assert_eq!(fixture.files().len(), 2);
}

#[test]
fn local_file_uri_is_decoded_once_and_copied_before_preview() {
    let fixture = Fixture::new();
    let external = fixture.0.join("with space%20.TORRENT");
    std::fs::write(&external, synthetic()).expect("source");
    let uri = url::Url::from_file_path(&external)
        .expect("file URL")
        .to_string();
    assert_eq!(
        classify_drop_input(&uri),
        Ok(LaunchIntent::OpenTorrentFile(external.clone()))
    );
    let mut app = app(&fixture);
    app.drop_input(uri);
    poll_until(&mut app, |app| app.pending_torrent.is_some());
    std::fs::remove_file(&external).expect("remove external source");
    let pending = app.pending_torrent.as_ref().expect("preview");
    assert_ne!(Path::new(&pending.path), external);
    assert_eq!(
        std::fs::read(&pending.path).expect("managed metadata"),
        synthetic()
    );
    app.cancel_pending_torrent();
    poll_until(&mut app, |app| app.pending_drop.is_none());
    assert!(fixture.files().is_empty());
}

#[test]
fn malformed_missing_nonregular_oversized_and_write_failures_leave_no_import() {
    let fixture = Fixture::new();
    assert_eq!(
        stage_import(
            &fixture.0,
            ImportRequest::Bytes {
                name: "secret.torrent".into(),
                bytes: b"secret-passkey".to_vec()
            }
        ),
        Err(DropReason::Unsupported)
    );
    assert!(fixture.files().is_empty());
    for path in [fixture.0.join("missing.torrent"), fixture.0.clone()] {
        assert_eq!(
            stage_import(&fixture.0, ImportRequest::Path(path)),
            Err(DropReason::ReadFailed)
        );
    }
    let oversized = fixture.0.join("large.torrent");
    File::create(&oversized)
        .expect("large fixture")
        .set_len((MAX_TORRENT_BYTES + 1) as u64)
        .expect("sparse fixture");
    assert_eq!(
        stage_import(&fixture.0, ImportRequest::Path(oversized)),
        Err(DropReason::TooLarge)
    );
    let blocked = fixture.0.join("blocked");
    std::fs::write(&blocked, []).expect("blocking file");
    assert_eq!(
        stage_import(
            &blocked,
            ImportRequest::Bytes {
                name: "sample.torrent".into(),
                bytes: synthetic()
            }
        ),
        Err(DropReason::ReadFailed)
    );
    assert!(fixture.files().is_empty());
}

#[test]
fn imported_preview_waits_for_confirmation_and_rejects_duplicate_or_browse() {
    let fixture = Fixture::new();
    let mut app = app(&fixture);
    assert!(!app.snapshot().drop_import_pending);
    app.drop_torrent("sample.torrent".into(), synthetic());
    assert!(app.snapshot().drop_import_pending);
    app.drop_torrent("duplicate.torrent".into(), synthetic());
    assert_eq!(app.last_error.as_deref(), Some(PREVIEW_BUSY));
    poll_until(&mut app, |app| app.pending_torrent.is_some());
    assert!(app.snapshot().drop_import_pending);
    let original = app.pending_torrent.clone();
    app.open_torrent_preview(&fixture.0.join("other.torrent"));
    assert_eq!(app.pending_torrent, original);
    app.handle_handoff(HandoffCommand::Open(LaunchIntent::OpenTorrentFile(
        fixture.0.join("other.torrent"),
    )));
    assert_eq!(app.pending_torrent, original);
    app.drop_torrent("duplicate.torrent".into(), synthetic());
    assert_eq!(app.pending_torrent, original);
    assert!(app.service.list_downloads().is_empty());
    assert!(app.torrent_workers.is_empty());
    assert!(app.torrent_adapter.get().is_none());
    assert_eq!(app.event_loop_control_flow(), ControlFlow::Wait);
    app.confirm_pending_torrent(&[]);
    assert_eq!(app.pending_torrent, original);
    app.cancel_pending_torrent();
    poll_until(&mut app, |app| app.pending_drop.is_none());
    assert!(!app.snapshot().drop_import_pending);
    assert!(fixture.files().is_empty());
}

#[test]
fn confirmation_keeps_managed_metadata_and_selection_across_restart() {
    let fixture = Fixture::new();
    let database = fixture.0.join("downloads.db");
    let mut app = DesktopApp::new(AppService::new(
        SqliteStore::open(&database).expect("store"),
    ));
    app.auto_fetch_artwork = false;
    app.runtime = Some(manual_runtime());
    app.os_paths.data_dir = fixture.0.clone();
    app.drop_torrent("external.torrent".into(), synthetic());
    poll_until(&mut app, |app| app.pending_torrent.is_some());
    let path = PathBuf::from(&app.pending_torrent.as_ref().expect("preview").path);
    app.confirm_pending_torrent(&[1]);
    poll_until(&mut app, |app| app.pending_drop.is_none());
    assert!(!app.snapshot().drop_import_pending);
    assert!(path.is_file());
    assert_eq!(app.service.list_downloads().len(), 1);
    let id = app.service.list_downloads()[0].id();
    assert_eq!(
        app.service.load_torrent_selection(id).expect("selection"),
        Some(vec![1])
    );
    let auxiliary = SqliteStore::open_auxiliary(&database).expect("coexisting store");
    assert_eq!(auxiliary.list().len(), 1);
    drop(auxiliary);
    drop(app);
    let restored = DesktopApp::new(AppService::new(
        SqliteStore::open(&database).expect("restart"),
    ));
    assert_eq!(
        restored.service.list_downloads()[0].source_url(),
        path.to_str()
    );
    assert!(!restored.torrent_files[&id][0].selected);
    assert!(restored.torrent_files[&id][1].selected);
    assert!(path.is_file());
}

#[test]
fn cancellation_before_and_after_preview_and_shutdown_remove_staged_files() {
    for observe_preview in [false, true] {
        let fixture = Fixture::new();
        let mut app = app(&fixture);
        app.drop_torrent("sample.torrent".into(), synthetic());
        if observe_preview {
            poll_until(&mut app, |app| app.pending_torrent.is_some());
        }
        app.cancel_pending_torrent();
        poll_until(&mut app, |app| app.pending_drop.is_none());
        assert!(app.pending_torrent.is_none());
        assert!(fixture.files().is_empty());
        assert!(app.service.list_downloads().is_empty());
    }
    let fixture = Fixture::new();
    let mut app = app(&fixture);
    app.drop_torrent("sample.torrent".into(), synthetic());
    poll_until(&mut app, |app| app.pending_torrent.is_some());
    app.shutdown();
    assert!(app.pending_drop.is_none());
    assert!(fixture.files().is_empty());
}

#[test]
fn dropping_controller_or_disconnecting_result_receiver_cleans_staged_files() {
    let fixture = Fixture::new();
    let mut app = app(&fixture);
    app.drop_torrent("sample.torrent".into(), synthetic());
    poll_until(&mut app, |app| app.pending_torrent.is_some());
    drop(app);
    assert!(fixture.files().is_empty());
    let (events, receiver) = sync_channel(1);
    let (_decision, decisions) = sync_channel(1);
    drop(receiver);
    run_import(
        fixture.0.clone(),
        ImportRequest::Bytes {
            name: "sample.torrent".into(),
            bytes: synthetic(),
        },
        HashSet::new(),
        Vec::new(),
        events,
        decisions,
        || {},
    );
    assert!(fixture.files().is_empty());
}

#[test]
fn cleanup_failure_is_visible_and_contains_no_external_payload() {
    let fixture = Fixture::new();
    let mut app = app(&fixture);
    app.drop_torrent("secret-passkey.torrent".into(), synthetic());
    poll_until(&mut app, |app| app.pending_torrent.is_some());
    let path = PathBuf::from(&app.pending_torrent.as_ref().expect("preview").path);
    std::fs::remove_file(&path).expect("remove managed file");
    std::fs::create_dir(&path).expect("block file removal");
    app.cancel_pending_torrent();
    poll_until(&mut app, |app| app.pending_drop.is_none());
    assert_eq!(app.last_error.as_deref(), Some(CLEANUP_FAILED));
    assert!(!app.last_error.expect("error").contains("secret-passkey"));
}

struct RejectingStore(InMemoryStore);

impl DownloadStore for RejectingStore {
    fn next_id(&mut self) -> Result<DownloadId, String> {
        self.0.next_id()
    }

    fn save(&mut self, _download: Download) -> Result<(), String> {
        Err("synthetic persistence failure".into())
    }

    fn list(&self) -> &[Download] {
        self.0.list()
    }

    fn get_mut(&mut self, id: DownloadId) -> Option<&mut Download> {
        self.0.get_mut(id)
    }

    fn remove(&mut self, id: DownloadId) -> Result<Option<Download>, String> {
        self.0.remove(id)
    }
}

#[test]
fn failed_confirmation_preserves_preview_until_cancel_and_removes_managed_file() {
    let fixture = Fixture::new();
    let mut app = DesktopApp::new(AppService::new(RejectingStore(InMemoryStore::new())));
    app.auto_fetch_artwork = false;
    app.runtime = Some(manual_runtime());
    app.os_paths.data_dir = fixture.0.clone();
    app.drop_torrent("sample.torrent".into(), synthetic());
    poll_until(&mut app, |app| app.pending_torrent.is_some());
    let original = app.pending_torrent.clone();
    app.confirm_pending_torrent(&[0]);
    assert_eq!(app.pending_torrent, original);
    assert_eq!(fixture.files().len(), 1);
    assert!(
        app.last_error
            .as_deref()
            .is_some_and(|error| error.contains("persistence failure"))
    );
    assert!(app.service.list_downloads().is_empty());
    app.cancel_pending_torrent();
    poll_until(&mut app, |app| app.pending_drop.is_none());
    assert!(fixture.files().is_empty());
}

#[test]
fn raw_ipc_and_deserialized_byte_limits_reject_excess_input() {
    let fixture = Fixture::new();
    let mut app = app(&fixture);
    let oversized = "x".repeat(MAX_DROP_IPC_BYTES + 1);
    assert_eq!(
        bounded_ipc_body(&oversized),
        r#"{"cmd":"drop_error","reason":"too_large"}"#
    );
    assert_eq!(
        bounded_ipc_body(r#"{"cmd":"get_state"}"#),
        r#"{"cmd":"get_state"}"#
    );
    app.handle_ipc_json(&oversized);
    assert_eq!(
        app.last_error.as_deref(),
        Some(DropReason::TooLarge.message())
    );
    assert!(app.service.list_downloads().is_empty());
    assert!(app.pending_drop.is_none());
    let bytes = serde::de::value::SeqDeserializer::<_, serde::de::value::Error>::new(
        std::iter::repeat_n(0u8, MAX_TORRENT_BYTES + 1),
    );
    assert!(deserialize_drop_bytes(bytes).is_err());
}

#[test]
fn next_import_sweeps_orphans_but_preserves_saved_sources_with_path_aliases() {
    let fixture = Fixture::new();
    let (orphan, _) = stage_import(
        &fixture.0,
        ImportRequest::Bytes {
            name: "old.torrent".into(),
            bytes: synthetic(),
        },
    )
    .expect("orphan from interrupted preview");
    let (referenced, _) = stage_import(
        &fixture.0,
        ImportRequest::Bytes {
            name: "kept.torrent".into(),
            bytes: synthetic(),
        },
    )
    .expect("saved import");
    let mut app = app(&fixture);
    // Conservatively preserve the basename even when a stored source uses a
    // different spelling of the same profile directory.
    let alias = fixture
        .0
        .join(".")
        .join("torrent-imports")
        .join(referenced.file_name().expect("basename"));
    app.service
        .add_torrent_file_download(&alias)
        .expect("saved source");
    app.drop_torrent("next.torrent".into(), synthetic());
    poll_until(&mut app, |app| app.pending_torrent.is_some());
    assert!(!orphan.exists());
    assert_eq!(
        std::fs::read(&referenced).expect("referenced source"),
        synthetic()
    );
    assert_eq!(fixture.files().len(), 2);
    app.cancel_pending_torrent();
    poll_until(&mut app, |app| app.pending_drop.is_none());
    assert_eq!(fixture.files(), vec![referenced]);
}

#[test]
fn sweep_keeps_unrelated_names_nonregular_entries_and_current_local_source() {
    let fixture = Fixture::new();
    let (source, _) = stage_import(
        &fixture.0,
        ImportRequest::Bytes {
            name: "local.torrent".into(),
            bytes: synthetic(),
        },
    )
    .expect("local source");
    let directory = fixture.0.join("torrent-imports");
    let unrelated = [
        "notes.txt".to_owned(),
        format!("{}.TORRENT", "a".repeat(32)),
        format!("{}.torrent", "A".repeat(32)),
        format!("{}.torrent", "a".repeat(31)),
    ];
    for name in &unrelated {
        std::fs::write(directory.join(name), b"keep").expect("unrelated entry");
    }
    let nested = directory.join(format!("{}.torrent", "b".repeat(32)));
    std::fs::create_dir(&nested).expect("nonregular entry");
    let mut app = app(&fixture);
    app.drop_input(url::Url::from_file_path(&source).expect("local URI").into());
    poll_until(&mut app, |app| app.pending_torrent.is_some());
    assert!(source.is_file());
    assert!(nested.is_dir());
    for name in unrelated {
        assert_eq!(
            std::fs::read(directory.join(name)).expect("preserved entry"),
            b"keep"
        );
    }
    app.cancel_pending_torrent();
    poll_until(&mut app, |app| app.pending_drop.is_none());
}

#[cfg(unix)]
#[test]
fn sweep_preserves_symlink_entries_and_rejects_symlink_import_directory() {
    use std::os::unix::fs::symlink;

    let fixture = Fixture::new();
    let directory = fixture.0.join("torrent-imports");
    std::fs::create_dir(&directory).expect("imports");
    let external = fixture.0.join("external.torrent");
    std::fs::write(&external, synthetic()).expect("external source");
    let link = directory.join(format!("{}.torrent", "c".repeat(32)));
    symlink(&external, &link).expect("symlink entry");
    sweep_imports(&fixture.0, &HashSet::new()).expect("safe sweep");
    assert!(
        std::fs::symlink_metadata(&link)
            .expect("entry")
            .is_symlink()
    );
    assert_eq!(
        std::fs::read(&external).expect("untouched target"),
        synthetic()
    );

    std::fs::remove_file(&link).expect("remove entry");
    std::fs::remove_dir(&directory).expect("remove imports");
    let outside = fixture.0.join("outside");
    std::fs::create_dir(&outside).expect("outside directory");
    let kept = outside.join(format!("{}.torrent", "d".repeat(32)));
    std::fs::write(&kept, synthetic()).expect("outside file");
    symlink(&outside, &directory).expect("symlink root");
    let mut app = app(&fixture);
    app.drop_torrent("new.torrent".into(), synthetic());
    poll_until(&mut app, |app| app.pending_drop.is_none());
    assert!(app.pending_torrent.is_none());
    assert_eq!(
        app.last_error.as_deref(),
        Some(DropReason::ReadFailed.message())
    );
    assert_eq!(
        std::fs::read(kept).expect("outside file unchanged"),
        synthetic()
    );
}

#[test]
fn sweep_read_and_cleanup_failures_are_fixed_errors_and_preserve_sources() {
    let fixture = Fixture::new();
    let (source, _) = stage_import(
        &fixture.0,
        ImportRequest::Bytes {
            name: "secret-source.torrent".into(),
            bytes: synthetic(),
        },
    )
    .expect("unreferenced file");
    let result = sweep_imports_with(&fixture.0, &HashSet::new(), |_| {
        Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "secret payload",
        ))
    });
    assert_eq!(result, Err(CLEANUP_FAILED));
    assert!(source.is_file());
    let blocked_profile = fixture.0.join("blocked-profile");
    std::fs::create_dir(&blocked_profile).expect("blocked profile");
    std::fs::write(blocked_profile.join("torrent-imports"), [])
        .expect("file blocks the import directory");
    assert_eq!(
        sweep_imports(&blocked_profile, &HashSet::new()),
        Err(DropReason::ReadFailed.message())
    );
    assert!(source.is_file());
}

#[test]
fn failed_import_clears_pending_snapshot_and_allows_a_later_drop() {
    let fixture = Fixture::new();
    let mut app = app(&fixture);
    assert!(!app.snapshot().drop_import_pending);
    app.drop_torrent("malformed.torrent".into(), b"invalid".to_vec());
    assert!(app.snapshot().drop_import_pending);
    poll_until(&mut app, |app| app.pending_drop.is_none());
    assert!(!app.snapshot().drop_import_pending);
    assert!(app.pending_torrent.is_none());
    assert_eq!(
        app.last_error.as_deref(),
        Some(DropReason::Unsupported.message())
    );
    app.drop_torrent("valid.torrent".into(), synthetic());
    assert!(app.snapshot().drop_import_pending);
    poll_until(&mut app, |app| app.pending_torrent.is_some());
    app.cancel_pending_torrent();
    poll_until(&mut app, |app| app.pending_drop.is_none());
    assert!(!app.snapshot().drop_import_pending);
    assert!(fixture.files().is_empty());
}

#[cfg(unix)]
#[test]
fn local_symlink_with_a_different_name_preserves_its_managed_target_during_sweep() {
    use std::os::unix::fs::symlink;

    let fixture = Fixture::new();
    let (target, _) = stage_import(
        &fixture.0,
        ImportRequest::Bytes {
            name: "target.torrent".into(),
            bytes: synthetic(),
        },
    )
    .expect("managed source");
    let link = fixture.0.join("different-name.torrent");
    symlink(&target, &link).expect("source alias");
    let mut app = app(&fixture);
    app.drop_input(
        url::Url::from_file_path(&link)
            .expect("source URI")
            .to_string(),
    );
    poll_until(&mut app, |app| {
        app.pending_torrent.is_some() || app.pending_drop.is_none()
    });
    assert!(app.pending_torrent.is_some(), "{:?}", app.last_error);
    assert!(target.is_file());
    assert_eq!(
        std::fs::read(&link).expect("source remains readable"),
        synthetic()
    );
    app.cancel_pending_torrent();
    poll_until(&mut app, |app| app.pending_drop.is_none());
    assert_eq!(fixture.files(), vec![target]);
}

#[cfg(unix)]
#[test]
fn saved_symlink_source_survives_an_unrelated_import_with_a_missing_external_source() {
    use std::os::unix::fs::symlink;

    let fixture = Fixture::new();
    let (target, _) = stage_import(
        &fixture.0,
        ImportRequest::Bytes {
            name: "saved.torrent".into(),
            bytes: synthetic(),
        },
    )
    .expect("managed source");
    let alias = fixture.0.join("saved-alias.torrent");
    symlink(&target, &alias).expect("saved source alias");
    let mut app = app(&fixture);
    app.service
        .add_torrent_file_download(&alias)
        .expect("saved source");
    app.service
        .add_torrent_file_download(&fixture.0.join("missing-external.torrent"))
        .expect("unavailable saved source");
    app.drop_torrent("next.torrent".into(), synthetic());
    poll_until(&mut app, |app| {
        app.pending_torrent.is_some() || app.pending_drop.is_none()
    });
    assert!(app.pending_torrent.is_some(), "{:?}", app.last_error);
    assert!(target.is_file());
    assert_eq!(
        std::fs::read(&alias).expect("saved source remains readable"),
        synthetic()
    );
    app.cancel_pending_torrent();
    poll_until(&mut app, |app| app.pending_drop.is_none());
    assert_eq!(fixture.files(), vec![target]);
}

#[test]
fn drop_request_ids_are_acknowledged_before_input_validation_and_bounded_by_bytes() {
    let fixture = Fixture::new();
    let mut app = app(&fixture);
    for (request_id, input) in [
        (
            "invalid-input".to_owned(),
            "ftp://example.invalid/a".to_owned(),
        ),
        (
            "oversized-input".to_owned(),
            "x".repeat(MAX_DROP_TEXT_BYTES + 1),
        ),
        ("é".repeat(32), "unsupported".to_owned()),
    ] {
        app.handle_ipc_json(
            &serde_json::json!({
                "cmd": "drop_input", "request_id": request_id, "input": input,
            })
            .to_string(),
        );
        assert_eq!(
            app.snapshot().drop_request_id.as_deref(),
            Some(request_id.as_str())
        );
        assert!(app.last_error.is_some());
        assert!(app.pending_drop.is_none());
    }
    let oversized_id = format!("secret-{}", "é".repeat(33));
    app.handle_ipc_json(&serde_json::json!({
        "cmd": "drop_input", "request_id": oversized_id, "input": "https://example.invalid/file",
    }).to_string());
    assert!(app.snapshot().drop_request_id.is_none());
    assert_eq!(
        app.last_error.as_deref(),
        Some(DropReason::Unsupported.message())
    );
    assert!(
        !serde_json::to_string(&app.snapshot())
            .expect("snapshot")
            .contains("secret-")
    );
    assert!(app.service.list_downloads().is_empty());
    app.handle_ipc_json(
        r#"{"cmd":"drop_input","input":"unsupported","request_id":"before-legacy"}"#,
    );
    assert_eq!(
        app.snapshot().drop_request_id.as_deref(),
        Some("before-legacy")
    );
    app.handle_ipc_json(r#"{"cmd":"drop_input","input":"unsupported"}"#);
    assert_eq!(
        app.snapshot().drop_request_id.as_deref(),
        Some("before-legacy")
    );
}

#[test]
fn intervening_legacy_link_drops_preserve_the_outstanding_file_acknowledgment() {
    let fixture = Fixture::new();
    let mut app = app(&fixture);
    app.handle_ipc_json(
        &serde_json::json!({
            "cmd": "drop_torrent", "name": "sample.torrent",
            "bytes": synthetic(), "request_id": "outstanding-file",
        })
        .to_string(),
    );
    assert!(app.snapshot().drop_import_pending);
    for input in [
        "https://example.invalid/archive.torrent".to_owned(),
        format!("magnet:?xt=urn:btih:{}", "ab".repeat(20)),
    ] {
        app.handle_ipc_json(
            &serde_json::json!({ "cmd": "drop_input", "input": input }).to_string(),
        );
        assert_eq!(
            app.snapshot().drop_request_id.as_deref(),
            Some("outstanding-file")
        );
    }
    assert_eq!(app.service.list_downloads().len(), 2);
    app.handle_ipc_json(r#"{"cmd":"drop_torrent","name":"invalid.txt","bytes":[1]}"#);
    assert_eq!(
        app.snapshot().drop_request_id.as_deref(),
        Some("outstanding-file")
    );
    poll_until(&mut app, |app| app.pending_torrent.is_some());
    assert_eq!(
        app.snapshot().drop_request_id.as_deref(),
        Some("outstanding-file")
    );
    app.cancel_pending_torrent();
    poll_until(&mut app, |app| app.pending_drop.is_none());
    assert_eq!(
        app.snapshot().drop_request_id.as_deref(),
        Some("outstanding-file")
    );
    assert!(fixture.files().is_empty());
}

#[test]
fn torrent_request_acknowledgment_survives_success_error_and_cancel() {
    let fixture = Fixture::new();
    let mut app = app(&fixture);
    app.handle_ipc_json(
        &serde_json::json!({
            "cmd": "drop_torrent", "name": "sample.torrent",
            "bytes": synthetic(), "request_id": "accepted-file",
        })
        .to_string(),
    );
    assert_eq!(
        app.snapshot().drop_request_id.as_deref(),
        Some("accepted-file")
    );
    poll_until(&mut app, |app| app.pending_torrent.is_some());
    app.cancel_pending_torrent();
    poll_until(&mut app, |app| app.pending_drop.is_none());
    assert_eq!(
        app.snapshot().drop_request_id.as_deref(),
        Some("accepted-file")
    );
    app.handle_ipc_json(
        &serde_json::json!({
            "cmd": "drop_torrent", "name": "malformed.torrent",
            "bytes": [1, 2, 3], "request_id": "rejected-file",
        })
        .to_string(),
    );
    poll_until(&mut app, |app| app.pending_drop.is_none());
    assert_eq!(
        app.snapshot().drop_request_id.as_deref(),
        Some("rejected-file")
    );
    assert!(app.last_error.is_some());
    app.apply_command(DesktopCommand::DropTorrent {
        name: "large.torrent".into(),
        bytes: vec![0; MAX_TORRENT_BYTES + 1],
        request_id: Some("oversized-file".into()),
    });
    assert_eq!(
        app.snapshot().drop_request_id.as_deref(),
        Some("oversized-file")
    );
    assert_eq!(
        app.last_error.as_deref(),
        Some(DropReason::TooLarge.message())
    );
    app.handle_ipc_json(
        &serde_json::json!({
            "cmd": "drop_torrent", "name": "confirmed.torrent",
            "bytes": synthetic(), "request_id": "confirmed-file",
        })
        .to_string(),
    );
    poll_until(&mut app, |app| app.pending_torrent.is_some());
    app.confirm_pending_torrent(&[0]);
    poll_until(&mut app, |app| app.pending_drop.is_none());
    assert_eq!(
        app.snapshot().drop_request_id.as_deref(),
        Some("confirmed-file")
    );
    assert_eq!(app.service.list_downloads().len(), 1);
}

#[test]
fn managed_import_path_and_cleanup_handle_edge_cases() {
    let fixture = Fixture::new();
    let external = fixture.0.join("external.torrent");
    std::fs::write(&external, synthetic()).expect("write external");

    let managed = copy_external_torrent_to_managed(&fixture.0, &external).expect("copy managed");
    let managed_name = managed.file_name().expect("file name");

    assert!(!is_managed_import_path(&fixture.0, Path::new("/")));
    assert!(!is_managed_import_path(&fixture.0, &external));
    assert!(!is_managed_import_path(
        &fixture.0,
        &fixture.0.join(managed_name)
    ));
    assert!(is_managed_import_path(&fixture.0, &managed));

    let non_normalized = fixture
        .0
        .join("torrent-imports")
        .join(".")
        .join(managed_name);
    assert!(is_managed_import_path(&fixture.0, &non_normalized));

    // Referenced managed copies and external files are preserved.
    remove_managed_import_if_unused(&fixture.0, &managed, true);
    assert!(managed.is_file());
    remove_managed_import_if_unused(&fixture.0, &external, false);
    assert!(external.is_file());

    // Symlinks carrying a managed filename are never removed or followed.
    #[cfg(unix)]
    {
        let symlink_name = format!("{}.torrent", "f".repeat(32));
        let symlink_path = fixture.0.join("torrent-imports").join(symlink_name);
        std::os::unix::fs::symlink(&external, &symlink_path).expect("create symlink");
        remove_managed_import_if_unused(&fixture.0, &symlink_path, false);
        assert!(symlink_path.symlink_metadata().is_ok());
        assert!(external.is_file());
    }

    // Missing managed path is a safe no-op.
    let missing_managed = fixture
        .0
        .join("torrent-imports")
        .join(format!("{}.torrent", "0".repeat(32)));
    remove_managed_import_if_unused(&fixture.0, &missing_managed, false);
    assert!(managed.is_file());
    remove_managed_import_if_unused(&fixture.0, &managed, false);
    assert!(!managed.exists());
}
