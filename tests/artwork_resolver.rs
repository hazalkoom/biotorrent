//! Integration tests for [`ArtworkResolver`] using a local `axum` mock HTTP server.
//!
//! Zero external internet calls are made and no real API credentials are stored in tests.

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
const TINY_JPEG: &[u8] = &[0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F'];

#[derive(Clone)]
struct MockState {
    base_url: String,
    steam_hits: Arc<AtomicUsize>,
    tvmaze_hits: Arc<AtomicUsize>,
    tvmaze_images_hits: Arc<AtomicUsize>,
    tmdb_hits: Arc<AtomicUsize>,
}

fn mock_endpoints(base_url: &str) -> ArtworkEndpoints {
    ArtworkEndpoints {
        steam_base: base_url.to_owned(),
        steam_cdn_base: base_url.to_owned(),
        tvmaze_base: base_url.to_owned(),
        jikan_base: base_url.to_owned(),
        wikipedia_base: base_url.to_owned(),
        tmdb_base: base_url.to_owned(),
        tmdb_image_base: format!("{base_url}/t/p/w780"),
    }
}

async fn start_mock_server() -> (MockState, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind local mock");
    let addr = listener.local_addr().expect("local addr");
    let base_url = format!("http://{addr}");
    let state = MockState {
        base_url,
        steam_hits: Arc::new(AtomicUsize::new(0)),
        tvmaze_hits: Arc::new(AtomicUsize::new(0)),
        tvmaze_images_hits: Arc::new(AtomicUsize::new(0)),
        tmdb_hits: Arc::new(AtomicUsize::new(0)),
    };

    let app = Router::new()
        .route(
            "/api/storesearch/",
            get(|State(s): State<MockState>| async move {
                s.steam_hits.fetch_add(1, Ordering::SeqCst);
                let body = json!({
                    "items": [
                        { "id": 99999, "name": "Resident Evil 4 Soundtrack" },
                        { "id": 2050650, "name": "Resident Evil 4" }
                    ]
                });
                (
                    [(header::CONTENT_TYPE, "application/json")],
                    body.to_string(),
                )
            }),
        )
        .route(
            "/steam/apps/2050650/header.jpg",
            get(|| async { ([(header::CONTENT_TYPE, "image/jpeg")], TINY_JPEG).into_response() }),
        )
        .route(
            "/search/shows",
            get(|State(s): State<MockState>| async move {
                s.tvmaze_hits.fetch_add(1, Ordering::SeqCst);
                let body = json!([
                    {
                        "show": {
                            "id": 555,
                            "name": "Lost in Space",
                            "weight": 92,
                            "image": { "medium": format!("{}/img/wrong.png", s.base_url) }
                        }
                    },
                    {
                        "show": {
                            "id": 123,
                            "name": "Lost",
                            "weight": 99,
                            "image": { "medium": format!("{}/img/poster.png", s.base_url) }
                        }
                    }
                ]);
                (
                    [(header::CONTENT_TYPE, "application/json")],
                    body.to_string(),
                )
            }),
        )
        .route(
            "/shows/123/images",
            get(|State(s): State<MockState>| async move {
                s.tvmaze_images_hits.fetch_add(1, Ordering::SeqCst);
                let body = json!([
                    {
                        "type": "poster",
                        "main": true,
                        "resolutions": { "original": { "url": format!("{}/img/poster.png", s.base_url), "width": 680, "height": 1000 } }
                    },
                    {
                        "type": "background",
                        "main": true,
                        "resolutions": { "original": { "url": format!("{}/img/backdrop.jpg", s.base_url), "width": 1920, "height": 1080 } }
                    }
                ]);
                (
                    [(header::CONTENT_TYPE, "application/json")],
                    body.to_string(),
                )
            }),
        )
        .route(
            "/3/search/tv",
            get(|State(s): State<MockState>| async move {
                s.tmdb_hits.fetch_add(1, Ordering::SeqCst);
                let body = json!({
                    "results": [
                        { "name": "Lost in Space", "first_air_date": "2018-04-13", "popularity": 80.0, "backdrop_path": "/wrong_backdrop.jpg" },
                        { "name": "Lost", "first_air_date": "2004-09-22", "popularity": 98.0, "backdrop_path": "/lost_backdrop.jpg" }
                    ]
                });
                (
                    [(header::CONTENT_TYPE, "application/json")],
                    body.to_string(),
                )
            }),
        )
        .route(
            "/t/p/w780/lost_backdrop.jpg",
            get(|| async { ([(header::CONTENT_TYPE, "image/jpeg")], TINY_JPEG).into_response() }),
        )
        .route(
            "/t/p/w780/wrong_backdrop.jpg",
            get(|| async { ([(header::CONTENT_TYPE, "image/png")], TINY_PNG).into_response() }),
        )
        .route(
            "/img/backdrop.jpg",
            get(|| async { ([(header::CONTENT_TYPE, "image/jpeg")], TINY_JPEG).into_response() }),
        )
        .route(
            "/img/poster.png",
            get(|| async { ([(header::CONTENT_TYPE, "image/png")], TINY_PNG).into_response() }),
        )
        .route(
            "/img/wrong.png",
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

    let resolver =
        ArtworkResolver::with_endpoints(cache_dir.clone(), None, mock_endpoints(&state.base_url))
            .expect("build resolver");

    let (bytes, mime) = resolver
        .fetch_and_cache(
            DownloadId::new(7),
            "Resident Evil 4 Remake [FitGirl Repack]",
        )
        .await
        .expect("fetch artwork");
    assert_eq!(mime, "image/jpeg");
    assert_eq!(bytes, TINY_JPEG);
    assert_eq!(state.steam_hits.load(Ordering::SeqCst), 1);

    let (cached_bytes, cached_mime) = resolver
        .fetch_and_cache(
            DownloadId::new(7),
            "Resident Evil 4 Remake [FitGirl Repack]",
        )
        .await
        .expect("cached artwork");
    assert_eq!(cached_mime, "image/jpeg");
    assert_eq!(cached_bytes, TINY_JPEG);
    assert_eq!(state.steam_hits.load(Ordering::SeqCst), 1);

    let (refreshed, _) = resolver
        .fetch_and_cache_with_options(
            DownloadId::new(7),
            "Resident Evil 4 Remake [FitGirl Repack]",
            true,
        )
        .await
        .expect("force refresh");
    assert_eq!(refreshed, TINY_JPEG);
    assert_eq!(state.steam_hits.load(Ordering::SeqCst), 2);

    server.abort();
    let _ = std::fs::remove_dir_all(&cache_dir);
}

#[tokio::test]
async fn tvmaze_lookup_picks_exact_show_and_widescreen_background() {
    let (state, server) = start_mock_server().await;
    let cache_dir =
        std::env::temp_dir().join(format!("biotorrent-artwork-tv-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&cache_dir);

    let resolver =
        ArtworkResolver::with_endpoints(cache_dir.clone(), None, mock_endpoints(&state.base_url))
            .expect("build resolver");

    let (bytes, mime) = resolver
        .fetch_and_cache(DownloadId::new(9), "Lost.S01.1080p.BluRay.x265")
        .await
        .expect("fetch show backdrop");
    assert_eq!(mime, "image/jpeg");
    assert_eq!(bytes, TINY_JPEG);
    assert_eq!(state.tvmaze_hits.load(Ordering::SeqCst), 1);
    assert_eq!(state.tvmaze_images_hits.load(Ordering::SeqCst), 1);

    server.abort();
    let _ = std::fs::remove_dir_all(&cache_dir);
}

#[tokio::test]
async fn tmdb_tv_lookup_disambiguates_lost_via_file_list_and_returns_candidates() {
    let (state, server) = start_mock_server().await;
    let cache_dir =
        std::env::temp_dir().join(format!("biotorrent-artwork-tmdb-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&cache_dir);

    let resolver =
        ArtworkResolver::with_endpoints(cache_dir.clone(), None, mock_endpoints(&state.base_url))
            .expect("build resolver")
            .with_tmdb_token(Some(String::from("eyJ-synthetic-test-token")));

    let (bytes, mime) = resolver
        .fetch_and_cache_with_files(
            DownloadId::new(42),
            "Lost",
            &["Lost.S01E01.mkv", "Lost.S01E02.mkv"],
            true,
        )
        .await
        .expect("fetch tmdb backdrop");
    assert_eq!(mime, "image/jpeg");
    assert_eq!(bytes, TINY_JPEG);
    assert_eq!(state.tmdb_hits.load(Ordering::SeqCst), 1);

    let candidates = resolver
        .search_candidates("Lost", Some(MediaCategory::Show), Some(2004))
        .await;
    assert!(!candidates.is_empty());
    assert_eq!(candidates[0].title, "Lost");
    assert_eq!(candidates[0].year.as_deref(), Some("2004"));
    assert_eq!(candidates[0].source, "TMDB TV");

    let (picked, picked_mime) = resolver
        .fetch_from_url_and_cache(DownloadId::new(43), &candidates[0].image_url)
        .await
        .expect("fetch chosen candidate");
    assert_eq!(picked_mime, "image/jpeg");
    assert_eq!(picked, TINY_JPEG);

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
