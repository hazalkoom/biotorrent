//! Desktop GUI shell built with `eframe` / `egui`.
//!
//! Express.js + React mental model:
//! - Think of this module as a thin immediate-mode view that talks to [`AppService`] instead of
//!   a database. Every frame, `egui` re-draws the sidebar, list, and details panel from current
//!   state and collects user clicks into `UiAction` before mutating [`AppService`].
//! - Never perform blocking disk, SQLite, or network work inside `ui()`.

use eframe::egui;

use crate::application::{AppService, DownloadStore, RemoveMode};
use crate::domain::{Download, DownloadId, DownloadKind, DownloadStatus, Priority};

/// Left-sidebar navigation filter for the download list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NavSection {
    /// Show every download regardless of status.
    #[default]
    All,
    /// Show downloads currently transferring (`Downloading`).
    Active,
    /// Show downloads waiting in the queue (`Queued`).
    Queued,
    /// Show paused downloads (`Paused`).
    Paused,
    /// Show finished downloads (`Completed`).
    Completed,
}

impl NavSection {
    const ALL_SECTIONS: [Self; 5] = [
        Self::All,
        Self::Active,
        Self::Queued,
        Self::Paused,
        Self::Completed,
    ];

    const fn label(self) -> &'static str {
        match self {
            Self::All => "All downloads",
            Self::Active => "Active",
            Self::Queued => "Queued",
            Self::Paused => "Paused",
            Self::Completed => "Completed",
        }
    }

    const fn matches(self, status: DownloadStatus) -> bool {
        match self {
            Self::All => true,
            Self::Active => matches!(status, DownloadStatus::Downloading),
            Self::Queued => matches!(status, DownloadStatus::Queued),
            Self::Paused => matches!(status, DownloadStatus::Paused),
            Self::Completed => matches!(status, DownloadStatus::Completed),
        }
    }
}

/// Visual theme preference for the desktop shell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ThemeMode {
    /// Low-glare dark palette (default).
    #[default]
    Dark,
    /// High-contrast light palette.
    Light,
}

/// Action requested by clicking a widget during a UI frame.
///
/// Why this exists (borrow-checker rule):
/// While we iterate over `self.filtered_downloads()`, `self.service` is immutably borrowed.
/// Rust forbids mutating `self.service` inside that same loop. Collecting the clicked
/// [`UiAction`] first and applying it *after* the UI panels finish rendering keeps borrowing
/// clean and explicit.
enum UiAction {
    Start(DownloadId),
    Pause(DownloadId),
    Stop(DownloadId),
    SetPriority(DownloadId, Priority),
    RequestRemove(DownloadId),
    ConfirmRemove(RemoveMode),
    CancelRemove,
    Select(DownloadId),
}

/// Top-level `eframe` application state for Rustorrent's Milestone `0.0.2` shell.
pub struct RustorrentApp<S: DownloadStore> {
    service: AppService<S>,
    active_section: NavSection,
    theme: ThemeMode,
    search_query: String,
    selected_id: Option<DownloadId>,
    pending_remove: Option<DownloadId>,
    new_name: String,
    new_kind: DownloadKind,
    last_error: Option<String>,
}

impl<S: DownloadStore> RustorrentApp<S> {
    /// Creates a new GUI state wrapping the given [`AppService`].
    pub fn new(service: AppService<S>) -> Self {
        Self {
            service,
            active_section: NavSection::default(),
            theme: ThemeMode::default(),
            search_query: String::new(),
            selected_id: None,
            pending_remove: None,
            new_name: String::new(),
            new_kind: DownloadKind::Http,
            last_error: None,
        }
    }

    /// Validates and submits the current "Add download" form input to [`AppService`].
    ///
    /// Keeping this logic in a plain method (outside `egui` widget calls) lets unit tests verify
    /// form validation and state updates without needing a display server.
    pub fn submit_new_download(&mut self) {
        match self.service.add_download(&self.new_name, self.new_kind) {
            Ok(id) => {
                self.new_name.clear();
                self.last_error = None;
                self.selected_id = Some(id);
            }
            Err(err) => {
                self.last_error = Some(err.to_string());
            }
        }
    }

    /// Returns downloads matching the active [`NavSection`] and case-insensitive `search_query`.
    pub fn filtered_downloads(&self) -> Vec<&Download> {
        let query = self.search_query.trim().to_ascii_lowercase();
        self.service
            .list_downloads()
            .iter()
            .filter(|dl| self.active_section.matches(dl.status()))
            .filter(|dl| query.is_empty() || dl.name().to_ascii_lowercase().contains(&query))
            .collect()
    }

    /// Toggles between [`ThemeMode::Dark`] and [`ThemeMode::Light`].
    pub fn toggle_theme(&mut self) {
        self.theme = match self.theme {
            ThemeMode::Dark => ThemeMode::Light,
            ThemeMode::Light => ThemeMode::Dark,
        };
    }

    /// Completes a pending task removal with the user's chosen [`RemoveMode`].
    pub fn confirm_remove(&mut self, mode: RemoveMode) {
        let Some(id) = self.pending_remove.take() else {
            return;
        };
        match self.service.remove_download(id, mode) {
            Ok(_) => {
                if self.selected_id == Some(id) {
                    self.selected_id = None;
                }
                self.last_error = None;
            }
            Err(err) => {
                self.last_error = Some(err.to_string());
            }
        }
    }

    /// Returns the active [`ThemeMode`].
    pub const fn theme(&self) -> ThemeMode {
        self.theme
    }

    /// Returns the most recent user-visible validation or action error, if any.
    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    /// Returns a read-only slice of all downloads for testing or inspection.
    pub fn downloads(&self) -> &[Download] {
        self.service.list_downloads()
    }

    fn count_for(&self, section: NavSection) -> usize {
        self.service
            .list_downloads()
            .iter()
            .filter(|dl| section.matches(dl.status()))
            .count()
    }

    fn apply_action(&mut self, action: UiAction) {
        match action {
            UiAction::Start(id) => {
                self.last_error = self
                    .service
                    .start_download(id)
                    .err()
                    .map(|err| err.to_string());
            }
            UiAction::Pause(id) => {
                self.last_error = self
                    .service
                    .pause_download(id)
                    .err()
                    .map(|err| err.to_string());
            }
            UiAction::Stop(id) => {
                self.last_error = self
                    .service
                    .stop_download(id)
                    .err()
                    .map(|err| err.to_string());
            }
            UiAction::SetPriority(id, priority) => {
                self.last_error = self
                    .service
                    .set_priority(id, priority)
                    .err()
                    .map(|err| err.to_string());
            }
            UiAction::RequestRemove(id) => {
                self.pending_remove = Some(id);
            }
            UiAction::ConfirmRemove(mode) => {
                self.confirm_remove(mode);
            }
            UiAction::CancelRemove => {
                self.pending_remove = None;
            }
            UiAction::Select(id) => {
                self.selected_id = Some(id);
            }
        }
    }
}

impl<S: DownloadStore> eframe::App for RustorrentApp<S> {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let visuals = match self.theme {
            ThemeMode::Dark => egui::Visuals::dark(),
            ThemeMode::Light => egui::Visuals::light(),
        };
        ui.ctx().set_visuals(visuals);

        let mut pending_action: Option<UiAction> = None;

        // Left navigation sidebar: section filters + theme toggle.
        egui::Panel::left("sidebar")
            .resizable(false)
            .default_size(175.0)
            .show(ui, |ui| {
                ui.heading("Rustorrent");
                ui.separator();

                for section in NavSection::ALL_SECTIONS {
                    let count = self.count_for(section);
                    let label = format!("{} ({count})", section.label());
                    if ui
                        .selectable_label(self.active_section == section, label)
                        .clicked()
                    {
                        self.active_section = section;
                    }
                }

                ui.separator();
                let theme_label = match self.theme {
                    ThemeMode::Dark => "Theme: Dark (switch)",
                    ThemeMode::Light => "Theme: Light (switch)",
                };
                if ui.button(theme_label).clicked() {
                    self.toggle_theme();
                }
            });

        // Right details panel: shown whenever a valid task is selected.
        if let Some(selected_id) = self.selected_id
            && let Some(selected) = self
                .service
                .list_downloads()
                .iter()
                .find(|d| d.id() == selected_id)
        {
            egui::Panel::right("details")
                .default_size(250.0)
                .show(ui, |ui| {
                    ui.heading("Details");
                    ui.separator();
                    ui.label(format!("ID: {}", selected.id()));
                    ui.label(format!("Name: {}", selected.name()));
                    ui.label(format!("Type: {}", selected.kind()));
                    ui.label(format!("Status: {}", selected.status()));
                    let total = match selected.bytes_total() {
                        Some(bytes) => format!("{bytes} B"),
                        None => String::from("unknown"),
                    };
                    ui.label(format!("Progress: {} B / {total}", selected.bytes_done()));

                    ui.separator();
                    ui.label("Priority:");
                    ui.horizontal(|ui| {
                        for prio in [Priority::Low, Priority::Normal, Priority::High] {
                            let label = prio.to_string();
                            if ui
                                .selectable_label(selected.priority() == prio, label)
                                .clicked()
                            {
                                pending_action = Some(UiAction::SetPriority(selected.id(), prio));
                            }
                        }
                    });

                    ui.separator();
                    ui.horizontal(|ui| {
                        match selected.status() {
                            DownloadStatus::Queued
                            | DownloadStatus::Paused
                            | DownloadStatus::Stopped => {
                                if ui.button("Start").clicked() {
                                    pending_action = Some(UiAction::Start(selected.id()));
                                }
                            }
                            DownloadStatus::Downloading => {
                                if ui.button("Pause").clicked() {
                                    pending_action = Some(UiAction::Pause(selected.id()));
                                }
                            }
                            DownloadStatus::Completed | DownloadStatus::Failed => {}
                        }
                        if matches!(
                            selected.status(),
                            DownloadStatus::Queued
                                | DownloadStatus::Downloading
                                | DownloadStatus::Paused
                        ) && ui.button("Stop").clicked()
                        {
                            pending_action = Some(UiAction::Stop(selected.id()));
                        }
                        if ui.button("Remove").clicked() {
                            pending_action = Some(UiAction::RequestRemove(selected.id()));
                        }
                    });
                });
        }

        // Main panel: search, inline add bar, remove confirmation, and filtered list.
        egui::CentralPanel::default().show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label("Search:");
                ui.text_edit_singleline(&mut self.search_query);
                if !self.search_query.is_empty() && ui.button("Clear").clicked() {
                    self.search_query.clear();
                }
            });

            ui.horizontal(|ui| {
                ui.label("Add:");
                let response = ui.text_edit_singleline(&mut self.new_name);
                ui.selectable_value(&mut self.new_kind, DownloadKind::Http, "HTTP");
                ui.selectable_value(&mut self.new_kind, DownloadKind::Torrent, "Torrent");

                let enter_pressed =
                    response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                if ui.button("Add").clicked() || enter_pressed {
                    self.submit_new_download();
                }
            });

            if let Some(err) = &self.last_error {
                ui.colored_label(egui::Color32::LIGHT_RED, err);
            }

            if let Some(target_id) = self.pending_remove {
                ui.separator();
                ui.horizontal(|ui| {
                    ui.colored_label(
                        egui::Color32::YELLOW,
                        format!("Remove {target_id}? Choose what to do with downloaded files:"),
                    );
                    if ui.button("Keep files").clicked() {
                        pending_action = Some(UiAction::ConfirmRemove(RemoveMode::KeepFiles));
                    }
                    if ui.button("Delete files").clicked() {
                        pending_action = Some(UiAction::ConfirmRemove(RemoveMode::DeleteFiles));
                    }
                    if ui.button("Cancel").clicked() {
                        pending_action = Some(UiAction::CancelRemove);
                    }
                });
            }

            ui.separator();

            egui::ScrollArea::vertical().show(ui, |ui| {
                let downloads = self.filtered_downloads();
                if downloads.is_empty() {
                    ui.label("No matching downloads.");
                    return;
                }

                for dl in downloads {
                    let is_selected = self.selected_id == Some(dl.id());
                    ui.horizontal(|ui| {
                        let total = match dl.bytes_total() {
                            Some(bytes) => format!("{bytes} B"),
                            None => String::from("unknown"),
                        };
                        let row_text = format!(
                            "{} [{}] {} ({}) — {} ({} B / {})",
                            dl.id(),
                            dl.kind(),
                            dl.status(),
                            dl.priority(),
                            dl.name(),
                            dl.bytes_done(),
                            total
                        );
                        if ui.selectable_label(is_selected, row_text).clicked() {
                            pending_action = Some(UiAction::Select(dl.id()));
                        }

                        match dl.status() {
                            DownloadStatus::Queued
                            | DownloadStatus::Paused
                            | DownloadStatus::Stopped => {
                                if ui.button("Start").clicked() {
                                    pending_action = Some(UiAction::Start(dl.id()));
                                }
                            }
                            DownloadStatus::Downloading => {
                                if ui.button("Pause").clicked() {
                                    pending_action = Some(UiAction::Pause(dl.id()));
                                }
                            }
                            DownloadStatus::Completed | DownloadStatus::Failed => {}
                        }
                    });
                }
            });
        });

        if let Some(action) = pending_action {
            self.apply_action(action);
        }
    }
}

/// Opens the native `eframe` desktop window and runs the event loop until closed.
///
/// # Errors
///
/// Returns [`eframe::Error`] if window creation or OpenGL/Wayland/X11 initialization fails.
pub fn launch_window<S: DownloadStore + 'static>(
    service: AppService<S>,
) -> Result<(), eframe::Error> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([960.0, 620.0]),
        ..Default::default()
    };

    eframe::run_native(
        "Rustorrent",
        options,
        Box::new(|_cc| Ok(Box::new(RustorrentApp::new(service)))),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::InMemoryStore;

    #[test]
    fn submit_valid_download_clears_input_and_adds_task() {
        let mut app = RustorrentApp::new(AppService::new(InMemoryStore::new()));
        app.new_name = String::from("ubuntu.iso");
        app.new_kind = DownloadKind::Http;

        app.submit_new_download();

        assert_eq!(app.downloads().len(), 1);
        assert_eq!(app.downloads()[0].name(), "ubuntu.iso");
        assert!(app.new_name.is_empty());
        assert_eq!(app.last_error(), None);
    }

    #[test]
    fn submit_empty_download_sets_error_without_adding_task() {
        let mut app = RustorrentApp::new(AppService::new(InMemoryStore::new()));
        app.new_name = String::from("   ");

        app.submit_new_download();

        assert!(app.downloads().is_empty());
        assert!(app.last_error().is_some());
    }

    #[test]
    fn filtered_downloads_respects_section_and_search_query() {
        let mut service = AppService::new(InMemoryStore::new());
        let id1 = service
            .add_download("Ubuntu-24.04.iso", DownloadKind::Http)
            .expect("valid");
        let id2 = service
            .add_download("Fedora-Workstation.iso", DownloadKind::Torrent)
            .expect("valid");
        service.start_download(id1).expect("start");
        service.pause_download(id2).expect("pause");

        let mut app = RustorrentApp::new(service);
        assert_eq!(app.filtered_downloads().len(), 2);

        app.active_section = NavSection::Active;
        let active = app.filtered_downloads();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].id(), id1);

        app.active_section = NavSection::All;
        app.search_query = String::from("fedora");
        let searched = app.filtered_downloads();
        assert_eq!(searched.len(), 1);
        assert_eq!(searched[0].id(), id2);
    }

    #[test]
    fn toggle_theme_switches_between_dark_and_light() {
        let mut app = RustorrentApp::new(AppService::new(InMemoryStore::new()));
        assert_eq!(app.theme(), ThemeMode::Dark);
        app.toggle_theme();
        assert_eq!(app.theme(), ThemeMode::Light);
        app.toggle_theme();
        assert_eq!(app.theme(), ThemeMode::Dark);
    }

    #[test]
    fn confirm_remove_deletes_selected_task_and_clears_selection() {
        let mut service = AppService::new(InMemoryStore::new());
        let id = service
            .add_download("sample.iso", DownloadKind::Http)
            .expect("valid");
        let mut app = RustorrentApp::new(service);
        app.selected_id = Some(id);
        app.pending_remove = Some(id);

        app.confirm_remove(RemoveMode::KeepFiles);

        assert!(app.downloads().is_empty());
        assert_eq!(app.selected_id, None);
        assert_eq!(app.pending_remove, None);
    }
}
