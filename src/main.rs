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

/// Runs the initial tracer-bullet pipeline end-to-end without `unwrap()` or `expect()`.
fn run() -> Result<(), rustorrent::domain::DomainError> {
    let store = InMemoryStore::new();
    let mut service = AppService::new(store);

    service.add_download("fedora-workstation.iso", DownloadKind::Http)?;
    service.add_download("rustorrent-sample.torrent", DownloadKind::Torrent)?;

    let summary = ui::render_summary(service.list_downloads());
    print!("{summary}");
    Ok(())
}
