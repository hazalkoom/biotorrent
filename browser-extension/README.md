# BioTorrent WebExtension (Firefox & Chromium)

Explicit context-menu extension that sends user-selected `http://`, `https://`, and `magnet:?` links to `rustorrent --native-host`.

- No automatic `downloads.onCreated` interception is enabled; downloads are queued only when you click **Download with BioTorrent**.
- Least-privilege permissions: `contextMenus` and `nativeMessaging` only.

## Register the Native Messaging Host

### Firefox
```bash
mkdir -p ~/.mozilla/native-messaging-hosts
rustorrent --print-firefox-manifest "rustorrent@example.org" \
  > ~/.mozilla/native-messaging-hosts/com.rustorrent.host.json
```

### Chromium / Chrome
Replace `<EXTENSION_ID>` with the loaded extension ID from `chrome://extensions`:
```bash
mkdir -p ~/.config/chromium/NativeMessagingHosts
rustorrent --print-chromium-manifest "chrome-extension://<EXTENSION_ID>/" \
  > ~/.config/chromium/NativeMessagingHosts/com.rustorrent.host.json
```
