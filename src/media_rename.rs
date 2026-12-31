//! Automatic Jellyfin-standard naming & directory organizer for downloaded movies and TV shows.
//!
//! Runs AFTER subtitle matching (so Thunder still sees full release tags like `BluRay`/`WEB-DL`)
//! and BEFORE Jellyfin `/Library/Refresh`:
//! - Movies (`movies/`):
//!   - Strips tracker prefixes (`www.UIndex.org - `, `[YTS.MX]`, etc.) and release clutter
//!     (`1080p BluRay DV HDR10 x265 10bit-GeneMige`).
//!   - Organizes into `movies/Title (Year)/Title (Year).<ext>` and renames matching sibling
//!     subtitles (`.zh.srt`, `.en.srt`, `.srt`, `.ass`, etc.) in lockstep.
//!   - Preserves multi-version folders (e.g. `1080p BluRay` + `2160p UHD REMUX` coexisting in one
//!     folder) without ever overwriting or colliding.
//!   - Cleans tiny tracker spam `.txt`/`.url` files (`Torrent Downloaded From UIndex.org.txt`).
//! - TV shows (`tv/`):
//!   - Normalizes messy show root directories (`WandaVision.S01.1080p.BluRay...` -> `WandaVision`,
//!     `Loki (2021) Season 1 S01 (1080p...)` -> `Loki (2021)`), while keeping episode `SxxExx`
//!     files and `Featurettes` intact.
//! - Always skips anything containing an active `.aria2` sidecar file.

use anyhow::Result;
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};

const MIN_MAIN_VIDEO_BYTES: u64 = 20 * 1024 * 1024;
const MAX_JUNK_TXT_BYTES: u64 = 4096;

const VIDEO_EXTS: &[&str] = &[
    "mkv", "mp4", "avi", "mov", "m4v", "ts", "m2ts", "wmv", "flv", "webm", "rmvb",
];

const JUNK_FILE_PATTERNS: &[&str] = &[
    "torrent downloaded from",
    "ytsproxies",
    "yify",
    "uindex",
    "rarbg",
    "tgx",
    "torrentgalaxy",
    "1337x",
];

const RELEASE_CUT_TOKENS: &[&str] = &[
    "2160p", "1080p", "720p", "480p", "4k", "uhd", "bluray", "blu-ray", "bdrip", "brrip", "remux",
    "web-dl", "webdl", "webrip", "web", "hdtv", "dvdrip", "hdts", "hdcam", "camrip", "telesync",
    "dcprip", "x264", "x265", "h264", "h265", "hevc", "avc", "av1", "10bit", "8bit", "hdr",
    "hdr10", "hdr10+", "dv", "dovi", "ddp", "ddp5", "ddp7", "eac3", "ac3", "aac", "aac5", "dts",
    "atmos", "truehd", "dsnp", "amzn", "nf", "atvp", "hmax", "yts", "rarbg", "repack", "proper",
    "extended", "imax", "uncut", "internal", "dual", "multi", "season", "complete", "series", "hd",
];

#[derive(Debug, Clone, Default)]
pub struct RenameSummary {
    pub renamed: Vec<String>,
    pub cleaned_junk: usize,
    pub skipped: usize,
}

impl RenameSummary {
    pub fn changed_count(&self) -> usize {
        self.renamed.len() + self.cleaned_junk
    }

    pub fn short_note(&self) -> Option<String> {
        if self.renamed.is_empty() {
            return None;
        }
        if self.renamed.len() == 1 {
            return Some(format!("命名整理：已规范为 {}", self.renamed[0]));
        }
        Some(format!("命名整理：已规范 {} 项命名", self.renamed.len()))
    }

    pub fn detailed_report(&self, refreshed_jellyfin: bool) -> String {
        if self.renamed.is_empty() && self.cleaned_junk == 0 {
            return "命名整理完成：当前电影和剧集目录均已规范，无需调整。".into();
        }
        let mut lines = vec![format!(
            "命名整理完成：规范 {} 项{}",
            self.renamed.len(),
            if self.cleaned_junk > 0 {
                format!(" · 清理广告文本 {} 个", self.cleaned_junk)
            } else {
                String::new()
            }
        )];
        for item in self.renamed.iter().take(20) {
            lines.push(format!("  📁 {item}"));
        }
        if self.renamed.len() > 20 {
            lines.push(format!("  … 其余 {} 项已省略", self.renamed.len() - 20));
        }
        if refreshed_jellyfin {
            lines.push("影院媒体库：已自动触发 Jellyfin 刷新。".into());
        }
        lines.join("\n")
    }
}

/// Format the entire `movies/` and `tv/` subdirectories under `download_root`.
pub fn format_media_library(download_root: &Path) -> RenameSummary {
    format_media_library_with(download_root, MIN_MAIN_VIDEO_BYTES)
}

/// Format specific recently completed paths if they fall inside a `movies/` or `tv/` directory.
/// Automatically detects the media root from each path's `movies`/`tv` ancestor.
pub fn format_completed_paths_auto(paths: &[PathBuf]) -> (RenameSummary, Vec<(PathBuf, PathBuf)>) {
    let mut total = RenameSummary::default();
    let mut all_remapped = Vec::new();
    let mut grouped: std::collections::HashMap<PathBuf, Vec<PathBuf>> =
        std::collections::HashMap::new();
    for p in paths {
        if let Some(root) = infer_media_root(p) {
            grouped.entry(root).or_default().push(p.clone());
        }
    }
    for (root, group) in grouped {
        let (summary, remapped) = format_completed_paths_with(&root, &group, MIN_MAIN_VIDEO_BYTES);
        total.renamed.extend(summary.renamed);
        total.cleaned_junk += summary.cleaned_junk;
        total.skipped += summary.skipped;
        all_remapped.extend(remapped);
    }
    (total, all_remapped)
}

fn infer_media_root(path: &Path) -> Option<PathBuf> {
    let mut cur = Some(path);
    while let Some(p) = cur {
        if let Some(name) = p.file_name().and_then(|n| n.to_str())
            && matches!(name.to_ascii_lowercase().as_str(), "movies" | "tv")
        {
            return p.parent().map(Path::to_path_buf);
        }
        cur = p.parent();
    }
    None
}

fn format_media_library_with(download_root: &Path, min_video_bytes: u64) -> RenameSummary {
    let mut summary = RenameSummary::default();

    let movies_dir = download_root.join("movies");
    if movies_dir.is_dir() {
        let Ok(entries) = std::fs::read_dir(&movies_dir) else {
            return summary;
        };
        let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        paths.sort();
        for path in paths {
            if let Ok(Some(_)) =
                format_movie_entry(&movies_dir, &path, min_video_bytes, &mut summary)
            {}
        }
    }

    let tv_dir = download_root.join("tv");
    if tv_dir.is_dir()
        && let Ok(entries) = std::fs::read_dir(&tv_dir)
    {
        let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        paths.sort();
        for path in paths {
            if path.is_dir() {
                let _ = format_tv_dir(&tv_dir, &path, &mut summary);
            }
        }
    }

    summary
}

fn format_completed_paths_with(
    download_root: &Path,
    paths: &[PathBuf],
    min_video_bytes: u64,
) -> (RenameSummary, Vec<(PathBuf, PathBuf)>) {
    let mut summary = RenameSummary::default();
    let mut remapped = Vec::new();
    let movies_dir = download_root.join("movies");
    let tv_dir = download_root.join("tv");
    let mut seen = HashSet::new();

    for raw in paths {
        if !seen.insert(raw.clone()) || !raw.exists() {
            continue;
        }
        if let Some(rel) = strip_dir_prefix(raw, &movies_dir) {
            if let Some(top) = first_component(rel) {
                let entry = movies_dir.join(top);
                if let Ok(Some(new_entry)) =
                    format_movie_entry(&movies_dir, &entry, min_video_bytes, &mut summary)
                    && new_entry != *raw
                {
                    remapped.push((raw.clone(), new_entry));
                }
            }
        } else if let Some(rel) = strip_dir_prefix(raw, &tv_dir)
            && let Some(top) = first_component(rel)
        {
            let entry = tv_dir.join(top);
            if entry.is_dir()
                && let Ok(Some(new_entry)) = format_tv_dir(&tv_dir, &entry, &mut summary)
                && new_entry != *raw
            {
                remapped.push((raw.clone(), new_entry));
            }
        }
    }

    (summary, remapped)
}

fn strip_dir_prefix<'a>(path: &'a Path, base: &Path) -> Option<&'a Path> {
    path.strip_prefix(base).ok()
}

fn first_component(rel: &Path) -> Option<PathBuf> {
    rel.components().next().and_then(|c| match c {
        std::path::Component::Normal(p) => Some(PathBuf::from(p)),
        _ => None,
    })
}

fn format_movie_entry(
    movies_dir: &Path,
    entry: &Path,
    min_video_bytes: u64,
    summary: &mut RenameSummary,
) -> Result<Option<PathBuf>> {
    let Some(raw_name) = entry.file_name().and_then(|n| n.to_str()) else {
        return Ok(None);
    };
    if raw_name.starts_with('.') {
        return Ok(None);
    }

    // Case 1: Loose video file directly inside `movies/` -> move into `movies/Title (Year)/Title (Year).ext`.
    if entry.is_file() {
        if !is_video_file(entry) || has_aria2_sidecar(entry) {
            return Ok(None);
        }
        let meta = std::fs::metadata(entry)?;
        if meta.len() < min_video_bytes {
            return Ok(None);
        }
        let Some(stem) = entry.file_stem().and_then(|s| s.to_str()) else {
            return Ok(None);
        };
        let Some(ext) = entry.extension().and_then(|e| e.to_str()) else {
            return Ok(None);
        };
        let Some(clean_name) = parse_clean_movie_name(stem) else {
            summary.skipped += 1;
            return Ok(None);
        };
        let target_dir = movies_dir.join(&clean_name);
        std::fs::create_dir_all(&target_dir)?;

        let final_stem = choose_movie_file_stem(&target_dir, &clean_name, stem, ext);
        let final_video = target_dir.join(format!("{final_stem}.{ext}"));
        if final_video.exists() {
            summary.skipped += 1;
            return Ok(None);
        }

        let siblings = collect_matching_siblings(movies_dir, stem, entry);
        std::fs::rename(entry, &final_video)?;
        move_siblings(&siblings, stem, &target_dir, &final_stem);

        summary
            .renamed
            .push(format!("{clean_name}/{final_stem}.{ext}"));
        return Ok(Some(target_dir));
    }

    // Case 2: Movie directory inside `movies/`.
    if !entry.is_dir() || contains_aria2_sidecar(entry, 2) {
        return Ok(None);
    }

    summary.cleaned_junk += remove_junk_files(entry);

    let main_videos = collect_direct_main_videos(entry, min_video_bytes);
    if main_videos.is_empty() {
        return Ok(None);
    }

    // Determine clean movie folder name from folder name (falling back to single video stem).
    let single_video_stem = (main_videos.len() == 1)
        .then(|| {
            main_videos[0]
                .file_stem()
                .and_then(|s| s.to_str())
                .map(str::to_owned)
        })
        .flatten();

    let clean_folder = parse_clean_movie_name(raw_name).or_else(|| {
        single_video_stem
            .as_deref()
            .and_then(parse_clean_movie_name)
    });
    let Some(clean_folder) = clean_folder else {
        return Ok(None);
    };

    let mut current_dir = entry.to_path_buf();
    let mut dir_renamed = false;
    if raw_name != clean_folder && !raw_name.eq_ignore_ascii_case(&clean_folder) {
        let target_dir = movies_dir.join(&clean_folder);
        if !target_dir.exists() {
            std::fs::rename(&current_dir, &target_dir)?;
            current_dir = target_dir;
            dir_renamed = true;
        }
    }

    // For a single-video movie directory, also normalize the video + its matching subtitle/nfo stems.
    let mut file_renamed = false;
    if main_videos.len() == 1 {
        let cur_video = current_dir.join(main_videos[0].file_name().unwrap());
        if let (Some(old_stem), Some(ext)) = (
            cur_video
                .file_stem()
                .and_then(|s| s.to_str())
                .map(str::to_owned),
            cur_video
                .extension()
                .and_then(|e| e.to_str())
                .map(str::to_owned),
        ) && old_stem != clean_folder
            && !old_stem.eq_ignore_ascii_case(&clean_folder)
        {
            let target_video = current_dir.join(format!("{clean_folder}.{ext}"));
            if !target_video.exists() {
                let siblings = collect_matching_siblings(&current_dir, &old_stem, &cur_video);
                std::fs::rename(&cur_video, &target_video)?;
                move_siblings(&siblings, &old_stem, &current_dir, &clean_folder);
                file_renamed = true;
            }
        }
    }

    if dir_renamed || file_renamed {
        summary.renamed.push(format!("movies/{clean_folder}"));
        return Ok(Some(current_dir));
    }
    Ok(None)
}

fn format_tv_dir(
    tv_dir: &Path,
    entry: &Path,
    summary: &mut RenameSummary,
) -> Result<Option<PathBuf>> {
    let Some(raw_name) = entry.file_name().and_then(|n| n.to_str()) else {
        return Ok(None);
    };
    if raw_name.starts_with('.') || contains_aria2_sidecar(entry, 3) {
        return Ok(None);
    }

    summary.cleaned_junk += remove_junk_files(entry);

    // Only normalize TV root directories that actually look messy (website prefix, dots, season/release clutter).
    if !looks_messy_tv_dir(raw_name) {
        return Ok(None);
    }
    let Some(clean_show) = parse_clean_tv_show_name(raw_name) else {
        return Ok(None);
    };
    if raw_name == clean_show || raw_name.eq_ignore_ascii_case(&clean_show) {
        return Ok(None);
    }

    let target_dir = tv_dir.join(&clean_show);
    if target_dir.exists() {
        // Avoid merging/overwriting an already-existing show directory automatically.
        summary.skipped += 1;
        return Ok(None);
    }
    std::fs::rename(entry, &target_dir)?;
    summary.renamed.push(format!("tv/{clean_show}"));
    Ok(Some(target_dir))
}

fn choose_movie_file_stem(
    target_dir: &Path,
    clean_name: &str,
    original_stem: &str,
    ext: &str,
) -> String {
    let base_candidate = target_dir.join(format!("{clean_name}.{ext}"));
    let existing_videos = collect_direct_main_videos(target_dir, 0);
    if !base_candidate.exists() && existing_videos.is_empty() {
        return clean_name.to_owned();
    }
    // Multi-version coexistence in the same movie directory: attach edition tag (e.g. ` - 1080p BluRay`).
    let edition = detect_edition_tag(original_stem).unwrap_or_else(|| "Alt".into());
    format!("{clean_name} - {edition}")
}

fn detect_edition_tag(stem: &str) -> Option<String> {
    let lower = stem.to_ascii_lowercase();
    let res = if lower.contains("2160p") || lower.contains("4k") {
        Some("2160p")
    } else if lower.contains("1080p") {
        Some("1080p")
    } else if lower.contains("720p") {
        Some("720p")
    } else {
        None
    };
    let src = if lower.contains("remux") {
        Some("UHD REMUX")
    } else if lower.contains("bluray") || lower.contains("blu-ray") {
        Some("BluRay")
    } else if lower.contains("web-dl") || lower.contains("webdl") {
        Some("WEB-DL")
    } else if lower.contains("webrip") {
        Some("WEBRip")
    } else {
        None
    };
    match (res, src) {
        (Some(r), Some(s)) => Some(format!("{r} {s}")),
        (Some(r), None) => Some(r.into()),
        (None, Some(s)) => Some(s.into()),
        (None, None) => None,
    }
}

fn collect_direct_main_videos(dir: &Path, min_bytes: u64) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let p = entry.path();
        if !p.is_file() || !is_video_file(&p) {
            continue;
        }
        let name = p
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if name.starts_with('.') || name.contains("sample") || name.contains("trailer") {
            continue;
        }
        if let Ok(meta) = std::fs::metadata(&p)
            && meta.len() >= min_bytes
        {
            out.push(p);
        }
    }
    out.sort();
    out
}

fn collect_matching_siblings(dir: &Path, old_stem: &str, exclude: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let prefix = format!("{}.", old_stem.to_ascii_lowercase());
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let p = entry.path();
        if p == exclude || !p.is_file() {
            continue;
        }
        let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.to_ascii_lowercase().starts_with(&prefix) {
            out.push(p);
        }
    }
    out.sort();
    out
}

fn move_siblings(siblings: &[PathBuf], old_stem: &str, target_dir: &Path, new_stem: &str) {
    for src in siblings {
        let Some(name) = src.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.len() <= old_stem.len() {
            continue;
        }
        let suffix = &name[old_stem.len()..]; // keeps `.zh.srt`, `.en.srt`, `.nfo`, etc.
        let dst = target_dir.join(format!("{new_stem}{suffix}"));
        if !dst.exists() {
            let _ = std::fs::rename(src, dst);
        }
    }
}

fn remove_junk_files(dir: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut count = 0;
    for entry in entries.flatten() {
        let p = entry.path();
        if !p.is_file() {
            continue;
        }
        let ext = p
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if !matches!(ext.as_str(), "txt" | "url" | "lnk") {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.len() > MAX_JUNK_TXT_BYTES {
            continue;
        }
        let name_lower = p
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if JUNK_FILE_PATTERNS
            .iter()
            .any(|pat| name_lower.contains(pat))
            && std::fs::remove_file(&p).is_ok()
        {
            count += 1;
        }
    }
    count
}

fn is_video_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| VIDEO_EXTS.contains(&e.to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}

fn has_aria2_sidecar(path: &Path) -> bool {
    let mut os = path.as_os_str().to_os_string();
    os.push(".aria2");
    PathBuf::from(os).exists()
}

fn contains_aria2_sidecar(dir: &Path, max_depth: usize) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_file() {
            if p.extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("aria2"))
            {
                return true;
            }
        } else if p.is_dir() && max_depth > 0 && contains_aria2_sidecar(&p, max_depth - 1) {
            return true;
        }
    }
    false
}

/// Strip leading tracker website prefixes like `www.UIndex.org    -    ` or `[www.ygdy8.com]`.
pub fn strip_tracker_prefix(raw: &str) -> String {
    let mut s = raw.trim().to_owned();
    loop {
        let before = s.clone();
        // Strip leading `[...]` or `【...】` wrapper if it looks like a site/group tag.
        if let Some(rest) = s.strip_prefix('[')
            && let Some((tag, after)) = rest.split_once(']')
            && !after.trim().is_empty()
            && tag.len() <= 48
        {
            s = after.trim_start_matches([' ', '-', '_', '.']).to_owned();
        } else if let Some(rest) = s.strip_prefix('【')
            && let Some((tag, after)) = rest.split_once('】')
            && !after.trim().is_empty()
            && tag.chars().count() <= 32
        {
            s = after.trim_start_matches([' ', '-', '_', '.']).to_owned();
        }

        // Strip leading `www.example.org - ` or `example.com - ` prefix.
        let lower = s.to_ascii_lowercase();
        if lower.starts_with("www.")
            && let Some(idx) = s.find(|c: char| c.is_whitespace() || c == '-' || c == '_')
        {
            let rest = s[idx..].trim_start_matches([' ', '-', '_']);
            if !rest.is_empty() {
                s = rest.to_owned();
            }
        }

        if s == before {
            break;
        }
    }
    s
}

/// Parse a raw movie folder/file name into Jellyfin standard `"Title (Year)"` (or clean `"Title"`).
pub fn parse_clean_movie_name(raw: &str) -> Option<String> {
    parse_clean_title_and_year(raw, false)
}

/// Parse a raw TV show folder name into Jellyfin standard `"Show Name (Year)"` or `"Show Name"`.
pub fn parse_clean_tv_show_name(raw: &str) -> Option<String> {
    parse_clean_title_and_year(raw, true)
}

fn looks_messy_tv_dir(raw: &str) -> bool {
    let lower = raw.to_ascii_lowercase();
    if lower.starts_with("www.") || raw.starts_with('[') || raw.starts_with('【') {
        return true;
    }
    if lower.contains("1080p")
        || lower.contains("2160p")
        || lower.contains("720p")
        || lower.contains("bluray")
        || lower.contains("web-dl")
        || lower.contains("webrip")
        || lower.contains("x265")
        || lower.contains("x264")
        || lower.contains("hevc")
        || lower.contains("season ")
        || lower.contains("complete")
    {
        return true;
    }
    // Check dot-separated season tags like `.S01.` or ` S01 `
    tokenize_for_title(raw)
        .iter()
        .any(|tok| is_season_token(tok))
}

fn parse_clean_title_and_year(raw: &str, is_tv: bool) -> Option<String> {
    let stripped = strip_tracker_prefix(raw);
    if stripped.is_empty() {
        return None;
    }

    let normalized = normalize_separators(&stripped);
    let tokens: Vec<&str> = normalized.split_whitespace().collect();
    if tokens.is_empty() {
        return None;
    }

    let mut title_parts: Vec<String> = Vec::new();
    let mut year: Option<u32> = None;

    for tok in tokens {
        let trimmed = tok.trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']' | '{' | '}'));
        if trimmed.is_empty() {
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();

        // Check year token (only after we already have >= 1 title token, so "2001 A Space Odyssey" works!).
        if !title_parts.is_empty()
            && let Some(y) = parse_year_token(trimmed)
        {
            year = Some(y);
            break;
        }

        // Stop at season/episode marker or release tag (only after >= 1 title token).
        if !title_parts.is_empty()
            && (is_season_token(&lower)
                || crate::subtitles::extract_episode(&lower).is_some()
                || is_release_cut_token(&lower))
        {
            break;
        }

        // Clean trailing dash like `GeneMige` or standalone `-`
        if trimmed == "-" || trimmed == "–" || trimmed == "—" {
            continue;
        }
        title_parts.push(trimmed.to_owned());
    }

    // If year was not found before a release tag, check if a valid year appeared right after title
    // (handled above) or inside parentheses anywhere in the raw string.
    if year.is_none() && !is_tv {
        year = extract_parenthesized_year(&stripped);
    }

    let title = sanitize_filename_component(&title_parts.join(" "));
    if title.is_empty() || title.chars().count() < 2 {
        return None;
    }

    match year {
        Some(y) => Some(format!("{title} ({y})")),
        None => Some(title),
    }
}

/// Convert dot/underscore separators into spaces while keeping abbreviations like `Dr.` / `Mr.`
/// and intra-word hyphens like `Shang-Chi` / `Spider-Man`.
fn normalize_separators(s: &str) -> String {
    let has_spaces = s.contains(' ');
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    for (i, &c) in chars.iter().enumerate() {
        match c {
            '_' => out.push(' '),
            '.' => {
                // Keep abbreviation dots like `Dr. `, `Mr. `, `St. ` when the string already uses spaces.
                let next_is_space = chars.get(i + 1).is_some_and(|n| n.is_whitespace());
                if has_spaces && next_is_space {
                    out.push('.');
                } else {
                    out.push(' ');
                }
            }
            '[' | ']' | '(' | ')' => {
                out.push(' ');
                out.push(c);
                out.push(' ');
            }
            _ => out.push(c),
        }
    }
    out
}

fn tokenize_for_title(raw: &str) -> Vec<String> {
    normalize_separators(&strip_tracker_prefix(raw))
        .split_whitespace()
        .map(|t| {
            t.trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']'))
                .to_ascii_lowercase()
        })
        .filter(|t| !t.is_empty())
        .collect()
}

fn parse_year_token(tok: &str) -> Option<u32> {
    if tok.len() != 4 || !tok.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let y = tok.parse::<u32>().ok()?;
    (1920..=2035).contains(&y).then_some(y)
}

fn extract_parenthesized_year(raw: &str) -> Option<u32> {
    let bytes = raw.as_bytes();
    for i in 0..bytes.len().saturating_sub(5) {
        if bytes[i] == b'(' && bytes[i + 5] == b')' {
            let mid = &raw[i + 1..i + 5];
            if let Some(y) = parse_year_token(mid) {
                return Some(y);
            }
        }
    }
    None
}

fn is_season_token(lower: &str) -> bool {
    if lower == "season" {
        return true;
    }
    if let Some(rest) = lower.strip_prefix('s') {
        if (1..=2).contains(&rest.len()) && rest.bytes().all(|b| b.is_ascii_digit()) {
            return true;
        }
        // S01-S03
        if let Some((a, b)) = rest.split_once("-s")
            && (1..=2).contains(&a.len())
            && (1..=2).contains(&b.len())
            && a.bytes().all(|c| c.is_ascii_digit())
            && b.bytes().all(|c| c.is_ascii_digit())
        {
            return true;
        }
    }
    false
}

fn is_release_cut_token(lower: &str) -> bool {
    if RELEASE_CUT_TOKENS.contains(&lower) {
        return true;
    }
    // Handle hyphenated group tags like `10bit-genemige`, `x265-edge2020`, `web-dl`
    if let Some((lhs, _)) = lower.split_once('-')
        && RELEASE_CUT_TOKENS.contains(&lhs)
    {
        return true;
    }
    false
}

fn sanitize_filename_component(s: &str) -> String {
    let cleaned: String = s
        .chars()
        .filter(|&c| {
            !matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') && !c.is_control()
        })
        .collect();
    cleaned
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim_matches([' ', '-', '.'])
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_real_messy_movie_and_tv_names_cleanly() {
        assert_eq!(
            parse_clean_movie_name(
                "www.UIndex.org    -    Black Widow 2021 1080p BluRay DV HDR10 x265 10bit-GeneMige"
            )
            .as_deref(),
            Some("Black Widow (2021)")
        );
        assert_eq!(
            parse_clean_movie_name(
                "Shang-Chi And The Legend Of The Ten Rings (2021) [1080p] [BluRay] [5.1] [YTS.MX]"
            )
            .as_deref(),
            Some("Shang-Chi And The Legend Of The Ten Rings (2021)")
        );
        assert_eq!(
            parse_clean_movie_name("Sovereign 2025 1080p WEB-DL HEVC x265 5.1 BONE").as_deref(),
            Some("Sovereign (2025)")
        );
        assert_eq!(
            parse_clean_movie_name("Famous Last Words Dr. Jane Goodall (2025)").as_deref(),
            Some("Famous Last Words Dr. Jane Goodall (2025)")
        );
        assert_eq!(
            parse_clean_movie_name("2001 A Space Odyssey (1968) 1080p BluRay").as_deref(),
            Some("2001 A Space Odyssey (1968)")
        );
        assert_eq!(
            parse_clean_movie_name("[www.ygdy8.com]流浪地球2.2023.HD.1080P.国语中字").as_deref(),
            Some("流浪地球2 (2023)")
        );

        assert_eq!(
            parse_clean_tv_show_name("WandaVision.S01.1080p.BluRay.DDP.7.1.x265-edge2020")
                .as_deref(),
            Some("WandaVision")
        );
        assert_eq!(
            parse_clean_tv_show_name(
                "Loki (2021) Season 1 S01 (1080p BluRay x265 HEVC 10bit EAC3 5.1 Silence)"
            )
            .as_deref(),
            Some("Loki (2021)")
        );
        assert_eq!(
            parse_clean_tv_show_name(
                "Moon Knight (2022) Season 1 S01 (1080p BluRay x265 HEVC 10bit EAC3 5.1 Silence)"
            )
            .as_deref(),
            Some("Moon Knight (2022)")
        );
    }

    #[test]
    fn formats_movies_and_tv_renaming_subtitles_in_lockstep_and_preserving_multiversion()
    -> Result<()> {
        let root = std::env::temp_dir().join(format!("mrli-rename-{}", uuid::Uuid::new_v4()));
        let movies = root.join("movies");
        let tv = root.join("tv");
        std::fs::create_dir_all(&movies)?;
        std::fs::create_dir_all(&tv)?;

        // 1. Messy Black Widow folder + video + subtitle + junk txt
        let bw_dir = movies.join(
            "www.UIndex.org    -    Black Widow 2021 1080p BluRay DV HDR10 x265 10bit-GeneMige",
        );
        std::fs::create_dir_all(&bw_dir)?;
        std::fs::write(
            bw_dir.join("Black Widow 2021 1080p BluRay DV HDR10 x265 10bit-GeneMige.mkv"),
            vec![0u8; 256],
        )?;
        std::fs::write(
            bw_dir.join("Black Widow 2021 1080p BluRay DV HDR10 x265 10bit-GeneMige.zh.srt"),
            "sub",
        )?;
        std::fs::write(
            bw_dir.join("Torrent Downloaded From     UIndex.org      .txt"),
            "spam",
        )?;

        // 2. Loose movie file + subtitle directly in movies/
        std::fs::write(
            movies.join("Sovereign 2025 1080p WEB-DL HEVC x265 5.1 BONE.mkv"),
            vec![0u8; 256],
        )?;
        std::fs::write(
            movies.join("Sovereign 2025 1080p WEB-DL HEVC x265 5.1 BONE.zh.srt"),
            "sub",
        )?;

        // 3. Multi-version Doctor Strange folder -> must NOT collapse or collide!
        let ds_dir = movies.join("Doctor Strange in the Multiverse of Madness (2022)");
        std::fs::create_dir_all(&ds_dir)?;
        std::fs::write(
            ds_dir.join("Doctor Strange in the Multiverse of Madness (2022) - 1080p BluRay.mkv"),
            vec![0u8; 256],
        )?;
        std::fs::write(
            ds_dir.join("Doctor Strange in the Multiverse of Madness (2022) - 2160p UHD REMUX.mkv"),
            vec![0u8; 256],
        )?;

        // 4. Active download with .aria2 sidecar -> must be skipped!
        let active_dir = movies.join("www.UIndex.org - Active Movie 2025 1080p");
        std::fs::create_dir_all(&active_dir)?;
        std::fs::write(active_dir.join("Active.Movie.2025.mkv"), vec![0u8; 256])?;
        std::fs::write(active_dir.join("Active.Movie.2025.mkv.aria2"), b"part")?;

        // 5. Messy TV show folder
        let wanda_dir = tv.join("WandaVision.S01.1080p.BluRay.DDP.7.1.x265-edge2020");
        std::fs::create_dir_all(&wanda_dir)?;
        std::fs::write(wanda_dir.join("WandaVision.S01E01.mkv"), vec![0u8; 256])?;

        let summary = format_media_library_with(&root, 100);
        assert_eq!(summary.cleaned_junk, 1);
        assert_eq!(summary.renamed.len(), 3);

        // Verify Black Widow formatted cleanly & junk removed
        assert!(
            movies
                .join("Black Widow (2021)/Black Widow (2021).mkv")
                .is_file()
        );
        assert!(
            movies
                .join("Black Widow (2021)/Black Widow (2021).zh.srt")
                .is_file()
        );
        assert!(!bw_dir.exists());

        // Verify loose Sovereign moved into folder with subtitle
        assert!(
            movies
                .join("Sovereign (2025)/Sovereign (2025).mkv")
                .is_file()
        );
        assert!(
            movies
                .join("Sovereign (2025)/Sovereign (2025).zh.srt")
                .is_file()
        );

        // Verify multi-version Doctor Strange untouched
        assert!(
            ds_dir
                .join("Doctor Strange in the Multiverse of Madness (2022) - 1080p BluRay.mkv")
                .is_file()
        );
        assert!(
            ds_dir
                .join("Doctor Strange in the Multiverse of Madness (2022) - 2160p UHD REMUX.mkv")
                .is_file()
        );

        // Verify active .aria2 skipped
        assert!(active_dir.exists());

        // Verify WandaVision TV folder cleaned
        assert!(tv.join("WandaVision/WandaVision.S01E01.mkv").is_file());
        assert!(!wanda_dir.exists());

        // Second run is a complete idempotent no-op!
        let summary2 = format_media_library_with(&root, 100);
        assert_eq!(summary2.changed_count(), 0);

        let _ = std::fs::remove_dir_all(&root);
        Ok(())
    }
}
