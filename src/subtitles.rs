//! Automatic Chinese subtitle downloader backed by Xunlei (Thunder) subtitle API.
//!
//! Workflow per video file:
//! 1. Skip if a Chinese external subtitle already exists beside the video (e.g. `.zh.srt`,
//!    `.chs.ass`, or an untagged `.srt` containing CJK characters; English-only `.srt` files
//!    like YTS releases do NOT block downloading `.zh.srt`).
//! 2. Compute Xunlei CID hash (SHA-1 of first/middle/last 20 KiB) and query Thunder API by `cid`.
//! 3. If `cid` misses (common for x265/custom encodes), fall back to `?name=<filename>` and
//!    cleaned title/episode queries with strict Chinese + episode + title + year ranking to
//!    prevent mismatches (e.g. wrong movie/episode or camrip subs).
//! 4. Download, normalize UTF-16/UTF-8, validate subtitle syntax, and atomically save as
//!    `<video_stem>.zh.<ext>` so Jellyfin, Kodi, and Infuse pick it up automatically.

use anyhow::{Context, Result, bail, ensure};
use reqwest::Client;
use serde::Deserialize;
use std::{
    collections::HashSet,
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::sync::Semaphore;

pub const DEFAULT_API_BASE: &str = "https://api-shoulei-ssl.xunlei.com/oracle/subtitle";
const CID_CHUNK_LEN: usize = 0x5000; // 20 KiB
const CID_FULL_THRESHOLD: u64 = 0xF000; // 60 KiB
const MIN_DIR_VIDEO_BYTES: u64 = 20 * 1024 * 1024; // 20 MiB: skip tiny sample/trailer clips in dir scan
const MAX_SUBTITLE_BYTES: usize = 10 * 1024 * 1024;
const MIN_SUBTITLE_BYTES: usize = 32;
const MAX_SCAN_DEPTH: usize = 6;
const MAX_CONCURRENT_VIDEOS: usize = 3;

const VIDEO_EXTS: &[&str] = &[
    "mkv", "mp4", "avi", "mov", "m4v", "ts", "m2ts", "wmv", "flv", "webm", "rmvb",
];

const SUBTITLE_EXTS: &[&str] = &["srt", "ass", "ssa", "vtt"];

const SKIP_DIR_NAMES: &[&str] = &[
    "featurettes",
    "extras",
    "extra",
    "behind the scenes",
    "deleted scenes",
    "trailers",
    "trailer",
    "sample",
    "samples",
    "subs",
    "subtitles",
    "proof",
    "bonus",
    "specials",
];

const STOP_WORDS: &[&str] = &[
    "the", "of", "and", "in", "to", "a", "an", "for", "on", "at", "by", "from", "with", "part",
    "season", "complete", "episode",
];

const RELEASE_STOP_TOKENS: &[&str] = &[
    "2160p",
    "1080p",
    "720p",
    "480p",
    "4k",
    "uhd",
    "bluray",
    "blu",
    "bdrip",
    "brrip",
    "remux",
    "web",
    "webrip",
    "webdl",
    "hdtv",
    "dvdrip",
    "hdts",
    "hdcam",
    "camrip",
    "x264",
    "x265",
    "h264",
    "h265",
    "hevc",
    "avc",
    "av1",
    "10bit",
    "8bit",
    "hdr",
    "hdr10",
    "dv",
    "dovi",
    "ddp",
    "ddp5",
    "ddp7",
    "eac3",
    "ac3",
    "aac",
    "dts",
    "atmos",
    "truehd",
    "dsnp",
    "amzn",
    "nf",
    "atvp",
    "hmax",
    "yts",
    "rarbg",
    "repack",
    "proper",
    "extended",
    "imax",
    "uncut",
    "directors",
    "season",
    "complete",
];

const CAM_PENALTY_TOKENS: &[&str] = &[
    "camrip", "hdcam", "hdts", "telesync", "tsrip", "1xbet", "slot", "betting",
];

#[derive(Debug, Clone, Default)]
pub struct SubtitleSummary {
    pub scanned: usize,
    pub downloaded: usize,
    pub already_present: usize,
    pub not_found: usize,
    pub failed: usize,
    pub saved_files: Vec<String>,
    pub missing_files: Vec<String>,
}

impl SubtitleSummary {
    pub fn merge(&mut self, other: Self) {
        self.scanned += other.scanned;
        self.downloaded += other.downloaded;
        self.already_present += other.already_present;
        self.not_found += other.not_found;
        self.failed += other.failed;
        self.saved_files.extend(other.saved_files);
        self.missing_files.extend(other.missing_files);
    }

    /// Concise one-line summary for download completion notifications.
    pub fn short_note(&self) -> Option<String> {
        if self.scanned == 0 {
            return None;
        }
        if self.downloaded > 0 {
            let mut parts = vec![format!("已自动补齐 {} 个（迅雷）", self.downloaded)];
            if self.already_present > 0 {
                parts.push(format!("已有 {}", self.already_present));
            }
            if self.not_found + self.failed > 0 {
                parts.push(format!("未匹配 {}", self.not_found + self.failed));
            }
            return Some(format!("中文字幕：{}", parts.join(" · ")));
        }
        if self.already_present == self.scanned {
            return Some(format!(
                "中文字幕：已存在（共 {} 个视频）",
                self.already_present
            ));
        }
        Some(format!(
            "中文字幕：暂未匹配到合适中文字幕（扫描 {} 个视频）",
            self.scanned
        ))
    }

    /// Multi-line human-readable report for `/cinema subs` and `/download subs`.
    pub fn detailed_report(&self, target_label: &str, refreshed_jellyfin: bool) -> String {
        if self.scanned == 0 {
            return format!("字幕补齐（{target_label}）：未发现可处理的视频文件。");
        }
        let mut lines = vec![format!(
            "字幕补齐完成（{target_label}）：共扫描 {} 个视频 · 新下载 {} · 已有 {} · 未匹配 {}{}",
            self.scanned,
            self.downloaded,
            self.already_present,
            self.not_found,
            if self.failed > 0 {
                format!(" · 失败 {}", self.failed)
            } else {
                String::new()
            }
        )];
        if !self.saved_files.is_empty() {
            lines.push("新增中文字幕：".into());
            for name in self.saved_files.iter().take(15) {
                lines.push(format!("  ✅ {name}"));
            }
            if self.saved_files.len() > 15 {
                lines.push(format!("  … 其余 {} 个已省略", self.saved_files.len() - 15));
            }
        }
        if !self.missing_files.is_empty() {
            lines.push("暂未匹配：".into());
            for name in self.missing_files.iter().take(10) {
                lines.push(format!("  ⚠️ {name}"));
            }
            if self.missing_files.len() > 10 {
                lines.push(format!(
                    "  … 其余 {} 个已省略",
                    self.missing_files.len() - 10
                ));
            }
        }
        if refreshed_jellyfin {
            lines.push("影院媒体库：已自动触发 Jellyfin 刷新，字幕马上生效。".into());
        }
        lines.join("\n")
    }
}

#[derive(Debug, Clone, Deserialize)]
struct ThunderResponse {
    #[serde(default)]
    code: i64,
    #[serde(default)]
    data: Option<Vec<ThunderCandidate>>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ThunderCandidate {
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub ext: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub simple_name: String,
    #[serde(default)]
    pub languages: Vec<String>,
    #[serde(default)]
    pub score: i32,
}

#[derive(Debug, Clone)]
struct VideoMeta {
    file_name: String,
    title_tokens: Vec<String>,
    episode: Option<(u32, u32)>,
    year: Option<u32>,
    source_kind: Option<&'static str>,
    cleaned_query: Option<String>,
}

#[derive(Debug, Clone)]
enum VideoOutcome {
    AlreadyPresent,
    Downloaded(String),
    NotFound(String),
    Failed(String),
}

/// Public entry point: scan a single video file or directory recursively and download missing Chinese subtitles.
pub async fn ensure_subtitles_for_path(path: &Path) -> SubtitleSummary {
    ensure_subtitles_for_path_with(path, DEFAULT_API_BASE, MIN_DIR_VIDEO_BYTES).await
}

/// Batch helper used right after download tasks finish.
pub async fn ensure_subtitles_for_paths(paths: &[PathBuf]) -> SubtitleSummary {
    let mut total = SubtitleSummary::default();
    let mut seen = HashSet::new();
    for path in paths {
        if !seen.insert(path.clone()) || !path.exists() {
            continue;
        }
        total.merge(ensure_subtitles_for_path(path).await);
    }
    total
}

async fn ensure_subtitles_for_path_with(
    path: &Path,
    api_base: &str,
    min_dir_video_bytes: u64,
) -> SubtitleSummary {
    let videos = collect_video_files(path, min_dir_video_bytes);
    if videos.is_empty() {
        return SubtitleSummary::default();
    }

    let client = match Client::builder()
        .no_proxy()
        .user_agent("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)")
        .timeout(Duration::from_secs(12))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(error = %e, "创建迅雷字幕 HTTP 客户端失败");
            return SubtitleSummary {
                scanned: videos.len(),
                failed: videos.len(),
                ..Default::default()
            };
        }
    };

    let sem = std::sync::Arc::new(Semaphore::new(MAX_CONCURRENT_VIDEOS));
    let mut handles = Vec::with_capacity(videos.len());
    for video in videos {
        let client = client.clone();
        let api_base = api_base.to_owned();
        let sem = sem.clone();
        handles.push(tokio::spawn(async move {
            let _permit = sem.acquire_owned().await.ok();
            process_single_video(&client, &api_base, &video).await
        }));
    }

    let mut summary = SubtitleSummary::default();
    for handle in handles {
        summary.scanned += 1;
        match handle.await {
            Ok(VideoOutcome::AlreadyPresent) => summary.already_present += 1,
            Ok(VideoOutcome::Downloaded(name)) => {
                summary.downloaded += 1;
                summary.saved_files.push(name);
            }
            Ok(VideoOutcome::NotFound(name)) => {
                summary.not_found += 1;
                summary.missing_files.push(name);
            }
            Ok(VideoOutcome::Failed(name)) => {
                summary.failed += 1;
                summary.missing_files.push(name);
            }
            Err(_) => {
                summary.failed += 1;
            }
        }
    }
    summary.saved_files.sort();
    summary.missing_files.sort();
    summary
}

async fn process_single_video(client: &Client, api_base: &str, video: &Path) -> VideoOutcome {
    let display_name = video
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("video")
        .to_owned();

    if has_chinese_subtitle(video) {
        return VideoOutcome::AlreadyPresent;
    }

    let meta = extract_video_meta(video);
    let cid = {
        let p = video.to_path_buf();
        tokio::task::spawn_blocking(move || compute_xunlei_cid(&p))
            .await
            .ok()
            .and_then(|r| r.ok())
            .flatten()
    };

    let mut candidates: Vec<(i32, ThunderCandidate, String)> = Vec::new();
    let mut had_network_error = false;

    // 1. Exact file hash match first (`?cid=...` alone; Thunder drops name fallback when bad cid is paired).
    if let Some(cid) = cid.as_deref() {
        match query_thunder(client, api_base, &[("cid", cid)]).await {
            Ok(items) => {
                candidates.extend(rank_candidates(&items, &meta, true));
            }
            Err(e) => {
                tracing::debug!(video = %display_name, error = %e, "迅雷 CID 字幕查询失败");
                had_network_error = true;
            }
        }
    }

    // 2. Exact filename query fallback when CID missed or returned no Chinese subtitle.
    if candidates.is_empty() {
        match query_thunder(client, api_base, &[("name", meta.file_name.as_str())]).await {
            Ok(items) => {
                candidates.extend(rank_candidates(&items, &meta, false));
            }
            Err(e) => {
                tracing::debug!(video = %display_name, error = %e, "迅雷文件名字幕查询失败");
                had_network_error = true;
            }
        }
    }

    // 3. Cleaned title/episode query fallback (e.g. generic episode filename or noisy release tags).
    if candidates.is_empty()
        && let Some(clean_q) = meta.cleaned_query.as_deref()
        && !clean_q.eq_ignore_ascii_case(&meta.file_name)
    {
        match query_thunder(client, api_base, &[("name", clean_q)]).await {
            Ok(items) => {
                candidates.extend(rank_candidates(&items, &meta, false));
            }
            Err(e) => {
                tracing::debug!(video = %display_name, error = %e, "迅雷精简片名字幕查询失败");
                had_network_error = true;
            }
        }
    }

    if candidates.is_empty() {
        return if had_network_error {
            VideoOutcome::Failed(display_name)
        } else {
            VideoOutcome::NotFound(display_name)
        };
    }

    candidates.sort_by(|a, b| b.0.cmp(&a.0));
    let mut tried_urls = HashSet::new();
    for (_score, cand, ext) in candidates.into_iter().take(5) {
        if !tried_urls.insert(cand.url.clone()) {
            continue;
        }
        match download_and_save_subtitle(client, &cand.url, video, &ext).await {
            Ok(saved_name) => {
                tracing::info!(
                    video = %display_name,
                    subtitle = %saved_name,
                    source_name = %cand.name,
                    "已自动下载迅雷中文字幕"
                );
                return VideoOutcome::Downloaded(saved_name);
            }
            Err(e) => {
                tracing::debug!(
                    video = %display_name,
                    url = %cand.url,
                    error = %e,
                    "候选字幕下载或校验失败，尝试下一条"
                );
            }
        }
    }

    VideoOutcome::Failed(display_name)
}

async fn query_thunder(
    client: &Client,
    api_base: &str,
    params: &[(&str, &str)],
) -> Result<Vec<ThunderCandidate>> {
    let resp = client
        .get(api_base)
        .query(params)
        .send()
        .await
        .context("请求迅雷字幕接口失败")?;
    let status = resp.status();
    if !status.is_success() {
        bail!("迅雷字幕接口返回 HTTP {status}");
    }
    let body: ThunderResponse = resp.json().await.context("解析迅雷字幕 JSON 失败")?;
    if body.code != 0 {
        return Ok(Vec::new());
    }
    Ok(body.data.unwrap_or_default())
}

async fn download_and_save_subtitle(
    client: &Client,
    url: &str,
    video_path: &Path,
    ext: &str,
) -> Result<String> {
    let resp = client.get(url).send().await.context("下载字幕文件失败")?;
    let status = resp.status();
    if !status.is_success() {
        bail!("下载字幕返回 HTTP {status}");
    }
    let raw = resp.bytes().await.context("读取字幕响应体失败")?;
    let normalized = normalize_subtitle_bytes(&raw, ext)?;

    let parent = video_path.parent().context("视频缺少父目录")?;
    let stem = video_path
        .file_stem()
        .and_then(|s| s.to_str())
        .context("视频文件名无效")?;
    let final_name = format!("{stem}.zh.{ext}");
    let final_path = parent.join(&final_name);
    let tmp_path = parent.join(format!(".{final_name}.tmp"));

    tokio::fs::write(&tmp_path, normalized)
        .await
        .with_context(|| format!("写入临时字幕失败：{}", tmp_path.display()))?;
    if let Err(e) = tokio::fs::rename(&tmp_path, &final_path).await {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return Err(e).with_context(|| format!("保存字幕失败：{}", final_path.display()));
    }
    Ok(final_name)
}

/// Normalize UTF-16LE/BE or UTF-8 (strip BOM) and verify the payload is valid subtitle text.
pub fn normalize_subtitle_bytes(raw: &[u8], ext: &str) -> Result<Vec<u8>> {
    ensure!(
        raw.len() >= MIN_SUBTITLE_BYTES && raw.len() <= MAX_SUBTITLE_BYTES,
        "字幕文件大小异常（{} bytes）",
        raw.len()
    );

    let text = if raw.starts_with(&[0xFF, 0xFE]) {
        // UTF-16LE with BOM
        let units: Vec<u16> = raw[2..]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        String::from_utf16(&units).context("UTF-16LE 字幕解码失败")?
    } else if raw.starts_with(&[0xFE, 0xFF]) {
        // UTF-16BE with BOM
        let units: Vec<u16> = raw[2..]
            .chunks_exact(2)
            .map(|c| u16::from_be_bytes([c[0], c[1]]))
            .collect();
        String::from_utf16(&units).context("UTF-16BE 字幕解码失败")?
    } else {
        let stripped = raw.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(raw);
        std::str::from_utf8(stripped)
            .context("字幕不是有效的 UTF-8 编码")?
            .to_owned()
    };

    let trimmed = text.trim_start();
    let lower_head: String = trimmed
        .chars()
        .take(64)
        .collect::<String>()
        .to_ascii_lowercase();
    ensure!(
        !lower_head.starts_with("<!doctype") && !lower_head.starts_with("<html"),
        "字幕内容为 HTML 错误页"
    );

    match ext {
        "srt" | "vtt" => ensure!(text.contains("-->"), "SRT/VTT 字幕缺少时间轴标记"),
        "ass" | "ssa" => ensure!(
            text.contains("Dialogue:")
                || text.contains("[Script Info]")
                || text.contains("[Events]"),
            "ASS/SSA 字幕格式无效"
        ),
        _ => bail!("不支持的字幕格式：{ext}"),
    }

    Ok(text.into_bytes())
}

fn collect_video_files(root: &Path, min_dir_video_bytes: u64) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if root.is_file() {
        if is_video_file(root) && !has_aria2_sidecar(root) {
            out.push(root.to_path_buf());
        }
        return out;
    }
    if root.is_dir() {
        walk_videos(root, 0, min_dir_video_bytes, &mut out);
        out.sort();
    }
    out
}

fn walk_videos(dir: &Path, depth: usize, min_bytes: u64, out: &mut Vec<PathBuf>) {
    if depth > MAX_SCAN_DEPTH {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        let lower = name.to_ascii_lowercase();
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.is_dir() {
            if SKIP_DIR_NAMES.iter().any(|skip| *skip == lower) {
                continue;
            }
            walk_videos(&path, depth + 1, min_bytes, out);
        } else if meta.is_file()
            && is_video_file(&path)
            && meta.len() >= min_bytes
            && !is_sample_name(&lower)
            && !has_aria2_sidecar(&path)
        {
            out.push(path);
        }
    }
}

fn is_video_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| {
            let lower = e.to_ascii_lowercase();
            VIDEO_EXTS.contains(&lower.as_str())
        })
        .unwrap_or(false)
}

fn is_sample_name(lower_name: &str) -> bool {
    let tokens = split_ascii_tokens(lower_name);
    tokens.iter().any(|t| t == "sample" || t == "trailer")
}

fn has_aria2_sidecar(path: &Path) -> bool {
    let mut os = path.as_os_str().to_os_string();
    os.push(".aria2");
    PathBuf::from(os).exists()
}

/// Returns true if a Chinese external subtitle already exists next to `video_path`.
pub fn has_chinese_subtitle(video_path: &Path) -> bool {
    let Some(parent) = video_path.parent() else {
        return false;
    };
    let Some(stem) = video_path.file_stem().and_then(|s| s.to_str()) else {
        return false;
    };
    let stem_lower = stem.to_ascii_lowercase();
    let Ok(entries) = std::fs::read_dir(parent) else {
        return false;
    };

    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
            continue;
        };
        let ext_lower = ext.to_ascii_lowercase();
        if !SUBTITLE_EXTS.contains(&ext_lower.as_str()) {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let name_lower = name.to_ascii_lowercase();
        let Some(rest) = name_lower.strip_prefix(&stem_lower) else {
            continue;
        };
        let ext_suffix = format!(".{ext_lower}");
        let Some(mid) = rest.strip_suffix(&ext_suffix) else {
            continue;
        };
        if !mid.is_empty() && !mid.starts_with('.') {
            continue;
        }
        if mid.is_empty() {
            if file_contains_cjk(&path) {
                return true;
            }
            continue;
        }
        if is_chinese_lang_tag(mid) {
            return true;
        }
    }
    false
}

fn is_chinese_lang_tag(mid_lower: &str) -> bool {
    if mid_lower.contains("简体")
        || mid_lower.contains("繁体")
        || mid_lower.contains("中文")
        || mid_lower.contains("双语")
        || mid_lower.contains("简英")
        || mid_lower.contains("中英")
    {
        return true;
    }
    for part in mid_lower.split(['.', '_', ' ']) {
        if matches!(
            part,
            "zh" | "zh-cn"
                | "zh-hans"
                | "zh-hant"
                | "zh-tw"
                | "zh-hk"
                | "chs"
                | "cht"
                | "chi"
                | "zho"
                | "cn"
                | "sc"
                | "tc"
                | "gb"
                | "big5"
        ) {
            return true;
        }
    }
    false
}

fn file_contains_cjk(path: &Path) -> bool {
    let Ok(mut f) = File::open(path) else {
        return false;
    };
    let mut buf = vec![0u8; 8192];
    let Ok(n) = f.read(&mut buf) else {
        return false;
    };
    buf.truncate(n);
    let text = if buf.starts_with(&[0xFF, 0xFE]) {
        let units: Vec<u16> = buf[2..]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        String::from_utf16_lossy(&units)
    } else if buf.starts_with(&[0xFE, 0xFF]) {
        let units: Vec<u16> = buf[2..]
            .chunks_exact(2)
            .map(|c| u16::from_be_bytes([c[0], c[1]]))
            .collect();
        String::from_utf16_lossy(&units)
    } else {
        String::from_utf8_lossy(&buf).into_owned()
    };
    let cjk_count = text
        .chars()
        .filter(|c| ('\u{4E00}'..='\u{9FFF}').contains(c))
        .take(6)
        .count();
    cjk_count >= 6
}

fn extract_video_meta(video_path: &Path) -> VideoMeta {
    let file_name = video_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_owned();
    let stem = video_path
        .file_stem()
        .and_then(|n| n.to_str())
        .unwrap_or(&file_name)
        .to_owned();
    let parent_name = video_path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .filter(|n| {
            !matches!(
                n.to_ascii_lowercase().as_str(),
                "tv" | "movies" | "downloads"
            )
        })
        .unwrap_or("");

    let episode = extract_episode(&stem).or_else(|| {
        let ep_only = extract_bare_episode(&stem)?;
        let season = extract_season_hint(parent_name).unwrap_or(1);
        Some((season, ep_only))
    });
    let year = extract_year(&stem).or_else(|| extract_year(parent_name));

    let mut title_tokens = extract_title_tokens(&stem);
    if title_tokens.is_empty() && !parent_name.is_empty() {
        title_tokens = extract_title_tokens(parent_name);
    }

    let combined_lower = format!(
        "{} {}",
        stem.to_ascii_lowercase(),
        parent_name.to_ascii_lowercase()
    );
    let source_kind = detect_source_kind(&combined_lower);

    let cleaned_query = if !title_tokens.is_empty() {
        let mut parts = title_tokens.clone();
        if let Some((s, e)) = episode {
            parts.push(format!("S{s:02}E{e:02}"));
        } else if let Some(y) = year {
            parts.push(y.to_string());
        }
        Some(format!("{}.mkv", parts.join(".")))
    } else {
        None
    };

    VideoMeta {
        file_name,
        title_tokens,
        episode,
        year,
        source_kind,
        cleaned_query,
    }
}

fn rank_candidates(
    items: &[ThunderCandidate],
    meta: &VideoMeta,
    matched_by_cid: bool,
) -> Vec<(i32, ThunderCandidate, String)> {
    let mut ranked = Vec::new();
    for cand in items {
        if !(cand.url.starts_with("http://") || cand.url.starts_with("https://")) {
            continue;
        }
        let Some(ext) = normalize_candidate_ext(cand) else {
            continue;
        };
        let Some(lang_score) = chinese_language_score(cand) else {
            continue;
        };

        let cand_text = format!("{} {}", cand.name, cand.simple_name);
        let cand_lower = cand_text.to_ascii_lowercase();
        let cand_ep = extract_episode(&cand_text);

        let mut score = lang_score;
        score += match ext.as_str() {
            "srt" => 8,
            "ass" => 6,
            "ssa" | "vtt" => 3,
            _ => 0,
        };

        if matched_by_cid {
            score += 120;
            if let (Some(vep), Some(cep)) = (meta.episode, cand_ep)
                && vep != cep
            {
                continue;
            }
        } else {
            // Episode matching: strict when video is a TV episode; reject episodic subs for movies.
            match (meta.episode, cand_ep) {
                (Some(vep), Some(cep)) if vep == cep => score += 70,
                (Some(_), Some(_)) => continue,
                (Some(_), None) => continue,
                (None, Some(_)) => continue,
                (None, None) => {}
            }

            // Title token overlap prevents wrong-movie hits like Rocky I for Loki.
            if !meta.title_tokens.is_empty() {
                let cand_tokens: HashSet<String> =
                    split_ascii_tokens(&cand_lower).into_iter().collect();
                let matched = meta
                    .title_tokens
                    .iter()
                    .filter(|t| cand_tokens.contains(t.as_str()) || cand_lower.contains(t.as_str()))
                    .count();
                if matched == 0 {
                    continue;
                }
                let total = meta.title_tokens.len();
                score += ((50 * matched) / total) as i32;
                if total >= 2 && matched * 2 < total {
                    score -= 25;
                }
            }

            // Year check for movies: reject obvious wrong-year remakes (e.g. Superman 1978 vs 2025).
            if meta.episode.is_none()
                && let Some(vy) = meta.year
                && let Some(cy) = extract_year(&cand_text)
            {
                if vy == cy {
                    score += 20;
                } else {
                    continue;
                }
            }
        }

        // Source sync bonus & camrip penalty
        if let (Some(vs), Some(cs)) = (meta.source_kind, detect_source_kind(&cand_lower))
            && vs == cs
        {
            score += 8;
        }
        if CAM_PENALTY_TOKENS
            .iter()
            .any(|tok| cand_lower.contains(tok))
        {
            score -= 40;
        }

        score += cand.score.clamp(0, 10);
        ranked.push((score, cand.clone(), ext));
    }
    ranked.sort_by(|a, b| b.0.cmp(&a.0));
    ranked
}

fn normalize_candidate_ext(cand: &ThunderCandidate) -> Option<String> {
    let raw = cand.ext.trim().trim_start_matches('.').to_ascii_lowercase();
    if SUBTITLE_EXTS.contains(&raw.as_str()) {
        return Some(raw);
    }
    let path_part = cand.url.split('?').next().unwrap_or(&cand.url);
    let from_url = path_part.rsplit('.').next()?.to_ascii_lowercase();
    SUBTITLE_EXTS
        .contains(&from_url.as_str())
        .then_some(from_url)
}

fn chinese_language_score(cand: &ThunderCandidate) -> Option<i32> {
    let langs = cand.languages.join(" ").to_ascii_lowercase();
    let name_all = format!("{} {}", cand.name, cand.simple_name).to_ascii_lowercase();

    let has_simp = langs.contains("简体")
        || name_all.contains("简体")
        || name_all.contains("zh-hans")
        || name_all.contains("zh-cn")
        || has_token(&name_all, "chs")
        || has_token(&name_all, "sc");
    let has_trad = langs.contains("繁体")
        || name_all.contains("繁体")
        || name_all.contains("zh-hant")
        || name_all.contains("zh-tw")
        || has_token(&name_all, "cht")
        || has_token(&name_all, "tc");
    let has_bilingual = langs.contains('&')
        || langs.contains("双语")
        || name_all.contains("双语")
        || name_all.contains("简英")
        || name_all.contains("中英");
    let has_generic_zh = langs.contains("中")
        || name_all.contains("中文")
        || has_token(&name_all, "zh")
        || has_token(&name_all, "chi");

    if has_simp && has_bilingual {
        return Some(45);
    }
    if has_simp {
        return Some(42);
    }
    if has_generic_zh {
        return Some(32);
    }
    if has_trad {
        return Some(18);
    }
    None
}

fn has_token(lower: &str, needle: &str) -> bool {
    split_ascii_tokens(lower).iter().any(|t| t == needle)
}

fn detect_source_kind(lower: &str) -> Option<&'static str> {
    if lower.contains("bluray")
        || lower.contains("blu-ray")
        || lower.contains("bdrip")
        || lower.contains("remux")
    {
        Some("bluray")
    } else if lower.contains("web-dl")
        || lower.contains("webdl")
        || lower.contains("webrip")
        || lower.contains("dsnp")
        || lower.contains("amzn")
        || lower.contains("hmax")
        || lower.contains("atvp")
    {
        Some("web")
    } else {
        None
    }
}

fn split_ascii_tokens(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase())
        .collect()
}

/// Extract clean lowercase title tokens appearing before year / SxxExx / release tags.
fn extract_title_tokens(name: &str) -> Vec<String> {
    let mut out = Vec::new();
    for tok in split_ascii_tokens(name) {
        if is_episode_token(&tok)
            || is_year_token(&tok)
            || RELEASE_STOP_TOKENS.contains(&tok.as_str())
        {
            break;
        }
        if tok.len() >= 2 && !STOP_WORDS.contains(&tok.as_str()) {
            out.push(tok);
        }
    }
    out
}

fn is_year_token(tok: &str) -> bool {
    tok.len() == 4
        && tok.bytes().all(|b| b.is_ascii_digit())
        && tok
            .parse::<u32>()
            .ok()
            .is_some_and(|y| (1920..=2035).contains(&y))
}

fn extract_year(text: &str) -> Option<u32> {
    for tok in split_ascii_tokens(text) {
        if is_year_token(&tok)
            && let Ok(y) = tok.parse::<u32>()
        {
            return Some(y);
        }
    }
    None
}

fn is_episode_token(tok: &str) -> bool {
    parse_s_e_token(tok).is_some()
}

/// Parse `(season, episode)` from strings like `S01E02`, `s1e2`, `1x02`, `S01.E02`.
pub fn extract_episode(text: &str) -> Option<(u32, u32)> {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    while i < len {
        let c = bytes[i].to_ascii_lowercase();
        if c == b's' {
            let mut j = i + 1;
            let s_start = j;
            while j < len && bytes[j].is_ascii_digit() && j - s_start < 2 {
                j += 1;
            }
            if j > s_start {
                let mut k = j;
                if k < len && matches!(bytes[k], b'.' | b'_' | b'-' | b' ') {
                    k += 1;
                }
                if k < len && bytes[k].to_ascii_lowercase() == b'e' {
                    let e_start = k + 1;
                    let mut m = e_start;
                    while m < len && bytes[m].is_ascii_digit() && m - e_start < 3 {
                        m += 1;
                    }
                    if m > e_start {
                        let boundary_before = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
                        let boundary_after = m == len || !bytes[m].is_ascii_alphanumeric();
                        if boundary_before
                            && boundary_after
                            && let (Ok(s), Ok(e)) = (
                                text[s_start..j].parse::<u32>(),
                                text[e_start..m].parse::<u32>(),
                            )
                        {
                            return Some((s, e));
                        }
                    }
                }
            }
        }
        i += 1;
    }

    // Fallback: `1x02` style
    for tok in split_ascii_tokens(text) {
        if let Some((s_str, e_str)) = tok.split_once('x')
            && (1..=2).contains(&s_str.len())
            && (1..=3).contains(&e_str.len())
            && s_str.bytes().all(|b| b.is_ascii_digit())
            && e_str.bytes().all(|b| b.is_ascii_digit())
            && let (Ok(s), Ok(e)) = (s_str.parse::<u32>(), e_str.parse::<u32>())
            && s > 0
        {
            return Some((s, e));
        }
    }
    None
}

fn parse_s_e_token(tok: &str) -> Option<(u32, u32)> {
    extract_episode(tok)
}

fn extract_bare_episode(stem: &str) -> Option<u32> {
    for tok in split_ascii_tokens(stem) {
        if let Some(rest) = tok.strip_prefix('e').or_else(|| tok.strip_prefix("ep"))
            && (1..=3).contains(&rest.len())
            && rest.bytes().all(|b| b.is_ascii_digit())
            && let Ok(e) = rest.parse::<u32>()
        {
            return Some(e);
        }
    }
    None
}

fn extract_season_hint(dir_name: &str) -> Option<u32> {
    let tokens = split_ascii_tokens(dir_name);
    for (idx, tok) in tokens.iter().enumerate() {
        if tok == "season"
            && let Some(next) = tokens.get(idx + 1)
            && let Ok(s) = next.parse::<u32>()
        {
            return Some(s);
        }
        if let Some(rest) = tok.strip_prefix('s')
            && (1..=2).contains(&rest.len())
            && rest.bytes().all(|b| b.is_ascii_digit())
            && let Ok(s) = rest.parse::<u32>()
        {
            return Some(s);
        }
    }
    None
}

/// Compute Xunlei (Thunder) CID hash: SHA-1 of the first, middle (len/3), and last 20 KiB chunks.
pub fn compute_xunlei_cid(path: &Path) -> Result<Option<String>> {
    let mut f =
        File::open(path).with_context(|| format!("打开视频文件失败：{}", path.display()))?;
    let len = f.metadata()?.len();
    if len == 0 {
        return Ok(None);
    }

    let mut data = Vec::with_capacity(CID_FULL_THRESHOLD as usize);
    if len < CID_FULL_THRESHOLD {
        f.read_to_end(&mut data)?;
    } else {
        let mut buf = [0u8; CID_CHUNK_LEN];
        f.seek(SeekFrom::Start(0))?;
        f.read_exact(&mut buf)?;
        data.extend_from_slice(&buf);

        f.seek(SeekFrom::Start(len / 3))?;
        f.read_exact(&mut buf)?;
        data.extend_from_slice(&buf);

        f.seek(SeekFrom::Start(len - CID_CHUNK_LEN as u64))?;
        f.read_exact(&mut buf)?;
        data.extend_from_slice(&buf);
    }

    Ok(Some(sha1_hex_upper(&data)))
}

/// Minimal RFC 3174 SHA-1 implementation (zero external crate dependency).
fn sha1_hex_upper(input: &[u8]) -> String {
    let mut h0: u32 = 0x6745_2301;
    let mut h1: u32 = 0xEFCD_AB89;
    let mut h2: u32 = 0x98BA_DCFE;
    let mut h3: u32 = 0x1032_5476;
    let mut h4: u32 = 0xC3D2_E1F0;

    let bit_len = (input.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity(input.len() + 72);
    padded.extend_from_slice(input);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.chunks_exact(64) {
        let mut w = [0u32; 80];
        for (i, word) in chunk.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }

        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    format!("{h0:08X}{h1:08X}{h2:08X}{h3:08X}{h4:08X}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Json, Router, extract::Query, routing::get};
    use serde_json::json;
    use std::collections::HashMap;

    #[test]
    fn sha1_matches_rfc3174_vectors() {
        assert_eq!(
            sha1_hex_upper(b""),
            "DA39A3EE5E6B4B0D3255BFEF95601890AFD80709"
        );
        assert_eq!(
            sha1_hex_upper(b"abc"),
            "A9993E364706816ABA3E25717850C26C9CD0D89D"
        );
    }

    #[test]
    fn cid_hashes_small_and_large_files() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("mrli-sub-cid-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir)?;

        let small = dir.join("small.mkv");
        std::fs::write(&small, b"abc")?;
        assert_eq!(
            compute_xunlei_cid(&small)?.as_deref(),
            Some("A9993E364706816ABA3E25717850C26C9CD0D89D")
        );

        let large = dir.join("large.mkv");
        let payload = vec![0x42u8; 100_000];
        std::fs::write(&large, &payload)?;
        let cid = compute_xunlei_cid(&large)?.expect("cid");
        assert_eq!(cid.len(), 40);
        assert_eq!(cid, sha1_hex_upper(&vec![0x42u8; CID_CHUNK_LEN * 3]));

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn rank_rejects_wrong_movie_and_wrong_episode_and_camrip_loses() {
        let meta = extract_video_meta(Path::new(
            "/downloads/tv/Loki/Loki (2021) - S01E01 - Glorious Purpose (1080p BluRay x265 Silence).mkv",
        ));
        assert_eq!(meta.episode, Some((1, 1)));
        assert_eq!(meta.title_tokens, vec!["loki"]);

        let items = vec![
            ThunderCandidate {
                url: "https://example.com/rocky.srt".into(),
                ext: "srt".into(),
                name: "Rocky I 洛基1(1976) BDRip 720p.srt".into(),
                simple_name: "繁体[SRT]洛基".into(),
                languages: vec!["繁体".into()],
                score: 5,
            },
            ThunderCandidate {
                url: "https://example.com/e02.srt".into(),
                ext: "srt".into(),
                name: "Loki.S01E02.1080p.WEB-DL.简体.srt".into(),
                simple_name: "简体[SRT]LokiS01E02".into(),
                languages: vec!["简体".into()],
                score: 5,
            },
            ThunderCandidate {
                url: "https://example.com/e01.srt".into(),
                ext: "srt".into(),
                name: "Loki.S01E01.Glorious.Purpose.1080p.BluRay.简体.srt".into(),
                simple_name: "简体[SRT]LokiS01E01".into(),
                languages: vec!["简体".into()],
                score: 0,
            },
        ];

        let ranked = rank_candidates(&items, &meta, false);
        assert_eq!(ranked.len(), 1);
        assert_eq!(ranked[0].1.url, "https://example.com/e01.srt");

        // Movie rejects TV episodes and wrong year, prefers BluRay/WEB over Camrip.
        let movie_meta = extract_video_meta(Path::new(
            "/downloads/movies/Thor Love and Thunder (2022)/Thor.Love.and.Thunder.2022.1080p.WEB-DL.mkv",
        ));
        let movie_items = vec![
            ThunderCandidate {
                url: "https://example.com/cam.srt".into(),
                ext: "srt".into(),
                name: "Thor.Love.and.Thunder.2022.720p.Camrip.1xbet.srt".into(),
                simple_name: "简体[SRT]雷神4".into(),
                languages: vec!["简体".into()],
                score: 0,
            },
            ThunderCandidate {
                url: "https://example.com/ep.srt".into(),
                ext: "srt".into(),
                name: "Thor.Love.and.Thunder.S01E01.srt".into(),
                simple_name: "简体[SRT]雷神4".into(),
                languages: vec!["简体".into()],
                score: 0,
            },
            ThunderCandidate {
                url: "https://example.com/web.srt".into(),
                ext: "srt".into(),
                name: "Thor.Love.and.Thunder.2022.1080p.WEB-DL.简体.srt".into(),
                simple_name: "简体[SRT]雷神4(2022)".into(),
                languages: vec!["简体".into()],
                score: 0,
            },
        ];
        let movie_ranked = rank_candidates(&movie_items, &movie_meta, false);
        assert_eq!(movie_ranked.len(), 2);
        assert_eq!(movie_ranked[0].1.url, "https://example.com/web.srt");
    }

    #[test]
    fn has_chinese_subtitle_ignores_english_only_srt() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("mrli-sub-chk-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir)?;
        let video = dir.join("Shang-Chi.2021.mkv");
        std::fs::write(&video, b"dummy")?;

        // English untagged SRT should NOT count as Chinese subtitle.
        std::fs::write(
            dir.join("Shang-Chi.2021.srt"),
            "1\n00:00:01,000 --> 00:00:03,000\nHello world!\n",
        )?;
        assert!(!has_chinese_subtitle(&video));

        // Adding `.zh.srt` marks it as present.
        std::fs::write(
            dir.join("Shang-Chi.2021.zh.srt"),
            "1\n00:00:01,000 --> 00:00:03,000\n你好世界，这是一句中文字幕。\n",
        )?;
        assert!(has_chinese_subtitle(&video));

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn normalize_converts_utf16le_and_rejects_html() -> Result<()> {
        let sample = "1\r\n00:00:01,000 --> 00:00:04,000\r\n你好，旺达幻视！\r\n";
        let mut utf16le = vec![0xFFu8, 0xFEu8];
        for unit in sample.encode_utf16() {
            utf16le.extend_from_slice(&unit.to_le_bytes());
        }
        let out = normalize_subtitle_bytes(&utf16le, "srt")?;
        assert_eq!(std::str::from_utf8(&out)?, sample);

        let html =
            b"<!DOCTYPE html><html><body>404 Not Found padding padding padding</body></html>";
        assert!(normalize_subtitle_bytes(html, "srt").is_err());
        Ok(())
    }

    #[tokio::test]
    async fn end_to_end_downloads_missing_subtitle_with_cid_fallback() -> Result<()> {
        let srt_body = "\u{feff}1\r\n00:00:01,000 --> 00:00:03,000\r\n一对新婚夫妇刚搬来小镇\r\n";
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let base_url = format!("http://{addr}");
        let sub_url = format!("{base_url}/sub/wanda.srt");

        let sub_url_clone = sub_url.clone();
        let app = Router::new()
            .route(
                "/oracle/subtitle",
                get(move |Query(q): Query<HashMap<String, String>>| {
                    let sub_url = sub_url_clone.clone();
                    async move {
                        if q.contains_key("cid") {
                            // Simulate CID miss so name fallback is exercised.
                            return Json(json!({ "code": 0, "data": [] }));
                        }
                        if q.get("name").is_some_and(|n| n.contains("WandaVision")) {
                            return Json(json!({
                                "code": 0,
                                "data": [
                                    {
                                        "url": sub_url,
                                        "ext": "srt",
                                        "name": "WandaVision.S01E01.1080p.DSNP.WEB-DL.简体.srt",
                                        "simple_name": "简体[SRT]WandaVisionS01E01",
                                        "languages": ["简体"],
                                        "score": 5
                                    }
                                ]
                            }));
                        }
                        Json(json!({ "code": 0, "data": [] }))
                    }
                }),
            )
            .route("/sub/wanda.srt", get(move || async move { srt_body }));

        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = std::env::temp_dir().join(format!("mrli-sub-e2e-{}", uuid::Uuid::new_v4()));
        let tv_dir = dir.join("tv").join("WandaVision");
        let extras = tv_dir.join("Featurettes");
        std::fs::create_dir_all(&extras)?;

        let ep1 = tv_dir.join("WandaVision.S01E01.1080p.BluRay.x265.mkv");
        std::fs::write(&ep1, vec![1u8; 256])?;
        // Featurettes should be skipped.
        std::fs::write(extras.join("Behind.mkv"), vec![1u8; 256])?;
        // Downloading file with .aria2 sidecar should be skipped.
        let active = tv_dir.join("WandaVision.S01E02.1080p.BluRay.x265.mkv");
        std::fs::write(&active, vec![1u8; 256])?;
        std::fs::write(
            tv_dir.join("WandaVision.S01E02.1080p.BluRay.x265.mkv.aria2"),
            b"part",
        )?;

        let summary =
            ensure_subtitles_for_path_with(&dir, &format!("{base_url}/oracle/subtitle"), 100).await;
        assert_eq!(summary.scanned, 1);
        assert_eq!(summary.downloaded, 1);
        assert_eq!(summary.already_present, 0);

        let saved = tv_dir.join("WandaVision.S01E01.1080p.BluRay.x265.zh.srt");
        assert!(saved.is_file());
        let text = std::fs::read_to_string(&saved)?;
        assert!(text.contains("一对新婚夫妇刚搬来小镇"));

        // Second run should see it as already present.
        let summary2 =
            ensure_subtitles_for_path_with(&dir, &format!("{base_url}/oracle/subtitle"), 100).await;
        assert_eq!(summary2.scanned, 1);
        assert_eq!(summary2.downloaded, 0);
        assert_eq!(summary2.already_present, 1);

        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
