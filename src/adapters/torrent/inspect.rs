//! Local `.torrent` bencode inspection without starting any network session.

use librqbit::torrent_from_bytes;

use crate::domain::{TorrentFileEntry, sanitize_filename};

/// Pure metadata extracted from a `.torrent` file or added magnet/torrent handle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TorrentMetadata {
    /// Sanitized display name of the torrent.
    pub name: String,
    /// Hex-encoded BitTorrent info hash.
    pub info_hash: String,
    /// Total payload size in bytes across all files.
    pub total_bytes: u64,
    /// File entries inside the torrent payload.
    pub files: Vec<TorrentFileEntry>,
}

/// Parses raw `.torrent` bencode bytes locally without starting any network session.
///
/// # Errors
///
/// Returns an error string if the bencode payload is malformed or missing required info fields.
pub fn inspect_torrent_bytes(bytes: &[u8]) -> Result<TorrentMetadata, String> {
    let parsed = torrent_from_bytes(bytes)
        .map_err(|err| format!("failed to parse .torrent metadata: {err}"))?;
    let info = &parsed.info.data;

    let raw_name = info
        .name
        .as_ref()
        .map(|b| String::from_utf8_lossy(b.as_ref()).into_owned())
        .unwrap_or_else(|| String::from("torrent-download"));
    let name = sanitize_filename(&raw_name);

    let mut files = Vec::new();
    let mut total_bytes: u64 = 0;

    if let Some(multi) = &info.files {
        for (index, entry) in multi.iter().enumerate() {
            let rel = entry
                .path
                .iter()
                .map(|c| sanitize_filename(&String::from_utf8_lossy(c.as_ref())))
                .collect::<Vec<_>>()
                .join("/");
            let relative_path = if rel.is_empty() {
                format!("file-{index}")
            } else {
                rel
            };
            total_bytes = total_bytes.saturating_add(entry.length);
            files.push(TorrentFileEntry {
                index,
                relative_path,
                length_bytes: entry.length,
                selected: true,
            });
        }
    } else if let Some(len) = info.length {
        total_bytes = len;
        files.push(TorrentFileEntry {
            index: 0,
            relative_path: name.clone(),
            length_bytes: len,
            selected: true,
        });
    } else {
        return Err(String::from(
            "invalid .torrent metadata: missing both 'files' and 'length'",
        ));
    }

    Ok(TorrentMetadata {
        name,
        info_hash: parsed.info_hash.as_string(),
        total_bytes,
        files,
    })
}
