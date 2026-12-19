//! Pure media title cleaner and category detector for cover art lookup.
//!
//! Strips torrent scene noise (file extensions, bracketed release groups, resolutions, codecs,
//! repack tags, version markers) so cover art resolvers receive a clean public title query
//! like `"Resident Evil 4 Remake"` or `"Breaking Bad"` instead of raw filenames.

use serde::{Deserialize, Serialize};

/// Broad media category used to pick the best keyless cover art provider order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaCategory {
    /// Video game release or repack (queries Steam Storefront first).
    Game,
    /// Television series or season pack (queries TVmaze first).
    Show,
    /// Anime series or release group pack (queries Jikan/MyAnimeList first).
    Anime,
    /// Feature film release (queries Wikipedia PageImages first).
    Movie,
    /// Unclassified download (Linux ISOs, archives, unknown media).
    Generic,
}

/// Cleaned title query and inferred [`MediaCategory`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedMediaTitle {
    /// Human-readable title safe to send to public metadata search endpoints.
    pub query: String,
    /// Best-effort media category inferred from release tags.
    pub category: MediaCategory,
}

const KNOWN_EXTENSIONS: [&str; 8] = [
    ".torrent", ".mkv", ".mp4", ".iso", ".zip", ".rar", ".7z", ".exe",
];

const GAME_MARKERS: [&str; 13] = [
    "fitgirl", "dodi", "elamigos", "repack", "codex", "rune", "gog", "skidrow", "plaza", "flt",
    "tenoke", "empress", "goty",
];

const ANIME_MARKERS: [&str; 6] = [
    "subsplease",
    "erai-raws",
    "judas",
    "dual audio",
    "bdmv",
    "anime",
];

const MOVIE_MARKERS: [&str; 12] = [
    "bluray", "web-dl", "webrip", "bdrip", "hdrip", "2160p", "1080p", "720p", "x264", "x265",
    "hevc", "remux",
];

const STOP_TOKENS: [&str; 22] = [
    "1080p", "2160p", "720p", "480p", "4k", "web-dl", "webrip", "bluray", "bdrip", "hdrip", "hdtv",
    "x264", "x265", "hevc", "remux", "repack", "multi", "rune", "codex", "elamigos", "dodi",
    "fitgirl",
];

/// Parses a raw torrent or download name into a cleaned search query and [`MediaCategory`].
///
/// The parser is pure, allocation-light, and never transmits tracker URLs or info hashes.
///
/// # Examples
/// ```
/// use rustorrent::domain::media_title::{MediaCategory, parse_media_title};
///
/// let parsed = parse_media_title("Resident Evil 4 Remake [FitGirl Repack]");
/// assert_eq!(parsed.query, "Resident Evil 4 Remake");
/// assert_eq!(parsed.category, MediaCategory::Game);
/// ```
pub fn parse_media_title(raw: &str) -> ParsedMediaTitle {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return ParsedMediaTitle {
            query: String::new(),
            category: MediaCategory::Generic,
        };
    }

    let lower = trimmed.to_ascii_lowercase();
    let category = detect_category(&lower);
    let stem = strip_known_extension(trimmed);
    let unbracketed = strip_bracketed_segments(stem);
    let cleaned = collect_clean_tokens(&unbracketed);

    let query = if cleaned.is_empty() {
        fallback_stem(stem)
    } else {
        cleaned
    };

    ParsedMediaTitle { query, category }
}

fn detect_category(lower: &str) -> MediaCategory {
    if contains_any(lower, &ANIME_MARKERS) {
        return MediaCategory::Anime;
    }
    if contains_season_marker(lower) || lower.contains("complete series") || lower.contains("hdtv")
    {
        return MediaCategory::Show;
    }
    if contains_any(lower, &GAME_MARKERS) || lower.contains("remake") || lower.contains("dlc") {
        return MediaCategory::Game;
    }
    if contains_version_marker(lower) {
        return MediaCategory::Game;
    }
    if contains_any(lower, &MOVIE_MARKERS) {
        return MediaCategory::Movie;
    }
    MediaCategory::Generic
}

fn contains_any(haystack: &str, needles: &[&str]) -> bool {
    needles.iter().any(|needle| haystack.contains(needle))
}

fn contains_season_marker(lower: &str) -> bool {
    if lower.contains("season ") {
        return true;
    }
    let bytes = lower.as_bytes();
    for (idx, window) in bytes.windows(3).enumerate() {
        if window[0] == b's' && window[1].is_ascii_digit() && window[2].is_ascii_digit() {
            let prev_ok = idx == 0 || !bytes[idx - 1].is_ascii_alphanumeric();
            if prev_ok {
                return true;
            }
        }
    }
    false
}

fn contains_version_marker(lower: &str) -> bool {
    let bytes = lower.as_bytes();
    for (idx, window) in bytes.windows(3).enumerate() {
        if window[0] == b'v' && window[1].is_ascii_digit() && window[2] == b'.' {
            let prev_ok = idx == 0 || !bytes[idx - 1].is_ascii_alphanumeric();
            if prev_ok {
                return true;
            }
        }
    }
    false
}

fn strip_known_extension(input: &str) -> &str {
    let lower = input.to_ascii_lowercase();
    for ext in KNOWN_EXTENSIONS {
        if lower.ends_with(ext) && input.len() > ext.len() {
            return &input[..input.len() - ext.len()];
        }
    }
    input
}

fn strip_bracketed_segments(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut square_depth: u32 = 0;
    let mut round_depth: u32 = 0;

    for ch in input.chars() {
        match ch {
            '[' => square_depth = square_depth.saturating_add(1),
            ']' => square_depth = square_depth.saturating_sub(1),
            '(' => round_depth = round_depth.saturating_add(1),
            ')' => round_depth = round_depth.saturating_sub(1),
            _ if square_depth == 0 && round_depth == 0 => out.push(ch),
            _ => {}
        }
    }
    out
}

fn is_stop_token(token: &str) -> bool {
    let lower = token.to_ascii_lowercase();
    if STOP_TOKENS.contains(&lower.as_str()) {
        return true;
    }
    if is_season_token(&lower) || is_version_token(&lower) || is_year_token(&lower) {
        return true;
    }
    false
}

fn is_season_token(lower: &str) -> bool {
    let b = lower.as_bytes();
    b.len() >= 3 && b[0] == b's' && b[1].is_ascii_digit() && b[2].is_ascii_digit()
}

fn is_version_token(lower: &str) -> bool {
    let b = lower.as_bytes();
    b.len() >= 2 && b[0] == b'v' && b[1].is_ascii_digit()
}

fn is_year_token(lower: &str) -> bool {
    let b = lower.as_bytes();
    b.len() == 4
        && b.iter().all(u8::is_ascii_digit)
        && (lower.starts_with("19") || lower.starts_with("20"))
}

fn collect_clean_tokens(input: &str) -> String {
    let mut normalized = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '.' | '_' => normalized.push(' '),
            '-' => {
                normalized.push(' ');
                normalized.push('-');
                normalized.push(' ');
            }
            _ => normalized.push(ch),
        }
    }

    let mut kept: Vec<&str> = Vec::new();
    for raw_tok in normalized.split_whitespace() {
        if raw_tok == "-" {
            if !kept.is_empty() {
                break;
            }
            continue;
        }
        if !kept.is_empty() && is_stop_token(raw_tok) {
            break;
        }
        if !is_stop_token(raw_tok) {
            kept.push(raw_tok);
        }
    }
    kept.join(" ")
}

fn fallback_stem(stem: &str) -> String {
    stem.chars()
        .map(|c| if c == '.' || c == '_' { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_game_repack_titles_cleanly() {
        let re4 = parse_media_title("Resident Evil 4 Remake [FitGirl Repack]");
        assert_eq!(re4.query, "Resident Evil 4 Remake");
        assert_eq!(re4.category, MediaCategory::Game);

        let er = parse_media_title("Elden.Ring.Shadow.of.the.Erdtree.v1.12-RUNE");
        assert_eq!(er.query, "Elden Ring Shadow of the Erdtree");
        assert_eq!(er.category, MediaCategory::Game);
    }

    #[test]
    fn parses_tv_show_and_anime_titles() {
        let bb = parse_media_title("Breaking.Bad.S01.1080p.BluRay.x265");
        assert_eq!(bb.query, "Breaking Bad");
        assert_eq!(bb.category, MediaCategory::Show);

        let frieren = parse_media_title("[SubsPlease] Frieren - 01 (1080p).mkv");
        assert_eq!(frieren.query, "Frieren");
        assert_eq!(frieren.category, MediaCategory::Anime);
    }

    #[test]
    fn parses_movie_and_generic_titles() {
        let dune = parse_media_title("Dune.Part.Two.2024.2160p.WEB-DL.HEVC.mkv");
        assert_eq!(dune.query, "Dune Part Two");
        assert_eq!(dune.category, MediaCategory::Movie);

        let iso = parse_media_title("fedora-workstation.iso");
        assert_eq!(iso.query, "fedora");
        assert_eq!(iso.category, MediaCategory::Generic);
    }
}
