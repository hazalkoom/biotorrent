//! Filename sanitization, percent-decoding, and collision-safe promotion.

use std::path::{Path, PathBuf};

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Decodes a single percent-encoded URL path segment into valid UTF-8.
///
/// Returns `None` on malformed/truncated `%` escapes, NUL bytes (`%00`), or invalid UTF-8 so
/// callers fall back cleanly to `"download.bin"`.
pub(super) fn percent_decode_segment(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'%' {
            let hi = hex_val(*bytes.get(i + 1)?)?;
            let lo = hex_val(*bytes.get(i + 2)?)?;
            let decoded = (hi << 4) | lo;
            if decoded == 0 {
                return None;
            }
            out.push(decoded);
            i += 3;
        } else if b == 0 {
            return None;
        } else {
            out.push(b);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Sanitizes an untrusted filename from a URL or `Content-Disposition` header.
///
/// Security invariant:
/// - Never allows `/`, `\`, `..`, or control characters to escape the target save directory.
/// - Rejects Windows reserved device names (`CON`, `PRN`, `AUX`, `NUL`, `COM1`..`COM9`,
///   `LPT1`..`LPT9`) so the same code is safe on both Linux and Windows.
pub fn sanitize_filename(raw: &str) -> String {
    // Take only the final path segment if any directory separators were included.
    let tail = raw.rsplit(['/', '\\']).next().unwrap_or("");
    let cleaned: String = tail
        .chars()
        .filter(|c| {
            !c.is_control() && !matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
        })
        .collect();
    let trimmed = cleaned.trim().trim_matches('.');

    if trimmed.is_empty() || trimmed == ".." || trimmed == "." {
        return String::from("download.bin");
    }

    let stem = trimmed.split('.').next().unwrap_or(trimmed);
    if is_windows_reserved_name(stem) {
        return format!("_{trimmed}");
    }

    trimmed.to_string()
}

fn is_windows_reserved_name(stem: &str) -> bool {
    let upper = stem.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

fn candidate_name(stem: &str, ext: Option<&str>, index: u32) -> String {
    match ext {
        Some(ext) if !ext.is_empty() => format!("{stem} ({index}).{ext}"),
        _ => format!("{stem} ({index})"),
    }
}

pub(super) fn fallback_candidate_name(stem: &str, ext: Option<&str>, attempt: u64) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    match ext {
        Some(ext) if !ext.is_empty() => format!("{stem}-copy-{nanos}-{attempt}.{ext}"),
        _ => format!("{stem}-copy-{nanos}-{attempt}"),
    }
}

/// Resolves a non-colliding destination path inside `dir` for `filename`.
///
/// Safety invariant: never silently overwrites an existing file. If `dir/filename` already
/// exists, appends ` (1)`, ` (2)`, ... before the extension, then falls back to a verified
/// unique timestamped suffix after `9999` collisions.
pub fn resolve_non_colliding_path(dir: &Path, filename: &str) -> PathBuf {
    let safe = sanitize_filename(filename);
    let candidate = dir.join(&safe);
    if !candidate.exists() {
        return candidate;
    }

    let path = Path::new(&safe);
    let stem = path
        .file_stem()
        .and_then(std::ffi::OsStr::to_str)
        .unwrap_or("download");
    let ext = path.extension().and_then(std::ffi::OsStr::to_str);

    for n in 1..=9999u32 {
        let next = dir.join(candidate_name(stem, ext, n));
        if !next.exists() {
            return next;
        }
    }

    for attempt in 1..=1000u64 {
        let next = dir.join(fallback_candidate_name(stem, ext, attempt));
        if !next.exists() {
            return next;
        }
    }

    dir.join(fallback_candidate_name(stem, ext, 1001))
}

/// Atomically promotes `part_path` to a non-colliding path inside `save_dir` without ever
/// replacing an existing destination file.
///
/// Uses `std::fs::hard_link` (atomic `EEXIST` on collision) followed by removing `part_path`.
/// If the filesystem does not support hard links, falls back to `OpenOptions::create_new(true)`
/// with a copy-and-remove so concurrent creators still cannot overwrite each other.
///
/// # Errors
///
/// Returns a descriptive error string if no unique destination can be created or if the file
/// system operation fails.
pub fn finalize_part_file_no_overwrite(
    part_path: &Path,
    save_dir: &Path,
    filename: &str,
) -> Result<PathBuf, String> {
    promote_part_file(part_path, save_dir, filename).map(|file| file.path)
}

pub(crate) struct PromotedFile {
    pub path: PathBuf,
    // Promotion can succeed on a filesystem without usable timestamps. The worker
    // must still report completion, but later deletion needs a verified identity.
    pub metadata: Option<std::fs::Metadata>,
}

// Some volumes do not support hard links. Exclusive creation keeps collision handling
// identical to the link path, including when another download wins the same name.
pub(super) fn copy_part_file(
    part_path: &Path,
    candidate: PathBuf,
) -> Result<Option<PromotedFile>, String> {
    let mut src =
        std::fs::File::open(part_path).map_err(|e| format!("failed to open .part file: {e}"))?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 1;
        options.share_mode(FILE_SHARE_READ);
    }
    let mut dst = match options.open(&candidate) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Ok(None),
        Err(e) => return Err(format!("failed to finalize file: {e}")),
    };
    std::io::copy(&mut src, &mut dst).map_err(|e| format!("failed to copy .part file: {e}"))?;
    #[cfg(windows)]
    let metadata = {
        // Windows may only publish the last-write time after the writer closes.
        // Pin the same file for inspection while the writer still prevents renames.
        let reader = std::fs::File::open(&candidate).ok();
        drop(dst);
        reader.and_then(|file| file.metadata().ok())
    };
    #[cfg(not(windows))]
    let metadata = dst.metadata().ok();
    drop(src);
    let _ = std::fs::remove_file(part_path);
    Ok(Some(PromotedFile {
        path: candidate,
        metadata,
    }))
}

pub(crate) fn promote_part_file(
    part_path: &Path,
    save_dir: &Path,
    filename: &str,
) -> Result<PromotedFile, String> {
    let safe = sanitize_filename(filename);
    let path = Path::new(&safe);
    let stem = path
        .file_stem()
        .and_then(std::ffi::OsStr::to_str)
        .unwrap_or("download");
    let ext = path.extension().and_then(std::ffi::OsStr::to_str);

    let try_link_or_copy = |candidate: PathBuf| -> Result<Option<PromotedFile>, String> {
        match std::fs::hard_link(part_path, &candidate) {
            Ok(()) => {
                // The partial is still our link to the file even if the user moves the
                // new destination before the desktop consumes the completion event.
                let metadata = std::fs::symlink_metadata(part_path).ok();
                let _ = std::fs::remove_file(part_path);
                Ok(Some(PromotedFile {
                    path: candidate,
                    metadata,
                }))
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => Ok(None),
            Err(_) => copy_part_file(part_path, candidate),
        }
    };

    let first = save_dir.join(&safe);
    if let Some(file) = try_link_or_copy(first)? {
        return Ok(file);
    }
    for n in 1..=9999u32 {
        let candidate = save_dir.join(candidate_name(stem, ext, n));
        if let Some(file) = try_link_or_copy(candidate)? {
            return Ok(file);
        }
    }
    for attempt in 1..=1000u64 {
        let candidate = save_dir.join(fallback_candidate_name(stem, ext, attempt));
        if let Some(file) = try_link_or_copy(candidate)? {
            return Ok(file);
        }
    }
    Err(String::from(
        "could not allocate a unique destination filename",
    ))
}
