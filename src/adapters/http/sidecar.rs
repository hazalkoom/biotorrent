//! Segmented HTTP checkpoint sidecar validation, snapshots, and atomic writes.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use tokio::fs::{self, OpenOptions};
use tokio::io::AsyncReadExt;

use crate::domain::plan_http_segments;

use super::HttpConfig;

pub(super) struct RangeProbe {
    pub(super) total_bytes: u64,
    pub(super) etag: Option<String>,
    pub(super) last_modified: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct SegmentSidecar {
    pub(super) etag: Option<String>,
    pub(super) last_modified: Option<String>,
    pub(super) total_bytes: u64,
    pub(super) segments: Vec<SegmentRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct SegmentRecord {
    pub(super) start: u64,
    pub(super) end: u64,
    pub(super) next_offset: u64,
}

// Even a damaged marker prevents a contiguous resume. Only a full-size partial and a
// committed, structurally valid checkpoint can establish previous progress.
pub(super) struct PendingSidecar<'a> {
    pub(super) cleanup: Option<&'a Path>,
    pub(super) checkpoint: Option<SegmentSidecar>,
}

impl<'a> PendingSidecar<'a> {
    pub(super) async fn inspect(
        path: &'a Path,
        part_len: Option<u64>,
        owned: bool,
    ) -> Option<Self> {
        let tmp = path.with_extension("segs.tmp");
        let committed = path.exists();
        if !committed && !tmp.exists() {
            return None;
        }
        // A valid temporary checkpoint may be the retired main file after a crash.
        // It establishes provenance for cleanup only, never offsets for resumption.
        let marker = if part_len.is_some() {
            read_checkpoint(if committed { path } else { &tmp }).await
        } else {
            None
        };
        Some(Self {
            cleanup: (owned || marker.is_some()).then_some(path),
            checkpoint: marker.filter(|s| committed && part_len == Some(s.total_bytes)),
        })
    }
}

pub(super) async fn partial_file_len(path: &Path) -> Option<u64> {
    fs::metadata(path)
        .await
        .ok()
        .filter(|m| m.is_file())
        .map(|m| m.len())
}

pub(super) async fn saved_progress(part: &Path, pending: Option<&PendingSidecar<'_>>) -> u64 {
    match pending {
        Some(pending) => pending
            .checkpoint
            .as_ref()
            .map_or(0, SegmentSidecar::bytes_done),
        None => partial_file_len(part).await.unwrap_or(0),
    }
}

pub(super) async fn read_checkpoint(path: &Path) -> Option<SegmentSidecar> {
    // A CLI download directory can contain unrelated files. Limit even a growing file.
    const MAX_CHECKPOINT_BYTES: u64 = 1024 * 1024;
    let metadata = fs::symlink_metadata(path).await.ok()?;
    if !metadata.is_file() || metadata.len() > MAX_CHECKPOINT_BYTES {
        return None;
    }
    let file = fs::File::open(path).await.ok()?;
    let mut data = Vec::new();
    file.take(MAX_CHECKPOINT_BYTES + 1)
        .read_to_end(&mut data)
        .await
        .ok()?;
    if data.len() as u64 > MAX_CHECKPOINT_BYTES {
        return None;
    }
    serde_json::from_slice(&data)
        .ok()
        .filter(valid_segment_layout)
}

impl SegmentSidecar {
    pub(super) fn bytes_done(&self) -> u64 {
        self.segments.iter().map(|s| s.next_offset - s.start).sum()
    }
}

pub(super) fn validate_sidecar(sidecar: &SegmentSidecar, probe: &RangeProbe) -> bool {
    sidecar.total_bytes == probe.total_bytes
        && (probe.etag.is_some() || probe.last_modified.is_some())
        && sidecar.etag == probe.etag
        && sidecar.last_modified == probe.last_modified
        && valid_segment_layout(sidecar)
}

pub(super) fn valid_segment_layout(sidecar: &SegmentSidecar) -> bool {
    if sidecar.segments.is_empty() || sidecar.segments.len() > 8 {
        return false;
    }
    let mut cursor = 0u64;
    for seg in &sidecar.segments {
        if seg.start != cursor || seg.start > seg.end || seg.end >= sidecar.total_bytes {
            return false;
        }
        let max_next = seg.end.saturating_add(1);
        if seg.next_offset < seg.start || seg.next_offset > max_next {
            return false;
        }
        cursor = max_next;
    }
    cursor == sidecar.total_bytes
}

pub(super) async fn load_or_init_sidecar(
    checkpoint: Option<SegmentSidecar>,
    part_path: &Path,
    probe: &RangeProbe,
    config: HttpConfig,
) -> SegmentSidecar {
    if let Some(existing) = checkpoint
        && validate_sidecar(&existing, probe)
        && partial_file_len(part_path).await == Some(probe.total_bytes)
    {
        return existing;
    }

    let ranges = plan_http_segments(
        probe.total_bytes,
        config.connections,
        config.min_segment_bytes,
    );
    SegmentSidecar {
        etag: probe.etag.clone(),
        last_modified: probe.last_modified.clone(),
        total_bytes: probe.total_bytes,
        segments: ranges
            .into_iter()
            .map(|(start, end)| SegmentRecord {
                start,
                end,
                next_offset: start,
            })
            .collect(),
    }
}

pub(super) fn snapshot_sidecar(
    base: &SegmentSidecar,
    offsets: &[Arc<AtomicU64>],
) -> SegmentSidecar {
    let segments = base
        .segments
        .iter()
        .zip(offsets.iter())
        .map(|(seg, atom)| SegmentRecord {
            start: seg.start,
            end: seg.end,
            next_offset: atom.load(Ordering::Relaxed).min(seg.end.saturating_add(1)),
        })
        .collect();
    SegmentSidecar {
        etag: base.etag.clone(),
        last_modified: base.last_modified.clone(),
        total_bytes: base.total_bytes,
        segments,
    }
}

pub(super) async fn write_sidecar(path: &Path, sidecar: &SegmentSidecar) -> Result<(), String> {
    let json = serde_json::to_vec(sidecar).map_err(|err| err.to_string())?;
    let tmp_path = path.with_extension("segs.tmp");
    fs::write(&tmp_path, json)
        .await
        .map_err(|err| format!("failed to write temp sidecar: {err}"))?;
    fs::rename(&tmp_path, path)
        .await
        .map_err(|err| format!("failed to replace sidecar atomically: {err}"))
}

pub(super) async fn ensure_preallocated_file(path: &Path, total_bytes: u64) -> Result<(), String> {
    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(path)
        .await
        .map_err(|err| format!("failed to open .part file: {err}"))?;
    let meta = file
        .metadata()
        .await
        .map_err(|err| format!("failed to stat .part file: {err}"))?;
    if meta.len() != total_bytes {
        file.set_len(total_bytes)
            .await
            .map_err(|err| format!("failed to preallocate .part file: {err}"))?;
    }
    Ok(())
}
