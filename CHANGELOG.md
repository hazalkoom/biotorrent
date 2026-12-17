# Changelog

All notable user-facing changes to **BioTorrent** are documented in this file.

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
