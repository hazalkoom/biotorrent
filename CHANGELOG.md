# Changelog

All notable user-facing changes to **BioTorrent** are documented in this file.

## [Unreleased]

## [v1.3.2] - 2027-01-02

BioTorrent 1.3.2 gets the browser extension ready for official free browser stores with proper icons and a clear privacy policy.

### Added & Improved
- **Browser Extension Icons:** Added crisp BioTorrent icons so the extension is easy to recognize in your browser toolbar, menus, and store listings.
- **Plain-English Privacy Policy:** Added a clear privacy note explaining that the extension collects nothing, shows no ads, and only talks to BioTorrent on your own computer.
- **Ready for Free Browser Stores:** Updated the extension version and included the new icons and privacy note in the Linux and Windows packages.

## [v1.3.1] - 2027-01-02

BioTorrent 1.3.1 makes connecting Chrome, Brave, Microsoft Edge, and Firefox easy, with automatic setup during installation and a helpful choice popup whenever BioTorrent is open.

### Added & Improved
- **Ask Before Downloading (When BioTorrent Is Open):** Starting a normal download in Chrome, Brave, Microsoft Edge, or Firefox while BioTorrent is open pauses it and asks whether to use **BioTorrent** or **Browser (Normal)**. When BioTorrent is closed, nothing auto-opens and your browser downloads normally.
- **Right-Click Send Works Across All Browsers:** Right-clicking an `https://` or magnet link and choosing **Download with BioTorrent** sends it straight to your running BioTorrent window and brings it to the front.
- **Bundled Ready-to-Load Extensions:** The Linux and Windows packages now include ready-to-load `browser-extension-chromium` (for Chrome, Brave, Edge, and Chromium) and `browser-extension-firefox` folders—no renaming files or copying IDs.
- **Automatic Setup & 1-Click Button:** Running the Windows installer or Linux `install-linux.sh` registers all supported browsers automatically. You can also click **Enable Browser Extension (Chrome/Brave/Edge/Firefox)** anytime in **Settings → OS Integration**.

## [v1.3.0] - 2027-01-01

BioTorrent 1.3.0 makes dropping files and links effortless, keeps a single open window when launching new downloads, preserves your typing and scrolling during live updates, keeps torrent file lists available after restarts, and tidies up the app inside and out.

### Added & Improved
- **Drag & Drop Anywhere:** Drop `.torrent` files or web and magnet links anywhere on the BioTorrent window. A clear highlight shows where to release, oversized or unsupported items are caught cleanly, and pressing `Esc` cancels an import before it opens.
- **One Running Window:** Opening a `.torrent` file, clicking a magnet link, or sending a link from the browser extension now hands it straight to your already-open BioTorrent window instead of interfering with running downloads.
- **Smoother Live Updates:** Typing in Settings, searching, scrolling through torrent file lists, or choosing files in pop-ups no longer resets or steals focus while downloads update in the background.
- **Saved Proxy & Settings Safety:** Saving unrelated preferences keeps your saved proxy untouched unless you explicitly replace or clear it, and entering an invalid custom speed limit leaves your current cap unchanged.
- **Torrent File Lists Survive Restarts:** Your torrent file lists and selections stay visible and editable after restarting—even if you moved or deleted the original `.torrent` file from your computer.
- **Fairer Speed Limits & Queueing:** Shared speed caps divide fairly across active downloads, waiting downloads start automatically when a slot opens, and monthly usage counts failed or retried downloads accurately.
- **Cleaner Installers & File Handlers:** Consistent `BioTorrent` launchers and file associations on Linux (while leaving customized older shortcuts untouched), and portable Windows handler setup that stays accurate if you move the folder.
- **Cleaner Under the Hood:** Reorganized the app into smaller, focused pieces without removing any features, keeping BioTorrent small, fast, and easier to maintain.

## [v1.2.0] - 2026-12-24

BioTorrent 1.2.0 brings cleaner torrent status controls, faster file verification, reliable saved settings and schedules, and stronger privacy and download safety.

### Improved Torrent & Download Experience
- **Cleaner Statuses (`Finished`, `Paused`, `Seeding`):** Completed downloads now clearly say **Finished** without showing `0 B/s` download/upload speeds or `"Done left"`, and paused/stopped/queued items show their status cleanly.
- **Smarter `Pause All` & `Resume All`:** **Pause All** now pauses both active and queued downloads (and stops seeding), and both buttons automatically disable when there is nothing to pause or resume.
- **Clearer Checksum Checking:** While checking existing files, BioTorrent now shows the checksum verification progress (`Checked X / Y`) and disables **Stop** until checking finishes—then switches back to your selected download size.
- **Faster File Verification:** Unselected files in multi-file torrents are skipped immediately instead of being hashed, and disk reads/writes use faster lock-free positional I/O.
- **Accurate Monthly Quota & Saved Settings:** Your monthly quota now counts both downloaded and uploaded torrent traffic, and your preferences, schedules (using your local clock), seeding rules, and network settings all persist cleanly across restarts.
- **BioTorrent Downloads Folder:** Default downloads now go into your `BioTorrent` downloads folder.

### Fixed
- **Safer File & Torrent Cleanup:** Deleting a download with "Delete files" now reliably cleans up HTTP partial files and torrent folders without ever deleting your shared downloads folder or unverified files.
- **More Reliable Web Downloads:** Improved handling of server responses, timeouts, and resuming partial downloads without overwriting existing files.
- **Torrent Verification Rejects Short Payload Files:** Missing or truncated files are no longer zero-padded during piece checking.
- **Safer Shared Database Use:** Download IDs and startup migrations are serialized across the desktop app, remote API, and browser helper, and late events can no longer overwrite finished or paused downloads.

### Security
- **Safer Remote Downloads:** Links submitted through the opt-in LAN Remote API can no longer reach local, private, or cloud-metadata addresses.
- **Remote Access Tokens & Secrets:** Remote tokens are no longer reprinted on every start, and your TMDB key and raw magnet/signed download links are stored in an owner-only credentials file rather than in the download database.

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
