//! Local-filesystem artifact cleanup port and verified implementation.

use std::io::ErrorKind;
use std::path::Path;

use crate::domain::{Download, DownloadKind};

/// Port for deleting a download task's local files when removed with [`super::RemoveMode::DeleteFiles`].
pub trait FileCleaner {
    /// Removes only recorded artifacts. The task’s output directory overrides the current default.
    ///
    /// `final_path` carries the exact resolved destination path recorded on completion (for
    /// example a collision-renamed file like `sample (1).bin`), when known.
    ///
    /// # Errors
    ///
    /// Returns an error string if an existing file or directory cannot be removed. Missing files
    /// must be treated as already deleted (`Ok(())`).
    fn delete_download_files(
        &self,
        download: &Download,
        save_dir: &Path,
        final_path: Option<&Path>,
    ) -> Result<(), String>;
}

/// Default local-filesystem implementation of [`FileCleaner`].
#[derive(Debug, Default, Clone, Copy)]
pub struct LocalFileCleaner;

fn remove_file_if_exists(path: &Path) -> Result<(), String> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(format!("failed to delete '{}': {err}", path.display())),
    }
}

impl LocalFileCleaner {
    /// Captures an opaque key for comparing a completed HTTP output with its current file.
    /// Returns no key when the path is missing. Never follows a symlink or reads the payload.
    ///
    /// # Errors
    /// Returns an error if the file cannot be inspected, is not regular or has the wrong size.
    pub fn file_identity(path: &Path, bytes: u64) -> Result<Option<String>, String> {
        let metadata = match std::fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(format!("Cannot inspect HTTP output: {err}")),
        };
        Self::metadata_identity(&metadata, bytes).map(Some)
    }

    pub(crate) fn metadata_identity(
        metadata: &std::fs::Metadata,
        bytes: u64,
    ) -> Result<String, String> {
        if !metadata.is_file() || metadata.len() != bytes {
            return Err(String::from("HTTP output has changed. Use Keep Files."));
        }
        let modified = metadata
            .modified()
            .map_err(|err| format!("Cannot read HTTP output modification time: {err}"))?;
        let stamp = modified
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|err| format!("Invalid HTTP output modification time: {err}"))?
            .as_nanos();
        #[cfg(unix)]
        let key = {
            use std::os::unix::fs::MetadataExt;
            format!("unix-{}-{}", metadata.dev(), metadata.ino())
        };
        #[cfg(not(unix))]
        let key = {
            let created = metadata
                .created()
                .map_err(|err| format!("Cannot read HTTP output creation time: {err}"))?;
            let created = created
                .duration_since(std::time::UNIX_EPOCH)
                .map_err(|err| format!("Invalid HTTP output creation time: {err}"))?
                .as_nanos();
            format!("created-{created}")
        };
        Ok(format!("{key}-{bytes}-{stamp}"))
    }
}

impl FileCleaner for LocalFileCleaner {
    fn delete_download_files(
        &self,
        download: &Download,
        save_dir: &Path,
        final_path: Option<&Path>,
    ) -> Result<(), String> {
        match download.kind() {
            DownloadKind::Http => {
                if download.status() == crate::domain::DownloadStatus::Completed {
                    if let Some(path) = final_path.filter(|path| {
                        path.is_absolute()
                            && path.parent() == Some(save_dir)
                            && Some(*path) == download.http_output()
                    }) {
                        let Some(identity) = Self::file_identity(path, download.bytes_done())?
                        else {
                            return Ok(());
                        };
                        if download.http_file_identity() == Some(identity.as_str()) {
                            return remove_file_if_exists(path);
                        }
                    }
                    return Err(String::from(
                        "Cannot verify the completed HTTP file. Use Keep Files and remove the file manually.",
                    ));
                }
                let Some(part) = download.http_output() else {
                    if download.status() != crate::domain::DownloadStatus::Queued
                        || download.bytes_done() > 0
                    {
                        return Err(String::from(
                            "Cannot verify the HTTP partial file. Use Keep Files and remove the file manually.",
                        ));
                    }
                    return Ok(());
                };
                if !download.has_valid_http_partial() || part.parent() != Some(save_dir) {
                    return Err(String::from(
                        "Cannot verify the HTTP partial file. Use Keep Files.",
                    ));
                }
                remove_file_if_exists(part)?;
                remove_file_if_exists(&part.with_extension("part.segs"))?;
                remove_file_if_exists(&part.with_extension("part.segs.tmp"))
            }
            // The engine may store multiple files directly in a shared directory.
            // A display name cannot identify which files belong to this task.
            DownloadKind::Torrent => Err(String::from(
                "Cannot verify torrent files without a managed session. Use Remove and keep files, or delete the files manually.",
            )),
        }
    }
}
