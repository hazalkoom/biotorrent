# Changelog

All notable user-facing changes to **BioTorrent** are documented in this file.

## [Unreleased]

### Fixed
- **Torrent verification rejects short payload files:** A missing or truncated file is no longer zero-padded during piece checking, preventing absent all-zero torrent pieces from being marked complete.
- **Safer shared database use:** Download IDs are allocated atomically in the database and startup migrations are serialized, so the desktop app, remote API and browser helper can share one database without duplicate IDs or migration races. Late transfer events no longer overwrite paused, stopped, completed or failed downloads, and database read/write errors are surfaced instead of silently dropping changes.

### Security
- **Safer remote downloads:** Links submitted through the opt-in LAN Remote API can no longer reach local, private, or cloud-metadata addresses; the same check is re-applied after DNS resolution and on every redirect.
- **Remote access tokens are no longer reprinted on every start:** They are created once, stored in an owner-only file next to your data, and shown only the first time (or when you pass `--remote-print-tokens`).
- **Fewer secrets on disk:** Your TMDB key and raw magnet/signed download links are no longer written into the download database. BioTorrent keeps only a redacted display form there and stores the real value in the owner-only credentials file. Copying a source link is now an explicit, one-time action.

## [v1.1.1] - 2026-12-20

### Fixed
- **Windows Installer Launch Fix:** Fixed the bug where BioTorrent wouldn't open after installing with the Windows `.exe` setup into Program Files. Browser profile data is now saved in your personal app folder where Windows always allows writing, and the installer launches BioTorrent normally as your user account.
- **Startup Error Log:** If BioTorrent ever fails to start, it now saves a short error note in your local app folder so problems are easy to spot.

### Added
- **Handy Keyboard Shortcuts:**
  - `Space`: Pause or resume the selected download.
  - `Delete`: Open the remove confirmation popup.
  - `Ctrl+N`: Add a new download.
  - `Ctrl+O`: Browse for a `.torrent` file.
  - `Ctrl+F`: Jump straight to the search bar.
  - `Esc`: Close any open popup or right-click menu.
- **1-Click Paste & Smart Link Detection:** The **Add Download** window now includes a **Paste** button and automatically picks **Torrent / Magnet** or **HTTP / HTTPS** based on what you paste.
- **Copy Safe Diagnostics:** Added a button in **About** to copy basic status and setting flags for troubleshooting—without ever including your links, file names, IP address, or saved keys.

## [v1.1.0] - 2026-12-19

BioTorrent 1.1.0 is our biggest update yet—a completely redesigned look, faster and more reliable downloads, smarter cover art, and better control over your internet quota.

### New Look & Smaller App
- **Brand-new dark glass design:** A cleaner, modern layout with orange accents, clear progress bars, live speed graphs, and a detailed side panel for every download.
- **Even lighter & faster:** Uses your computer's built-in display engine instead of a heavy extra browser, cutting app size down while staying snappy and quiet when idle.

### Cover Art That Matches What You're Downloading
- **Automatic widescreen artwork:** BioTorrent now finds artwork for games, TV shows, movies, and anime and saves it locally so it loads instantly.
- **1-click "Change Cover Art..." picker:** Right-click any download to search and pick the exact image you want—or choose any image from your own computer.
- **Optional TMDB support:** Add your free TMDB key in **Settings → Storage & Cover Art** for much more accurate movie and TV show covers (saved only on your own computer).

### Faster & More Reliable Downloads
- **Up to 4x faster normal downloads:** Large regular downloads can now use multiple connections at once (adjustable from 1 to 8 in Settings) to get the full speed of your internet connection.
- **Automatic recovery from Wi-Fi drops:** If your connection drops or freezes, BioTorrent automatically waits a moment, reconnects, and picks up right where it left off instead of failing.
- **Better torrent connections:** Uses a consistent port and optional UPnP port forwarding in Settings to help you find more peers and start downloading faster.

### Save Your Internet Quota by Default
- **No uploading or seeding by default:** BioTorrent no longer uploads data in the background after you finish downloading, so your monthly internet quota stays safe.
- **Optional switch for unlimited internet:** If you have unlimited internet and want to share back, just turn on **Allow torrent uploading & seeding** inside **Settings → Speed & Connection**.

### Better Controls & Fixes
- **Smooth, real-time progress:** Download numbers now update continuously instead of jumping in big chunks, and upload speed is shown right on every download card.
- **Download skipped episodes anytime:** When you finish a few episodes of a show and click **Download** on another episode later, the size updates, the progress bar adjusts, and it automatically resumes downloading.
- **Right-click Resume, Pause & Stop:** Every download now has a full right-click menu with Resume, Pause, Stop (automatically greyed out when not available), priority, and quick speed limits.
- **Clear total sizes:** Shows both the full size of a torrent and the exact size of only the files you picked.

## [v1.0.5] - 2026-12-18

### Fixed
- **Accurate Monthly Quota Counter:** Session/month usage now counts strictly newly received network bytes (`downloaded_delta` via HTTP chunk reads and `librqbit` `fetched_bytes`), never pre-existing partial files or full torrent size estimates.
- **Exact Resume Progress on Reopen:** Download progress (`bytes_done`, `bytes_total`) and quota counters flush periodically (every 2 seconds) and in `on_exit()` before exit, restoring exact progress bars and percentages after reopening the app.
- **Live Checking Progress:** Fast torrent verification displays a dedicated `CHECKING` status badge, `"Checking existing files..."`, and live `Checking X.X%` progress bar polled every 150ms while keeping download speed at `0 B/s`.
- **Single-Window Windows Launch:** Enabled `#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]` so Windows release builds launch cleanly without an empty black console window behind the app.
- **Tighter Performance & Size Ceilings:** Capped binary/package size budgets within +3% of `v1.0.4` across Linux (`<= 18.50 MiB`), macOS (`<= 12.35 MiB`), and Windows (`<= 11.15 MiB` binary, `<= 5.27 MiB` zip, `<= 5.77 MiB` setup `.exe`) alongside narrowed microbenchmark ceilings.

## [v1.0.4] - 2026-12-17

### Added
- **Zero-Overhead Desktop UI Upgrade (`src/ui/gui.rs`):**
  - Rounded slate dark & light theme styling with improved spacing and padding.
  - Rounded download cards with colored status pills (`DOWNLOADING`, `COMPLETED`, `PAUSED`, `FAILED`, `QUEUED`, `STOPPED`).
  - Live **ETA** estimation (`format_eta`) alongside progress bars, transferred bytes, speed, and priority.
  - Right-click context menu on download cards (`Start` / `Pause`, `Open Folder`, `Copy Source URL`, `Remove...`).
  - Global bottom status bar showing active downloads, aggregate throughput, quota usage, an `Open Folder` button, and shortcut hints.
  - Keyboard shortcuts when no input box is focused: `Space` (Start/Pause selected download) and `Delete` (remove confirmation).
- **OS & Domain Helpers:**
  - Non-blocking native file manager opener (`open_folder_in_file_manager`) supporting Linux (`xdg-open`), Windows (`explorer`), and macOS (`open`).
  - Pure integer `format_eta` formatter in `src/domain/mod.rs`.
- **Strict Size, Performance & Architecture Budget Enforcement:**
  - Added `scripts/check-budgets.py` (`static`, `bench`, `size`) and `scripts/dev.sh budgets` command.
  - Added `--json` output mode plus `parse_content_range` and `render_summary` benchmarks to `benches/core_benchmarks.rs`.
  - Wired strict binary, package archive, static rule, and benchmark `ns/op` gates into CI and Linux/Windows packagers.

## [v1.0.3] - 2026-12-16

### Security & Reliability
- Achieved SonarCloud Quality Gate pass (**Security A**, 0 security issues, 0 hotspots) and split complex GUI/domain helpers below cognitive complexity limits.
- Replaced `unmarked`/`/tmp` path handling in scripts and pinned all GitHub Actions workflows to 40-character commit SHAs.

## [v1.0.2] - 2026-12-15

### Added
- Persistent BitTorrent `.torrent` file selection and HTTP resume metadata across app restarts via SQLite migrations.
- Fixed drag-and-drop `.torrent` inspection on desktop and registered `.torrent` / `magnet:` OS launch handlers (`v1.0.1` -> `v1.0.2`).

## [v1.0.1] - 2026-12-14

### Added
- Minimal Windows (`zip` + Inno Setup `.exe` installer) and Linux (`zip` + `install-linux.sh`) release packaging scripts and GitHub Actions release workflow.
- Rebranded application to **BioTorrent**.

## [v1.0.0] - 2026-12-13

### Added
- Initial public release with hybrid HTTP/HTTPS (range resume, rate throttling, atomic `.part` writes) and BitTorrent (`librqbit` with selective file downloads via `only_files`) engines, SQLite persistence, schedules, quotas, native browser messaging, and desktop `egui` shell.
