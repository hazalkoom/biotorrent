# BioTorrent

[![CI](https://github.com/hazalkoom/biotorrent/actions/workflows/ci.yml/badge.svg)](https://github.com/hazalkoom/biotorrent/actions/workflows/ci.yml)
[![Release](https://github.com/hazalkoom/biotorrent/actions/workflows/release.yml/badge.svg)](https://github.com/hazalkoom/biotorrent/actions/workflows/release.yml)

**BioTorrent** is a fast, lightweight, cross-platform desktop download manager written in Rust. It combines ordinary **HTTP/HTTPS** file downloading with **BitTorrent** (`.torrent` files and `magnet:?` links) in a single clean interface—without background bloat, telemetry, or cloud relays.

## Features

- **HTTP/HTTPS Streaming & Safe Resume** — Streams to `.part` files with HTTP `Range` resume support, atomic finalization, and overwrite protection.
- **BitTorrent & Magnet Links** — Live peer counts, transfer speeds, and opt-in uploading and seeding through `librqbit`.
- **Interactive `.torrent` File Picker** — Inspects `.torrent` metadata locally before starting, shows the real torrent name and info-hash, lets you pick specific files/episodes, and **never creates 0-byte placeholder files** on disk for unchecked files.
- **SQLite Persistence & Crash Recovery** — Automatically saves tasks, priorities, resume metadata, bandwidth quotas, and schedules to SQLite and recovers interrupted transfers safely on restart.
- **Queue, Speed Caps, Quotas & Schedules** — Set concurrency and rate limits, get quota warnings, and pause or limit transfers on a local schedule.
- **Browser Integration** — Firefox & Chromium WebExtension (`browser-extension/`) with an explicit **Download with BioTorrent** context menu communicating over bounded Native Messaging (`--native-host`).
- **Opt-In LAN Remote Management** — Disabled by default; `--remote-api` starts a local/LAN web UI and REST API secured by constant-time Bearer tokens (`ReadOnly` and `Control` scopes), instant revocation, and rate limiting.
- **Cross-Platform** — Builds and runs on **Windows 10/11**, **Linux (Fedora / X11 & Wayland)**, and **macOS**.

## Installation

### Prebuilt Releases (Windows 10 & Linux Fedora / x86-64)
Open the [GitHub Releases](https://github.com/hazalkoom/biotorrent/releases) page and download the package for your OS:

- **Windows 10/11 (Installer — recommended):**
  Download `biotorrent-<version>-windows-x86_64-setup.exe` and run it. Leave **Register .torrent files and magnet: links with BioTorrent** selected to open those items in BioTorrent.
- **Windows 10/11 (Portable `.zip`):**
  Download `biotorrent-<version>-windows-x86_64.zip`, extract, and double-click `biotorrent.exe`.
  To register `.torrent` files and `magnet:` links for your Windows account, open PowerShell in the extracted folder and run `.\generate-handlers.ps1`. Review the generated `register-handlers.reg` in a text editor, then double-click it to import. If you move the folder, regenerate and import the file again.
- **Linux (Fedora / x86-64 `.zip`):**
  Download `biotorrent-<version>-linux-x86_64.zip`, extract, and run `./biotorrent`. To install for the current user, run `./install-linux.sh` inside the extracted folder. It copies the executable to `~/.local/bin/biotorrent` and writes the launcher to `$XDG_DATA_HOME/applications/biotorrent.desktop`. If `XDG_DATA_HOME` is unset, empty, or relative, the installer uses `~/.local/share`. It also tries to set BioTorrent as the default handler for `.torrent` files and magnet links.

On Linux, **Settings → OS Integration** lets you reinstall the file and link handlers or enable **Start with OS** separately. The launcher and the optional autostart entry both use `biotorrent.desktop` in their respective directories. Updating either entry removes the matching generated `rustorrent.desktop` in that directory. BioTorrent leaves customized entries alone.

### Build from Source
Requirements: Rust toolchain (`rustup` / `cargo` stable) and standard system C build tools.

```bash
git clone https://github.com/hazalkoom/biotorrent.git
cd biotorrent
cargo build --release --locked --bin biotorrent
./target/release/biotorrent
```

## Usage

### Desktop GUI
Launch `biotorrent` (or `cargo run --release`):
- **HTTP/HTTPS:** Select **HTTP**, paste a URL, and click **Add**.
- **Magnet link:** Select **Torrent**, paste `magnet:?xt=urn:btih:...`, and click **Add**.
- **`.torrent` file:** Drag and drop a `.torrent` file onto the window (or paste its path with **Torrent** selected). The **Add Torrent — Select Files** modal displays the real torrent name and lets you choose exactly which files to download.

You can also drag an HTTP, HTTPS or magnet link into the window. A drop overlay shows where to release it. Drop one file or link at a time. Unsupported files produce an error message. All local torrent imports accept up to 8 MiB of metadata, and dropped links accept up to 16 KiB of UTF-8 text. Press Escape to cancel a file read or an unconfirmed preview.

Dropped, pasted and opened local torrent files share one background import flow. BioTorrent stages the metadata before showing the file picker. Confirmation saves the original preview bytes in `torrents/<task-id>.torrent` under the application data directory, then commits the task and file choices together. You can then move or delete the original. A failed save restores the preview and your choices for retry. Older tasks still use their original file.

Canceling removes the unconfirmed copy. The next accepted import reclaims abandoned preview files while preserving saved task sources. A web link ending in `.torrent` remains an HTTP download.

For a magnet link, the inspector shows the torrent name, size and file list once metadata resolves. BioTorrent saves the list and your file choices across restarts. If saving fails, fix the storage problem and choose **Resume** to retry. Resuming a magnet after a restart still requires peers to provide the metadata.

After a clean pause, BioTorrent can reuse a verified-piece checkpoint on the next start. It checks the selected files and samples piece checksums before reuse. Missing or changed files, invalid checkpoints and interrupted runs use regular piece verification. Torrents whose checkpoints exceed the size or file-count bounds also use regular verification.
After a payload write failure, Resume rebuilds the torrent's engine state and verifies the existing files before transferring again.

You can pause and resume a torrent while BioTorrent verifies existing files. To change the selected files, resume the torrent if paused and wait for verification to finish. Until then, BioTorrent keeps your saved choices.

### Opening files and links from another app

BioTorrent opens one desktop window per data directory. Launching it again asks the existing window to come to the front. Open an associated file or link, or pass it directly to the executable.

```bash
biotorrent "./example file.torrent"
biotorrent "https://example.com/file.iso"
```

A local `.torrent` file opens the file picker. Confirm or cancel the current preview before opening another. HTTP, HTTPS and magnet links enter the live queue and start when your transfer settings allow. A web URL ending in `.torrent` downloads the metadata file over HTTP. Open the saved file to choose its contents.

If a request times out, check the queue before trying again. BioTorrent may have accepted the request before the reply was lost.

### Desktop transfer settings

When you stop or remove an active HTTP download, BioTorrent starts the highest-priority queued download that your settings allow. At equal priority, the oldest queued download starts first. With **Delete Files**, the next download can start while the previous worker finishes writing its last checkpoint.

Right-click a download and choose **Custom** under either speed limit to set the global cap in KB/s (1 KB = 1024 bytes). BioTorrent rounds to the nearest whole byte per second. Enter zero or leave the prompt blank for unlimited speed. Canceling or entering an invalid value, including a positive rate that rounds to zero or exceeds the safe integer range, keeps the previous cap.

Open **Quota & Rules** to set limits or add a daily schedule. BioTorrent checks local time at startup, after a schedule change, before starting a transfer, and every 30 seconds while a rule is enabled. The first matching rule wins.

- **Night Owl** allows transfers from 23:00 to 06:00. Outside that window, transfers are still allowed unless another rule applies.
- **Work Hours** caps downloads at 500 KiB/s from 09:00 to 17:00. A stricter personal limit still applies. When the window ends, BioTorrent restores your latest saved limits.
- **Evening Peak** pauses active transfers and blocks starts from 19:00 to 23:00. Use **Resume** or **Resume All** after the window ends to restart paused downloads.

BioTorrent normally divides the download limit equally among active HTTP downloads and one shared torrent session. It recalculates the shares when downloads start, pause or finish. Two HTTP downloads alone get 250 KiB/s each under a 500 KiB/s limit. Each gets at least 1 B/s, so very small limits can be exceeded. A limit of zero means unlimited.

The torrent session needs at least **16 KiB/s** when capped. If an equal split would give it less, BioTorrent reserves 16 KiB/s for all downloading or verifying torrents together. With a 24 KiB/s limit, that leaves 4 KiB/s each for two HTTP downloads. If the limit cannot cover 16 KiB/s plus 1 B/s per active HTTP download, BioTorrent pauses queued and active torrent downloads and explains why. Raise the limit, pause HTTP downloads or wait for the schedule to change, then select **Resume**.

The monthly quota counts downloaded and uploaded payload, including torrent seeding. HTTP downloads count bytes received even if a transfer fails or retries part of the file. Your provider may also count protocol overhead. With auto-pause enabled, reaching the limit pauses transfers and blocks new starts. Choose **Reset Counters** at the start of your billing period. Counters survive restarts and do not reset automatically.

Torrent uploading is off by default. Enable **Allow torrent uploading & seeding** in **Settings**, then choose **Seed Until Stopped** or **Stop On Completion** in **Quota & Rules**. With uploading enabled, a positive upload limit below 16 KiB/s pauses torrent downloads and stops seeding. Seeders use only the upload limit and remain **Completed** when stopped. To apply new torrent connection settings, pause active torrents and stop any seeders. HTTP downloads can keep running.

For HTTP downloads, **Delete Files** uses the file recorded for that task, including numbered copies. Changing the default folder affects new downloads. If a file has changed, was replaced or belongs to an older task without a recorded path, you may need to use **Keep Files** and remove it manually. Resuming an old partial without a recorded path starts a fresh transfer and leaves the original partial untouched.

When removing a torrent, **Delete Files** requires the current session to manage that torrent. If BioTorrent cannot identify the files after a restart, **Keep Files** removes the task and leaves the downloaded files on disk. Both choices remove BioTorrent’s own unchanged metadata copy and leave your original `.torrent` file alone. If cleanup fails, the task stays removed and a warning identifies any metadata or credentials that may remain.

### CLI Modes
```bash
# Download one HTTP/HTTPS file directly from the terminal
biotorrent --download https://example.com/file.iso ./downloads

# Inspect .torrent metadata locally without starting a network session
biotorrent --inspect-torrent ./ubuntu.torrent

# Start the opt-in LAN Remote API & web UI (disabled by default)
biotorrent --remote-api 127.0.0.1:8787

# Bearer tokens are provisioned once into an owner-only credentials file and are not reprinted
# on every start; re-display them explicitly only when you need to copy them:
biotorrent --remote-api 127.0.0.1:8787 --remote-print-tokens

# Generate browser Native Messaging manifests
biotorrent --print-firefox-manifest "rustorrent@example.org"
biotorrent --print-chromium-manifest "chrome-extension://<EXTENSION_ID>/"

# Print headless domain summary
biotorrent --summary
```

`--remote-api` runs separately. Its commands change stored tasks without controlling workers or refreshing the open desktop window.

### Browser Extension
After [installing the extension and registering its host](browser-extension/README.md), right-click an HTTPS or magnet link and choose **Download with BioTorrent**. If the desktop is open, it selects the new task in the queue. Otherwise the host saves it for the next desktop launch. Select **Resume** to start a waiting task.

## Development & Testing

The `ui` and `all` checks need Python 3, Node.js and npm. CI uses Node.js 22.23.4. You can build and run BioTorrent without these test tools.

```bash
# From the repository root, install once and repeat when the UI lockfile changes
npm --prefix tests/ui ci --ignore-scripts

# Run the WebView DOM tests alone
bash scripts/dev.sh ui

# Check the local engine patch, its formatting and focused resume tests
bash scripts/dev.sh engine

# Run formatting, Clippy, cargo check, Rust and UI tests, rustdoc, static checks, benchmark budgets and link validation
bash scripts/dev.sh all

# Run only the core performance benchmarks and enforce their ceilings
bash scripts/dev.sh bench

# Run frontend and browser-extension tests with JavaScript coverage
mkdir -p coverage
npm --prefix tests/ui ci --ignore-scripts
npm --prefix tests/ui run coverage
```

### Architecture & Documentation
BioTorrent follows a ports-and-adapters (hexagonal) layout:
- `src/domain/` — Pure domain entities, state transitions, filename sanitization, quotas, and schedules.
- `src/application/` — `AppService` use cases and `DownloadStore` port trait.
- `src/adapters/` — `http` (`reqwest`), `torrent` (`librqbit` + `SelectiveFilesystemStorage`), `persistence` (`rusqlite` + migrations), `os`, `browser`, `handoff` (local desktop requests), and `remote` (`axum`).
- `src/ui/` — Desktop shell using `tao` and `wry` with the web interface in `assets/ui/`.

Additional engineering docs live under `docs/` ([architecture](docs/TECHNICAL_DESIGN.md), [database](docs/DATABASE_DESIGN.md), [security](docs/SECURITY_PRIVACY.md), [roadmap](docs/ROADMAP.md), [testing](docs/TESTING_STRATEGY.md)). See [CONTRIBUTING.md](CONTRIBUTING.md) and [SECURITY.md](SECURITY.md) for contribution and vulnerability reporting guidelines.
