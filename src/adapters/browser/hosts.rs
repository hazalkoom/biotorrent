//! Cross-browser, cross-OS Native Messaging host registration.
//!
//! Writes per-user host manifests for Firefox, Google Chrome, Brave, Microsoft
//! Edge, and Chromium on Linux, macOS, and Windows without requiring admin
//! privileges. All ID and origin validation reuses the builders in
//! [`super`].

use std::path::{Path, PathBuf};

use super::{NATIVE_HOST_NAME, render_chromium_manifest_for_origins, render_firefox_host_manifest};

/// Default Firefox add-on ID used by `browser-extension/manifest.firefox.json`.
pub const DEFAULT_FIREFOX_EXTENSION_ID: &str = "rustorrent@example.org";

/// Default Chromium extension origin derived from the public `"key"` in
/// `browser-extension/manifest.chromium.json`.
pub const DEFAULT_CHROMIUM_EXTENSION_ORIGIN: &str =
    "chrome-extension://pnppakibiiojfonbkfmabefjpiolflnl/";

/// Resolves the per-user base directory used by [`install_browser_hosts`].
///
/// Uses `AppPaths::data_dir` on Windows and `$HOME` on Linux/macOS.
///
/// # Errors
///
/// Returns an error if `$HOME` is unset or empty on Linux/macOS.
pub fn default_browser_hosts_base_dir() -> Result<PathBuf, String> {
    if cfg!(windows) {
        Ok(crate::adapters::os::AppPaths::resolve().data_dir)
    } else {
        std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .ok_or_else(|| String::from("could not resolve home directory"))
    }
}

/// Supported desktop browsers for Native Messaging host registration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowserTarget {
    Firefox,
    Chrome,
    Brave,
    Edge,
    Chromium,
}

impl BrowserTarget {
    /// All supported browser targets in stable installation order.
    pub const ALL: [Self; 5] = [
        Self::Firefox,
        Self::Chrome,
        Self::Brave,
        Self::Edge,
        Self::Chromium,
    ];

    /// Short display label used in CLI output and diagnostics.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Firefox => "Firefox",
            Self::Chrome => "Google Chrome",
            Self::Brave => "Brave",
            Self::Edge => "Microsoft Edge",
            Self::Chromium => "Chromium",
        }
    }

    /// Per-user Linux Native Messaging manifest path under `home`.
    pub fn linux_manifest_path(self, home: &Path) -> PathBuf {
        let dir = match self {
            Self::Firefox => ".mozilla/native-messaging-hosts",
            Self::Chrome => ".config/google-chrome/NativeMessagingHosts",
            Self::Brave => ".config/BraveSoftware/Brave-Browser/NativeMessagingHosts",
            Self::Edge => ".config/microsoft-edge/NativeMessagingHosts",
            Self::Chromium => ".config/chromium/NativeMessagingHosts",
        };
        home.join(dir).join(format!("{NATIVE_HOST_NAME}.json"))
    }

    /// Per-user macOS Native Messaging manifest path under `home`.
    pub fn macos_manifest_path(self, home: &Path) -> PathBuf {
        let dir = match self {
            Self::Firefox => "Library/Application Support/Mozilla/NativeMessagingHosts",
            Self::Chrome => "Library/Application Support/Google/Chrome/NativeMessagingHosts",
            Self::Brave => {
                "Library/Application Support/BraveSoftware/Brave-Browser/NativeMessagingHosts"
            }
            Self::Edge => "Library/Application Support/Microsoft Edge/NativeMessagingHosts",
            Self::Chromium => "Library/Application Support/Chromium/NativeMessagingHosts",
        };
        home.join(dir).join(format!("{NATIVE_HOST_NAME}.json"))
    }

    /// Per-user (`HKCU`) Windows registry key path for this browser target.
    pub const fn windows_registry_key(self) -> &'static str {
        match self {
            Self::Firefox => r"HKCU\Software\Mozilla\NativeMessagingHosts\com.rustorrent.host",
            Self::Chrome => r"HKCU\Software\Google\Chrome\NativeMessagingHosts\com.rustorrent.host",
            Self::Brave => {
                r"HKCU\Software\BraveSoftware\Brave-Browser\NativeMessagingHosts\com.rustorrent.host"
            }
            Self::Edge => r"HKCU\Software\Microsoft\Edge\NativeMessagingHosts\com.rustorrent.host",
            Self::Chromium => r"HKCU\Software\Chromium\NativeMessagingHosts\com.rustorrent.host",
        }
    }

    const fn is_firefox(self) -> bool {
        matches!(self, Self::Firefox)
    }
}

/// Renders a `.reg` entry mapping `target`'s `HKCU` Native Messaging key to `manifest_path`.
///
/// # Errors
///
/// Returns an error if `manifest_path` is empty.
pub fn render_windows_browser_reg(
    manifest_path: &Path,
    target: BrowserTarget,
) -> Result<String, String> {
    let raw = manifest_path.to_string_lossy();
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("manifest path must not be empty".to_string());
    }
    let key = target
        .windows_registry_key()
        .replacen("HKCU\\", "HKEY_CURRENT_USER\\", 1);
    let escaped = trimmed.replace('\\', "\\\\").replace('"', "\\\"");
    Ok(format!(
        "Windows Registry Editor Version 5.00\r\n\r\n[{key}]\r\n@=\"{escaped}\"\r\n"
    ))
}

fn write_manifest(path: &Path, contents: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|err| format!("failed to create '{}': {err}", parent.display()))?;
    }
    std::fs::write(path, contents)
        .map_err(|err| format!("failed to write '{}': {err}", path.display()))
}

#[cfg(windows)]
fn register_windows_hkcu(target: BrowserTarget, manifest_path: &Path) -> Result<(), String> {
    let status = std::process::Command::new("reg")
        .args([
            "add",
            target.windows_registry_key(),
            "/ve",
            "/t",
            "REG_SZ",
            "/d",
            &manifest_path.to_string_lossy(),
            "/f",
        ])
        .status()
        .map_err(|err| format!("failed to run reg.exe for {}: {err}", target.label()))?;
    if !status.success() {
        return Err(format!(
            "reg.exe failed for {} with status {status}",
            target.label()
        ));
    }
    Ok(())
}

/// Writes Native Messaging host manifests for Firefox and Chromium-family browsers.
///
/// When `chromium_origins` is empty, registers [`DEFAULT_CHROMIUM_EXTENSION_ORIGIN`] so
/// Chrome, Brave, Microsoft Edge, and Chromium work out of the box with the bundled
/// extension folders.
///
/// On Linux and macOS, `base_dir` is the user's home directory. On Windows, manifests are
/// written under `base_dir/browser-hosts/` and registered under `HKCU`.
///
/// # Errors
///
/// Returns an error if the executable path, Firefox ID, or any Chromium origin is invalid,
/// or if writing a manifest or updating the Windows registry fails.
pub fn install_browser_hosts(
    executable: &Path,
    base_dir: &Path,
    firefox_id: &str,
    chromium_origins: &[String],
) -> Result<Vec<String>, String> {
    let exe_str = executable.to_string_lossy();
    let firefox_json = render_firefox_host_manifest(&exe_str, firefox_id)?;
    let default_origins = [String::from(DEFAULT_CHROMIUM_EXTENSION_ORIGIN)];
    let origins = if chromium_origins.is_empty() {
        &default_origins[..]
    } else {
        chromium_origins
    };
    let chromium_json = render_chromium_manifest_for_origins(&exe_str, origins)?;

    let mut installed = Vec::new();
    for target in BrowserTarget::ALL {
        let content = if target.is_firefox() {
            firefox_json.as_str()
        } else {
            chromium_json.as_str()
        };

        let path = if cfg!(target_os = "macos") {
            target.macos_manifest_path(base_dir)
        } else if cfg!(target_os = "windows") {
            let file = if target.is_firefox() {
                "com.rustorrent.host.firefox.json"
            } else {
                "com.rustorrent.host.chromium.json"
            };
            base_dir.join("browser-hosts").join(file)
        } else {
            target.linux_manifest_path(base_dir)
        };

        write_manifest(&path, content)?;
        #[cfg(windows)]
        register_windows_hkcu(target, &path)?;
        installed.push(format!("{}: {}", target.label(), path.display()));
    }
    Ok(installed)
}

#[cfg(test)]
#[path = "hosts_tests.rs"]
mod tests;
