//! Binary entry point for BioTorrent.
//!
//! Explicit CLI modes and browser Native Messaging launches are handled before
//! desktop startup. Only the desktop owner runs recovery for a profile.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::collections::VecDeque;
use std::path::PathBuf;
use std::process::ExitCode;

use rustorrent::adapters::InMemoryStore;
use rustorrent::adapters::browser::hosts::{DEFAULT_FIREFOX_EXTENSION_ID, install_browser_hosts};
use rustorrent::adapters::browser::{
    NativeRequest, NativeResponse, handle_request, is_browser_host_launch, is_ping_request,
    read_frame, render_chromium_host_manifest, render_firefox_host_manifest, write_frame,
};
use rustorrent::adapters::handoff::{DesktopRoute, HandoffCommand, route};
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
        eprintln!("biotorrent error: {err}");
        let paths = AppPaths::resolve();
        let _ = std::fs::create_dir_all(&paths.data_dir);
        let _ = std::fs::write(paths.data_dir.join("startup-error.log"), &err);
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();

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

    #[cfg(target_os = "linux")]
    if args.iter().any(|arg| arg == "--install-desktop-entry") {
        let exe = std::env::current_exe()
            .map_err(|err| format!("failed to locate desktop executable: {err}"))?;
        rustorrent::adapters::os::install_linux_desktop_entry(
            &AppPaths::linux_applications_dir(),
            &exe,
        )?;
        return Ok(());
    }

    if args.iter().any(|arg| arg == "--print-windows-reg") {
        let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("rustorrent.exe"));
        print!("{}", render_windows_reg_file(&exe));
        return Ok(());
    }

    if args.iter().any(|arg| arg == "--native-host") || is_browser_host_launch(&args) {
        return run_native_host();
    }

    if let Some(pos) = args.iter().position(|arg| arg == "--remote-api") {
        let bind_override = args.get(pos + 1).filter(|s| !s.starts_with("--"));
        return run_remote_api(bind_override.map(String::as_str));
    }

    if let Some(pos) = args
        .iter()
        .position(|arg| arg == "--print-firefox-manifest")
    {
        let ext_id = args
            .get(pos + 1)
            .ok_or_else(|| String::from("usage: biotorrent --print-firefox-manifest <EXT_ID>"))?;
        let json = render_firefox_host_manifest(&native_host_path()?, ext_id)?;
        println!("{json}");
        return Ok(());
    }

    if let Some(pos) = args
        .iter()
        .position(|arg| arg == "--print-chromium-manifest")
    {
        let origin = args
            .get(pos + 1)
            .ok_or_else(|| String::from("usage: biotorrent --print-chromium-manifest <ORIGIN>"))?;
        let json = render_chromium_host_manifest(&native_host_path()?, origin)?;
        println!("{json}");
        return Ok(());
    }

    if args.iter().any(|arg| arg == "--install-browser-hosts") {
        let mut firefox_id = String::from(DEFAULT_FIREFOX_EXTENSION_ID);
        let mut chromium_origins = Vec::new();
        let mut iter = args.iter().skip(1);
        while let Some(arg) = iter.next() {
            match arg.as_str() {
                "--firefox-id" => {
                    firefox_id = iter
                        .next()
                        .ok_or_else(|| String::from("missing value for --firefox-id"))?
                        .clone();
                }
                "--chromium-origin" => {
                    chromium_origins.push(
                        iter.next()
                            .ok_or_else(|| String::from("missing value for --chromium-origin"))?
                            .clone(),
                    );
                }
                _ => {}
            }
        }
        let exe = PathBuf::from(native_host_path()?);
        let base_dir = if cfg!(windows) {
            AppPaths::resolve().data_dir
        } else {
            std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .ok_or_else(|| String::from("could not resolve home directory"))?
        };
        for line in install_browser_hosts(&exe, &base_dir, &firefox_id, &chromium_origins)? {
            println!("installed {line}");
        }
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

    run_desktop(&args)
}

fn run_desktop(args: &[String]) -> Result<(), String> {
    let paths = AppPaths::resolve();
    let mut pending = VecDeque::new();
    for mut intent in args.iter().filter_map(|arg| parse_launch_intent(arg)) {
        if let LaunchIntent::OpenTorrentFile(path) = &mut intent {
            // The running desktop can have a different working directory.
            *path = std::path::absolute(path.as_path())
                .map_err(|err| format!("failed to resolve torrent path: {err}"))?;
            if path.to_str().is_none() {
                return Err("torrent path must be valid UTF-8".into());
            }
        }
        pending.push_back(intent);
    }

    let mut rejected = false;
    loop {
        let command = pending
            .pop_front()
            .map_or(HandoffCommand::Focus, HandoffCommand::Open);
        match route(&paths.data_dir, &command)? {
            DesktopRoute::Primary(owner) => {
                // Only the current and remaining arguments still need to be processed.
                if let HandoffCommand::Open(intent) = command {
                    pending.push_front(intent);
                }
                let store = SqliteStore::open(&paths.db_path)?;
                return ui::gui::launch_desktop(AppService::new(store), pending.into(), owner);
            }
            DesktopRoute::Forwarded(response) => rejected |= !response.ok,
        }
        if pending.is_empty() {
            break;
        }
    }
    if rejected {
        return Err(
            "Desktop rejected a request. Check the torrent preview or download queue.".into(),
        );
    }
    Ok(())
}

// A relative fallback or lossy conversion can point the browser at a different binary.
fn native_host_path() -> Result<String, String> {
    std::env::current_exe()
        .map_err(|err| format!("failed to locate native host executable: {err}"))?
        .into_os_string()
        .into_string()
        .map_err(|_| "native host executable path must be valid UTF-8".to_string())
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
/// Only length-prefixed JSON frames go to stdout. Framing errors terminate the
/// host, while request errors get a framed reply.
fn run_native_host() -> Result<(), String> {
    let paths = AppPaths::resolve();
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut reader = stdin.lock();
    let mut writer = stdout.lock();

    while let Some(request) = read_frame(&mut reader)? {
        let response = route_browser_request(&paths, request);
        write_frame(&mut writer, &response)?;
    }

    Ok(())
}

fn route_browser_request(paths: &AppPaths, request: NativeRequest) -> NativeResponse {
    let ping = is_ping_request(&request);
    let command = HandoffCommand::Browser(request);
    let unavailable = || {
        if ping {
            NativeResponse::pong(false)
        } else {
            NativeResponse::err("Could not confirm the request. Check the queue before retrying.")
        }
    };
    // A missing reply can mean the desktop accepted the request. Never replay it locally.
    match (route(&paths.data_dir, &command), command) {
        (Ok(DesktopRoute::Forwarded(response)), _) => response,
        (Ok(DesktopRoute::Primary(_owner)), HandoffCommand::Browser(_)) if ping => {
            // Never open SQLite or launch a window just to answer a browser liveness probe.
            NativeResponse::pong(false)
        }
        (Ok(DesktopRoute::Primary(_owner)), HandoffCommand::Browser(request)) => {
            // Keep ownership through the write, then release it before waiting on stdio.
            match SqliteStore::open_auxiliary(&paths.db_path) {
                Ok(store) => handle_request(&mut AppService::new(store), request),
                Err(_) => unavailable(),
            }
        }
        _ => unavailable(),
    }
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
/// Bearer tokens are stored solely in the owner-only credentials file and are never written to
/// stdout or stderr logs.
fn run_remote_api(bind_override: Option<&str>) -> Result<(), String> {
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
    let store = SqliteStore::open_auxiliary(&paths.db_path)?;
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
            "BioTorrent LAN Remote listening on http://{}",
            handle.local_addr
        );
        if newly_provisioned {
            eprintln!(
                "Remote API tokens were provisioned and saved to the owner-only credentials file in your BioTorrent data directory."
            );
        } else {
            eprintln!(
                "Remote API tokens loaded from the owner-only credentials file in your BioTorrent data directory."
            );
        }
        eprintln!("Press Ctrl-C to stop.");
        std::future::pending::<()>().await;
        handle.shutdown();
        Ok(())
    })
}
