//! Desktop GUI shell built with `eframe` / `egui`.
//!
//! Express.js mental model:
//! - Think of this module as a thin React/HTML view that talks to [`AppService`] instead of a
//!   database. It holds only ephemeral UI form state (`new_name`, `new_kind`, `last_error`) and
//!   never performs blocking disk, SQLite, or network work.

use eframe::egui;

use crate::application::{AppService, DownloadStore};
use crate::domain::{DownloadId, DownloadKind, DownloadStatus};

/// Action requested by clicking a row button during a UI frame.
///
/// Why this exists (borrow-checker rule):
/// While we loop over `self.service.list_downloads()`, `self.service` is immutably borrowed
/// (`&[Download]`). Rust forbids mutating `self.service` (calling `start_download` /
/// `pause_download`) inside that same loop. Collecting the clicked [`RowAction`] first and
/// applying it *after* the loop ends keeps borrowing clean and explicit.
enum RowAction {
    Start(DownloadId),
    Pause(DownloadId),
}

/// Top-level `eframe` application state for Rustorrent's Milestone `0.0.1` shell.
pub struct RustorrentApp<S: DownloadStore> {
    service: AppService<S>,
    new_name: String,
    new_kind: DownloadKind,
    last_error: Option<String>,
}

impl<S: DownloadStore> RustorrentApp<S> {
    /// Creates a new GUI state wrapping the given [`AppService`].
    pub fn new(service: AppService<S>) -> Self {
        Self {
            service,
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
            Ok(_) => {
                self.new_name.clear();
                self.last_error = None;
            }
            Err(err) => {
                self.last_error = Some(err.to_string());
            }
        }
    }

    /// Returns the most recent user-visible validation or action error, if any.
    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    /// Returns a read-only slice of current downloads for testing or inspection.
    pub fn downloads(&self) -> &[crate::domain::Download] {
        self.service.list_downloads()
    }
}

impl<S: DownloadStore> eframe::App for RustorrentApp<S> {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let mut pending_action: Option<RowAction> = None;

        egui::CentralPanel::default().show(ui, |ui| {
            ui.heading("Rustorrent");
            ui.label(format!(
                "{} task(s) in queue (tracer-bullet shell)",
                self.service.list_downloads().len()
            ));
            ui.separator();

            // Inline "Add download" bar (avoids modal dialogs for routine actions).
            ui.horizontal(|ui| {
                ui.label("Name / URL:");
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

            ui.separator();

            // Render the current download list while collecting at most one button action.
            egui::ScrollArea::vertical().show(ui, |ui| {
                let downloads = self.service.list_downloads();
                if downloads.is_empty() {
                    ui.label("No downloads in queue.");
                    return;
                }

                for dl in downloads {
                    ui.horizontal(|ui| {
                        let total = match dl.bytes_total() {
                            Some(bytes) => format!("{bytes} B"),
                            None => String::from("unknown"),
                        };
                        ui.label(format!(
                            "{} [{}] {} — {} ({} B / {})",
                            dl.id(),
                            dl.kind(),
                            dl.status(),
                            dl.name(),
                            dl.bytes_done(),
                            total
                        ));

                        match dl.status() {
                            DownloadStatus::Queued
                            | DownloadStatus::Paused
                            | DownloadStatus::Stopped => {
                                if ui.button("Start").clicked() {
                                    pending_action = Some(RowAction::Start(dl.id()));
                                }
                            }
                            DownloadStatus::Downloading => {
                                if ui.button("Pause").clicked() {
                                    pending_action = Some(RowAction::Pause(dl.id()));
                                }
                            }
                            DownloadStatus::Completed | DownloadStatus::Failed => {}
                        }
                    });
                }
            });
        });

        // Apply any clicked row action now that the immutable borrow of `downloads` has ended.
        if let Some(action) = pending_action {
            let result = match action {
                RowAction::Start(id) => self.service.start_download(id),
                RowAction::Pause(id) => self.service.pause_download(id),
            };
            self.last_error = result.err().map(|err| err.to_string());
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
        viewport: egui::ViewportBuilder::default().with_inner_size([900.0, 600.0]),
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
}
