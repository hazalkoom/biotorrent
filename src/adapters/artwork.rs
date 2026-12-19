//! Keyless public cover art resolver with bounded local disk caching and procedural SVG fallback.
//!
//! Safety & privacy invariants:
//! - Only the cleaned public title query from [`parse_media_title_with_files`] is transmitted (never magnet
//!   hashes, tracker URLs, passkeys, or local filesystem paths).
//! - Honors configured HTTP/HTTPS proxy URLs and fails closed if a proxy URL is invalid or SOCKS5.
//! - Caps response bodies strictly at [`MAX_IMAGE_BYTES`] (2 MiB) while streaming chunks and
//!   validates JPEG/PNG/WebP magic bytes before persisting to disk.
//! - Writes cached files atomically inside `cache_dir` so corrupted/partial images are never served.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::Url;

use crate::domain::DownloadId;
use crate::domain::media_title::{MediaCategory, parse_media_title_with_files};
use crate::domain::network::validate_proxy_url;

/// Strict upper bound on downloaded or custom cover art payload size (2 MiB).
pub const MAX_IMAGE_BYTES: usize = 2 * 1024 * 1024;
const MAX_JSON_BYTES: usize = 512 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const CACHE_EXTENSIONS: [&str; 3] = ["jpg", "png", "webp"];
const USER_AGENT: &str = "BioTorrent/1.0 (desktop download manager; cover-art cache)";

/// Configurable upstream base URLs so integration tests can target a local mock HTTP server.
#[derive(Debug, Clone)]
pub struct ArtworkEndpoints {
    /// Steam Storefront search base URL (`https://store.steampowered.com`).
    pub steam_base: String,
    /// Steam static header CDN base URL (`https://cdn.cloudflare.steamstatic.com`).
    pub steam_cdn_base: String,
    /// TVmaze API base URL (`https://api.tvmaze.com`).
    pub tvmaze_base: String,
    /// Jikan (MyAnimeList) API base URL (`https://api.jikan.moe`).
    pub jikan_base: String,
    /// Wikipedia MediaWiki API base URL (`https://en.wikipedia.org`).
    pub wikipedia_base: String,
    /// TMDB REST API base URL (`https://api.themoviedb.org`).
    pub tmdb_base: String,
    /// TMDB widescreen image base URL (`https://image.tmdb.org/t/p/w780`).
    pub tmdb_image_base: String,
}

impl Default for ArtworkEndpoints {
    fn default() -> Self {
        Self {
            steam_base: String::from("https://store.steampowered.com"),
            steam_cdn_base: String::from("https://cdn.cloudflare.steamstatic.com"),
            tvmaze_base: String::from("https://api.tvmaze.com"),
            jikan_base: String::from("https://api.jikan.moe"),
            wikipedia_base: String::from("https://en.wikipedia.org"),
            tmdb_base: String::from("https://api.themoviedb.org"),
            tmdb_image_base: String::from("https://image.tmdb.org/t/p/w780"),
        }
    }
}

/// Candidate cover image returned for the interactive "Change Cover Art" picker modal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtworkCandidate {
    /// Display title returned by the metadata provider.
    pub title: String,
    /// Optional 4-digit release/first-air year.
    pub year: Option<String>,
    /// Provider label (`TMDB TV`, `TMDB Movie`, `TVmaze`, `Steam`, `Jikan`, `Wikipedia`).
    pub source: String,
    /// Direct HTTP/HTTPS URL for preview and download.
    pub image_url: String,
}

/// Detects JPEG, PNG, or WebP format from raw magic bytes, returning `(extension, mime_type)`.
pub fn detect_image_format(bytes: &[u8]) -> Option<(&'static str, &'static str)> {
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some(("jpg", "image/jpeg"));
    }
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        return Some(("png", "image/png"));
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some(("webp", "image/webp"));
    }
    None
}

/// Keyless cover art resolver backed by local disk cache.
#[derive(Clone)]
pub struct ArtworkResolver {
    client: reqwest::Client,
    cache_dir: PathBuf,
    endpoints: ArtworkEndpoints,
    tmdb_token: Option<String>,
}

impl ArtworkResolver {
    /// Creates a resolver targeting public keyless endpoints and honoring `proxy_url`.
    ///
    /// # Errors
    ///
    /// Returns an error if `proxy_url` is invalid or SOCKS5, or if client construction fails.
    pub fn new(cache_dir: PathBuf, proxy_url: Option<&str>) -> Result<Self, String> {
        Self::with_endpoints(cache_dir, proxy_url, ArtworkEndpoints::default())
    }

    /// Creates a resolver with custom endpoint base URLs (used for deterministic mock tests).
    ///
    /// # Errors
    ///
    /// Returns an error if `proxy_url` is invalid or SOCKS5, or if client construction fails.
    pub fn with_endpoints(
        cache_dir: PathBuf,
        proxy_url: Option<&str>,
        endpoints: ArtworkEndpoints,
    ) -> Result<Self, String> {
        let mut builder = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .redirect(reqwest::redirect::Policy::limited(5))
            .timeout(REQUEST_TIMEOUT);

        if let Some(raw) = proxy_url.map(str::trim).filter(|s| !s.is_empty()) {
            let normalized = validate_proxy_url(raw)?;
            if normalized.starts_with("socks5://") || normalized.starts_with("socks5h://") {
                return Err(String::from(
                    "cover art lookup requires an http:// or https:// proxy URL; refusing to bypass proxy",
                ));
            }
            let proxy = reqwest::Proxy::all(&normalized)
                .map_err(|err| format!("failed to configure artwork proxy: {err}"))?;
            builder = builder.proxy(proxy);
        }

        let client = builder
            .build()
            .map_err(|err| format!("failed to build artwork HTTP client: {err}"))?;

        Ok(Self {
            client,
            cache_dir,
            endpoints,
            tmdb_token: None,
        })
    }

    /// Configures an optional TMDB v4 Read Access Token (JWT) or v3 API key.
    #[must_use]
    pub fn with_tmdb_token(mut self, token: Option<String>) -> Self {
        self.tmdb_token = token.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty());
        self
    }

    /// Returns `true` when a local TMDB token or API key is configured.
    pub const fn has_tmdb_token(&self) -> bool {
        self.tmdb_token.is_some()
    }

    /// Returns cached cover art bytes and MIME type for `id`, without performing any network I/O.
    pub fn cached_artwork(&self, id: DownloadId) -> Option<(Vec<u8>, &'static str)> {
        let raw_id = id.as_u64();
        for ext in CACHE_EXTENSIONS {
            let path = self.cache_dir.join(format!("{raw_id}.{ext}"));
            if let Ok(bytes) = std::fs::read(&path)
                && bytes.len() <= MAX_IMAGE_BYTES
                && let Some((_, mime)) = detect_image_format(&bytes)
            {
                return Some((bytes, mime));
            }
        }
        None
    }

    /// Validates and atomically stores user-provided cover artwork bytes for `id`.
    ///
    /// # Errors
    ///
    /// Returns an error if the image exceeds [`MAX_IMAGE_BYTES`], fails magic-byte verification,
    /// or cannot be written to disk.
    pub fn save_custom_artwork(&self, id: DownloadId, bytes: &[u8]) -> Result<PathBuf, String> {
        if bytes.is_empty() || bytes.len() > MAX_IMAGE_BYTES {
            return Err(format!(
                "artwork size must be between 1 and {MAX_IMAGE_BYTES} bytes"
            ));
        }
        let Some((ext, _)) = detect_image_format(bytes) else {
            return Err(String::from(
                "unsupported artwork format (expected JPEG, PNG, or WebP)",
            ));
        };
        write_cache_atomic(&self.cache_dir, id, ext, bytes)
    }

    /// Resolves cover artwork for `raw_title`, caches it on disk, and returns `(bytes, mime_type)`.
    ///
    /// Checks the local cache first so repeated lookups perform zero network requests.
    ///
    /// # Errors
    ///
    /// Returns an error if no provider returned a valid image within size and timeout limits.
    pub async fn fetch_and_cache(
        &self,
        id: DownloadId,
        raw_title: &str,
    ) -> Result<(Vec<u8>, &'static str), String> {
        self.fetch_and_cache_with_options(id, raw_title, false)
            .await
    }

    /// Resolves cover artwork for `raw_title`, optionally bypassing the existing disk cache when
    /// `force_refresh` is `true`.
    ///
    /// # Errors
    ///
    /// Returns an error if no provider returned a valid image within size and timeout limits.
    pub async fn fetch_and_cache_with_options(
        &self,
        id: DownloadId,
        raw_title: &str,
        force_refresh: bool,
    ) -> Result<(Vec<u8>, &'static str), String> {
        self.fetch_and_cache_with_files(id, raw_title, &[], force_refresh)
            .await
    }

    /// Resolves cover artwork using both `raw_title` and internal torrent `file_paths` to
    /// disambiguate short single-word titles (e.g., `"Lost"`).
    ///
    /// # Errors
    ///
    /// Returns an error if no provider returned a valid image within size and timeout limits.
    pub async fn fetch_and_cache_with_files(
        &self,
        id: DownloadId,
        raw_title: &str,
        file_paths: &[&str],
        force_refresh: bool,
    ) -> Result<(Vec<u8>, &'static str), String> {
        if !force_refresh && let Some(hit) = self.cached_artwork(id) {
            return Ok(hit);
        }

        let parsed = parse_media_title_with_files(raw_title, file_paths);
        if parsed.query.is_empty() {
            return Err(String::from("empty media title query"));
        }

        let image_url = self
            .resolve_image_url(&parsed.query, parsed.category, parsed.year)
            .await
            .ok_or_else(|| format!("no cover artwork found for '{}'", parsed.query))?;

        self.fetch_from_url_and_cache(id, &image_url).await
    }

    /// Downloads a specific candidate `image_url`, validates magic bytes & 2 MiB size limit,
    /// and caches it atomically under `id`.
    ///
    /// # Errors
    ///
    /// Returns an error if the URL is invalid, exceeds 2 MiB, fails image validation, or cannot
    /// be written to disk.
    pub async fn fetch_from_url_and_cache(
        &self,
        id: DownloadId,
        image_url: &str,
    ) -> Result<(Vec<u8>, &'static str), String> {
        let bytes = self.fetch_bounded(image_url, MAX_IMAGE_BYTES).await?;
        let Some((ext, mime)) = detect_image_format(&bytes) else {
            return Err(String::from(
                "upstream artwork payload failed image magic-byte validation",
            ));
        };
        let _ = write_cache_atomic(&self.cache_dir, id, ext, &bytes)?;
        Ok((bytes, mime))
    }

    /// Searches configured cover art providers and returns up to 8 deduplicated candidates for
    /// the interactive "Change Cover Art" picker modal.
    pub async fn search_candidates(
        &self,
        query: &str,
        category: Option<MediaCategory>,
        year: Option<u16>,
    ) -> Vec<ArtworkCandidate> {
        let q = query.trim();
        if q.is_empty() {
            return Vec::new();
        }
        let mut results: Vec<ArtworkCandidate> = Vec::new();
        match category.unwrap_or(MediaCategory::Generic) {
            MediaCategory::Show => {
                results.extend(self.search_tmdb("tv", "TMDB TV", q, year, 5).await);
                results.extend(self.search_tvmaze_candidates(q, 4).await);
            }
            MediaCategory::Movie => {
                results.extend(self.search_tmdb("movie", "TMDB Movie", q, year, 5).await);
                results.extend(self.search_tmdb("tv", "TMDB TV", q, year, 2).await);
            }
            MediaCategory::Game => {
                results.extend(self.search_steam_candidates(q, 6).await);
            }
            MediaCategory::Anime => {
                results.extend(self.search_tmdb("tv", "TMDB TV", q, year, 4).await);
                if let Some(url) = self.lookup_jikan(q).await {
                    results.push(ArtworkCandidate {
                        title: q.to_owned(),
                        year: year.map(|y| y.to_string()),
                        source: String::from("Jikan"),
                        image_url: url,
                    });
                }
            }
            MediaCategory::Generic => {
                results.extend(self.search_tmdb("tv", "TMDB TV", q, year, 3).await);
                results.extend(self.search_tmdb("movie", "TMDB Movie", q, year, 3).await);
                results.extend(self.search_tvmaze_candidates(q, 2).await);
                results.extend(self.search_steam_candidates(q, 2).await);
            }
        }
        if results.is_empty()
            && let Some(url) = self.lookup_wikipedia(q).await
        {
            results.push(ArtworkCandidate {
                title: q.to_owned(),
                year: None,
                source: String::from("Wikipedia"),
                image_url: url,
            });
        }
        dedup_candidates(results, 8)
    }

    async fn resolve_image_url(
        &self,
        query: &str,
        category: MediaCategory,
        year: Option<u16>,
    ) -> Option<String> {
        match category {
            MediaCategory::Game => {
                self.first_or_wiki(self.lookup_steam(query).await, query)
                    .await
            }
            MediaCategory::Show => {
                if let Some(c) = self
                    .search_tmdb("tv", "TMDB TV", query, year, 1)
                    .await
                    .into_iter()
                    .next()
                {
                    return Some(c.image_url);
                }
                self.first_or_wiki(self.lookup_tvmaze(query).await, query)
                    .await
            }
            MediaCategory::Movie => {
                if let Some(c) = self
                    .search_tmdb("movie", "TMDB Movie", query, year, 1)
                    .await
                    .into_iter()
                    .next()
                {
                    return Some(c.image_url);
                }
                self.first_or_wiki(None, query).await
            }
            MediaCategory::Anime => {
                if let Some(c) = self
                    .search_tmdb("tv", "TMDB TV", query, year, 1)
                    .await
                    .into_iter()
                    .next()
                {
                    return Some(c.image_url);
                }
                self.first_or_wiki(self.lookup_jikan(query).await, query)
                    .await
            }
            MediaCategory::Generic => {
                if let Some(c) = self
                    .search_tmdb("tv", "TMDB TV", query, year, 1)
                    .await
                    .into_iter()
                    .next()
                {
                    return Some(c.image_url);
                }
                if let Some(c) = self
                    .search_tmdb("movie", "TMDB Movie", query, year, 1)
                    .await
                    .into_iter()
                    .next()
                {
                    return Some(c.image_url);
                }
                match self.lookup_tvmaze(query).await {
                    Some(url) => Some(url),
                    None => {
                        self.first_or_wiki(self.lookup_steam(query).await, query)
                            .await
                    }
                }
            }
        }
    }

    async fn first_or_wiki(&self, primary: Option<String>, query: &str) -> Option<String> {
        match primary {
            Some(url) => Some(url),
            None => self.lookup_wikipedia(query).await,
        }
    }

    async fn fetch_json_with_bearer(&self, url: &Url, bearer: Option<&str>) -> Option<Value> {
        let mut req = self.client.get(url.clone());
        if let Some(tok) = bearer {
            req = req.bearer_auth(tok);
        }
        let mut resp = req.send().await.ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let mut buf = Vec::new();
        while let Some(chunk) = resp.chunk().await.ok()? {
            if buf.len().saturating_add(chunk.len()) > MAX_JSON_BYTES {
                return None;
            }
            buf.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&buf).ok()
    }

    async fn search_tmdb(
        &self,
        kind: &str,
        source_label: &str,
        query: &str,
        year: Option<u16>,
        limit: usize,
    ) -> Vec<ArtworkCandidate> {
        let Some(token) = self.tmdb_token.as_deref() else {
            return Vec::new();
        };
        let Ok(mut url) = Url::parse(&format!(
            "{}/3/search/{kind}",
            self.endpoints.tmdb_base.trim_end_matches('/')
        )) else {
            return Vec::new();
        };
        let is_jwt = token.starts_with("eyJ");
        {
            let mut pairs = url.query_pairs_mut();
            pairs.append_pair("query", query);
            if let Some(y) = year {
                let param = if kind == "tv" {
                    "first_air_date_year"
                } else {
                    "year"
                };
                pairs.append_pair(param, &y.to_string());
            }
            if !is_jwt {
                pairs.append_pair("api_key", token);
            }
        }
        let bearer = is_jwt.then_some(token);
        let Some(json) = self.fetch_json_with_bearer(&url, bearer).await else {
            return Vec::new();
        };
        let Some(items) = json.get("results").and_then(Value::as_array) else {
            return Vec::new();
        };
        let img_base = self.endpoints.tmdb_image_base.trim_end_matches('/');
        let mut scored: Vec<(i32, ArtworkCandidate)> = items
            .iter()
            .filter_map(|item| {
                let path = item
                    .get("backdrop_path")
                    .or_else(|| item.get("poster_path"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())?;
                let title = item
                    .get("name")
                    .or_else(|| item.get("title"))
                    .and_then(Value::as_str)
                    .unwrap_or(query);
                let date = item
                    .get("first_air_date")
                    .or_else(|| item.get("release_date"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let item_year = (date.len() >= 4).then(|| date[..4].to_owned());
                let pop = item
                    .get("popularity")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0)
                    .min(100.0) as u32;
                let mut score = score_title_match(query, title, pop);
                if item.get("backdrop_path").and_then(Value::as_str).is_some() {
                    score += 80;
                }
                if let (Some(want), Some(got)) = (year, item_year.as_deref())
                    && got == want.to_string()
                {
                    score += 120;
                }
                Some((
                    score,
                    ArtworkCandidate {
                        title: title.to_owned(),
                        year: item_year,
                        source: String::from(source_label),
                        image_url: format!("{img_base}{path}"),
                    },
                ))
            })
            .collect();
        scored.sort_by_key(|b| std::cmp::Reverse(b.0));
        scored.into_iter().take(limit).map(|(_, c)| c).collect()
    }

    async fn search_tvmaze_candidates(&self, query: &str, limit: usize) -> Vec<ArtworkCandidate> {
        let Ok(mut url) = Url::parse(&format!(
            "{}/search/shows",
            self.endpoints.tvmaze_base.trim_end_matches('/')
        )) else {
            return Vec::new();
        };
        url.query_pairs_mut().append_pair("q", query);
        let Some(json) = self.fetch_json(&url).await else {
            return Vec::new();
        };
        let Some(items) = json.as_array() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for item in items.iter().take(limit) {
            let Some(show) = item.get("show") else {
                continue;
            };
            let Some(name) = show.get("name").and_then(Value::as_str) else {
                continue;
            };
            let year = show
                .get("premiered")
                .and_then(Value::as_str)
                .filter(|d| d.len() >= 4)
                .map(|d| d[..4].to_owned());
            let url = if let Some(id) = show.get("id").and_then(Value::as_u64) {
                self.lookup_tvmaze_backdrop(id).await
            } else {
                None
            }
            .or_else(|| {
                show.get("image")
                    .and_then(|im| im.get("original").or_else(|| im.get("medium")))
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned)
            });
            if let Some(image_url) = url {
                out.push(ArtworkCandidate {
                    title: name.to_owned(),
                    year,
                    source: String::from("TVmaze"),
                    image_url,
                });
            }
        }
        out
    }

    async fn search_steam_candidates(&self, query: &str, limit: usize) -> Vec<ArtworkCandidate> {
        let Ok(mut url) = Url::parse(&format!(
            "{}/api/storesearch/",
            self.endpoints.steam_base.trim_end_matches('/')
        )) else {
            return Vec::new();
        };
        url.query_pairs_mut()
            .append_pair("term", query)
            .append_pair("l", "english")
            .append_pair("cc", "US");
        let Some(json) = self.fetch_json(&url).await else {
            return Vec::new();
        };
        let Some(items) = json.get("items").and_then(Value::as_array) else {
            return Vec::new();
        };
        let cdn = self.endpoints.steam_cdn_base.trim_end_matches('/');
        items
            .iter()
            .filter_map(|item| {
                let id = item.get("id").and_then(Value::as_u64)?;
                let name = item.get("name").and_then(Value::as_str)?;
                Some(ArtworkCandidate {
                    title: name.to_owned(),
                    year: None,
                    source: String::from("Steam"),
                    image_url: format!("{cdn}/steam/apps/{id}/header.jpg"),
                })
            })
            .take(limit)
            .collect()
    }

    async fn fetch_json(&self, url: &Url) -> Option<Value> {
        let body = self
            .fetch_bounded(url.as_str(), MAX_JSON_BYTES)
            .await
            .ok()?;
        serde_json::from_slice(&body).ok()
    }

    async fn fetch_bounded(&self, raw_url: &str, max_bytes: usize) -> Result<Vec<u8>, String> {
        let parsed = Url::parse(raw_url).map_err(|err| format!("invalid artwork URL: {err}"))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(String::from("artwork URL must use http:// or https://"));
        }

        let mut resp = self
            .client
            .get(parsed)
            .send()
            .await
            .map_err(|err| format!("artwork request failed: {err}"))?;

        if !resp.status().is_success() {
            return Err(format!("artwork HTTP status {}", resp.status()));
        }

        if let Some(len) = resp.content_length()
            && len > max_bytes as u64
        {
            return Err(format!("artwork response exceeds {max_bytes} byte limit"));
        }

        let mut buf = Vec::new();
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|err| format!("artwork stream read failed: {err}"))?
        {
            if buf.len().saturating_add(chunk.len()) > max_bytes {
                return Err(format!("artwork payload exceeds {max_bytes} byte limit"));
            }
            buf.extend_from_slice(&chunk);
        }
        Ok(buf)
    }

    async fn lookup_steam(&self, query: &str) -> Option<String> {
        let mut url = Url::parse(&format!(
            "{}/api/storesearch/",
            self.endpoints.steam_base.trim_end_matches('/')
        ))
        .ok()?;
        url.query_pairs_mut()
            .append_pair("term", query)
            .append_pair("l", "english")
            .append_pair("cc", "US");
        let json = self.fetch_json(&url).await?;
        let items = json.get("items")?.as_array()?;
        let query_lower = query.to_ascii_lowercase();
        let best = items.iter().max_by_key(|item| {
            let name = item.get("name").and_then(Value::as_str).unwrap_or("");
            let mut score = score_title_match(query, name, 0);
            let name_lower = name.to_ascii_lowercase();
            for noise in ["soundtrack", "ost", "demo", "playtest", "dlc"] {
                if name_lower.contains(noise) && !query_lower.contains(noise) {
                    score -= 400;
                }
            }
            score
        })?;
        if let Some(app_id) = best.get("id").and_then(Value::as_u64) {
            return Some(format!(
                "{}/steam/apps/{app_id}/header.jpg",
                self.endpoints.steam_cdn_base.trim_end_matches('/')
            ));
        }
        best.get("tiny_image")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
    }

    async fn lookup_tvmaze(&self, query: &str) -> Option<String> {
        let mut url = Url::parse(&format!(
            "{}/search/shows",
            self.endpoints.tvmaze_base.trim_end_matches('/')
        ))
        .ok()?;
        url.query_pairs_mut().append_pair("q", query);
        let json = self.fetch_json(&url).await?;
        let best_show = json
            .as_array()?
            .iter()
            .filter_map(|item| item.get("show"))
            .max_by_key(|show| {
                let name = show.get("name").and_then(Value::as_str).unwrap_or("");
                let weight = show.get("weight").and_then(Value::as_u64).unwrap_or(0) as u32;
                score_title_match(query, name, weight)
            })?;

        if let Some(show_id) = best_show.get("id").and_then(Value::as_u64)
            && let Some(backdrop) = self.lookup_tvmaze_backdrop(show_id).await
        {
            return Some(backdrop);
        }

        let image = best_show.get("image")?;
        image
            .get("original")
            .or_else(|| image.get("medium"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
    }

    async fn lookup_tvmaze_backdrop(&self, show_id: u64) -> Option<String> {
        let url = Url::parse(&format!(
            "{}/shows/{show_id}/images",
            self.endpoints.tvmaze_base.trim_end_matches('/')
        ))
        .ok()?;
        let images = self.fetch_json(&url).await?;
        let list = images.as_array()?;
        pick_best_tvmaze_image(list, "background")
            .or_else(|| pick_best_tvmaze_image(list, "banner"))
    }

    async fn lookup_jikan(&self, query: &str) -> Option<String> {
        let mut url = Url::parse(&format!(
            "{}/v4/anime",
            self.endpoints.jikan_base.trim_end_matches('/')
        ))
        .ok()?;
        url.query_pairs_mut()
            .append_pair("q", query)
            .append_pair("limit", "5");
        let json = self.fetch_json(&url).await?;
        let best = json.get("data")?.as_array()?.iter().max_by_key(|item| {
            let t1 = item.get("title").and_then(Value::as_str).unwrap_or("");
            let t2 = item
                .get("title_english")
                .and_then(Value::as_str)
                .unwrap_or("");
            let members = item.get("members").and_then(Value::as_u64).unwrap_or(0);
            let pop = (members / 5_000).min(100) as u32;
            score_title_match(query, t1, pop).max(score_title_match(query, t2, pop))
        })?;
        let images = best.get("images")?;
        images
            .get("webp")
            .and_then(|v| v.get("large_image_url"))
            .or_else(|| images.get("jpg").and_then(|v| v.get("large_image_url")))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
    }

    async fn lookup_wikipedia(&self, query: &str) -> Option<String> {
        let mut url = Url::parse(&format!(
            "{}/w/api.php",
            self.endpoints.wikipedia_base.trim_end_matches('/')
        ))
        .ok()?;
        url.query_pairs_mut()
            .append_pair("action", "query")
            .append_pair("generator", "search")
            .append_pair("gsrsearch", query)
            .append_pair("gsrlimit", "1")
            .append_pair("prop", "pageimages")
            .append_pair("piprop", "thumbnail")
            .append_pair("pithumbsize", "640")
            .append_pair("format", "json");
        let json = self.fetch_json(&url).await?;
        let pages = json.get("query")?.get("pages")?.as_object()?;
        pages
            .values()
            .next()?
            .get("thumbnail")?
            .get("source")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
    }
}

/// Scores how closely `candidate` matches `query`, using `popularity` (clamped to `0..=100`) as a
/// tie-breaker so iconic exact titles (e.g., `"Lost"`) beat spin-offs or loosely related results.
pub fn score_title_match(query: &str, candidate: &str, popularity: u32) -> i32 {
    let q_raw = query.trim().to_ascii_lowercase();
    let c_raw = candidate.trim().to_ascii_lowercase();
    let pop = popularity.min(100) as i32;
    if q_raw.is_empty() || c_raw.is_empty() {
        return pop;
    }
    if q_raw == c_raw {
        return 1000 + pop;
    }
    let q_norm = normalize_title(&q_raw);
    let c_norm = normalize_title(&c_raw);
    if !q_norm.is_empty() && q_norm == c_norm {
        return 850 + pop;
    }
    let len_diff = c_norm.len().abs_diff(q_norm.len()) as i32;
    if c_norm.starts_with(&q_norm) {
        return 300 - len_diff * 4 + pop;
    }
    if contains_word_phrase(&c_norm, &q_norm) {
        return 150 - len_diff * 2 + pop;
    }
    pop
}

fn normalize_title(lower: &str) -> String {
    let mut cleaned = String::with_capacity(lower.len());
    for ch in lower.chars() {
        if ch.is_ascii_alphanumeric() {
            cleaned.push(ch);
        } else {
            cleaned.push(' ');
        }
    }
    let joined = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    joined.strip_prefix("the ").unwrap_or(&joined).to_owned()
}

fn contains_word_phrase(haystack: &str, phrase: &str) -> bool {
    if phrase.is_empty() {
        return false;
    }
    let padded_h = format!(" {haystack} ");
    let padded_p = format!(" {phrase} ");
    padded_h.contains(&padded_p)
}

fn pick_best_tvmaze_image(images: &[Value], target_type: &str) -> Option<String> {
    let best = images
        .iter()
        .filter(|img| img.get("type").and_then(Value::as_str) == Some(target_type))
        .max_by_key(|img| {
            let is_main = i32::from(img.get("main").and_then(Value::as_bool).unwrap_or(false));
            let res = img.get("resolutions").and_then(|r| r.get("original"));
            let w = res
                .and_then(|o| o.get("width"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let h = res
                .and_then(|o| o.get("height"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let landscape_bonus = if w > h { 10 } else { 0 };
            (landscape_bonus + is_main, w)
        })?;
    let resolutions = best.get("resolutions")?;
    resolutions
        .get("medium")
        .or_else(|| resolutions.get("original"))
        .and_then(|r| r.get("url"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
}

fn dedup_candidates(items: Vec<ArtworkCandidate>, max: usize) -> Vec<ArtworkCandidate> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for item in items {
        if seen.insert(item.image_url.clone()) {
            out.push(item);
            if out.len() >= max {
                break;
            }
        }
    }
    out
}

fn write_cache_atomic(
    cache_dir: &Path,
    id: DownloadId,
    ext: &str,
    bytes: &[u8],
) -> Result<PathBuf, String> {
    std::fs::create_dir_all(cache_dir)
        .map_err(|err| format!("failed to create artwork cache dir: {err}"))?;
    let raw_id = id.as_u64();
    let final_path = cache_dir.join(format!("{raw_id}.{ext}"));
    let tmp_path = cache_dir.join(format!("{raw_id}.{ext}.tmp"));

    std::fs::write(&tmp_path, bytes)
        .map_err(|err| format!("failed to write temporary artwork file: {err}"))?;
    std::fs::rename(&tmp_path, &final_path)
        .map_err(|err| format!("failed to finalize cached artwork file: {err}"))?;

    for old_ext in CACHE_EXTENSIONS {
        if old_ext != ext {
            let _ = std::fs::remove_file(cache_dir.join(format!("{raw_id}.{old_ext}")));
        }
    }
    Ok(final_path)
}

/// Generates a local dark-ember procedural SVG cover card for offline or unknown downloads.
pub fn fallback_svg(title: &str, category: MediaCategory) -> String {
    let badge = match category {
        MediaCategory::Game => "GAME",
        MediaCategory::Show => "SHOW",
        MediaCategory::Anime => "ANIME",
        MediaCategory::Movie => "MOVIE",
        MediaCategory::Generic => "FILE",
    };
    let initials = extract_initials(title);
    let safe_initials = escape_xml(&initials);
    let safe_title = escape_xml(&truncate_chars(title.trim(), 28));

    let mut svg = String::with_capacity(640);
    let _ = write!(
        svg,
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 460 260\" width=\"460\" height=\"260\">"
    );
    let _ = write!(
        svg,
        "<defs><linearGradient id=\"bg\" x1=\"0\" y1=\"0\" x2=\"1\" y2=\"1\">"
    );
    let _ = write!(
        svg,
        "<stop offset=\"0%\" stop-color=\"#1a120d\"/><stop offset=\"100%\" stop-color=\"#0b0908\"/>"
    );
    let _ = write!(
        svg,
        "</linearGradient><radialGradient id=\"glow\" cx=\"82%\" cy=\"24%\" r=\"65%\">"
    );
    let _ = write!(
        svg,
        "<stop offset=\"0%\" stop-color=\"#f97316\" stop-opacity=\"0.55\"/>"
    );
    let _ = write!(
        svg,
        "<stop offset=\"100%\" stop-color=\"#f97316\" stop-opacity=\"0\"/>"
    );
    let _ = write!(svg, "</radialGradient></defs>");
    let _ = write!(
        svg,
        "<rect width=\"460\" height=\"260\" fill=\"url(#bg)\"/>"
    );
    let _ = write!(
        svg,
        "<rect width=\"460\" height=\"260\" fill=\"url(#glow)\"/>"
    );
    let _ = write!(
        svg,
        "<text x=\"28\" y=\"42\" fill=\"#fb923c\" font-family=\"sans-serif\" font-size=\"13\" font-weight=\"700\" letter-spacing=\"2\">{badge}</text>"
    );
    let _ = write!(
        svg,
        "<text x=\"28\" y=\"160\" fill=\"#f5f5f4\" font-family=\"sans-serif\" font-size=\"76\" font-weight=\"800\" opacity=\"0.92\">{safe_initials}</text>"
    );
    let _ = write!(
        svg,
        "<text x=\"28\" y=\"226\" fill=\"#a8a29e\" font-family=\"sans-serif\" font-size=\"16\" font-weight=\"600\">{safe_title}</text>"
    );
    let _ = write!(svg, "</svg>");
    svg
}

fn extract_initials(title: &str) -> String {
    let mut out = String::new();
    for word in title.split(|c: char| !c.is_alphanumeric()) {
        if let Some(ch) = word.chars().next() {
            out.push(ch.to_ascii_uppercase());
            if out.len() == 2 {
                break;
            }
        }
    }
    if out.is_empty() {
        String::from("BT")
    } else {
        out
    }
}

fn truncate_chars(input: &str, max_chars: usize) -> String {
    let mut iter = input.chars();
    let collected: String = iter.by_ref().take(max_chars).collect();
    if iter.next().is_some() {
        format!("{collected}...")
    } else {
        collected
    }
}

fn escape_xml(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detect_image_format_checks_magic_bytes() {
        assert_eq!(
            detect_image_format(&[0xFF, 0xD8, 0xFF, 0xE0]),
            Some(("jpg", "image/jpeg"))
        );
        assert_eq!(
            detect_image_format(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00]),
            Some(("png", "image/png"))
        );
        assert_eq!(
            detect_image_format(b"RIFF\x00\x00\x00\x00WEBP"),
            Some(("webp", "image/webp"))
        );
        assert_eq!(detect_image_format(b"<html>not an image</html>"), None);
    }

    #[test]
    fn fallback_svg_escapes_xml_metacharacters() {
        let svg = fallback_svg("A <B> & \"C\"", MediaCategory::Game);
        assert!(svg.contains("GAME"));
        assert!(svg.contains("&lt;B&gt; &amp; &quot;C&quot;"));
        assert!(!svg.contains("<B>"));
    }

    #[test]
    fn resolver_rejects_socks5_proxy_to_fail_closed() {
        let res = ArtworkResolver::new(
            std::env::temp_dir().join("biotorrent-artwork-socks-test"),
            Some("socks5://127.0.0.1:1080"),
        );
        assert!(res.is_err());
    }

    #[test]
    fn score_title_match_prefers_exact_title_over_spinoffs() {
        let exact = score_title_match("Lost", "Lost", 99);
        let spinoff = score_title_match("Lost", "Lost in Space", 85);
        let girl = score_title_match("Lost", "Lost Girl", 80);
        let with_the = score_title_match("Lost", "The Lost", 70);

        assert!(exact > with_the);
        assert!(exact > spinoff);
        assert!(exact > girl);
    }
}
