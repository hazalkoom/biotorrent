# BioTorrent

[![CI](https://github.com/hazalkoom/biotorrent/actions/workflows/ci.yml/badge.svg)](https://github.com/hazalkoom/biotorrent/actions/workflows/ci.yml)
[![Release](https://github.com/hazalkoom/biotorrent/actions/workflows/release.yml/badge.svg)](https://github.com/hazalkoom/biotorrent/actions/workflows/release.yml)

**BioTorrent** is a fast, lightweight, cross-platform desktop download manager written in Rust. It combines ordinary **HTTP/HTTPS** file downloading with **BitTorrent** (`.torrent` files and `magnet:?` links) in a single clean interface—without background bloat, telemetry, or cloud relays.

## Features

- **HTTP/HTTPS Streaming & Safe Resume** — Streams to `.part` files with HTTP `Range` resume support, atomic finalization, and overwrite protection.
- **BitTorrent & Magnet Links** — Powered by `librqbit` behind an isolated adapter boundary, with live peer counts, upload/download speeds, and configurable seeding policy (`Seed until stopped` or `Stop on completion`).
- **Interactive `.torrent` File Picker** — Inspects `.torrent` metadata locally before starting, shows the real torrent name and info-hash, lets you pick specific files/episodes, and **never creates 0-byte placeholder files** on disk for unchecked files.
- **SQLite Persistence & Crash Recovery** — Automatically saves tasks, priorities, resume metadata, bandwidth quotas, and schedules to SQLite and recovers interrupted transfers safely on restart.
- **Queue, Speed Caps, Quotas & Schedules** — Concurrent task queue, live global download speed limit, monthly traffic quota warnings/auto-pause, and day/time-window schedules.
- **Browser Integration** — Firefox & Chromium WebExtension (`browser-extension/`) with an explicit **Download with Rustorrent** context menu communicating over bounded Native Messaging (`--native-host`).
- **Opt-In LAN Remote Management** — Disabled by default; `--remote-api` starts a local/LAN web UI and REST API secured by constant-time Bearer tokens (`ReadOnly` and `Control` scopes), instant revocation, and rate limiting.
- **Cross-Platform** — Builds and runs on **Windows 10/11**, **Linux (Fedora / X11 & Wayland)**, and **macOS**.

## Installation

### Prebuilt Releases (Windows 10 & Linux Fedora / x86-64)
Open the [GitHub Releases](https://github.com/hazalkoom/biotorrent/releases) page and download the package for your OS:

- **Windows 10/11 (Installer — recommended):**
  Download `biotorrent-<version>-windows-x86_64-setup.exe` and run it. It installs `biotorrent.exe` into `Program Files\BioTorrent`, adds a Start Menu shortcut, and registers `.torrent` and `magnet:` handlers cleanly.
- **Windows 10/11 (Portable `.zip`):**
  Download `biotorrent-<version>-windows-x86_64.zip`, extract, and double-click `biotorrent.exe`.
- **Linux (Fedora / x86-64 `.zip`):**
  Download `biotorrent-<version>-linux-x86_64.zip`, extract, and run `./biotorrent` (or run `./install-linux.sh` inside the folder to install `~/.local/bin/biotorrent` and the desktop menu shortcut).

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

### Browser Extension
See [browser-extension/README.md](browser-extension/README.md) for Firefox and Chromium installation steps.

## Development & Testing

```bash
# Run formatting, Clippy, check, unit + integration + doc tests, rustdoc, and link validation
bash scripts/dev.sh all

# Run core performance benchmarks
bash scripts/dev.sh bench
```

### Architecture & Documentation
BioTorrent follows a ports-and-adapters (hexagonal) layout:
- `src/domain/` — Pure domain entities, state transitions, filename sanitization, quotas, and schedules.
- `src/application/` — `AppService` use cases and `DownloadStore` port trait.
- `src/adapters/` — `http` (`reqwest`), `torrent` (`librqbit` + `SelectiveFilesystemStorage`), `persistence` (`rusqlite` + migrations), `os`, `browser`, and `remote` (`axum`).
- `src/ui/` — Thin `eframe` / `egui` desktop shell.

Additional engineering docs live under `docs/` ([architecture](docs/TECHNICAL_DESIGN.md), [database](docs/DATABASE_DESIGN.md), [security](docs/SECURITY_PRIVACY.md), [roadmap](docs/ROADMAP.md), [testing](docs/TESTING_STRATEGY.md)). See [CONTRIBUTING.md](CONTRIBUTING.md) and [SECURITY.md](SECURITY.md) for contribution and vulnerability reporting guidelines.
