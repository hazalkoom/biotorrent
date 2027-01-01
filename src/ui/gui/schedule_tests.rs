#![cfg(test)]

use std::path::Path;

use jiff::ZonedDateTime;

use super::policies::effective_limits;
use super::{
    AppService, Arc, ControlFlow, DesktopApp, DesktopCommand, DownloadKind, DownloadStatus,
    DownloadStore, HandoffCommand, Instant, LaunchIntent, RateLimit, SCHEDULE_PAUSE_MESSAGE,
    ScheduleAction, TransferEvent, UiPreferences, schedule_time, watch,
};
use crate::adapters::InMemoryStore;
use crate::adapters::persistence::SqliteStore;
use crate::domain::TransferProgress;
use crate::domain::schedule::{ALL_WEEKDAYS, LocalTime, ScheduleRule, Weekday};

const LIMITED: ScheduleAction = ScheduleAction::Limited {
    download_bps: Some(500_000),
    upload_bps: Some(200_000),
};

fn hour(h: u8) -> LocalTime {
    LocalTime::new(h, 0).expect("valid hour")
}

fn rule(start: u8, end: u8, action: ScheduleAction) -> ScheduleRule {
    ScheduleRule {
        id: 0,
        name: String::from("Test window"),
        enabled: true,
        weekdays_mask: ALL_WEEKDAYS,
        start: hour(start),
        end: hour(end),
        action,
    }
}

fn configured_service<S: DownloadStore>(store: S) -> AppService<S> {
    let mut service = AppService::new(store);
    assert!(service.set_ui_preferences(UiPreferences {
        download_limit_bps: Some(2_000_000),
        upload_limit_bps: Some(800_000),
        ..UiPreferences::default()
    }));
    service.add_schedule(rule(9, 12, LIMITED));
    service
}

#[test]
fn torrent_rate_floor_blocks_queued_and_manual_starts_after_restart() {
    let dir = std::env::temp_dir().join(format!("biotorrent-rates-{}", std::process::id()));
    std::fs::create_dir(&dir).expect("isolated directory");
    let path = dir.join("settings.db");
    let id = {
        let mut service = AppService::new(SqliteStore::open(&path).expect("open"));
        assert!(service.set_ui_preferences(UiPreferences {
            download_limit_bps: Some(1),
            ..UiPreferences::default()
        }));
        service
            .add_torrent_file_download(Path::new("fixture.torrent"))
            .expect("torrent")
    };
    let mut app = DesktopApp::new(AppService::new(SqliteStore::open(&path).expect("reopen")));
    app.runtime = None;
    app.start_next_queued();
    assert_eq!(app.snapshot().counts.paused, 1);
    assert!(
        app.last_error
            .as_deref()
            .is_some_and(|e| e.contains("download") && e.contains("16 KiB/s"))
    );
    app.last_error = None;
    app.start_task(id);
    assert!(app.last_error.is_some());
    app.handle_ipc_json(r#"{"cmd":"resume_all"}"#);
    assert_eq!(app.snapshot().counts.paused, 1);
    assert_eq!(app.snapshot().rate_limit_bps, Some(1));
    assert!(!app.has_active_transfers());
    assert!(
        app.last_error
            .as_deref()
            .is_some_and(|e| e.contains("16 KiB/s"))
    );
    drop(app);
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[test]
fn torrent_rate_floor_cancels_a_deferred_resume_when_a_limit_drops() {
    let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
    let id = app
        .service
        .add_torrent_file_download(Path::new("fixture.torrent"))
        .expect("torrent");
    app.service.pause_download(id).expect("paused");
    app.pending_manual_starts.insert(id);
    app.set_global_rate_limit(RateLimit::bytes_per_sec(1));
    assert!(app.pending_manual_starts.is_empty());
    assert!(
        app.last_error
            .as_deref()
            .is_some_and(|e| e.contains("16 KiB/s"))
    );
    app.set_global_rate_limit(RateLimit::unlimited());
    assert_eq!(app.snapshot().counts.paused, 1);
}

#[test]
fn torrent_rate_floor_refreshes_the_schedule_before_filling_the_last_slot() {
    let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
    // Keep the worker unpolled so the test never opens a socket or a file.
    app.runtime = Some(
        tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime"),
    );
    assert!(app.service.set_max_concurrent(1));
    let torrent = app
        .service
        .add_torrent_file_download(Path::new("fixture.torrent"))
        .expect("torrent");
    let http = app
        .service
        .add_http_download("http://127.0.0.1/file", None)
        .expect("http");
    let cap = ScheduleAction::Limited {
        download_bps: Some(12_288),
        upload_bps: None,
    };
    app.service.add_schedule(rule(0, 12, cap));
    app.service.add_schedule(rule(12, 0, cap));

    app.start_next_queued();
    assert_eq!(app.snapshot().counts.paused, 1);
    assert!(!app.active_cancels.contains_key(&torrent));
    assert!(app.active_cancels.contains_key(&http));
    assert_eq!(app.snapshot().rate_limit_bps, Some(12_288));
    assert!(
        app.last_error
            .as_deref()
            .is_some_and(|e| e.contains("16 KiB/s"))
    );
}

#[test]
fn torrent_rate_floor_does_not_let_an_unlimited_schedule_mask_a_saved_cap() {
    let mut app = DesktopApp::new(all_day_service(ScheduleAction::Limited {
        download_bps: Some(0),
        upload_bps: Some(0),
    }));
    app.set_global_rate_limit(RateLimit::bytes_per_sec(12_288));
    assert_eq!(app.snapshot().rate_limit_bps, Some(12_288));
    app.set_global_rate_limit(RateLimit::unlimited());
    assert_eq!(app.snapshot().rate_limit_bps, None);
    assert_eq!(app.snapshot().upload_limit_bps, None);
}

#[test]
fn torrent_rate_floor_cancels_before_publishing_blocked_controls() {
    use std::task::{Context, Wake, Waker};

    // Observe the cancellation flag at the instant the worker is notified.
    struct CheckCancellation(watch::Receiver<bool>);
    impl Wake for CheckCancellation {
        fn wake(self: Arc<Self>) {
            assert!(
                *self.0.borrow(),
                "blocked limits arrived before cancellation"
            );
        }
    }

    let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
    let id = app
        .service
        .add_torrent_file_download(Path::new("fixture.torrent"))
        .expect("torrent");
    app.service.start_download(id).expect("start");
    let (tx, cancel) = watch::channel(false);
    app.active_cancels.insert(id, tx);
    let mut controls = app.torrent_controls.subscribe();
    let mut changed = std::pin::pin!(controls.changed());
    let waker = Waker::from(Arc::new(CheckCancellation(cancel)));
    let mut cx = Context::from_waker(&waker);
    assert!(changed.as_mut().poll(&mut cx).is_pending());
    app.set_global_rate_limit(RateLimit::bytes_per_sec(1));
    assert!(changed.as_mut().poll(&mut cx).is_ready());
    assert_eq!(app.torrent_controls.borrow().down, Some(1));
}

#[test]
fn torrent_rate_floor_pauses_checking_on_schedule_and_preserves_http() {
    let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
    let torrent = app
        .service
        .add_torrent_file_download(Path::new("fixture.torrent"))
        .expect("torrent");
    let http = app
        .service
        .add_http_download("http://127.0.0.1/file", None)
        .expect("http");
    app.service.start_download(torrent).expect("start");
    app.service.start_download(http).expect("start");
    assert!(
        app.service
            .apply_transfer_event(&TransferEvent::Progress(TransferProgress {
                id: torrent,
                bytes_done: 0,
                bytes_total: Some(16_384),
                speed_bytes_per_sec: 0,
                downloaded_delta: 0,
                is_checking: true,
            }))
    );
    let (tx, torrent_cancel) = watch::channel(false);
    app.active_cancels.insert(torrent, tx);
    let (tx, http_cancel) = watch::channel(false);
    app.active_cancels.insert(http, tx);
    app.set_global_rate_limit(RateLimit::bytes_per_sec(65_536));
    app.service.add_schedule(rule(
        9,
        12,
        ScheduleAction::Limited {
            download_bps: Some(16_383),
            upload_bps: None,
        },
    ));
    app.enforce_schedule_at(Weekday::Mon, hour(10));
    assert!(*torrent_cancel.borrow());
    assert!(!*http_cancel.borrow());
    assert_eq!(app.snapshot().counts.paused, 1);
    assert_eq!(*app.rate_limit_tx.borrow(), Some(16_383));
    assert!(
        app.last_error
            .as_deref()
            .is_some_and(|e| e.contains("16 KiB/s"))
    );
    app.enforce_schedule_at(Weekday::Mon, hour(12));
    assert_eq!(*app.rate_limit_tx.borrow(), Some(65_536));
    assert_eq!(app.snapshot().counts.paused, 1);
}

#[test]
fn global_download_limit_treats_zero_in_restored_preferences_as_unlimited() {
    for (down, up) in [(0, 0), (0, 16_384), (1, 0), (u64::MAX, u64::MAX)] {
        let prefs = UiPreferences {
            download_limit_bps: Some(down),
            upload_limit_bps: Some(up),
            ..UiPreferences::default()
        };
        let expected = ((down > 0).then_some(down), (up > 0).then_some(up));
        assert_eq!(effective_limits(&prefs, ScheduleAction::Allow), expected);
        assert_eq!(effective_limits(&prefs, ScheduleAction::Pause), expected);
    }
}

#[test]
fn global_download_limit_splits_the_stricter_cap_and_keeps_uploads_independent() {
    let mut app = DesktopApp::new(configured_service(InMemoryStore::new()));
    for name in ["one", "two"] {
        let id = app
            .service
            .add_http_download(&format!("http://127.0.0.1/{name}"), None)
            .expect("add");
        app.service.start_download(id).expect("start");
        app.active_cancels.insert(id, watch::channel(false).0);
    }
    app.enforce_schedule_at(Weekday::Mon, hour(10));
    assert_eq!(*app.rate_limit_tx.borrow(), Some(250_000));
    assert_eq!(app.snapshot().rate_limit_bps, Some(500_000));
    assert_eq!(app.snapshot().upload_limit_bps, Some(200_000));
    assert_eq!(
        app.service.ui_preferences().download_limit_bps,
        Some(2_000_000)
    );

    app.enforce_schedule_at(Weekday::Mon, hour(14));
    assert_eq!(*app.rate_limit_tx.borrow(), Some(1_000_000));
    assert_eq!(app.snapshot().upload_limit_bps, Some(800_000));
    app.set_global_rate_limit(RateLimit::bytes_per_sec(1));
    assert_eq!(*app.rate_limit_tx.borrow(), Some(1));
    app.set_global_rate_limit(RateLimit::unlimited());
    assert_eq!(*app.rate_limit_tx.borrow(), None);
    app.service.add_schedule(rule(
        14,
        15,
        ScheduleAction::Limited {
            download_bps: Some(0),
            upload_bps: None,
        },
    ));
    app.enforce_schedule_at(Weekday::Mon, hour(14));
    assert_eq!(*app.rate_limit_tx.borrow(), None);
}

#[test]
fn unrelated_edits_during_a_limit_preserve_user_rates_across_restart() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("biotorrent-schedule-{nanos}"));
    std::fs::create_dir(&dir).expect("create isolated directory");
    let path = dir.join("settings.db");
    let mut app = DesktopApp::new(configured_service(SqliteStore::open(&path).expect("open")));
    app.enforce_schedule_at(Weekday::Mon, hour(10));
    app.toggle_theme();
    app.handle_ipc_json(r#"{"cmd":"set_save_dir","path":"custom"}"#);
    app.handle_ipc_json(r#"{"cmd":"set_auto_fetch_artwork","enabled":false}"#);
    assert_eq!(app.snapshot().rate_limit_bps, Some(500_000));
    drop(app);

    let mut app = DesktopApp::new(AppService::new(SqliteStore::open(&path).expect("reopen")));
    app.enforce_schedule_at(Weekday::Mon, hour(12));
    let state = app.snapshot();
    drop(app);
    std::fs::remove_dir_all(dir).expect("remove isolated directory");
    assert_eq!(state.theme, "light");
    assert_eq!(state.save_dir, "custom");
    assert!(!state.auto_fetch_artwork);
    assert_eq!(state.rate_limit_bps, Some(2_000_000));
    assert_eq!(state.upload_limit_bps, Some(800_000));
}

#[test]
fn rate_edits_keep_the_stricter_cap_without_overwriting_the_other_direction() {
    let mut app = DesktopApp::new(configured_service(InMemoryStore::new()));
    app.enforce_schedule_at(Weekday::Mon, hour(10));
    app.set_global_rate_limit(RateLimit::bytes_per_sec(3_000_000));
    assert_eq!(*app.rate_limit_tx.borrow(), Some(500_000));
    assert_eq!(app.service.ui_preferences().upload_limit_bps, Some(800_000));
    app.set_global_upload_limit(RateLimit::unlimited());
    assert_eq!(app.torrent_controls.borrow().up, Some(200_000));
    assert_eq!(
        app.service.ui_preferences().download_limit_bps,
        Some(3_000_000)
    );
    app.set_global_rate_limit(RateLimit::bytes_per_sec(50_000));
    assert_eq!(*app.rate_limit_tx.borrow(), Some(50_000));
    app.enforce_schedule_at(Weekday::Mon, hour(12));
    assert_eq!(*app.rate_limit_tx.borrow(), Some(50_000));
    assert_eq!(app.torrent_controls.borrow().up, None);
}

#[test]
fn pause_between_limited_and_allow_restores_the_user_limits() {
    let mut app = DesktopApp::new(configured_service(InMemoryStore::new()));
    app.service
        .add_schedule(rule(12, 14, ScheduleAction::Pause));
    app.enforce_schedule_at(Weekday::Mon, hour(11));
    app.enforce_schedule_at(Weekday::Mon, hour(12));
    app.enforce_schedule_at(Weekday::Mon, hour(14));
    assert_eq!(*app.rate_limit_tx.borrow(), Some(2_000_000));
    assert_eq!(app.torrent_controls.borrow().up, Some(800_000));
}

#[test]
fn lifecycle_schedule_cancels_mixed_workers_and_restores_edits_made_while_limited() {
    let (mut app, torrent, http, _) = super::tests::mixed_rate_fixture();
    app.set_global_rate_limit(RateLimit::bytes_per_sec(2_000_000));
    app.set_global_upload_limit(RateLimit::bytes_per_sec(800_000));
    app.start_task(torrent);
    app.start_task(http);
    let torrent_cancel = app.active_cancels[&torrent].subscribe();
    let http_cancel = app.active_cancels[&http].subscribe();
    // Install rules after starting so the host's wall clock cannot select the window.
    app.service.add_schedule(rule(9, 12, LIMITED));
    app.service
        .add_schedule(rule(12, 14, ScheduleAction::Pause));
    app.enforce_schedule_at(Weekday::Mon, hour(8));
    assert_eq!(*app.rate_limit_tx.borrow(), Some(1_000_000));
    assert_eq!(app.torrent_controls.borrow().down, Some(1_000_000));
    assert_eq!(app.torrent_controls.borrow().up, Some(800_000));

    app.enforce_schedule_at(Weekday::Mon, hour(9));
    assert_eq!(*app.rate_limit_tx.borrow(), Some(250_000));
    assert_eq!(app.torrent_controls.borrow().down, Some(250_000));
    assert_eq!(app.torrent_controls.borrow().up, Some(200_000));
    app.set_global_rate_limit(RateLimit::bytes_per_sec(1_200_000));
    app.set_global_upload_limit(RateLimit::bytes_per_sec(400_000));
    assert_eq!(app.snapshot().rate_limit_bps, Some(500_000));
    assert_eq!(app.snapshot().upload_limit_bps, Some(200_000));
    assert!(!*torrent_cancel.borrow() && !*http_cancel.borrow());

    app.enforce_schedule_at(Weekday::Mon, hour(12));
    assert!(*torrent_cancel.borrow() && *http_cancel.borrow());
    assert_eq!(app.snapshot().counts.paused, 3);
    assert_eq!(app.status_message.as_deref(), Some(SCHEDULE_PAUSE_MESSAGE));
    app.enforce_schedule_at(Weekday::Mon, hour(14));
    assert_eq!(app.status_message, None);
    assert_eq!(app.snapshot().counts.paused, 3);
    assert_eq!(*app.rate_limit_tx.borrow(), Some(1_200_000));
    assert_eq!(app.torrent_controls.borrow().down, Some(1_200_000));
    assert_eq!(app.torrent_controls.borrow().up, Some(400_000));
}

#[test]
fn removing_the_final_rule_immediately_restores_both_limits() {
    let mut app = DesktopApp::new(configured_service(InMemoryStore::new()));
    app.enforce_schedule_at(Weekday::Mon, hour(10));
    let id = app.service.schedules()[0].id;
    app.apply_command(DesktopCommand::RemoveSchedule { id });
    assert!(app.service.schedules().is_empty());
    assert_eq!(*app.rate_limit_tx.borrow(), Some(2_000_000));
    assert_eq!(app.torrent_controls.borrow().up, Some(800_000));
}

fn all_day_service(action: ScheduleAction) -> AppService<InMemoryStore> {
    // Two half-open windows cover every minute, independent of the host clock.
    let mut service = AppService::new(InMemoryStore::new());
    service.add_schedule(rule(0, 12, action));
    service.add_schedule(rule(12, 0, action));
    service
}

#[test]
fn handoff_respects_schedule_and_vpn_before_starting() {
    let mut app = DesktopApp::new(all_day_service(ScheduleAction::Pause));
    app.auto_fetch_artwork = false;
    let http = LaunchIntent::OpenHttpUrl("http://127.0.0.1:1/held.bin".into());
    let response = app.handle_handoff(HandoffCommand::Open(http.clone()));
    assert!(response.ok);
    assert_eq!(app.snapshot().counts.queued, 1);
    assert_eq!(app.status_message.as_deref(), Some(SCHEDULE_PAUSE_MESSAGE));
    assert!(!app.has_active_transfers());

    app.apply_network_policy(true, "missing-test-interface".into(), None, true);
    for id in [1, 2] {
        app.apply_command(DesktopCommand::ToggleSchedule { id });
    }
    assert!(app.handle_handoff(HandoffCommand::Open(http)).ok);
    assert_eq!(app.snapshot().counts.queued, 2);
    assert!(
        app.last_error
            .as_deref()
            .is_some_and(|e| e.contains("missing-test-interface"))
    );
    assert!(!app.has_active_transfers());
}

#[test]
fn resume_all_keeps_paused_tasks_on_hold_during_schedule_or_vpn_block() {
    let mut app = DesktopApp::new(all_day_service(ScheduleAction::Pause));
    let id = app
        .service
        .add_download("held", DownloadKind::Http)
        .expect("add");
    app.service.pause_download(id).expect("pause");
    app.resume_all_paused();
    assert_eq!(app.snapshot().counts.paused, 1);
    assert_eq!(app.status_message.as_deref(), Some(SCHEDULE_PAUSE_MESSAGE));

    for id in [1, 2] {
        app.apply_command(DesktopCommand::ToggleSchedule { id });
    }
    app.apply_network_policy(true, "missing-test-interface".into(), None, true);
    app.handle_ipc_json(r#"{"cmd":"resume_all"}"#);
    assert_eq!(app.snapshot().counts.paused, 1);
    assert!(
        app.last_error
            .as_deref()
            .is_some_and(|e| e.contains("missing-test-interface"))
    );
}

#[test]
fn startup_and_edits_apply_local_rules_without_waiting_for_a_tick() {
    let mut app = DesktopApp::new(all_day_service(LIMITED));
    assert_eq!(*app.rate_limit_tx.borrow(), Some(500_000));
    assert_eq!(app.torrent_controls.borrow().up, Some(200_000));
    for id in [1, 2] {
        app.apply_command(DesktopCommand::ToggleSchedule { id });
    }
    assert_eq!(*app.rate_limit_tx.borrow(), None);
    assert_eq!(app.torrent_controls.borrow().up, None);
    assert_eq!(app.event_loop_control_flow(), ControlFlow::Wait);
    for id in [1, 2] {
        app.apply_command(DesktopCommand::ToggleSchedule { id });
    }
    assert_eq!(*app.rate_limit_tx.borrow(), Some(500_000));
}

#[test]
fn adding_and_removing_the_first_preset_controls_idle_wakeups() {
    let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
    app.handle_ipc_json(r#"{"cmd":"add_schedule_preset","preset":"work_hours"}"#);
    assert_eq!(app.service.schedules().len(), 1);
    assert!(matches!(
        app.event_loop_control_flow(),
        ControlFlow::WaitUntil(_)
    ));
    app.handle_ipc_json(r#"{"cmd":"remove_schedule","id":1}"#);
    assert_eq!(app.event_loop_control_flow(), ControlFlow::Wait);
    assert_eq!(*app.rate_limit_tx.borrow(), None);
}

#[test]
fn invalid_schedule_edits_report_an_error_without_changing_active_limits() {
    let mut app = DesktopApp::new(all_day_service(LIMITED));
    for command in [
        r#"{"cmd":"add_schedule_preset","preset":"unknown"}"#,
        r#"{"cmd":"toggle_schedule","id":999}"#,
        r#"{"cmd":"remove_schedule","id":999}"#,
    ] {
        app.handle_ipc_json(command);
        assert!(app.snapshot().last_error.is_some(), "{command}");
        assert_eq!(app.service.schedules().len(), 2);
        assert_eq!(*app.rate_limit_tx.borrow(), Some(500_000));
        assert_eq!(app.torrent_controls.borrow().up, Some(200_000));
    }
}

#[test]
fn idle_controller_wakes_to_follow_enabled_rules() {
    let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
    assert_eq!(app.event_loop_control_flow(), ControlFlow::Wait);
    app.service.add_schedule(rule(0, 12, LIMITED));
    app.service.add_schedule(rule(12, 0, LIMITED));
    let due = Instant::now();
    app.next_schedule_check = Some(due);
    assert_eq!(app.event_loop_control_flow(), ControlFlow::WaitUntil(due));
    assert!(app.tick_background());
    assert_eq!(*app.rate_limit_tx.borrow(), Some(500_000));
    assert_eq!(app.torrent_controls.borrow().up, Some(200_000));
    assert!(!app.has_active_transfers());
    assert!(app.next_schedule_check.is_some_and(|next| next > due));
    assert!(!app.tick_background());
}

#[test]
fn schedule_clock_uses_the_local_weekday_and_minute_across_offset_changes() {
    for (timestamp, day, h, m) in [
        ("2026-12-28T00:15:42[+03:00]", Weekday::Mon, 0, 15),
        ("2026-12-27T23:45:59[-08:00]", Weekday::Sun, 23, 45),
        // A repeated wall-clock hour on the same day matches the same rule twice.
        ("2026-11-01T01:30:00[-04:00]", Weekday::Sun, 1, 30),
        ("2026-11-01T01:30:00[-05:00]", Weekday::Sun, 1, 30),
    ] {
        let now = timestamp.parse().expect("valid offset timestamp");
        assert_eq!(
            schedule_time(now),
            Some((day, LocalTime::new(h, m).expect("valid minute")))
        );
    }
}

#[test]
fn schedule_clock_rejects_an_unknown_time_zone() {
    let now = ZonedDateTime::new(jiff::Timestamp::UNIX_EPOCH, jiff::tz::TimeZone::unknown());
    assert_eq!(schedule_time(now), None);
}

#[test]
fn a_manual_start_rechecks_the_window_before_advancing_the_queue() {
    let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
    let id = app
        .service
        .add_http_download("http://127.0.0.1/test", None)
        .expect("queue");
    app.runtime = None;
    app.service.add_schedule(rule(0, 12, ScheduleAction::Pause));
    app.service.add_schedule(rule(12, 0, ScheduleAction::Pause));
    app.apply_command(DesktopCommand::Start { id: id.as_u64() });
    assert_eq!(
        app.service.list_downloads()[0].status(),
        DownloadStatus::Queued
    );
    assert!(!app.has_active_transfers());
    assert!(
        app.status_message
            .as_deref()
            .is_some_and(|s| s.contains("schedule"))
    );
}
