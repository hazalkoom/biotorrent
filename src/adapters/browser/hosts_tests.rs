#![cfg(test)]

use std::path::Path;

use super::{
    BrowserTarget, DEFAULT_FIREFOX_EXTENSION_ID, install_browser_hosts, render_windows_browser_reg,
};
use crate::test_support::TestDir;

#[test]
fn manifest_paths_cover_all_five_browsers_on_linux_and_macos() {
    let home = Path::new("/home/tester");
    assert_eq!(
        BrowserTarget::Firefox.linux_manifest_path(home),
        home.join(".mozilla/native-messaging-hosts/com.rustorrent.host.json")
    );
    assert_eq!(
        BrowserTarget::Chrome.linux_manifest_path(home),
        home.join(".config/google-chrome/NativeMessagingHosts/com.rustorrent.host.json")
    );
    assert_eq!(
        BrowserTarget::Brave.linux_manifest_path(home),
        home.join(
            ".config/BraveSoftware/Brave-Browser/NativeMessagingHosts/com.rustorrent.host.json"
        )
    );
    assert_eq!(
        BrowserTarget::Edge.linux_manifest_path(home),
        home.join(".config/microsoft-edge/NativeMessagingHosts/com.rustorrent.host.json")
    );
    assert_eq!(
        BrowserTarget::Chromium.linux_manifest_path(home),
        home.join(".config/chromium/NativeMessagingHosts/com.rustorrent.host.json")
    );

    assert_eq!(
        BrowserTarget::Firefox.macos_manifest_path(home),
        home.join(
            "Library/Application Support/Mozilla/NativeMessagingHosts/com.rustorrent.host.json"
        )
    );
    assert_eq!(
        BrowserTarget::Chrome.macos_manifest_path(home),
        home.join(
            "Library/Application Support/Google/Chrome/NativeMessagingHosts/com.rustorrent.host.json"
        )
    );
    assert_eq!(
        BrowserTarget::Brave.macos_manifest_path(home),
        home.join(
            "Library/Application Support/BraveSoftware/Brave-Browser/NativeMessagingHosts/com.rustorrent.host.json"
        )
    );
    assert_eq!(
        BrowserTarget::Edge.macos_manifest_path(home),
        home.join(
            "Library/Application Support/Microsoft Edge/NativeMessagingHosts/com.rustorrent.host.json"
        )
    );
    assert_eq!(
        BrowserTarget::Chromium.macos_manifest_path(home),
        home.join(
            "Library/Application Support/Chromium/NativeMessagingHosts/com.rustorrent.host.json"
        )
    );
}

#[test]
fn windows_registry_keys_and_reg_rendering_escape_paths_and_reject_empty() {
    let manifest = Path::new(r"C:\Users\me\BioTorrent\com.rustorrent.host.json");
    let reg = render_windows_browser_reg(manifest, BrowserTarget::Brave).expect("render reg");
    assert!(reg.contains(
        r"[HKEY_CURRENT_USER\Software\BraveSoftware\Brave-Browser\NativeMessagingHosts\com.rustorrent.host]"
    ));
    assert!(reg.contains(r#"@="C:\\Users\\me\\BioTorrent\\com.rustorrent.host.json""#));
    assert_eq!(
        BrowserTarget::Edge.windows_registry_key(),
        r"HKCU\Software\Microsoft\Edge\NativeMessagingHosts\com.rustorrent.host"
    );
    assert!(render_windows_browser_reg(Path::new("   "), BrowserTarget::Chrome).is_err());
}

#[test]
fn install_browser_hosts_defaults_to_fixed_chromium_origin_and_supports_custom_origins() {
    let dir = TestDir::new("browser-hosts");
    let exe = Path::new("/opt/biotorrent/biotorrent");

    let defaults = install_browser_hosts(exe, dir.path(), DEFAULT_FIREFOX_EXTENSION_ID, &[])
        .expect("default origins install all browsers");
    assert_eq!(defaults.len(), BrowserTarget::ALL.len());
    #[cfg(not(windows))]
    {
        use super::DEFAULT_CHROMIUM_EXTENSION_ORIGIN;

        let chrome_path = if cfg!(target_os = "macos") {
            BrowserTarget::Chrome.macos_manifest_path(dir.path())
        } else {
            BrowserTarget::Chrome.linux_manifest_path(dir.path())
        };
        let default_manifest = std::fs::read_to_string(chrome_path).expect("default manifest");
        assert!(default_manifest.contains(DEFAULT_CHROMIUM_EXTENSION_ORIGIN));
    }

    let origin = String::from("chrome-extension://abcdefghijklmnopabcdefghijklmnop/");
    let all = install_browser_hosts(
        exe,
        dir.path(),
        DEFAULT_FIREFOX_EXTENSION_ID,
        std::slice::from_ref(&origin),
    )
    .expect("all targets");
    assert_eq!(all.len(), BrowserTarget::ALL.len());

    #[cfg(not(windows))]
    {
        for target in [
            BrowserTarget::Chrome,
            BrowserTarget::Brave,
            BrowserTarget::Edge,
            BrowserTarget::Chromium,
        ] {
            let path = if cfg!(target_os = "macos") {
                target.macos_manifest_path(dir.path())
            } else {
                target.linux_manifest_path(dir.path())
            };
            let content = std::fs::read_to_string(path).expect("manifest exists");
            assert!(content.contains(&origin));
            assert!(content.contains("/opt/biotorrent/biotorrent"));
        }
    }
}

#[test]
fn install_browser_hosts_rejects_invalid_ids_and_origins_without_writing() {
    let dir = TestDir::new("browser-hosts-invalid");
    let exe = Path::new("/opt/biotorrent/biotorrent");

    assert!(install_browser_hosts(exe, dir.path(), "not-an-id", &[]).is_err());
    assert!(
        install_browser_hosts(
            exe,
            dir.path(),
            DEFAULT_FIREFOX_EXTENSION_ID,
            &[String::from("chrome-extension://bad/")],
        )
        .is_err()
    );
    assert!(
        std::fs::read_dir(dir.path())
            .expect("read dir")
            .next()
            .is_none()
    );
}
