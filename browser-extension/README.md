# BioTorrent WebExtension (Firefox & Chromium)

Choose **Download with BioTorrent** on a link to queue it through Native Messaging. The [extension](src/background.js) forwards only `https://` and `magnet:?` links. The [native host](../src/adapters/browser/mod.rs) also accepts `http://` requests directly.

The extension requests only `contextMenus` and `nativeMessaging` permissions. It never intercepts downloads automatically. The host saves requests to the local queue. If the desktop app is running, reopen it to see newly queued items.

## Load the extension for development

Copy this directory to a working folder. In the copy, name the selected browser manifest `manifest.json` and keep `src/background.js` in place.

- For Firefox, use [manifest.firefox.json](manifest.firefox.json). Open `about:debugging#/runtime/this-firefox`, choose **Load Temporary Add-on** and select `manifest.json`.
- For Chromium or Chrome, use [manifest.chromium.json](manifest.chromium.json). Enable **Developer mode** at `chrome://extensions`, choose **Load unpacked** and select the folder. Copy the extension ID for registration.

## Register the Native Messaging host on Linux

Run the [manifest commands](../src/main.rs) from the installed BioTorrent executable. These examples assume the Linux installer placed it in `~/.local/bin`. Adjust the executable path if needed and regenerate the manifest if you move BioTorrent.

Keep the filename `com.rustorrent.host.json` and the generated executable path. Firefox supplies the absolute manifest path and add-on ID. Chromium supplies the extension origin and, on Windows, a parent window handle. BioTorrent recognizes these arguments and starts in stdio mode. You can also run `biotorrent --native-host` manually to test the protocol.

### Firefox
```bash
mkdir -p ~/.mozilla/native-messaging-hosts
"$HOME/.local/bin/biotorrent" --print-firefox-manifest "rustorrent@example.org" \
  > ~/.mozilla/native-messaging-hosts/com.rustorrent.host.json
```

### Chromium / Chrome
Replace `<EXTENSION_ID>` with the 32-letter ID you copied. Keep the trailing slash. For Google Chrome, use `~/.config/google-chrome/NativeMessagingHosts` in both commands.

```bash
mkdir -p ~/.config/chromium/NativeMessagingHosts
"$HOME/.local/bin/biotorrent" --print-chromium-manifest "chrome-extension://<EXTENSION_ID>/" \
  > ~/.config/chromium/NativeMessagingHosts/com.rustorrent.host.json
```
