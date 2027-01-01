//! Human-readable byte count and ETA formatting helpers.

/// Formats an unsigned byte count for human-readable UI display.
///
/// Byte counters are always stored as exact `u64` internally and converted to `KB`/`MB`/`GB`
/// only at the UI formatting boundary.
pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;

    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.2} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

/// Formats an estimated time remaining (`ETA`) from exact byte counters and throughput.
///
/// Returns `"—"` when total size is unknown, throughput is zero, or transfer is already complete.
pub fn format_eta(bytes_done: u64, bytes_total: Option<u64>, speed_bps: u64) -> String {
    let Some(total) = bytes_total else {
        return String::from("—");
    };
    if speed_bps == 0 || bytes_done >= total {
        return String::from("—");
    }

    let remaining = total.saturating_sub(bytes_done);
    let secs = remaining / speed_bps;
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3_600 {
        let mins = secs / 60;
        let rem_secs = secs % 60;
        format!("{mins}m {rem_secs:02}s")
    } else if secs < 86_400 {
        let hours = secs / 3_600;
        let mins = (secs % 3_600) / 60;
        format!("{hours}h {mins:02}m")
    } else {
        let days = secs / 86_400;
        let hours = (secs % 86_400) / 3_600;
        format!("{days}d {hours:02}h")
    }
}
