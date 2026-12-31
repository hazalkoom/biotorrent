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

// Earlier versions wrote these entries even after the binary was renamed to biotorrent.
const OLD_HANDLER: &str = "[Desktop Entry]\n\
    Type=Application\n\
    Name=Rustorrent\n\
    Comment=HTTP/HTTPS and BitTorrent download manager\n\
    Exec=\"/opt/old location/biotorrent\" %U\n\
    Terminal=false\n\
    Categories=Network;FileTransfer;P2P;\n\
    MimeType=application/x-bittorrent;x-scheme-handler/magnet;\n";
const OLD_AUTOSTART: &str = "[Desktop Entry]\n\
    Type=Application\n\
    Name=Rustorrent\n\
    Exec=\"/opt/v1/rustorrent\"\n\
    Terminal=false\n\
    X-GNOME-Autostart-enabled=true\n";

#[test]
fn linux_desktop_entry_install_upgrade_and_autostart_toggle() {
    let dir = temp_os_dir("linux_handlers");
    let apps_dir = dir.join("applications");
    let autostart_dir = dir.join("autostart");
    let exe = Path::new("/opt/v2/biotorrent");
    let old_handler = apps_dir.join("rustorrent.desktop");
    let old_autostart = autostart_dir.join("rustorrent.desktop");
    std::fs::create_dir_all(&apps_dir).expect("applications");
    std::fs::create_dir_all(&autostart_dir).expect("autostart");
    std::fs::write(&old_handler, OLD_HANDLER).expect("old handler");
    std::fs::write(&old_autostart, OLD_AUTOSTART).expect("old autostart");

    let installed = install_linux_desktop_entry(&apps_dir, exe).expect("upgrade handler");
    assert_eq!(installed, apps_dir.join("biotorrent.desktop"));
    let entry = std::fs::read_to_string(&installed).expect("read handler");
    assert!(entry.lines().any(|line| line == "Name=BioTorrent"));
    assert!(entry.contains("Exec=\"/opt/v2/biotorrent\" %U"));
    assert!(!old_handler.exists());
    assert!(old_autostart.exists());

    install_linux_desktop_entry(&apps_dir, Path::new("/opt/v3/biotorrent")).expect("update");
    let updated = std::fs::read_to_string(&installed).expect("read updated handler");
    assert!(updated.contains("/opt/v3/biotorrent"));
    assert!(!updated.contains("/opt/v2/biotorrent"));

    set_linux_autostart(&autostart_dir, exe, true).expect("enable");
    let autostart_file = autostart_dir.join("biotorrent.desktop");
    let entry = std::fs::read_to_string(&autostart_file).expect("read autostart");
    assert!(entry.lines().any(|line| line == "Name=BioTorrent"));
    assert!(
        entry
            .lines()
            .any(|line| line == "Exec=\"/opt/v2/biotorrent\"")
    );
    assert!(!old_autostart.exists());

    set_linux_autostart(&autostart_dir, exe, false).expect("disable");
    assert!(!autostart_file.exists());
    assert!(installed.exists());
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[test]
fn old_packaged_launcher_is_upgraded_in_place() {
    let dir = temp_os_dir("old_package");
    std::fs::create_dir_all(&dir).expect("applications");
    let target = dir.join("biotorrent.desktop");
    let old = OLD_HANDLER.replace(
        "\"/opt/old location/biotorrent\"",
        "/home/dev/.local/bin/biotorrent",
    );
    std::fs::write(&target, old).expect("old package");
    install_linux_desktop_entry(&dir, Path::new("/opt/biotorrent")).expect("update");
    let entry = std::fs::read_to_string(&target).expect("updated handler");
    assert!(entry.contains("Name=BioTorrent\n"));
    assert!(entry.contains("Exec=\"/opt/biotorrent\" %U"));
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[test]
fn disabling_autostart_removes_a_legacy_entry_without_enabling_it_first() {
    let dir = temp_os_dir("disable_old");
    let exe = Path::new("/opt/new/biotorrent");
    set_linux_autostart(&dir, exe, false).expect("already disabled");
    assert!(!dir.exists());
    std::fs::create_dir_all(&dir).expect("autostart");
    let legacy = dir.join("rustorrent.desktop");
    std::fs::write(&legacy, OLD_AUTOSTART).expect("old autostart");
    set_linux_autostart(&dir, exe, false).expect("disable legacy autostart");
    assert!(!legacy.exists());
    assert!(!dir.join("biotorrent.desktop").exists());
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[test]
fn linux_upgrade_preserves_unrelated_entries_and_customizations() {
    let dir = temp_os_dir("customized");
    std::fs::create_dir_all(&dir).expect("test directory");
    let exe = Path::new("/opt/biotorrent");
    let legacy = dir.join("rustorrent.desktop");
    let custom = format!("{OLD_HANDLER}Hidden=true\n");
    std::fs::write(&legacy, &custom).expect("custom handler");
    install_linux_desktop_entry(&dir, exe).expect("install");
    assert_eq!(
        std::fs::read_to_string(&legacy).expect("custom entry"),
        custom
    );

    let login = dir.join("autostart");
    std::fs::create_dir(&login).expect("autostart directory");
    let legacy = login.join("rustorrent.desktop");
    let unrelated = "[Desktop Entry]\nName=Other App\nExec=other\n";
    std::fs::write(&legacy, unrelated).expect("unrelated entry");
    set_linux_autostart(&login, exe, true).expect("enable");
    set_linux_autostart(&login, exe, false).expect("disable");
    assert_eq!(
        std::fs::read_to_string(&legacy).expect("other entry"),
        unrelated
    );
    let current = login.join("biotorrent.desktop");
    std::fs::write(&current, unrelated).expect("unrelated entry");
    assert!(set_linux_autostart(&login, exe, true).is_err());
    assert!(set_linux_autostart(&login, exe, false).is_err());
    assert_eq!(
        std::fs::read_to_string(current).expect("other entry"),
        unrelated
    );
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[cfg(unix)]
#[test]
fn linux_upgrade_leaves_symlinks_and_their_targets_alone() {
    let dir = temp_os_dir("linked");
    std::fs::create_dir_all(&dir).expect("test directory");
    let other = dir.join("other.desktop");
    let legacy = dir.join("rustorrent.desktop");
    let current = dir.join("biotorrent.desktop");
    std::fs::write(&other, OLD_HANDLER).expect("original entry");
    std::os::unix::fs::symlink(&other, &legacy).expect("linked legacy entry");
    std::os::unix::fs::symlink(&other, &current).expect("linked current entry");
    let exe = Path::new("/opt/biotorrent");
    assert!(install_linux_desktop_entry(&dir, exe).is_err());
    assert!(current.is_symlink());
    std::fs::remove_file(current).expect("remove fixture link");
    install_linux_desktop_entry(&dir, exe).expect("install");
    assert!(legacy.is_symlink());
    assert_eq!(
        std::fs::read_to_string(&other).expect("linked file"),
        OLD_HANDLER
    );
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[test]
fn linux_upgrade_preserves_a_custom_executable_command() {
    let dir = temp_os_dir("custom_executable");
    std::fs::create_dir_all(&dir).expect("applications");
    let customized = OLD_HANDLER.replace(
        "/opt/old location/biotorrent",
        "/home/dev/bin/biotorrent-wrapper",
    );
    let legacy = dir.join("rustorrent.desktop");
    std::fs::write(&legacy, &customized).expect("custom launcher");
    let installed = install_linux_desktop_entry(&dir, Path::new("/opt/biotorrent"))
        .expect("install current launcher");
    assert_eq!(
        std::fs::read_to_string(legacy).expect("preserved legacy command"),
        customized
    );
    std::fs::write(&installed, &customized).expect("custom current launcher");
    assert!(install_linux_desktop_entry(&dir, Path::new("/opt/biotorrent")).is_err());
    assert_eq!(
        std::fs::read_to_string(installed).expect("preserved current command"),
        customized
    );
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[test]
fn failed_linux_upgrade_preserves_the_working_legacy_entry() {
    let dir = temp_os_dir("failed_upgrade");
    std::fs::create_dir_all(dir.join("biotorrent.desktop")).expect("block destination");
    let legacy = dir.join("rustorrent.desktop");
    std::fs::write(&legacy, OLD_HANDLER).expect("old handler");
    assert!(install_linux_desktop_entry(&dir, Path::new("/opt/biotorrent")).is_err());
    assert_eq!(
        std::fs::read_to_string(&legacy).expect("old entry"),
        OLD_HANDLER
    );
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[test]
fn windows_reg_script_registers_torrent_and_magnet_under_hkcu() {
    let reg = render_windows_reg_file(Path::new(r"C:\Users\Dev\Bio Torrent\biotorrent.exe"));
    assert!(reg.starts_with("Windows Registry Editor Version 5.00"));
    assert!(reg.contains(
        "[HKEY_CURRENT_USER\\Software\\Classes\\.torrent]\r\n@=\"BioTorrent.TorrentFile\""
    ));
    assert!(!reg.contains("Rustorrent.Torrent"));
    let command = r#"@="\"C:\\Users\\Dev\\Bio Torrent\\biotorrent.exe\" \"%1\"""#;
    for handler in ["BioTorrent.TorrentFile", "magnet"] {
        let key = format!(r"[HKEY_CURRENT_USER\Software\Classes\{handler}\shell\open\command]");
        assert!(reg.contains(&format!("{key}\r\n{command}\r\n")));
    }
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
