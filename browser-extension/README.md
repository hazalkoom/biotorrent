# BioTorrent WebExtension (Chrome, Brave, Microsoft Edge & Firefox)

Connects your browser to BioTorrent over Native Messaging—without running any background web server or opening BioTorrent automatically when it is closed.

## How it works

- **Right-click any `https://` or `magnet:?` link** → choose **Download with BioTorrent** to send it to BioTorrent (and bring the running window to the front).
- **Normal browser downloads when BioTorrent is open:** the download pauses and a small popup asks whether to download with **BioTorrent** or **Browser (Normal)**. Closing the popup resumes the browser download cleanly.
- **When BioTorrent is closed:** nothing auto-opens and normal browser downloads run without interruption.

Permissions requested: `contextMenus`, `nativeMessaging`, and `downloads` (no host permissions, no telemetry, no automatic redirects when BioTorrent is closed).

## 1. Load the extension in your browser

Copy the `browser-extension/` folder to a working folder. In your copy, rename the matching manifest to `manifest.json` and keep `src/` in place:

- **Firefox:** use [manifest.firefox.json](manifest.firefox.json). Open `about:debugging#/runtime/this-firefox`, click **Load Temporary Add-on**, and select `manifest.json`. Default add-on ID: `rustorrent@example.org`.
- **Google Chrome, Brave, Microsoft Edge, or Chromium:** use [manifest.chromium.json](manifest.chromium.json). Open `chrome://extensions` (or `brave://extensions`, `edge://extensions`), enable **Developer mode**, click **Load unpacked**, and select the folder. Copy the 32-letter extension ID.

## 2. Register the Native Messaging host (one command)

BioTorrent can register **Firefox, Google Chrome, Brave, Microsoft Edge, and Chromium** automatically for your user account (no admin rights required):

### Linux & macOS
```bash
# Firefox only:
biotorrent --install-browser-hosts

# Firefox + Chrome, Brave, Edge, and Chromium:
biotorrent --install-browser-hosts \
  --firefox-id "rustorrent@example.org" \
  --chromium-origin "chrome-extension://<EXTENSION_ID>/"
```

Pass `--chromium-origin` multiple times if you load the extension in more than one Chromium browser with different IDs.

- **Linux paths written:** `~/.mozilla/native-messaging-hosts/`, `~/.config/google-chrome/NativeMessagingHosts/`, `~/.config/BraveSoftware/Brave-Browser/NativeMessagingHosts/`, `~/.config/microsoft-edge/NativeMessagingHosts/`, `~/.config/chromium/NativeMessagingHosts/`.
- **macOS paths written:** `~/Library/Application Support/{Mozilla,Google/Chrome,BraveSoftware/Brave-Browser,Microsoft Edge,Chromium}/NativeMessagingHosts/`.

### Windows 10/11 (PowerShell)
```powershell
.\biotorrent.exe --install-browser-hosts `
  --firefox-id "rustorrent@example.org" `
  --chromium-origin "chrome-extension://<EXTENSION_ID>/"
```
Manifests are written under `%LOCALAPPDATA%\BioTorrent\browser-hosts\` and registered under `HKEY_CURRENT_USER\Software\{Mozilla,Google\Chrome,BraveSoftware\Brave-Browser,Microsoft\Edge,Chromium}\NativeMessagingHosts\com.rustorrent.host`.

Re-run the command if you move the BioTorrent executable.

## Manual manifest printing (optional)

You can still print individual manifests with:
```bash
biotorrent --print-firefox-manifest "rustorrent@example.org"
biotorrent --print-chromium-manifest "chrome-extension://<EXTENSION_ID>/"
```
