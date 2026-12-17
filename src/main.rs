//! Binary entry point for Rustorrent.
//!
//! Supports three modes:
//! - Default (no flags): opens the `eframe` desktop window.
//! - `--summary`: prints a headless tracer-bullet summary (no network, no GUI).
//! - `--download <URL> [SAVE_DIR]`: downloads one HTTP/HTTPS URL from the terminal with live
//!   progress output.

use std::path::PathBuf;
use std::process::ExitCode;

use rustorrent::adapters::InMemoryStore;
use rustorrent::adapters::http::{HttpDownloader, HttpResumeMeta, TransferEvent};
use rustorrent::adapters::os::{
    AppPaths, LaunchIntent, parse_launch_intent, render_linux_desktop_entry,
    render_windows_reg_file,
};
use rustorrent::adapters::persistence::SqliteStore;
use rustorrent::adapters::torrent::inspect_torrent_bytes;
use rustorrent::application::AppService;
use rustorrent::domain::{Download, DownloadId, DownloadKind, format_bytes};
use rustorrent::ui;
use tokio::sync::{mpsc, watch};

fn main() -> ExitCode {
    if let Err(err) = run() {
        eprintln!("rustorrent error: {err}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().collect();

    if args.iter().any(|arg| arg == "--summary") {
        let store = InMemoryStore::new();
        let mut service = AppService::new(store);
        service
            .add_download("fedora-workstation.iso", DownloadKind::Http)
            .map_err(|err| err.to_string())?;
        service
            .add_download("rustorrent-sample.torrent", DownloadKind::Torrent)
            .map_err(|err| err.to_string())?;
        print!("{}", ui::render_summary(service.list_downloads()));
        return Ok(());
    }

    if args.iter().any(|arg| arg == "--print-desktop-entry") {
        let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("rustorrent"));
        print!("{}", render_linux_desktop_entry(&exe));
        return Ok(());
    }

    if args.iter().any(|arg| arg == "--print-windows-reg") {
        let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("rustorrent.exe"));
        print!("{}", render_windows_reg_file(&exe));
        return Ok(());
    }

    if let Some(pos) = args.iter().position(|arg| arg == "--inspect-torrent") {
        let path = args
            .get(pos + 1)
            .ok_or_else(|| String::from("usage: rustorrent --inspect-torrent <PATH>"))?;
        let bytes = std::fs::read(path).map_err(|err| format!("failed to read '{path}': {err}"))?;
        let meta = inspect_torrent_bytes(&bytes)?;
        println!(
            "torrent: {} (info_hash: {}, total: {}, files: {})",
            meta.name,
            meta.info_hash,
            format_bytes(meta.total_bytes),
            meta.files.len()
        );
        for f in meta.files {
            println!(
                "  [{}] {} ({})",
                f.index,
                f.relative_path,
                format_bytes(f.length_bytes)
            );
        }
        return Ok(());
    }

    if let Some(pos) = args.iter().position(|arg| arg == "--download") {
        let url = args
            .get(pos + 1)
            .ok_or_else(|| String::from("usage: rustorrent --download <URL> [SAVE_DIR]"))?;
        let save_dir = args
            .get(pos + 2)
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("downloads"));
        return run_cli_download(url, save_dir);
    }

    let paths = AppPaths::resolve();
    let store = SqliteStore::open(&paths.db_path)?;
    let mut service = AppService::new(store);

    for arg in args.iter().skip(1) {
        if let Some(intent) = parse_launch_intent(arg) {
            match intent {
                LaunchIntent::OpenHttpUrl(url) => {
                    service
                        .add_http_download(&url, None)
                        .map_err(|err| err.to_string())?;
                }
                LaunchIntent::OpenMagnet(magnet) => {
                    service
                        .add_magnet_download(&magnet)
                        .map_err(|err| err.to_string())?;
                }
                LaunchIntent::OpenTorrentFile(path) => {
                    service
                        .add_torrent_file_download(&path)
                        .map_err(|err| err.to_string())?;
                }
            }
        }
    }

    ui::gui::launch_window(service).map_err(|err| err.to_string())
}

fn run_cli_download(url: &str, save_dir: PathBuf) -> Result<(), String> {
    let id = DownloadId::new(1);
    let dl = Download::with_url(id, url, None).map_err(|err| err.to_string())?;
    let name = dl.name().to_owned();
    let url = url.to_owned();

    let runtime = tokio::runtime::Runtime::new()
        .map_err(|err| format!("failed to start tokio runtime: {err}"))?;
    let downloader = HttpDownloader::new()?;

    runtime.block_on(async move {
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let (tx, mut rx) = mpsc::channel(64);

        let handle = tokio::spawn(async move {
            downloader
                .download(
                    id,
                    &url,
                    &save_dir,
                    &name,
                    HttpResumeMeta::default(),
                    cancel_rx,
                    tx,
                )
                .await
        });

        while let Some(event) = rx.recv().await {
            match event {
                TransferEvent::Progress(prog) => {
                    let total = prog
                        .bytes_total
                        .map(format_bytes)
                        .unwrap_or_else(|| String::from("unknown"));
                    println!(
                        "progress: {} / {} ({}/s)",
                        format_bytes(prog.bytes_done),
                        total,
                        format_bytes(prog.speed_bytes_per_sec)
                    );
                }
                TransferEvent::Completed {
                    final_path,
                    bytes_total,
                    ..
                } => {
                    println!(
                        "completed: {} ({})",
                        final_path.display(),
                        format_bytes(bytes_total)
                    );
                }
                TransferEvent::Paused { bytes_done, .. } => {
                    println!("paused at {}", format_bytes(bytes_done));
                }
                TransferEvent::Failed { error, .. } => {
                    return Err(error);
                }
            }
        }

        let _ = handle.await;
        Ok(())
    })
}
