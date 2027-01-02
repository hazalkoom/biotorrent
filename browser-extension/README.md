# BioTorrent WebExtension (Chrome, Brave, Microsoft Edge & Firefox)

Connects your browser to BioTorrent over Native Messaging—without running any background web server or opening BioTorrent automatically when it is closed.

## How it works

- **Right-click any `https://` or `magnet:?` link** → choose **Download with BioTorrent** to send it to BioTorrent (and bring the running window to the front).
- **Normal browser downloads when BioTorrent is open:** the download pauses and a small popup asks whether to download with **BioTorrent** or **Browser (Normal)**. Closing the popup resumes the browser download cleanly.
- **When BioTorrent is closed:** nothing auto-opens and normal browser downloads run without interruption.

Permissions requested: `contextMenus`, `nativeMessaging`, and `downloads` (no host permissions, no telemetry, no automatic redirects when BioTorrent is closed).

## Quick setup (no terminal commands needed)

1. **Install BioTorrent** (`v1.3.1+`):
   - **Windows installer (`.exe`):** automatically registers Chrome, Brave, Microsoft Edge, Chromium, and Firefox when **Register .torrent files and magnet: links** is checked.
   - **Linux (`install-linux.sh`):** automatically registers all five browsers during install.
   - **Portable ZIP or anytime later:** open **BioTorrent → Settings → OS Integration → Enable Browser Extension (Chrome/Brave/Edge/Firefox)**.
2. **Load the ready-made extension folder once** (browser security requires picking it once):
   - **Chrome / Brave / Microsoft Edge / Chromium:** open `chrome://extensions`, `brave://extensions`, or `edge://extensions` → enable **Developer mode** → click **Load unpacked** → pick the bundled `browser-extension-chromium` folder. *(Its ID is permanently fixed to `pnppakibiiojfonbkfmabefjpiolflnl`, so you never need to copy or paste an ID.)*
   - **Firefox:** open `about:debugging#/runtime/this-firefox` → click **Load Temporary Add-on** → pick `browser-extension-firefox/manifest.json`. *(Default ID: `rustorrent@example.org`.)*

## Manual / custom registration (optional)

Register all five browsers from the command line (defaults to the fixed extension IDs automatically):
```bash
biotorrent --install-browser-hosts
```

Or pass custom IDs/origins:
```bash
biotorrent --install-browser-hosts \
  --firefox-id "rustorrent@example.org" \
  --chromium-origin "chrome-extension://<EXTENSION_ID>/"
```

- **Linux paths written:** `~/.mozilla/native-messaging-hosts/`, `~/.config/google-chrome/NativeMessagingHosts/`, `~/.config/BraveSoftware/Brave-Browser/NativeMessagingHosts/`, `~/.config/microsoft-edge/NativeMessagingHosts/`, `~/.config/chromium/NativeMessagingHosts/`.
- **macOS paths written:** `~/Library/Application Support/{Mozilla,Google/Chrome,BraveSoftware/Brave-Browser,Microsoft Edge,Chromium}/NativeMessagingHosts/`.
- **Windows:** `%LOCALAPPDATA%\BioTorrent\browser-hosts\` + `HKEY_CURRENT_USER\Software\{Mozilla,Google\Chrome,BraveSoftware\Brave-Browser,Microsoft\Edge,Chromium}\NativeMessagingHosts\com.rustorrent.host`.

Re-run the button or command if you move the BioTorrent executable.
