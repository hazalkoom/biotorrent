//! Native `tao`/`wry` window loop, custom `biotorrent://` protocol, and OS file dialogs.

use std::borrow::Cow;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tao::dpi::LogicalSize;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tao::window::WindowBuilder;
use wry::http::{Response, StatusCode, header};
use wry::{WebContext, WebViewBuilder};

use crate::adapters::artwork::fallback_svg;
use crate::adapters::handoff::{DesktopOwner, HandoffRequest};
use crate::adapters::os::LaunchIntent;
use crate::application::{AppService, DownloadStore};
use crate::domain::DownloadId;
use crate::domain::media_title::{MediaCategory, parse_media_title};
use crate::ui::gui::DesktopApp;
use crate::ui::gui::artwork::{ArtworkLookup, ArtworkSearchResult};
use crate::ui::gui::drops;
use crate::ui::gui::dto::webview_data_dir;
use crate::ui::gui::live_updates::{ProgressDelivery, push_state};

const INDEX_HTML: &[u8] = include_bytes!("../../../assets/ui/index.html");
const STYLES_CSS: &[u8] = include_bytes!("../../../assets/ui/styles.css");
const FORMAT_JS: &[u8] = include_bytes!("../../../assets/ui/format.js");
const DROP_JS: &[u8] = include_bytes!("../../../assets/ui/drop.js");
const VIEWS_JS: &[u8] = include_bytes!("../../../assets/ui/views.js");
const MODALS_JS: &[u8] = include_bytes!("../../../assets/ui/modals.js");
const APP_JS: &[u8] = include_bytes!("../../../assets/ui/app.js");
const HERO_JPG: &[u8] = include_bytes!("../../../assets/ui/hero.jpg");

pub(super) enum UserEvent {
    Ipc(String),
    Handoff(HandoffRequest),
    DropReady,
    BrowseResult(PathBuf),
    ArtworkReady(DownloadId),
    ArtworkCandidatesReady(ArtworkSearchResult),
    LocalArtworkPicked {
        request: Arc<DownloadId>,
        path: PathBuf,
    },
}

pub(super) fn serve_protocol_request(
    uri_path: &str,
    shared: &Arc<Mutex<ArtworkLookup>>,
) -> Response<Cow<'static, [u8]>> {
    let clean = uri_path.split('?').next().unwrap_or(uri_path);
    let (body, mime): (Cow<'static, [u8]>, &'static str) = match clean {
        "/" | "/index.html" => (Cow::Borrowed(INDEX_HTML), "text/html; charset=utf-8"),
        "/styles.css" => (Cow::Borrowed(STYLES_CSS), "text/css; charset=utf-8"),
        "/format.js" => (
            Cow::Borrowed(FORMAT_JS),
            "application/javascript; charset=utf-8",
        ),
        "/drop.js" => (
            Cow::Borrowed(DROP_JS),
            "application/javascript; charset=utf-8",
        ),
        "/views.js" => (
            Cow::Borrowed(VIEWS_JS),
            "application/javascript; charset=utf-8",
        ),
        "/modals.js" => (
            Cow::Borrowed(MODALS_JS),
            "application/javascript; charset=utf-8",
        ),
        "/app.js" => (
            Cow::Borrowed(APP_JS),
            "application/javascript; charset=utf-8",
        ),
        "/hero.jpg" => (Cow::Borrowed(HERO_JPG), "image/jpeg"),
        path if path.starts_with("/artwork/") => {
            let raw_id = path.trim_start_matches("/artwork/");
            let (bytes, content_type) = serve_artwork_bytes(raw_id, shared);
            (Cow::Owned(bytes), content_type)
        }
        _ => {
            return Response::builder()
                .status(StatusCode::NOT_FOUND)
                .header(header::CONTENT_TYPE, "text/plain")
                .body(Cow::Borrowed(&b"Not Found"[..]))
                .unwrap_or_default();
        }
    };

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, mime)
        .header(header::CACHE_CONTROL, "no-cache")
        .body(body)
        .unwrap_or_default()
}

fn serve_artwork_bytes(
    raw_id: &str,
    shared: &Arc<Mutex<ArtworkLookup>>,
) -> (Vec<u8>, &'static str) {
    let id = raw_id.parse::<u64>().ok().map(DownloadId::new);
    if let (Some(id), Ok(guard)) = (id, shared.lock()) {
        if let Some(resolver) = &guard.resolver
            && let Some(hit) = resolver.cached_artwork(id)
        {
            return hit;
        }
        let title = guard
            .titles
            .get(&id)
            .map(String::as_str)
            .unwrap_or("BioTorrent");
        let parsed = parse_media_title(title);
        return (
            fallback_svg(title, parsed.category).into_bytes(),
            "image/svg+xml",
        );
    }
    (
        fallback_svg("BioTorrent", MediaCategory::Generic).into_bytes(),
        "image/svg+xml",
    )
}

/// Opens the native `wry` + `tao` desktop window with the Ember Glassmorphism WebView UI.
///
/// # Errors
///
/// Returns an error string if window or WebView creation fails.
pub fn launch_window<S: DownloadStore + 'static>(service: AppService<S>) -> Result<(), String> {
    launch_window_with_torrent(service, None)
}

/// Opens the desktop window and, when `initial_torrent` is `Some`, opens the `.torrent`
/// file-selection modal immediately on startup.
///
/// # Errors
///
/// Returns an error string if window or WebView creation fails.
pub fn launch_window_with_torrent<S: DownloadStore + 'static>(
    service: AppService<S>,
    initial_torrent: Option<PathBuf>,
) -> Result<(), String> {
    let intents = initial_torrent
        .into_iter()
        .map(LaunchIntent::OpenTorrentFile)
        .collect();
    run_window(service, intents, None)
}

/// Opens the primary desktop and routes startup and subsequent requests to the same queue.
///
/// # Errors
///
/// Returns an error if window, WebView or handoff listener setup fails.
pub fn launch_desktop<S: DownloadStore + 'static>(
    service: AppService<S>,
    intents: Vec<LaunchIntent>,
    owner: DesktopOwner,
) -> Result<(), String> {
    run_window(service, intents, Some(owner))
}

fn run_window<S: DownloadStore + 'static>(
    service: AppService<S>,
    intents: Vec<LaunchIntent>,
    owner: Option<DesktopOwner>,
) -> Result<(), String> {
    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();
    let mut app = DesktopApp::new(service);
    app.set_event_proxy(proxy.clone());

    let window = WindowBuilder::new()
        .with_title("BioTorrent")
        .with_inner_size(LogicalSize::new(1280.0, 780.0))
        .with_min_inner_size(LogicalSize::new(920.0, 600.0))
        .build(&event_loop)
        .map_err(|err| format!("failed to create window: {err}"))?;

    let artwork_shared = Arc::clone(&app.artwork_shared);
    let ipc_proxy = proxy.clone();

    #[cfg(target_os = "windows")]
    let entry_url = "http://biotorrent.localhost/";
    #[cfg(not(target_os = "windows"))]
    let entry_url = "biotorrent://localhost/";

    let webview_dir = webview_data_dir(&app.os_paths);
    let _ = std::fs::create_dir_all(&webview_dir);
    let mut web_context = WebContext::new(Some(webview_dir));

    let builder = WebViewBuilder::new_with_web_context(&mut web_context)
        .with_custom_protocol(String::from("biotorrent"), move |_id, request| {
            serve_protocol_request(request.uri().path(), &artwork_shared)
        })
        .with_ipc_handler(move |request| {
            let body = drops::bounded_ipc_body(request.body()).to_owned();
            let _ = ipc_proxy.send_event(UserEvent::Ipc(body));
        })
        .with_url(entry_url);

    #[cfg(target_os = "linux")]
    let webview = {
        use tao::platform::unix::WindowExtUnix;
        use wry::WebViewBuilderExtUnix;
        let vbox = window
            .default_vbox()
            .ok_or_else(|| String::from("GTK window container is unavailable"))?;
        builder
            .build_gtk(vbox)
            .map_err(|err| format!("failed to build WebView: {err}"))?
    };

    #[cfg(not(target_os = "linux"))]
    let webview = builder
        .build(&window)
        .map_err(|err| format!("failed to build WebView: {err}"))?;

    let mut listener = owner
        .map(|owner| {
            let proxy = event_loop.create_proxy();
            owner.listen(move |request| {
                let _ = proxy.send_event(UserEvent::Handoff(request));
            })
        })
        .transpose()?;
    app.handle_launch_intents(intents);
    let mut delivery = ProgressDelivery::default();

    let _web_context = web_context;
    event_loop.run(move |event, _, control_flow| {
        match event {
            Event::UserEvent(event) => {
                let refresh = match event {
                    UserEvent::Ipc(msg) => {
                        app.handle_ipc_json(&msg);
                        true
                    }
                    UserEvent::Handoff(request) => {
                        let activate = app.handle_live_handoff(request);
                        if activate {
                            window.set_minimized(false);
                            window.set_focus();
                        }
                        activate
                    }
                    UserEvent::BrowseResult(path) => {
                        app.open_torrent_preview(&path);
                        true
                    }
                    UserEvent::DropReady => app.drain_drop_events(),
                    UserEvent::ArtworkReady(id) => {
                        app.bump_artwork_revision(id);
                        true
                    }
                    UserEvent::ArtworkCandidatesReady(result) => {
                        app.apply_artwork_candidates(result)
                    }
                    UserEvent::LocalArtworkPicked { request, path } => {
                        app.apply_local_artwork(&request, &path)
                    }
                };
                if refresh {
                    push_state(&mut app, &webview, &mut delivery, true);
                    // Consume the one-shot source reveal so it is never re-sent on later ticks.
                    app.clear_revealed_source();
                }
            }
            Event::MainEventsCleared if app.tick_background() || delivery.retry => {
                push_state(&mut app, &webview, &mut delivery, false);
            }
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                let _ = &_web_context;
                app.shutdown();
                // Keep exclusive ownership through the final persistence pass.
                drop(listener.take());
                *control_flow = ControlFlow::Exit;
                return;
            }
            _ => {}
        }
        *control_flow = if delivery.retry {
            ControlFlow::WaitUntil(Instant::now() + Duration::from_millis(200))
        } else {
            app.event_loop_control_flow()
        };
    });
}

fn run_file_dialog_command(program: &str, args: &[&str]) -> Option<PathBuf> {
    let out = std::process::Command::new(program)
        .args(args)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let path = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    (!path.is_empty()).then(|| PathBuf::from(path))
}

pub(super) fn pick_image_file_dialog() -> Option<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        run_file_dialog_command(
            "zenity",
            &[
                "--file-selection",
                "--title=Select cover artwork image",
                "--file-filter=Images (*.jpg *.jpeg *.png *.webp) | *.jpg *.jpeg *.png *.webp",
            ],
        )
    }
    #[cfg(target_os = "windows")]
    {
        let script = "Add-Type -AssemblyName System.Windows.Forms; $d = New-Object System.Windows.Forms.OpenFileDialog; $d.Filter = 'Images (*.jpg;*.jpeg;*.png;*.webp)|*.jpg;*.jpeg;*.png;*.webp'; if ($d.ShowDialog() -eq 'OK') { Write-Output $d.FileName }";
        run_file_dialog_command("powershell", &["-NoProfile", "-Command", script])
    }
    #[cfg(target_os = "macos")]
    {
        run_file_dialog_command(
            "osascript",
            &[
                "-e",
                "POSIX path of (choose file of type {\"public.image\"} with prompt \"Select cover artwork image\")",
            ],
        )
    }
}

pub(super) fn pick_torrent_file_dialog() -> Option<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        run_file_dialog_command(
            "zenity",
            &[
                "--file-selection",
                "--title=Select a .torrent file",
                "--file-filter=Torrent files (*.torrent) | *.torrent",
            ],
        )
        .or_else(|| run_file_dialog_command("kdialog", &["--getopenfilename", ".", "*.torrent"]))
    }
    #[cfg(target_os = "windows")]
    {
        let script = "Add-Type -AssemblyName System.Windows.Forms; $d = New-Object System.Windows.Forms.OpenFileDialog; $d.Filter = 'Torrent files (*.torrent)|*.torrent'; if ($d.ShowDialog() -eq 'OK') { Write-Output $d.FileName }";
        run_file_dialog_command("powershell", &["-NoProfile", "-Command", script])
    }
    #[cfg(target_os = "macos")]
    {
        run_file_dialog_command(
            "osascript",
            &[
                "-e",
                "POSIX path of (choose file of type {\"torrent\"} with prompt \"Select a .torrent file\")",
            ],
        )
    }
}
