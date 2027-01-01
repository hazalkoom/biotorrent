//! Cover artwork resolution, search picker state, and background fetch coordination.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use crate::adapters::artwork::{ArtworkCandidate, ArtworkResolver};
use crate::application::DownloadStore;
use crate::domain::media_title::{MediaCategory, parse_media_title};
use crate::domain::network::KillSwitchDecision;
use crate::domain::{Download, DownloadId};

use super::DesktopApp;
use super::dto::ArtworkPickerStateDto;
use super::webview::{UserEvent, pick_image_file_dialog};

pub(super) struct ArtworkSearchResult {
    pub(super) request: Arc<DownloadId>,
    pub(super) candidates: Vec<ArtworkCandidate>,
}

pub(super) struct ArtworkPicker {
    // An event can already be queued when its worker is aborted. A fresh allocation
    // distinguishes even identical searches for the same download.
    pub(super) request: Arc<DownloadId>,
    pub(super) search: Option<tokio::task::JoinHandle<()>>,
    pub(super) state: ArtworkPickerStateDto,
}

impl ArtworkPicker {
    pub(super) fn new(id: DownloadId, query: String, category: String) -> Self {
        Self {
            request: Arc::new(id),
            search: None,
            state: ArtworkPickerStateDto {
                download_id: id.as_u64(),
                query,
                category,
                loading: true,
                candidates: Vec::new(),
            },
        }
    }
}

impl Drop for ArtworkPicker {
    fn drop(&mut self) {
        if let Some(search) = &self.search {
            search.abort();
        }
    }
}

/// Shared read-only artwork lookup cache so the custom protocol handler never blocks the main thread.
pub(super) struct ArtworkLookup {
    pub(super) resolver: Option<ArtworkResolver>,
    pub(super) titles: HashMap<DownloadId, String>,
}

pub(super) fn build_artwork_resolver(
    data_dir: &Path,
    proxy_url: Option<&str>,
    tmdb_token: Option<&str>,
) -> Option<ArtworkResolver> {
    let art_dir = data_dir.join("artwork");
    let token = tmdb_token.map(ToOwned::to_owned);
    ArtworkResolver::new(art_dir, proxy_url)
        .ok()
        .map(|r| r.with_tmdb_token(token))
}

pub(super) fn parse_category_param(raw: &str) -> Option<MediaCategory> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "show" | "tv" => Some(MediaCategory::Show),
        "movie" => Some(MediaCategory::Movie),
        "game" => Some(MediaCategory::Game),
        "anime" => Some(MediaCategory::Anime),
        _ => None,
    }
}

impl<S: DownloadStore> DesktopApp<S> {
    pub(super) fn sync_artwork_title(&self, id: DownloadId) {
        if let Some(dl) = self.service.list_downloads().iter().find(|d| d.id() == id)
            && let Ok(mut guard) = self.artwork_shared.lock()
        {
            guard.titles.insert(id, dl.name().to_owned());
        }
    }

    pub(super) fn bump_artwork_revision(&mut self, id: DownloadId) {
        let entry = self.artwork_revisions.entry(id).or_insert(0);
        *entry = entry.saturating_add(1);
    }

    pub(super) fn spawn_artwork_fetch(&self, id: DownloadId, force: bool) {
        if (!self.auto_fetch_artwork && !force) || self.artwork_resolver.is_none() {
            return;
        }
        if self.service.network_policy().kill_switch_enabled
            && matches!(
                self.service.evaluate_kill_switch(&(self.interface_probe)()),
                KillSwitchDecision::Block { .. }
            )
        {
            return;
        }
        let Some(resolver) = self.artwork_resolver.clone() else {
            return;
        };
        let Some(title) = self
            .service
            .list_downloads()
            .iter()
            .find(|d| d.id() == id)
            .map(|d| d.name().to_owned())
        else {
            return;
        };
        let file_paths: Vec<String> = self
            .torrent_files
            .get(&id)
            .map(|entries| entries.iter().map(|e| e.relative_path.clone()).collect())
            .unwrap_or_default();
        let Some(runtime) = &self.runtime else {
            return;
        };
        let proxy = self.event_proxy.clone();
        runtime.spawn(async move {
            let path_refs: Vec<&str> = file_paths.iter().map(String::as_str).collect();
            if resolver
                .fetch_and_cache_with_files(id, &title, &path_refs, force)
                .await
                .is_ok()
                && let Some(p) = proxy
            {
                let _ = p.send_event(UserEvent::ArtworkReady(id));
            }
        });
    }

    pub(super) fn rebuild_artwork_resolver(&mut self) {
        let resolver = build_artwork_resolver(
            &self.os_paths.data_dir,
            self.service.network_policy().proxy_url.as_deref(),
            self.service.tmdb_token(),
        );
        self.artwork_resolver = resolver.clone();
        if let Ok(mut guard) = self.artwork_shared.lock() {
            guard.resolver = resolver;
        }
    }

    pub(super) fn save_tmdb_token(&mut self, token: String) {
        let trimmed = token.trim().to_owned();
        let next = (!trimmed.is_empty()).then_some(trimmed);
        let configured = next.is_some();
        if let Err(err) = self.service.set_tmdb_token(next) {
            self.last_error = Some(err);
            return;
        }
        self.rebuild_artwork_resolver();
        self.status_message = Some(String::from(if configured {
            "TMDB token saved locally."
        } else {
            "TMDB token cleared."
        }));
    }

    pub(super) fn spawn_artwork_search(&mut self, id: DownloadId, query: String, category: String) {
        let parsed_cat = parse_category_param(&category);
        let Some(raw_title) = self
            .service
            .list_downloads()
            .iter()
            .find(|d| d.id() == id)
            .map(Download::name)
        else {
            self.last_error = Some(String::from("Download no longer available."));
            return;
        };
        let year = crate::domain::media_title::extract_release_year(&query.to_ascii_lowercase())
            .or_else(|| {
                crate::domain::media_title::extract_release_year(&raw_title.to_ascii_lowercase())
            });
        let q = if query.trim().is_empty() {
            parse_media_title(raw_title).query
        } else {
            query.trim().to_owned()
        };
        let picker = self
            .artwork_picker
            .insert(ArtworkPicker::new(id, q, category));
        let (Some(resolver), Some(runtime), Some(proxy)) = (
            self.artwork_resolver.clone(),
            &self.runtime,
            self.event_proxy.clone(),
        ) else {
            picker.state.loading = false;
            self.last_error = Some(String::from("Artwork search is unavailable."));
            return;
        };
        let request = Arc::clone(&picker.request);
        let q = picker.state.query.clone();
        picker.search = Some(runtime.spawn(async move {
            let candidates = resolver.search_candidates(&q, parsed_cat, year).await;
            let _ = proxy.send_event(UserEvent::ArtworkCandidatesReady(ArtworkSearchResult {
                request,
                candidates,
            }));
        }));
    }

    pub(super) fn apply_artwork_candidates(&mut self, result: ArtworkSearchResult) -> bool {
        let Some(picker) = self.artwork_picker.as_mut() else {
            return false;
        };
        if !picker.state.loading || !Arc::ptr_eq(&picker.request, &result.request) {
            return false;
        }
        picker.search = None;
        picker.state.loading = false;
        picker.state.candidates = result.candidates;
        true
    }

    pub(super) fn spawn_apply_artwork_url(&mut self, id: DownloadId, image_url: String) {
        self.artwork_picker = None;
        let Some(resolver) = self.artwork_resolver.clone() else {
            return;
        };
        let Some(runtime) = &self.runtime else {
            return;
        };
        let proxy = self.event_proxy.clone();
        runtime.spawn(async move {
            if resolver
                .fetch_from_url_and_cache(id, &image_url)
                .await
                .is_ok()
                && let Some(p) = proxy
            {
                let _ = p.send_event(UserEvent::ArtworkReady(id));
            }
        });
    }

    pub(super) fn spawn_local_artwork_picker(&self, id: DownloadId) {
        let Some(picker) = self.artwork_picker.as_ref().filter(|p| *p.request == id) else {
            return;
        };
        let request = Arc::clone(&picker.request);
        let Some(proxy) = self.event_proxy.clone() else {
            return;
        };
        std::thread::spawn(move || {
            if let Some(path) = pick_image_file_dialog() {
                let _ = proxy.send_event(UserEvent::LocalArtworkPicked { request, path });
            }
        });
    }

    pub(super) fn apply_local_artwork(&mut self, request: &Arc<DownloadId>, path: &Path) -> bool {
        let Some(picker) = self.artwork_picker.as_ref() else {
            return false;
        };
        if !Arc::ptr_eq(&picker.request, request) {
            return false;
        }
        let id = *picker.request;
        let Some(resolver) = &self.artwork_resolver else {
            return false;
        };
        match std::fs::read(path) {
            Ok(bytes) => match resolver.save_custom_artwork(id, &bytes) {
                Ok(_) => {
                    self.artwork_picker = None;
                    self.bump_artwork_revision(id);
                    self.status_message = Some(String::from("Custom cover artwork applied."));
                }
                Err(err) => self.last_error = Some(err),
            },
            Err(err) => self.last_error = Some(format!("Failed to read image: {err}")),
        }
        true
    }
}
