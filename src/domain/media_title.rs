//! Pure media title cleaner, release-year extractor, and category detector for cover art lookup.
//!
//! Strips torrent scene noise (file extensions, bracketed release groups, resolutions, codecs,
//! repack tags, version markers) and optionally inspects internal torrent file paths so cover art
//! resolvers receive an accurate `(query, category, year)` tuple even for ambiguous titles like
//! `"Lost"`.

use serde::{Deserialize, Serialize};

/// Broad media category used to pick the best cover art provider order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaCategory {
    /// Video game release or repack (queries Steam Storefront first).
    Game,
    /// Television series or season pack (queries TMDB TV / TVmaze first).
    Show,
    /// Anime series or release group pack (queries TMDB TV / Jikan first).
    Anime,
    /// Feature film release (queries TMDB Movie / Wikipedia first).
    Movie,
    /// Unclassified download (Linux ISOs, archives, unknown media).
    Generic,
}

/// Cleaned title query, inferred [`MediaCategory`], and optional release year.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedMediaTitle {
    /// Human-readable title safe to send to public metadata search endpoints.
    pub query: String,
    /// Best-effort media category inferred from release tags and optional file list.
    pub category: MediaCategory,
    /// Optional 4-digit release year (`1950..=2035`) extracted from the title.
    pub year: Option<u16>,
}

const KNOWN_EXTENSIONS: [&str; 8] = ["torrent", "mkv", "mp4", "iso", "zip", "rar", "7z", "exe"];

const VIDEO_EXTENSIONS: [&str; 5] = [".mkv", ".mp4", ".avi", ".mov", ".wmv"];
const GAME_EXTENSIONS: [&str; 5] = [".exe", ".dll", ".pak", ".nsp", ".xci"];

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

const STOP_TOKENS: [&str; 21] = [
    "1080p", "2160p", "720p", "480p", "4k", "webrip", "bluray", "bdrip", "hdrip", "hdtv", "x264",
    "x265", "hevc", "remux", "repack", "multi", "rune", "codex", "elamigos", "dodi", "fitgirl",
];

/// Parses a raw torrent or download name into a cleaned search query, [`MediaCategory`], and year.
///
/// Release tags such as `WEB-DL` end the query once a title has started. Leading tags are
/// skipped. If no title remains, the parser falls back to the normalized filename stem.
/// The parser is pure, allocation-light, and never transmits tracker URLs or info hashes.
///
/// # Examples
/// ```
/// use rustorrent::domain::media_title::{MediaCategory, parse_media_title};
///
/// let parsed = parse_media_title("Resident Evil 4 Remake [FitGirl Repack]");
/// assert_eq!(parsed.query, "Resident Evil 4 Remake");
/// assert_eq!(parsed.category, MediaCategory::Game);
/// assert_eq!(parsed.year, None);
/// ```
pub fn parse_media_title(raw: &str) -> ParsedMediaTitle {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return ParsedMediaTitle {
            query: String::new(),
            category: MediaCategory::Generic,
            year: None,
        };
    }

    let lower = trimmed.to_ascii_lowercase();
    let category = detect_category(&lower);
    let year = extract_release_year(&lower);
    let stem = strip_known_extension(trimmed);
    let unbracketed = strip_bracketed_segments(stem);
    let cleaned = collect_clean_tokens(&unbracketed);

    let query = if cleaned.is_empty() {
        fallback_stem(stem)
    } else {
        cleaned
    };

    ParsedMediaTitle {
        query,
        category,
        year,
    }
}

/// Parses a raw download name and refines its [`MediaCategory`] using internal torrent file paths.
///
/// Inspecting internal filenames disambiguates short names like `"Lost"`:
/// - `.exe` / `.pak` / `fg-*.bin` -> [`MediaCategory::Game`]
/// - multiple video files or `S01E01` markers -> [`MediaCategory::Show`]
/// - a single main video file (when title is otherwise generic) -> [`MediaCategory::Movie`]
pub fn parse_media_title_with_files(raw: &str, file_paths: &[&str]) -> ParsedMediaTitle {
    let mut parsed = parse_media_title(raw);
    if file_paths.is_empty() {
        return parsed;
    }

    if let Some(refined) = classify_from_files(file_paths, parsed.category) {
        parsed.category = refined;
    }
    parsed
}

fn classify_from_files(file_paths: &[&str], current: MediaCategory) -> Option<MediaCategory> {
    let mut video_count: usize = 0;
    let mut saw_show_marker = false;

    for path in file_paths {
        let lower = path.to_ascii_lowercase();
        if GAME_EXTENSIONS.iter().any(|ext| lower.ends_with(ext))
            || (lower.ends_with(".bin") && (lower.contains("setup") || lower.contains("fg-")))
        {
            return Some(MediaCategory::Game);
        }
        if contains_any(&lower, &ANIME_MARKERS) {
            return Some(MediaCategory::Anime);
        }
        if VIDEO_EXTENSIONS.iter().any(|ext| lower.ends_with(ext)) && !lower.contains("sample") {
            video_count += 1;
            if contains_season_marker(&lower) || lower.contains("episode ") {
                saw_show_marker = true;
            }
        }
    }

    if saw_show_marker || video_count >= 2 {
        return Some(MediaCategory::Show);
    }
    if video_count == 1 && current == MediaCategory::Generic {
        return Some(MediaCategory::Movie);
    }
    None
}

/// Extracts a plausible 4-digit release year (`1950..=2035`) bounded by non-alphanumerics.
pub fn extract_release_year(lower: &str) -> Option<u16> {
    let bytes = lower.as_bytes();
    if bytes.len() < 4 {
        return None;
    }
    for (idx, window) in bytes.windows(4).enumerate() {
        if !window.iter().all(u8::is_ascii_digit) {
            continue;
        }
        let prev_ok = idx == 0 || !bytes[idx - 1].is_ascii_alphanumeric();
        let next_ok = idx + 4 == bytes.len() || !bytes[idx + 4].is_ascii_alphanumeric();
        if !prev_ok || !next_ok {
            continue;
        }
        if let Ok(text) = std::str::from_utf8(window)
            && let Ok(year) = text.parse::<u16>()
            && (1950..=2035).contains(&year)
        {
            return Some(year);
        }
    }
    None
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
    if let Some((stem, extension)) = input.rsplit_once('.')
        && !stem.is_empty()
        && KNOWN_EXTENSIONS
            .iter()
            .any(|ext| extension.eq_ignore_ascii_case(ext))
    {
        return stem;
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
    is_season_token(token)
        || is_version_token(token)
        || is_year_token(token)
        || STOP_TOKENS
            .iter()
            .any(|stop| token.eq_ignore_ascii_case(stop))
}

fn is_season_token(token: &str) -> bool {
    let b = token.as_bytes();
    b.len() >= 3
        && b[0].eq_ignore_ascii_case(&b's')
        && b[1].is_ascii_digit()
        && b[2].is_ascii_digit()
}

fn is_version_token(token: &str) -> bool {
    let b = token.as_bytes();
    b.len() >= 2 && b[0].eq_ignore_ascii_case(&b'v') && b[1].is_ascii_digit()
}

fn is_year_token(token: &str) -> bool {
    let b = token.as_bytes();
    b.len() == 4
        && b.iter().all(u8::is_ascii_digit)
        && (token.starts_with("19") || token.starts_with("20"))
}

fn collect_clean_tokens(input: &str) -> String {
    let mut query = String::with_capacity(input.len());
    let words = input.split(|ch: char| matches!(ch, '.' | '_') || ch.is_whitespace());
    for word in words.filter(|word| !word.is_empty()) {
        let mut parts = word.split('-').peekable();
        while let Some(token) = parts.next() {
            // Match both halves within one word so a standalone "Web" stays in the title.
            let web_dl = token.eq_ignore_ascii_case("web")
                && parts
                    .next_if(|part| part.eq_ignore_ascii_case("dl"))
                    .is_some();
            if token.is_empty() || web_dl || is_stop_token(token) {
                if query.is_empty() {
                    continue;
                }
                return query;
            }
            if !query.is_empty() {
                query.push(' ');
            }
            query.push_str(token);
            if parts.peek().is_some() {
                return query;
            }
        }
    }
    query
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
        assert_eq!(dune.year, Some(2024));

        let iso = parse_media_title("fedora-workstation.iso");
        assert_eq!(iso.query, "fedora");
        assert_eq!(iso.category, MediaCategory::Generic);
        assert_eq!(iso.year, None);
    }

    #[test]
    fn stops_at_web_dl_before_other_release_tags() {
        let movie = parse_media_title("Harbor.WEB-DL.mkv");
        assert_eq!(movie.query, "Harbor");
        assert_eq!(movie.category, MediaCategory::Movie);

        let mixed = parse_media_title("North_Harbor wEb-Dl-GROUP.2024.MKV");
        assert_eq!(mixed.query, "North Harbor");
        assert_eq!(mixed.year, Some(2024));
    }

    #[test]
    fn keeps_web_as_a_title_word_and_stops_at_ordinary_hyphens() {
        assert_eq!(parse_media_title("The.Web.MP4").query, "The Web");
        assert_eq!(parse_media_title("The.Web-DLuxe.mkv").query, "The Web");
        assert_eq!(parse_media_title("Open.Web.DL.mkv").query, "Open Web DL");
        assert_eq!(parse_media_title("Harbor - 01.mkv").query, "Harbor");
    }

    #[test]
    fn skips_leading_tags_and_falls_back_when_no_title_remains() {
        assert_eq!(parse_media_title("WEB-DL.Harbor.mkv").query, "Harbor");
        assert_eq!(parse_media_title("WEB-DL.MKV").query, "WEB-DL");
        assert_eq!(parse_media_title("1080P.HDTV.mp4").query, "1080P HDTV");
    }

    #[test]
    fn extracts_release_year_from_parentheses_and_dots() {
        assert_eq!(extract_release_year("lost (2004)"), Some(2004));
        assert_eq!(
            extract_release_year("dune.part.two.2024.2160p.mkv"),
            Some(2024)
        );
        assert_eq!(extract_release_year("no year here"), None);
    }

    #[test]
    fn classifies_ambiguous_title_using_internal_file_list() {
        let show = parse_media_title_with_files("Lost", &["Lost.S01E01.mkv", "Lost.S01E02.mkv"]);
        assert_eq!(show.query, "Lost");
        assert_eq!(show.category, MediaCategory::Show);

        let game = parse_media_title_with_files("Lost", &["setup.exe", "fg-01.bin"]);
        assert_eq!(game.category, MediaCategory::Game);

        let movie = parse_media_title_with_files("Lost", &["Lost.2023.1080p.mkv"]);
        assert_eq!(movie.category, MediaCategory::Movie);
    }
}
