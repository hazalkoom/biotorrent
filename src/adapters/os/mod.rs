//! Operating-system integration adapter (paths, `.torrent`/magnet handlers, autostart).
//!
//! Safety invariant (`AGENTS.md` Section 3):
//! - Merely resolving [`AppPaths`] or opening a UI screen must NEVER write `.desktop` files,
//!   autostart entries, or Windows registry keys.
//! - All OS registration helpers are strictly opt-in and accept explicit target directories so
//!   automated tests never touch the user's real `$HOME` or registry.

use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};

use crate::domain::network::{NetworkInterfaceInfo, is_vpn_interface_name};

/// Standard per-user directories resolved for Linux (XDG) and Windows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppPaths {
    /// Directory for application data (SQLite database, state).
    pub data_dir: PathBuf,
    /// Directory for configuration files.
    pub config_dir: PathBuf,
    /// Path to the primary SQLite database (`rustorrent.db`).
    pub db_path: PathBuf,
    /// Default directory where downloaded files are saved.
    pub default_downloads_dir: PathBuf,
}

impl AppPaths {
    /// Resolves per-user directories from OS environment variables without creating or modifying
    /// any files on disk.
    pub fn resolve() -> Self {
        #[cfg(target_os = "windows")]
        {
            let local_app_data = std::env::var_os("LOCALAPPDATA")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("."));
            let app_data = std::env::var_os("APPDATA")
                .map(PathBuf::from)
                .unwrap_or_else(|| local_app_data.clone());
            let home = std::env::var_os("USERPROFILE")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("."));

            // Keep data_dir/config_dir/db_path under `rustorrent` so existing users' SQLite state
            // is preserved on upgrade; default user-facing downloads go to `Downloads/BioTorrent`.
            let data_dir = local_app_data.join("rustorrent");
            let config_dir = app_data.join("rustorrent");
            let db_path = data_dir.join("rustorrent.db");
            let default_downloads_dir = home.join("Downloads").join("BioTorrent");
            Self {
                data_dir,
                config_dir,
                db_path,
                default_downloads_dir,
            }
        }

        #[cfg(not(target_os = "windows"))]
        {
            let home = std::env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("."));
            let xdg_data = std::env::var_os("XDG_DATA_HOME")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".local").join("share"));
            let xdg_config = std::env::var_os("XDG_CONFIG_HOME")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".config"));

            let data_dir = xdg_data.join("rustorrent");
            let config_dir = xdg_config.join("rustorrent");
            let db_path = data_dir.join("rustorrent.db");
            let default_downloads_dir = home.join("Downloads").join("BioTorrent");
            Self {
                data_dir,
                config_dir,
                db_path,
                default_downloads_dir,
            }
        }
    }

    /// Returns the path to the owner-only credential file for secrets that must not live in
    /// SQLite (Remote API bearer tokens and the optional TMDB token).
    pub fn secrets_file(&self) -> PathBuf {
        self.data_dir.join("secrets.json")
    }

    /// Returns the Linux XDG applications directory (`$XDG_DATA_HOME/applications`).
    pub fn linux_applications_dir() -> PathBuf {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        let xdg_data = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .unwrap_or_else(|| home.join(".local").join("share"));
        xdg_data.join("applications")
    }

    /// Returns the Linux XDG autostart directory (`$XDG_CONFIG_HOME/autostart`).
    pub fn linux_autostart_dir() -> PathBuf {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        let xdg_config = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .unwrap_or_else(|| home.join(".config"));
        xdg_config.join("autostart")
    }
}

/// Download target passed via OS file association or URI handler launch arguments.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum LaunchIntent {
    /// Direct `http://` or `https://` URL.
    OpenHttpUrl(String),
    /// BitTorrent `magnet:?` URI.
    OpenMagnet(String),
    /// Local `.torrent` file path.
    OpenTorrentFile(PathBuf),
}

/// Classifies a single CLI/OS handoff argument into a [`LaunchIntent`], ignoring unknown flags.
/// Local file URIs are decoded once before checking the torrent extension. Native paths are
/// passed through without percent decoding.
pub fn parse_launch_intent(arg: &str) -> Option<LaunchIntent> {
    let trimmed = arg.trim();
    if trimmed.is_empty() || trimmed.starts_with('-') {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        return Some(LaunchIntent::OpenHttpUrl(trimmed.to_string()));
    }
    if lower.starts_with("magnet:?") {
        return Some(LaunchIntent::OpenMagnet(trimmed.to_string()));
    }
    if lower.starts_with("file:") {
        // The URL parser preserves stray percent signs as literal filename bytes.
        // Require complete escapes only for URIs, before decoding the path once.
        if trimmed.split('%').skip(1).any(|suffix| {
            !matches!(suffix.as_bytes(), [a, b, ..] if a.is_ascii_hexdigit() && b.is_ascii_hexdigit())
        }) {
            return None;
        }
        // Desktop %U can supply a URI. Reject remote hosts even on Windows, where
        // converting a file URL to a path would otherwise allow a network share.
        let uri = url::Url::parse(trimmed).ok()?;
        if !lower.starts_with("file:/")
            || uri.has_host()
            || uri.query().is_some()
            || uri.fragment().is_some()
        {
            return None;
        }
        let path = uri.to_file_path().ok()?;
        // The preview stores the path as UTF-8 for use after confirmation.
        if path.to_str()?.contains('\0') || !path.extension()?.eq_ignore_ascii_case("torrent") {
            return None;
        }
        return Some(LaunchIntent::OpenTorrentFile(path));
    }
    if lower.ends_with(".torrent") {
        return Some(LaunchIntent::OpenTorrentFile(PathBuf::from(trimmed)));
    }
    None
}

/// Desktop file ID shared by the Linux installer, MIME defaults and opt-in autostart.
pub const LINUX_DESKTOP_FILE: &str = "biotorrent.desktop";

/// Renders a FreeDesktop `.desktop` entry registering `.torrent` and `magnet:` handlers.
pub fn render_linux_desktop_entry(exec_path: &Path) -> String {
    let exec = exec_path.display();
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=BioTorrent\n\
         Comment=HTTP/HTTPS and BitTorrent download manager\n\
         Exec=\"{exec}\" %U\n\
         Terminal=false\n\
         Categories=Network;FileTransfer;P2P;\n\
         MimeType=application/x-bittorrent;x-scheme-handler/magnet;\n"
    )
}

/// Renders an XDG autostart `.desktop` entry for opt-in Start-with-OS behavior.
pub fn render_linux_autostart_entry(exec_path: &Path) -> String {
    let exec = exec_path.display();
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=BioTorrent\n\
         Exec=\"{exec}\"\n\
         Terminal=false\n\
         X-GNOME-Autostart-enabled=true\n"
    )
}

/// Renders a user-scoped Windows `.reg` file (`HKCU\Software\Classes`) for `.torrent` and
/// `magnet:` URI handling without requiring Administrator privileges.
pub fn render_windows_reg_file(exec_path: &Path) -> String {
    let escaped = exec_path.to_string_lossy().replace('\\', "\\\\");
    format!(
        "Windows Registry Editor Version 5.00\r\n\r\n\
         [HKEY_CURRENT_USER\\Software\\Classes\\.torrent]\r\n\
         @=\"BioTorrent.TorrentFile\"\r\n\r\n\
         [HKEY_CURRENT_USER\\Software\\Classes\\BioTorrent.TorrentFile]\r\n\
         @=\"BitTorrent Metadata File\"\r\n\r\n\
         [HKEY_CURRENT_USER\\Software\\Classes\\BioTorrent.TorrentFile\\shell\\open\\command]\r\n\
         @=\"\\\"{escaped}\\\" \\\"%1\\\"\"\r\n\r\n\
         [HKEY_CURRENT_USER\\Software\\Classes\\magnet]\r\n\
         @=\"URL:Magnet Protocol\"\r\n\
         \"URL Protocol\"=\"\"\r\n\r\n\
         [HKEY_CURRENT_USER\\Software\\Classes\\magnet\\shell\\open\\command]\r\n\
         @=\"\\\"{escaped}\\\" \\\"%1\\\"\"\r\n"
    )
}

/// Installs or updates `biotorrent.desktop` inside `apps_dir`, then retires the old generated launcher.
///
/// # Errors
///
/// Returns an error if the target is unrelated or customized, writing fails or a legacy entry
/// cannot be examined or removed.
pub fn install_linux_desktop_entry(apps_dir: &Path, exec_path: &Path) -> Result<PathBuf, String> {
    update_linux_entry(apps_dir, Some(exec_path), render_linux_desktop_entry)
}

/// Enables or disables BioTorrent at login, including removal of its generated legacy entry.
///
/// # Errors
///
/// Returns an error if the target is unrelated or customized, or a file operation fails.
pub fn set_linux_autostart(
    autostart_dir: &Path,
    exec_path: &Path,
    enabled: bool,
) -> Result<(), String> {
    update_linux_entry(
        autostart_dir,
        enabled.then_some(exec_path),
        render_linux_autostart_entry,
    )?;
    Ok(())
}

fn update_linux_entry(
    dir: &Path,
    exec_path: Option<&Path>,
    render: fn(&Path) -> String,
) -> Result<PathBuf, String> {
    let target = dir.join(LINUX_DESKTOP_FILE);
    let current = linux_entry_state(&target, render)?;
    if current == EntryState::Other {
        return Err(format!(
            "refusing to change unrecognized entry {}",
            target.display()
        ));
    }
    if let Some(exec) = exec_path {
        std::fs::create_dir_all(dir)
            .map_err(|err| format!("failed to create {}: {err}", dir.display()))?;
        std::fs::write(&target, render(exec))
            .map_err(|err| format!("failed to write {}: {err}", target.display()))?;
    } else if current == EntryState::Generated {
        remove_linux_entry(&target)?;
    }

    // Only retire the previous launcher once its replacement was written successfully.
    let legacy = dir.join("rustorrent.desktop");
    if linux_entry_state(&legacy, render)? == EntryState::Generated {
        remove_linux_entry(&legacy)?;
    }
    Ok(target)
}

fn remove_linux_entry(path: &Path) -> Result<(), String> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(format!("failed to remove {}: {err}", path.display())),
    }
}

#[derive(PartialEq, Eq)]
enum EntryState {
    Missing,
    Generated,
    Other,
}

fn linux_entry_state(path: &Path, render: fn(&Path) -> String) -> Result<EntryState, String> {
    // Keep links, special files and customized entries out of the migration.
    const LIMIT: u64 = 8192;
    match std::fs::symlink_metadata(path) {
        Ok(meta) if !meta.is_file() || meta.len() > LIMIT => return Ok(EntryState::Other),
        Ok(_) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(EntryState::Missing),
        Err(err) => return Err(format!("failed to inspect {}: {err}", path.display())),
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(LIMIT + 1).read_to_end(&mut bytes))
        .map_err(|err| format!("failed to read {}: {err}", path.display()))?;
    let Ok(entry) = std::str::from_utf8(&bytes) else {
        return Ok(EntryState::Other);
    };
    // Compare against the generated template using the executable's previous location.
    let Some(command) = entry.lines().find_map(|line| line.strip_prefix("Exec=")) else {
        return Ok(EntryState::Other);
    };
    let exec = command
        .strip_suffix(" %U")
        .unwrap_or(command)
        .trim_matches('"');
    let executable = Path::new(exec)
        .file_name()
        .and_then(std::ffi::OsStr::to_str);
    if !matches!(executable, Some("biotorrent" | "rustorrent"))
        || exec.contains('"')
        || bytes.len() as u64 > LIMIT
    {
        return Ok(EntryState::Other);
    }
    let expected = render(Path::new(exec));
    let legacy = expected.replacen("Name=BioTorrent", "Name=Rustorrent", 1);
    // The first BioTorrent installer rewrote this line without quoting the installed path.
    if entry == expected
        || entry == legacy
        || (exec.ends_with("/.local/bin/biotorrent")
            && entry == legacy.replace(&format!("Exec=\"{exec}\" %U"), &format!("Exec={exec} %U")))
    {
        Ok(EntryState::Generated)
    } else {
        Ok(EntryState::Other)
    }
}

/// Best-effort registration of `desktop_file` as the default handler for `.torrent` files
/// and `magnet:` URIs on Linux XDG desktops (`xdg-mime` + `update-desktop-database`).
pub fn register_linux_mime_defaults(desktop_file: &str) {
    let _ = std::process::Command::new("xdg-mime")
        .args([
            "default",
            desktop_file,
            "application/x-bittorrent",
            "x-scheme-handler/magnet",
        ])
        .status();
    let apps_dir = AppPaths::linux_applications_dir();
    let _ = std::process::Command::new("update-desktop-database")
        .arg(&apps_dir)
        .status();
}

/// Opens the target directory (or parent directory if `path` is a file) in the native OS file
/// manager without blocking the calling UI thread.
///
/// # Errors
///
/// Returns a descriptive error string when `path` does not exist or launching the platform file
/// manager fails.
pub fn open_folder_in_file_manager(path: &Path) -> Result<(), String> {
    if !path.exists() {
        return Err(format!("path does not exist: {}", path.display()));
    }
    let target = if path.is_file() {
        path.parent().unwrap_or(path)
    } else {
        path
    };

    #[cfg(target_os = "linux")]
    let program = "xdg-open";
    #[cfg(target_os = "windows")]
    let program = "explorer";
    #[cfg(target_os = "macos")]
    let program = "open";
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    return Err(String::from(
        "opening folders is not supported on this platform",
    ));

    #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
    {
        std::process::Command::new(program)
            .arg(target)
            .spawn()
            .map(|_| ())
            .map_err(|err| format!("failed to launch {program}: {err}"))
    }
}

/// Parses `netsh interface show interface` output from Windows into structured interface snapshots.
pub fn parse_netsh_interfaces(output: &str) -> Vec<NetworkInterfaceInfo> {
    let mut interfaces = Vec::new();
    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("Admin") || trimmed.starts_with("---") {
            continue;
        }
        let Some((admin, rest)) = split_first_token(trimmed) else {
            continue;
        };
        let Some((state, rest)) = split_first_token(rest) else {
            continue;
        };
        let Some((iface_type, raw_name)) = split_first_token(rest) else {
            continue;
        };
        let name = raw_name.trim();
        if name.is_empty() || iface_type.eq_ignore_ascii_case("loopback") {
            continue;
        }
        let is_up =
            admin.eq_ignore_ascii_case("enabled") && state.eq_ignore_ascii_case("connected");
        interfaces.push(NetworkInterfaceInfo {
            is_vpn_like: is_vpn_interface_name(name),
            name: name.to_owned(),
            is_up,
        });
    }
    interfaces
}

fn split_first_token(input: &str) -> Option<(&str, &str)> {
    let trimmed = input.trim_start();
    let idx = trimmed.find(char::is_whitespace)?;
    Some((&trimmed[..idx], trimmed[idx..].trim_start()))
}

/// Parses macOS `ifconfig -u -l` output into active [`NetworkInterfaceInfo`] items.
pub fn parse_ifconfig_interfaces(output: &str) -> Vec<NetworkInterfaceInfo> {
    output
        .split_whitespace()
        .filter(|name| *name != "lo0" && *name != "lo")
        .map(|name| NetworkInterfaceInfo {
            name: name.to_owned(),
            is_up: true,
            is_vpn_like: is_vpn_interface_name(name),
        })
        .collect()
}

#[cfg(target_os = "linux")]
fn read_linux_sys_interfaces(sys_net: &Path) -> Vec<NetworkInterfaceInfo> {
    let Ok(entries) = std::fs::read_dir(sys_net) else {
        return Vec::new();
    };
    let mut interfaces = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == "lo" {
            continue;
        }
        let dir = entry.path();
        let operstate = std::fs::read_to_string(dir.join("operstate"))
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        let flags_raw = std::fs::read_to_string(dir.join("flags")).unwrap_or_default();
        let iff_up = parse_hex_u64(flags_raw.trim()).is_some_and(|flags| (flags & 0x1) != 0);
        // Linux virtual VPN devices (`wg0`, `tun0`) often report `operstate == "unknown"` with `IFF_UP`.
        let is_up = operstate == "up" || (operstate == "unknown" && iff_up);
        interfaces.push(NetworkInterfaceInfo {
            is_vpn_like: is_vpn_interface_name(&name),
            name,
            is_up,
        });
    }
    interfaces.sort_by(|a, b| a.name.cmp(&b.name));
    interfaces
}

#[cfg(target_os = "linux")]
fn parse_hex_u64(raw: &str) -> Option<u64> {
    let hex = raw.strip_prefix("0x").unwrap_or(raw);
    u64::from_str_radix(hex, 16).ok()
}

/// Probes OS network interfaces without touching external networks or mutating system state.
pub fn list_network_interfaces() -> Vec<NetworkInterfaceInfo> {
    #[cfg(target_os = "linux")]
    {
        read_linux_sys_interfaces(Path::new("/sys/class/net"))
    }
    #[cfg(target_os = "windows")]
    {
        let Ok(out) = std::process::Command::new("netsh")
            .args(["interface", "show", "interface"])
            .output()
        else {
            return Vec::new();
        };
        parse_netsh_interfaces(&String::from_utf8_lossy(&out.stdout))
    }
    #[cfg(target_os = "macos")]
    {
        let Ok(out) = std::process::Command::new("ifconfig")
            .args(["-u", "-l"])
            .output()
        else {
            return Vec::new();
        };
        parse_ifconfig_interfaces(&String::from_utf8_lossy(&out.stdout))
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_launch_intent_recognizes_http_magnet_and_torrent() {
        assert_eq!(
            parse_launch_intent("https://example.com/file.iso"),
            Some(LaunchIntent::OpenHttpUrl(String::from(
                "https://example.com/file.iso"
            )))
        );
        assert_eq!(
            parse_launch_intent("magnet:?xt=urn:btih:0123"),
            Some(LaunchIntent::OpenMagnet(String::from(
                "magnet:?xt=urn:btih:0123"
            )))
        );
        assert_eq!(
            parse_launch_intent("/tmp/ubuntu.torrent"),
            Some(LaunchIntent::OpenTorrentFile(PathBuf::from(
                "/tmp/ubuntu.torrent"
            )))
        );
        assert_eq!(parse_launch_intent("--summary"), None);
        assert_eq!(parse_launch_intent(""), None);
    }

    #[cfg(unix)]
    #[test]
    fn parse_launch_intent_decodes_local_file_uris_once() {
        for (uri, expected) in [
            ("file:///tmp/My%20Test.torrent", "/tmp/My Test.torrent"),
            (
                "FILE://localhost/tmp/Caf%C3%A9+%2520%23%2ETORRENT",
                "/tmp/Café+%20#.TORRENT",
            ),
        ] {
            assert_eq!(
                parse_launch_intent(uri),
                Some(LaunchIntent::OpenTorrentFile(PathBuf::from(expected)))
            );
        }
    }

    #[test]
    fn parse_launch_intent_ignores_invalid_or_nonlocal_file_uris() {
        for uri in [
            "file://server/share/remote.torrent",
            "file://[invalid/invalid.torrent",
            "file:relative.torrent",
            "file:///tmp/bad%ZZ.torrent",
            "file:///tmp/bad%.torrent",
            "file:///tmp/bad%2.torrent",
            "file:///tmp/bad%00name.torrent",
            "file:///tmp/bad%FFname.torrent",
            "file:///tmp/file.torrent?name=other.torrent",
            "file:///tmp/file.torrent#other.torrent",
            "file:///tmp/note.txt",
        ] {
            assert_eq!(parse_launch_intent(uri), None, "{uri}");
        }
    }

    #[test]
    fn parse_launch_intent_leaves_native_paths_and_http_urls_unchanged() {
        for raw in [
            "./My%20Test.torrent",
            "./bad%ZZ.torrent",
            r"C:\Downloads\My%20Test.torrent",
        ] {
            assert_eq!(
                parse_launch_intent(raw),
                Some(LaunchIntent::OpenTorrentFile(PathBuf::from(raw)))
            );
        }
        let http = "https://example.com/My%20Test.torrent";
        assert_eq!(
            parse_launch_intent(http),
            Some(LaunchIntent::OpenHttpUrl(http.to_owned()))
        );
    }

    #[test]
    fn desktop_entry_and_windows_reg_contain_expected_handlers() {
        let desktop = render_linux_desktop_entry(Path::new("/usr/local/bin/biotorrent"));
        assert!(desktop.contains("MimeType=application/x-bittorrent;x-scheme-handler/magnet;"));
        assert!(desktop.contains("Exec=\"/usr/local/bin/biotorrent\" %U"));

        let reg = render_windows_reg_file(Path::new(r"C:\Program Files\BioTorrent\biotorrent.exe"));
        assert!(reg.contains(r"HKEY_CURRENT_USER\Software\Classes\.torrent"));
        assert!(reg.contains(r"HKEY_CURRENT_USER\Software\Classes\magnet"));
        assert!(reg.contains(r"C:\\Program Files\\BioTorrent\\biotorrent.exe"));
    }

    #[test]
    fn app_paths_resolve_populates_db_and_downloads_paths() {
        let paths = AppPaths::resolve();
        assert!(paths.db_path.ends_with("rustorrent.db"));
        assert!(paths.default_downloads_dir.ends_with("BioTorrent"));
    }

    #[test]
    fn open_folder_in_file_manager_rejects_missing_path() {
        let missing = Path::new("/nonexistent/biotorrent/test/folder-404");
        let err = open_folder_in_file_manager(missing).expect_err("missing path must fail");
        assert!(err.contains("does not exist"));
    }

    #[test]
    fn network_interface_parsers_detect_up_vpn_interfaces() {
        let netsh_sample = "\
Admin State    State          Type             Interface Name
-------------------------------------------------------------------------
Enabled        Connected      Dedicated        Ethernet
Enabled        Disconnected   Dedicated        Wi-Fi
Enabled        Connected      Dedicated        ProtonVPN TUN
Enabled        Connected      Loopback         Loopback Pseudo-Interface 1
";
        let win = parse_netsh_interfaces(netsh_sample);
        assert_eq!(win.len(), 3);
        assert_eq!(win[0].name, "Ethernet");
        assert!(win[0].is_up && !win[0].is_vpn_like);
        assert_eq!(win[1].name, "Wi-Fi");
        assert!(!win[1].is_up);
        assert_eq!(win[2].name, "ProtonVPN TUN");
        assert!(win[2].is_up && win[2].is_vpn_like);

        let mac = parse_ifconfig_interfaces("lo0 en0 utun4 wg0");
        assert_eq!(mac.len(), 3);
        assert!(mac[1].is_vpn_like && mac[1].name == "utun4");
        assert!(mac[2].is_vpn_like && mac[2].name == "wg0");
    }
}
