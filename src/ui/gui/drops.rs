//! Bounded background imports for files and links dropped into the desktop.

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::sync::mpsc::{Receiver, SyncSender, TryRecvError, sync_channel};

use serde::Deserialize;

use super::*;
use crate::adapters::os::parse_launch_intent;
use crate::adapters::torrent::TorrentMetadata;

const MAX_TORRENT_BYTES: usize = 8 * 1024 * 1024;
const MAX_DROP_TEXT_BYTES: usize = 16 * 1024;
// JSON represents a byte using at most three digits and one comma. Leave room
// for the filename and command envelope without queuing an oversized IPC body.
pub(super) const MAX_DROP_IPC_BYTES: usize = MAX_TORRENT_BYTES * 4 + MAX_DROP_TEXT_BYTES;
const PREVIEW_BUSY: &str = "Finish the current torrent preview before opening another file.";
const CLEANUP_FAILED: &str = "Could not remove the unconfirmed torrent import.";

pub(super) fn bounded_ipc_body(raw: &str) -> &str {
    if raw.len() > MAX_DROP_IPC_BYTES {
        r#"{"cmd":"drop_error","reason":"too_large"}"#
    } else {
        raw
    }
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(super) enum DropReason {
    Unsupported,
    TooMany,
    TooLarge,
    ReadFailed,
}

impl DropReason {
    pub(super) fn message(&self) -> &'static str {
        match self {
            Self::Unsupported => "Drop a .torrent file, magnet link, or HTTP/HTTPS link.",
            Self::TooMany => "Drop one file or link at a time.",
            Self::TooLarge => {
                "Dropped torrent files must be at most 8 MiB and links at most 16 KiB."
            }
            Self::ReadFailed => "Could not read or save the dropped torrent file.",
        }
    }
}

enum ImportRequest {
    Bytes { name: String, bytes: Vec<u8> },
    Path(PathBuf),
}

enum ImportEvent {
    Preview(PendingTorrentDto),
    Finished(Result<(), &'static str>),
}

pub(super) fn deserialize_drop_bytes<'de, D>(deserializer: D) -> Result<Vec<u8>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct BoundedBytes;

    impl<'de> serde::de::Visitor<'de> for BoundedBytes {
        type Value = Vec<u8>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("at most 8 MiB of torrent bytes")
        }

        fn visit_seq<A>(self, mut sequence: A) -> Result<Self::Value, A::Error>
        where
            A: serde::de::SeqAccess<'de>,
        {
            let mut bytes =
                Vec::with_capacity(sequence.size_hint().unwrap_or(0).min(MAX_TORRENT_BYTES));
            while let Some(byte) = sequence.next_element::<u8>()? {
                if bytes.len() == MAX_TORRENT_BYTES {
                    return Err(serde::de::Error::custom("dropped torrent exceeds 8 MiB"));
                }
                bytes.push(byte);
            }
            Ok(bytes)
        }
    }

    deserializer.deserialize_seq(BoundedBytes)
}

pub(super) struct DropImport {
    // Dropping this sender cancels a preview and releases the blocking worker.
    decision: Option<SyncSender<()>>,
    events: Receiver<ImportEvent>,
    waiting_for_user: bool,
    canceled: bool,
    _task: tokio::task::JoinHandle<()>,
}

fn classify_drop_input(input: &str) -> Result<LaunchIntent, DropReason> {
    if input.len() > MAX_DROP_TEXT_BYTES {
        return Err(DropReason::TooLarge);
    }
    if input.contains(['\r', '\n']) {
        return Err(DropReason::TooMany);
    }
    let input = input.trim();
    if input.is_empty() || input.chars().any(char::is_control) {
        return Err(DropReason::Unsupported);
    }
    let url = url::Url::parse(input).map_err(|_| DropReason::Unsupported)?;
    match url.scheme() {
        "http" | "https" if url.has_host() => {
            Download::with_url(DownloadId::new(1), input, None)
                .map_err(|_| DropReason::Unsupported)?;
        }
        "magnet" => {
            Download::with_magnet(DownloadId::new(1), input)
                .map_err(|_| DropReason::Unsupported)?;
        }
        "file" => {}
        _ => return Err(DropReason::Unsupported),
    }
    parse_launch_intent(input).ok_or(DropReason::Unsupported)
}

fn validate_drop_bytes(name: &str, bytes: &[u8]) -> Result<(), DropReason> {
    if bytes.len() > MAX_TORRENT_BYTES {
        return Err(DropReason::TooLarge);
    }
    if bytes.is_empty()
        || !Path::new(name)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("torrent"))
    {
        return Err(DropReason::Unsupported);
    }
    Ok(())
}

fn read_import_path(path: &Path) -> Result<Vec<u8>, DropReason> {
    let metadata = std::fs::metadata(path).map_err(|_| DropReason::ReadFailed)?;
    if !metadata.is_file() {
        return Err(DropReason::ReadFailed);
    }
    if metadata.len() > MAX_TORRENT_BYTES as u64 {
        return Err(DropReason::TooLarge);
    }
    let file = File::open(path).map_err(|_| DropReason::ReadFailed)?;
    if !file
        .metadata()
        .map_err(|_| DropReason::ReadFailed)?
        .is_file()
    {
        return Err(DropReason::ReadFailed);
    }
    let mut bytes = Vec::new();
    file.take((MAX_TORRENT_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| DropReason::ReadFailed)?;
    validate_drop_bytes(&path.to_string_lossy(), &bytes)?;
    Ok(bytes)
}

fn discard_import(path: &Path) -> Result<(), &'static str> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(CLEANUP_FAILED),
    }
}

fn is_managed_import_name(name: &str) -> bool {
    name.len() == 40
        && name.ends_with(".torrent")
        && name.as_bytes()[..32]
            .iter()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(byte))
}

/// Returns `true` when `path` is a managed import file directly inside `<profile>/torrent-imports`.
pub(super) fn is_managed_import_path(profile: &Path, path: &Path) -> bool {
    let managed_dir = profile.join("torrent-imports");
    let Some(name) = path.file_name().and_then(std::ffi::OsStr::to_str) else {
        return false;
    };
    if !is_managed_import_name(name) {
        return false;
    }
    let Some(parent) = path.parent() else {
        return false;
    };
    if parent == managed_dir.as_path() {
        return true;
    }
    match (
        std::fs::canonicalize(parent),
        std::fs::canonicalize(&managed_dir),
    ) {
        (Ok(p), Ok(m)) => p == m,
        _ => false,
    }
}

/// Copies an external `.torrent` file into `<profile>/torrent-imports/<random>.torrent`
/// so moving or deleting the user's original file never breaks restarts or Inspector trees.
pub(super) fn copy_external_torrent_to_managed(
    profile: &Path,
    source_path: &Path,
) -> Result<PathBuf, String> {
    let (managed_path, _metadata) =
        stage_import(profile, ImportRequest::Path(source_path.to_path_buf()))
            .map_err(|reason| reason.message().to_owned())?;
    Ok(managed_path)
}

/// Removes a managed `.torrent` import copy when no task still references it.
///
/// Never follows symlinks and never deletes external user `.torrent` files.
pub(super) fn remove_managed_import_if_unused(profile: &Path, path: &Path, still_referenced: bool) {
    if still_referenced || !is_managed_import_path(profile, path) {
        return;
    }
    if let Ok(meta) = std::fs::symlink_metadata(path)
        && meta.is_file()
        && let Err(message) = discard_import(path)
    {
        eprintln!("{message}");
    }
}

fn retain_import_source(retained: &mut HashSet<String>, source: &Path) {
    if let Some(name) = source.file_name().and_then(|name| name.to_str())
        && is_managed_import_name(name)
    {
        retained.insert(name.to_owned());
    }
}

fn sweep_imports(profile: &Path, retained: &HashSet<String>) -> Result<(), &'static str> {
    sweep_imports_with(profile, retained, |path| std::fs::remove_file(path))
}

fn sweep_imports_with(
    profile: &Path,
    retained: &HashSet<String>,
    remove: impl Fn(&Path) -> std::io::Result<()>,
) -> Result<(), &'static str> {
    let directory = profile.join("torrent-imports");
    match std::fs::symlink_metadata(&directory) {
        Ok(metadata) if metadata.is_dir() => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        _ => return Err(DropReason::ReadFailed.message()),
    }
    let entries = std::fs::read_dir(&directory).map_err(|_| DropReason::ReadFailed.message())?;
    for entry in entries {
        let entry = entry.map_err(|_| DropReason::ReadFailed.message())?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !is_managed_import_name(name) || retained.contains(name) {
            continue;
        }
        // file_type reads the directory entry itself. Symlink targets and
        // directories remain outside the managed-file cleanup contract.
        let file_type = entry
            .file_type()
            .map_err(|_| DropReason::ReadFailed.message())?;
        if file_type.is_file() {
            remove(&entry.path()).map_err(|_| CLEANUP_FAILED)?;
        }
    }
    Ok(())
}

fn stage_import(
    profile: &Path,
    request: ImportRequest,
) -> Result<(PathBuf, TorrentMetadata), DropReason> {
    let bytes = match request {
        ImportRequest::Bytes { name, bytes } => {
            validate_drop_bytes(&name, &bytes)?;
            bytes
        }
        ImportRequest::Path(path) => read_import_path(&path)?,
    };
    let metadata = inspect_torrent_bytes(&bytes).map_err(|_| DropReason::Unsupported)?;
    let directory = profile.join("torrent-imports");
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(&directory)
        .map_err(|_| DropReason::ReadFailed)?;
    if !std::fs::symlink_metadata(&directory)
        .map_err(|_| DropReason::ReadFailed)?
        .is_dir()
    {
        return Err(DropReason::ReadFailed);
    }
    // The original filename never participates in the managed path. create_new
    // makes even an improbable random collision fail without replacing a source.
    let mut unique = [0u8; 16];
    getrandom::fill(&mut unique).map_err(|_| DropReason::ReadFailed)?;
    let name: String = unique.iter().map(|byte| format!("{byte:02x}")).collect();
    let path = directory.join(format!("{name}.torrent"));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&path).map_err(|_| DropReason::ReadFailed)?;
    let result = file.write_all(&bytes).and_then(|()| file.sync_all());
    drop(file);
    if result.is_err() {
        // Report the failure even if removal also fails. Neither error can include
        // an external filename, parser input, tracker URL, or credential.
        if let Err(message) = discard_import(&path) {
            eprintln!("{message}");
        }
        return Err(DropReason::ReadFailed);
    }
    Ok((path, metadata))
}

fn import_preview(path: PathBuf, metadata: TorrentMetadata) -> PendingTorrentDto {
    PendingTorrentDto {
        path: path.to_string_lossy().into_owned(),
        name: metadata.name,
        info_hash: metadata.info_hash,
        total_bytes: metadata.total_bytes,
        files: metadata
            .files
            .into_iter()
            .map(|file| TorrentFileDto {
                index: file.index,
                relative_path: file.relative_path,
                length_bytes: file.length_bytes,
                done_bytes: 0,
                selected: file.selected,
                progress_percent: 0.0,
                state: "selected".into(),
            })
            .collect(),
    }
}

fn run_import(
    profile: PathBuf,
    request: ImportRequest,
    mut retained: HashSet<String>,
    saved_sources: Vec<PathBuf>,
    events: SyncSender<ImportEvent>,
    decision: Receiver<()>,
    wake: impl Fn(),
) {
    // Saved external sources may have moved or become unavailable. Their
    // lexical basenames stay protected when resolution fails.
    for source in saved_sources {
        if let Ok(canonical) = std::fs::canonicalize(source) {
            retain_import_source(&mut retained, &canonical);
        }
    }
    // The incoming source can be a differently named symlink to a managed file.
    // Resolve it on this worker before the sweep can consider its target stale.
    let preserve_source = match &request {
        ImportRequest::Path(path) => std::fs::canonicalize(path)
            .map(|canonical| retain_import_source(&mut retained, &canonical))
            .map_err(|_| DropReason::ReadFailed.message()),
        ImportRequest::Bytes { .. } => Ok(()),
    };
    let staged = preserve_source
        .and_then(|()| sweep_imports(&profile, &retained))
        .and_then(|()| stage_import(&profile, request).map_err(|reason| reason.message()));
    let result = match staged {
        Ok((path, metadata)) => {
            let preview = import_preview(path.clone(), metadata);
            let delivered = events.send(ImportEvent::Preview(preview)).is_ok();
            wake();
            if delivered && decision.recv().is_ok() {
                Ok(())
            } else {
                discard_import(&path)
            }
        }
        Err(message) => Err(message),
    };
    if let Err(failed_send) = events.send(ImportEvent::Finished(result))
        && let ImportEvent::Finished(Err(message)) = failed_send.0
    {
        eprintln!("{message}");
    }
    wake();
}

impl<S: DownloadStore> DesktopApp<S> {
    pub(super) fn acknowledge_drop_request(&mut self, request_id: Option<String>) -> bool {
        if request_id.as_ref().is_some_and(|id| id.len() > 64) {
            self.last_drop_request_id = None;
            self.last_error = Some(DropReason::Unsupported.message().into());
            self.status_message = None;
            return false;
        }
        // A link can arrive before the frontend observes the pending file response.
        if let Some(request_id) = request_id {
            self.last_drop_request_id = Some(request_id);
        }
        true
    }

    pub(super) fn drop_input(&mut self, input: String) {
        match classify_drop_input(&input) {
            Ok(LaunchIntent::OpenTorrentFile(path)) => {
                self.start_drop_import(ImportRequest::Path(path));
            }
            Ok(intent) => {
                let response = self.handle_handoff(HandoffCommand::Open(intent));
                if !response.ok {
                    self.last_error = Some("Could not add the dropped link.".into());
                }
            }
            Err(reason) => self.last_error = Some(reason.message().into()),
        }
    }

    pub(super) fn drop_torrent(&mut self, name: String, bytes: Vec<u8>) {
        if let Err(reason) = validate_drop_bytes(&name, &bytes) {
            self.last_error = Some(reason.message().into());
            return;
        }
        self.start_drop_import(ImportRequest::Bytes { name, bytes });
    }

    fn start_drop_import(&mut self, request: ImportRequest) {
        if self.shutting_down {
            self.last_error = Some("Desktop is shutting down.".into());
            return;
        }
        if self.pending_torrent.is_some() || self.pending_drop.is_some() {
            self.last_error = Some(PREVIEW_BUSY.into());
            return;
        }
        let Some(runtime) = self.runtime.as_ref() else {
            self.last_error = Some("The torrent import worker is unavailable.".into());
            return;
        };
        let (events_tx, events) = sync_channel(1);
        let (decision, decision_rx) = sync_channel(1);
        // Stored paths can use equivalent profile aliases. Matching basenames
        // conservatively keeps every source still referenced by a task.
        let mut retained = HashSet::new();
        let mut saved_sources = Vec::new();
        for download in self.service.list_downloads() {
            let Some(source) = download.source_url() else {
                continue;
            };
            retain_import_source(&mut retained, Path::new(source));
            if download.kind() == DownloadKind::Torrent && !source.starts_with("magnet:?") {
                saved_sources.push(PathBuf::from(source));
            }
        }
        if let ImportRequest::Path(path) = &request {
            retain_import_source(&mut retained, path);
        }
        let profile = self.os_paths.data_dir.clone();
        let proxy = self.event_proxy.clone();
        let task = runtime.spawn_blocking(move || {
            run_import(
                profile,
                request,
                retained,
                saved_sources,
                events_tx,
                decision_rx,
                || {
                    if let Some(proxy) = &proxy {
                        let _ = proxy.send_event(UserEvent::DropReady);
                    }
                },
            );
        });
        self.pending_drop = Some(DropImport {
            decision: Some(decision),
            events,
            waiting_for_user: false,
            canceled: false,
            _task: task,
        });
        self.last_error = None;
        self.status_message = Some("Reading dropped torrent metadata.".into());
    }

    pub(super) fn cancel_pending_torrent(&mut self) {
        self.pending_torrent = None;
        self.status_message = None;
        if let Some(import) = self.pending_drop.as_mut() {
            import.canceled = true;
            import.waiting_for_user = false;
            import.decision = None;
        }
    }

    pub(super) fn keep_dropped_torrent(&mut self) {
        if let Some(import) = self.pending_drop.as_mut() {
            import.waiting_for_user = false;
            if let Some(decision) = import.decision.take()
                && decision.try_send(()).is_err()
            {
                self.last_error = Some("The torrent import worker stopped unexpectedly.".into());
            }
        }
    }

    pub(super) fn drop_needs_poll(&self) -> bool {
        self.pending_drop
            .as_ref()
            .is_some_and(|import| !import.waiting_for_user)
    }

    pub(super) fn drain_drop_events(&mut self) -> bool {
        let mut changed = false;
        while let Some(import) = self.pending_drop.as_mut() {
            match import.events.try_recv() {
                Ok(ImportEvent::Preview(preview)) => {
                    if !import.canceled {
                        import.waiting_for_user = true;
                        self.pending_torrent = Some(preview);
                        self.status_message = None;
                        changed = true;
                    }
                }
                Ok(ImportEvent::Finished(result)) => {
                    self.pending_drop = None;
                    self.status_message = None;
                    if let Err(message) = result {
                        self.last_error = Some(message.into());
                    }
                    changed = true;
                    break;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.pending_drop = None;
                    self.pending_torrent = None;
                    self.status_message = None;
                    self.last_error =
                        Some("The torrent import worker stopped unexpectedly.".into());
                    changed = true;
                    break;
                }
            }
        }
        changed
    }
}

#[cfg(test)]
mod tests;
