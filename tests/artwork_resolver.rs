//! Integration tests for [`ArtworkResolver`] using a local `axum` mock HTTP server.
//!
//! Zero external internet calls are made.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Router;
use axum::extract::State;
use axum::http::header;
use axum::response::IntoResponse;
use axum::routing::get;
use rustorrent::adapters::artwork::{ArtworkEndpoints, ArtworkResolver, fallback_svg};
use rustorrent::domain::DownloadId;
use rustorrent::domain::media_title::MediaCategory;
use serde_json::json;

const TINY_PNG: &[u8] = &[
    0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D', b'R',
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4,
    0x89,
];

#[derive(Clone)]
struct MockState {
    base_url: String,
    steam_hits: Arc<AtomicUsize>,
    tvmaze_hits: Arc<AtomicUsize>,
}

async fn start_mock_server() -> (MockState, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind local mock");
    let addr = listener.local_addr().expect("local addr");
    let base_url = format!("http://{addr}");
    let state = MockState {
        base_url: base_url.clone(),
        steam_hits: Arc::new(AtomicUsize::new(0)),
        tvmaze_hits: Arc::new(AtomicUsize::new(0)),
    };

    let app = Router::new()
        .route(
            "/api/storesearch/",
            get(|State(s): State<MockState>| async move {
                s.steam_hits.fetch_add(1, Ordering::SeqCst);
                let body = json!({
                    "items": [{
                        "id": 2050650,
                        "tiny_image": format!("{}/img/re4.png", s.base_url),
                    }]
                });
                (
                    [(header::CONTENT_TYPE, "application/json")],
                    body.to_string(),
                )
            }),
        )
        .route(
            "/search/shows",
            get(|State(s): State<MockState>| async move {
                s.tvmaze_hits.fetch_add(1, Ordering::SeqCst);
                let body = json!([{
                    "show": {
                        "image": {
                            "medium": format!("{}/img/show.png", s.base_url),
                        }
                    }
                }]);
                (
                    [(header::CONTENT_TYPE, "application/json")],
                    body.to_string(),
                )
            }),
        )
        .route(
            "/img/re4.png",
            get(|| async { ([(header::CONTENT_TYPE, "image/png")], TINY_PNG).into_response() }),
        )
        .route(
            "/img/show.png",
            get(|| async { ([(header::CONTENT_TYPE, "image/png")], TINY_PNG).into_response() }),
        )
        .route(
            "/img/bad.png",
            get(|| async {
                ([(header::CONTENT_TYPE, "image/png")], "not-an-image").into_response()
            }),
        )
        .with_state(state.clone());

    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    (state, handle)
}

#[tokio::test]
async fn steam_lookup_caches_image_and_skips_repeat_network_calls() {
    let (state, server) = start_mock_server().await;
    let cache_dir =
        std::env::temp_dir().join(format!("biotorrent-artwork-steam-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&cache_dir);

    let endpoints = ArtworkEndpoints {
        steam_base: state.base_url.clone(),
        steam_cdn_base: state.base_url.clone(),
        tvmaze_base: state.base_url.clone(),
        jikan_base: state.base_url.clone(),
        wikipedia_base: state.base_url.clone(),
    };
    let resolver = ArtworkResolver::with_endpoints(cache_dir.clone(), None, endpoints)
        .expect("build resolver");

    let (bytes, mime) = resolver
        .fetch_and_cache(
            DownloadId::new(7),
            "Resident Evil 4 Remake [FitGirl Repack]",
        )
        .await
        .expect("fetch artwork");
    assert_eq!(mime, "image/png");
    assert_eq!(bytes, TINY_PNG);
    assert_eq!(state.steam_hits.load(Ordering::SeqCst), 1);

    // Second call must hit disk cache with zero upstream requests.
    let (cached_bytes, cached_mime) = resolver
        .fetch_and_cache(
            DownloadId::new(7),
            "Resident Evil 4 Remake [FitGirl Repack]",
        )
        .await
        .expect("cached artwork");
    assert_eq!(cached_mime, "image/png");
    assert_eq!(cached_bytes, TINY_PNG);
    assert_eq!(state.steam_hits.load(Ordering::SeqCst), 1);

    server.abort();
    let _ = std::fs::remove_dir_all(&cache_dir);
}

#[tokio::test]
async fn tvmaze_lookup_resolves_tv_show_artwork() {
    let (state, server) = start_mock_server().await;
    let cache_dir =
        std::env::temp_dir().join(format!("biotorrent-artwork-tv-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&cache_dir);

    let endpoints = ArtworkEndpoints {
        steam_base: state.base_url.clone(),
        steam_cdn_base: state.base_url.clone(),
        tvmaze_base: state.base_url.clone(),
        jikan_base: state.base_url.clone(),
        wikipedia_base: state.base_url.clone(),
    };
    let resolver = ArtworkResolver::with_endpoints(cache_dir.clone(), None, endpoints)
        .expect("build resolver");

    let (bytes, mime) = resolver
        .fetch_and_cache(DownloadId::new(9), "Breaking.Bad.S01.1080p.BluRay.x265")
        .await
        .expect("fetch show artwork");
    assert_eq!(mime, "image/png");
    assert_eq!(bytes, TINY_PNG);
    assert_eq!(state.tvmaze_hits.load(Ordering::SeqCst), 1);

    server.abort();
    let _ = std::fs::remove_dir_all(&cache_dir);
}

#[tokio::test]
async fn invalid_custom_image_and_svg_escaping_are_enforced() {
    let cache_dir =
        std::env::temp_dir().join(format!("biotorrent-artwork-bad-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&cache_dir);

    let resolver = ArtworkResolver::new(cache_dir.clone(), None).expect("build resolver");
    assert!(
        resolver
            .save_custom_artwork(DownloadId::new(3), b"not-a-real-image")
            .is_err()
    );

    let path = resolver
        .save_custom_artwork(DownloadId::new(3), TINY_PNG)
        .expect("save valid png");
    assert!(path.exists());

    let svg = fallback_svg("Show <One> & \"Two\"", MediaCategory::Show);
    assert!(svg.contains("SHOW"));
    assert!(svg.contains("&lt;One&gt; &amp; &quot;Two&quot;"));

    let _ = std::fs::remove_dir_all(&cache_dir);
}
