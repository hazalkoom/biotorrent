//! Binary entry point for Rustorrent.
//!
//! Keeps startup wiring thin: constructs adapters, wires application services, and delegates
//! presentation to [`rustorrent::ui`].

use std::process::ExitCode;

use rustorrent::adapters::InMemoryStore;
use rustorrent::application::AppService;
use rustorrent::domain::DownloadKind;
use rustorrent::ui;

fn main() -> ExitCode {
    if let Err(err) = run() {
        eprintln!("rustorrent startup error: {err}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

/// Wires the tracer-bullet application and either prints a headless `--summary` or opens the
/// native `eframe` desktop window.
fn run() -> Result<(), String> {
    let store = InMemoryStore::new();
    let mut service = AppService::new(store);

    service
        .add_download("fedora-workstation.iso", DownloadKind::Http)
        .map_err(|err| err.to_string())?;
    service
        .add_download("rustorrent-sample.torrent", DownloadKind::Torrent)
        .map_err(|err| err.to_string())?;

    // `--summary` lets CI and headless terminals run a smoke check without X11/Wayland.
    if std::env::args().any(|arg| arg == "--summary") {
        let summary = ui::render_summary(service.list_downloads());
        print!("{summary}");
        return Ok(());
    }

    ui::gui::launch_window(service).map_err(|err| err.to_string())
}
