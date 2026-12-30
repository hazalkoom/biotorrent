//! Isolated OS integration smoke tests (no modifications to real `$HOME` or Windows registry).

use std::path::{Path, PathBuf};

use rustorrent::adapters::InMemoryStore;
use rustorrent::adapters::os::{
    LaunchIntent, install_linux_desktop_entry, parse_launch_intent, render_windows_reg_file,
    set_linux_autostart,
};
use rustorrent::adapters::persistence::SqliteStore;
use rustorrent::application::AppService;
use rustorrent::domain::DownloadKind;
use rustorrent::ui::gui::DesktopApp;

fn temp_os_dir(label: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    std::env::temp_dir().join(format!("rustorrent_os_{label}_{nanos}"))
}

#[test]
fn linux_desktop_entry_install_upgrade_and_autostart_toggle() {
    let dir = temp_os_dir("linux_handlers");
    let apps_dir = dir.join("applications");
    let autostart_dir = dir.join("autostart");

    // Install v1
    let installed = install_linux_desktop_entry(&apps_dir, Path::new("/opt/v1/rustorrent"))
        .expect("install v1");
    let v1 = std::fs::read_to_string(&installed).expect("read v1");
    assert!(v1.contains("/opt/v1/rustorrent"));

    // Upgrade v2 (overwrites .desktop cleanly)
    install_linux_desktop_entry(&apps_dir, Path::new("/opt/v2/rustorrent")).expect("upgrade v2");
    let v2 = std::fs::read_to_string(&installed).expect("read v2");
    assert!(v2.contains("/opt/v2/rustorrent"));
    assert!(!v2.contains("/opt/v1/rustorrent"));

    // Enable & disable autostart
    set_linux_autostart(&autostart_dir, Path::new("/opt/v2/rustorrent"), true).expect("enable");
    let autostart_file = autostart_dir.join("rustorrent.desktop");
    assert!(autostart_file.exists());

    set_linux_autostart(&autostart_dir, Path::new("/opt/v2/rustorrent"), false).expect("disable");
    assert!(!autostart_file.exists());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn windows_reg_script_registers_torrent_and_magnet_under_hkcu() {
    let reg = render_windows_reg_file(Path::new(r"C:\Users\Dev\rustorrent\rustorrent.exe"));
    assert!(reg.starts_with("Windows Registry Editor Version 5.00"));
    assert!(reg.contains(r"[HKEY_CURRENT_USER\Software\Classes\.torrent]"));
    assert!(reg.contains(r"[HKEY_CURRENT_USER\Software\Classes\magnet]"));
    assert!(reg.contains(r"C:\\Users\\Dev\\rustorrent\\rustorrent.exe"));
}

#[test]
fn file_uri_launch_opens_the_local_preview_without_starting_a_transfer() {
    let dir = temp_os_dir("file_uri");
    std::fs::create_dir_all(&dir).expect("create temporary directory");
    let file = dir.join("My Test #1.torrent");
    std::fs::write(
        &file,
        b"d4:infod6:lengthi1e4:name8:demo.txt12:piece lengthi16384e6:pieces20:01234567890123456789ee",
    )
    .expect("write synthetic torrent");

    let uri = url::Url::from_file_path(&file).expect("absolute file path");
    let Some(LaunchIntent::OpenTorrentFile(path)) = parse_launch_intent(uri.as_str()) else {
        panic!("expected a local torrent launch");
    };
    let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
    app.open_torrent_preview(&path);
    let snapshot = app.snapshot();
    app.shutdown();
    std::fs::remove_dir_all(&dir).expect("remove temporary torrent");

    let preview = snapshot.pending_torrent.expect("file preview");
    assert_eq!(Path::new(&preview.path), file);
    assert_eq!(preview.name, "demo.txt");
    assert!(snapshot.downloads.is_empty());
}

#[test]
fn launch_intent_registers_magnet_torrent_and_http_into_sqlite_store() {
    let dir = temp_os_dir("intent_db");
    let db_path = dir.join("rustorrent.db");

    let inputs = [
        "https://example.com/archive.tar.gz",
        "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=Sample",
        "/tmp/distro.torrent",
    ];

    {
        let store = SqliteStore::open(&db_path).expect("open db");
        let mut service = AppService::new(store);
        for raw in inputs {
            match parse_launch_intent(raw).expect("valid intent") {
                LaunchIntent::OpenHttpUrl(u) => {
                    service.add_http_download(&u, None).expect("http");
                }
                LaunchIntent::OpenMagnet(m) => {
                    service.add_magnet_download(&m).expect("magnet");
                }
                LaunchIntent::OpenTorrentFile(p) => {
                    service.add_torrent_file_download(&p).expect("torrent");
                }
            }
        }
        assert_eq!(service.list_downloads().len(), 3);
    }

    {
        let store = SqliteStore::open(&db_path).expect("reopen db");
        let service = AppService::new(store);
        assert_eq!(service.list_downloads().len(), 3);
        assert_eq!(service.list_downloads()[0].kind(), DownloadKind::Http);
        assert_eq!(service.list_downloads()[1].kind(), DownloadKind::Torrent);
        assert_eq!(service.list_downloads()[2].kind(), DownloadKind::Torrent);
    }

    let _ = std::fs::remove_dir_all(&dir);
}
