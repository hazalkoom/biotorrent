//! Binary entry point for Rustorrent.
//!
//! Supports three modes:
//! - Default (no flags): opens the native `wry`/`tao` WebView desktop window.
//! - `--summary`: prints a headless tracer-bullet summary (no network, no GUI).
//! - `--download <URL> [SAVE_DIR]`: downloads one HTTP/HTTPS URL from the terminal with live
//!   progress output.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::path::PathBuf;
use std::process::ExitCode;

use rustorrent::adapters::InMemoryStore;
use rustorrent::adapters::browser::{
    handle_request, read_frame, render_chromium_host_manifest, render_firefox_host_manifest,
    write_frame,
};
use rustorrent::adapters::http::{HttpDownloader, HttpResumeMeta, TransferEvent};
use rustorrent::adapters::os::{
    AppPaths, LaunchIntent, parse_launch_intent, render_linux_desktop_entry,
    render_windows_reg_file,
};
use rustorrent::adapters::persistence::SqliteStore;
use rustorrent::adapters::remote::{
    RemoteConfig, RemoteState, TokenRegistry, TokenScope, start_remote_server,
};
use rustorrent::adapters::secrets::{CredentialStore, FileSecretStore};
use rustorrent::adapters::torrent::inspect_torrent_bytes;
use rustorrent::application::AppService;
use rustorrent::domain::{Download, DownloadId, DownloadKind, format_bytes};
use rustorrent::ui;
use tokio::sync::{mpsc, watch};

fn main() -> ExitCode {
    if let Err(err) = run() {
        eprintln!("rustorrent error: {err}");
        let paths = AppPaths::resolve();
        let _ = std::fs::create_dir_all(&paths.data_dir);
        let _ = std::fs::write(paths.data_dir.join("startup-error.log"), &err);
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

    if args.iter().any(|arg| arg == "--native-host") {
        return run_native_host();
    }

    if let Some(pos) = args.iter().position(|arg| arg == "--remote-api") {
        let bind_override = args.get(pos + 1).filter(|s| !s.starts_with("--"));
        let print_tokens = args.iter().any(|arg| arg == "--remote-print-tokens");
        return run_remote_api(bind_override.map(String::as_str), print_tokens);
    }

    if let Some(pos) = args
        .iter()
        .position(|arg| arg == "--print-firefox-manifest")
    {
        let ext_id = args
            .get(pos + 1)
            .ok_or_else(|| String::from("usage: rustorrent --print-firefox-manifest <EXT_ID>"))?;
        let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("rustorrent"));
        let json = render_firefox_host_manifest(&exe.to_string_lossy(), ext_id)?;
        println!("{json}");
        return Ok(());
    }

    if let Some(pos) = args
        .iter()
        .position(|arg| arg == "--print-chromium-manifest")
    {
        let origin = args
            .get(pos + 1)
            .ok_or_else(|| String::from("usage: rustorrent --print-chromium-manifest <ORIGIN>"))?;
        let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("rustorrent"));
        let json = render_chromium_host_manifest(&exe.to_string_lossy(), origin)?;
        println!("{json}");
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

    let mut initial_torrent: Option<PathBuf> = None;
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
                    initial_torrent = Some(path);
                }
            }
        }
    }

    ui::gui::launch_window_with_torrent(service, initial_torrent).map_err(|err| err.to_string())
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

        // budget-bounded: spawns a single CLI transfer task awaited below via `handle`.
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

/// Runs the Native Messaging host loop over `stdin`/`stdout`.
///
/// `stdout` is strictly reserved for 4-byte length-prefixed JSON frames;
/// any operational error is returned to `main()` and printed to `stderr`.
fn run_native_host() -> Result<(), String> {
    let paths = AppPaths::resolve();
    let store = SqliteStore::open(&paths.db_path)?;
    let mut service = AppService::new(store);

    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut reader = stdin.lock();
    let mut writer = stdout.lock();

    while let Some(request) = read_frame(&mut reader)? {
        let response = handle_request(&mut service, request);
        write_frame(&mut writer, &response)?;
    }

    Ok(())
}

/// Credential-store key for the Remote API control-scope bearer token.
const CONTROL_TOKEN_KEY: &str = "remote.control.token";
/// Credential-store key for the Remote API read-only-scope bearer token.
const READONLY_TOKEN_KEY: &str = "remote.readonly.token";

/// Loads the persisted Remote API bearer tokens, provisioning and persisting them on first use.
///
/// Tokens are generated once and stored in the owner-only credential file so they survive restarts
/// and clients do not need reconfiguring. Returns `(control, readonly, newly_provisioned)`.
fn provision_remote_tokens(store: &FileSecretStore) -> Result<(String, String, bool), String> {
    let control = store.get(CONTROL_TOKEN_KEY)?;
    let readonly = store.get(READONLY_TOKEN_KEY)?;
    if let (Some(control), Some(readonly)) = (control, readonly) {
        return Ok((control, readonly, false));
    }

    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id();
    let control = format!("rt-ctrl-{pid}-{nanos:x}");
    let readonly = format!("rt-read-{pid}-{:x}", nanos.wrapping_add(1));
    store.set(CONTROL_TOKEN_KEY, &control)?;
    store.set(READONLY_TOKEN_KEY, &readonly)?;
    Ok((control, readonly, true))
}

/// Runs the opt-in LAN remote management HTTP server until Ctrl-C.
///
/// When `print_tokens` is set the persisted tokens are echoed once for convenience; otherwise raw
/// secrets are never written to stderr so they cannot leak into logs or terminals (issue #27).
fn run_remote_api(bind_override: Option<&str>, print_tokens: bool) -> Result<(), String> {
    let mut config = RemoteConfig {
        enabled: true,
        ..RemoteConfig::default()
    };
    if let Some(raw) = bind_override {
        config.bind_addr = raw
            .parse()
            .map_err(|err| format!("invalid bind address '{raw}': {err}"))?;
    }

    let paths = AppPaths::resolve();
    let store = SqliteStore::open(&paths.db_path)?;
    let service = AppService::new(store);

    let secret_store = FileSecretStore::new(paths.secrets_file());
    let (control_secret, readonly_secret, newly_provisioned) =
        provision_remote_tokens(&secret_store)?;

    let mut tokens = TokenRegistry::default();
    tokens.issue_token(
        "cli-ctrl",
        "CLI Control",
        TokenScope::Control,
        &control_secret,
    );
    tokens.issue_token(
        "cli-read",
        "CLI ReadOnly",
        TokenScope::ReadOnly,
        &readonly_secret,
    );

    let state = RemoteState::new(service, tokens, config.rate_limit_per_minute);
    let runtime = tokio::runtime::Runtime::new()
        .map_err(|err| format!("failed to start tokio runtime: {err}"))?;

    runtime.block_on(async move {
        let mut handle = start_remote_server(&config, state).await?;
        eprintln!(
            "Rustorrent LAN Remote listening on http://{}",
            handle.local_addr
        );
        if newly_provisioned || print_tokens {
            eprintln!(
                "Remote API tokens were provisioned for this device and are shown only now; store them securely:"
            );
            eprintln!("Control Bearer token : {control_secret}");
            eprintln!("ReadOnly Bearer token: {readonly_secret}");
        } else {
            eprintln!(
                "Remote API tokens loaded from {} (run `biotorrent --remote-api --remote-print-tokens` to display them).",
                secret_store.path().display()
            );
        }
        eprintln!("Press Ctrl-C to stop.");
        std::future::pending::<()>().await;
        handle.shutdown();
        Ok(())
    })
}
