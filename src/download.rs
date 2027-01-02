//! Persistent file downloader backed by a shared aria2 RPC daemon with automatic Clash/Mihomo proxy routing.
mod rpc;

use crate::config::Config;
use anyhow::{Context, Result, bail, ensure};
use axum::{
    Json, Router,
    body::Body,
    extract::{Path as AxumPath, Query, State},
    http::{HeaderMap, Method, StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::{any, get, post},
};
use futures_util::stream;
use reqwest::{Client, Url};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
    future::Future,
    net::IpAddr,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{Arc, Mutex, Once, OnceLock},
    time::{Duration, Instant},
};
use tokio::sync::watch;

pub const HELP: &str = "/download <链接...> [选项] 高并发下载文件（外网自动走 Clash 代理）\n\
选项：\n\
  --proxy / --clash   强制走 Clash 代理\n\
  --direct / --no-proxy 强制直连（不走代理）\n\
  --name <文件名>      指定保存文件名（仅单链接有效）\n\
  --dir <子目录>       保存到子目录（省略时电影自动归入 movies/、剧集自动归入 tv/）\n\
  -x <1-16>           单文件并发连接数（默认 16）\n\
管理：\n\
  /download list                 查看进行中任务与最近记录\n\
  /download status [任务ID]       查看进度与详情\n\
  /download pause <任务ID|all>    暂停下载\n\
  /download resume <任务ID|all>   继续下载（失败/已取消任务重试也用它）\n\
  /download cancel <任务ID|all>   取消并移除任务\n\
搜索与字幕：\n\
  /download search <关键词>       聚合搜索 torrentGalaxy 与 TheRarBg 种子磁力链接（去重按做种数排序）\n\
  /download subs [--force] [子目录] 用迅雷字幕补齐并自动修复乱码/错版中文字幕（下载完成后也会自动补齐）\n\
  /download tidy                 按 Jellyfin 标准自动整理 movies/ 与 tv/ 目录与文件命名\n\
也可以直接在飞书发送 .torrent 种子文件（含图文消息中的种子），自动开始下载种子内容。";

pub const DEFAULT_MAX_CONCURRENT: usize = 8;
pub const DEFAULT_CONNECTIONS: u8 = 16;
pub const DEFAULT_RPC_PORT: u16 = 16800;
const QUICK_WAIT: Duration = Duration::from_secs(5);
const MAX_HISTORY: usize = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProxyMode {
    Auto,
    On,
    Off,
}

impl ProxyMode {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::On => "on",
            Self::Off => "off",
        }
    }

    fn parse(s: &str) -> Self {
        match s {
            "on" => Self::On,
            "off" => Self::Off,
            _ => Self::Auto,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskStatus {
    Queued,
    Downloading,
    Paused,
    Completed,
    Failed,
    Cancelled,
}

impl TaskStatus {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Queued => "排队中",
            Self::Downloading => "下载中",
            Self::Paused => "已暂停",
            Self::Completed => "已完成",
            Self::Failed => "失败",
            Self::Cancelled => "已取消",
        }
    }

    fn as_str(&self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Downloading => "downloading",
            Self::Paused => "paused",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    fn parse(s: &str) -> Self {
        match s {
            "downloading" => Self::Downloading,
            "paused" => Self::Paused,
            "completed" => Self::Completed,
            "failed" => Self::Failed,
            "cancelled" => Self::Cancelled,
            _ => Self::Queued,
        }
    }

    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotifyRoute {
    pub kind: String,
    pub target: String,
}

type NotifySender =
    Arc<dyn Fn(String, String, String) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

static NOTIFY_SENDER: OnceLock<NotifySender> = OnceLock::new();

pub fn set_notify_sender(sender: NotifySender) {
    let _ = NOTIFY_SENDER.set(sender);
}

fn now_ts() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[derive(Debug, Clone)]
pub struct DownloadTask {
    pub id: String,
    pub url: String,
    pub target_dir: PathBuf,
    pub requested_name: Option<String>,
    pub saved_path: Option<PathBuf>,
    pub file_size: Option<u64>,
    pub status: TaskStatus,
    pub progress: String,
    pub proxy_label: String,
    pub connections: u8,
    pub created_at: i64,
    pub finished_at: Option<i64>,
    pub error: Option<String>,
    pub gid: Option<String>,
    pub downloaded: u64,
    pub total_size: u64,
    pub speed: u64,
    proxy_mode: ProxyMode,
    notify_on_finish: bool,
    notified: bool,
    notify_route: Option<NotifyRoute>,
    pub torrent_name: String,
    pub torrent_path: String,
    pub display_name: String,
}

fn percent_decode(raw: &str, plus_as_space: bool) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(h), Some(l)) = (
                (bytes[i + 1] as char).to_digit(16),
                (bytes[i + 2] as char).to_digit(16),
            )
        {
            out.push(((h << 4) | l) as u8);
            i += 3;
        } else if plus_as_space && bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn clean_display_name(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.starts_with("[METADATA]")
        || trimmed.contains("[METADATA]")
        || trimmed.starts_with("magnet:?")
    {
        return None;
    }
    Some(trimmed.to_owned())
}

fn magnet_display_name(url: &str) -> Option<String> {
    let query = url.strip_prefix("magnet:?")?;
    for part in query.split('&') {
        if let Some(val) = part.strip_prefix("dn=") {
            let decoded = percent_decode(val, true);
            if let Some(clean) = clean_display_name(&decoded) {
                return Some(clean);
            }
        }
    }
    None
}

fn url_file_name(url: &str) -> Option<String> {
    if url.starts_with("magnet:?") || url.starts_with("torrent:") {
        return None;
    }
    let no_frag = url.split('#').next().unwrap_or(url);
    let no_query = no_frag.split('?').next().unwrap_or(no_frag);
    let seg = no_query.rsplit('/').next()?;
    let decoded = percent_decode(seg, false);
    let clean = clean_display_name(&decoded)?;
    (clean.len() <= 160).then_some(clean)
}

fn bencode_read_bytes<'a>(data: &'a [u8], pos: &mut usize) -> Option<&'a [u8]> {
    let start = *pos;
    while *pos < data.len() && data[*pos].is_ascii_digit() {
        *pos += 1;
    }
    if *pos == start || *pos >= data.len() || data[*pos] != b':' {
        return None;
    }
    let len: usize = std::str::from_utf8(&data[start..*pos]).ok()?.parse().ok()?;
    *pos += 1;
    let end = pos.checked_add(len)?;
    if end > data.len() {
        return None;
    }
    let slice = &data[*pos..end];
    *pos = end;
    Some(slice)
}

fn bencode_skip(data: &[u8], pos: &mut usize, depth: usize) -> Option<()> {
    if depth > 16 || *pos >= data.len() {
        return None;
    }
    match data[*pos] {
        b'i' => {
            *pos += 1;
            while *pos < data.len() && data[*pos] != b'e' {
                *pos += 1;
            }
            if *pos >= data.len() {
                return None;
            }
            *pos += 1;
            Some(())
        }
        b'l' => {
            *pos += 1;
            while *pos < data.len() && data[*pos] != b'e' {
                bencode_skip(data, pos, depth + 1)?;
            }
            if *pos >= data.len() {
                return None;
            }
            *pos += 1;
            Some(())
        }
        b'd' => {
            *pos += 1;
            while *pos < data.len() && data[*pos] != b'e' {
                bencode_read_bytes(data, pos)?;
                bencode_skip(data, pos, depth + 1)?;
            }
            if *pos >= data.len() {
                return None;
            }
            *pos += 1;
            Some(())
        }
        b'0'..=b'9' => {
            bencode_read_bytes(data, pos)?;
            Some(())
        }
        _ => None,
    }
}

/// Extract `info.name` and multi-file relative paths (`info.files[*].path`) from a .torrent file.
fn extract_torrent_info_paths(bytes: &[u8]) -> (Option<String>, Vec<String>) {
    if bytes.first() != Some(&b'd') {
        return (None, Vec::new());
    }
    let mut pos = 1;
    while pos < bytes.len() && bytes[pos] != b'e' {
        let Some(key) = bencode_read_bytes(bytes, &mut pos) else {
            break;
        };
        if key == b"info" && bytes.get(pos) == Some(&b'd') {
            pos += 1;
            let mut utf8_name: Option<String> = None;
            let mut fallback_name: Option<String> = None;
            let mut files: Vec<String> = Vec::new();
            while pos < bytes.len() && bytes[pos] != b'e' {
                let Some(ikey) = bencode_read_bytes(bytes, &mut pos) else {
                    break;
                };
                if ikey == b"name.utf-8" {
                    let Some(val) = bencode_read_bytes(bytes, &mut pos) else {
                        break;
                    };
                    utf8_name = clean_display_name(&String::from_utf8_lossy(val));
                } else if ikey == b"name" {
                    let Some(val) = bencode_read_bytes(bytes, &mut pos) else {
                        break;
                    };
                    fallback_name = clean_display_name(&String::from_utf8_lossy(val));
                } else if ikey == b"files" && bytes.get(pos) == Some(&b'l') {
                    pos += 1;
                    while pos < bytes.len() && bytes[pos] != b'e' {
                        if bytes.get(pos) != Some(&b'd') {
                            if bencode_skip(bytes, &mut pos, 2).is_none() {
                                break;
                            }
                            continue;
                        }
                        pos += 1;
                        let mut utf8_path: Option<Vec<String>> = None;
                        let mut fallback_path: Option<Vec<String>> = None;
                        while pos < bytes.len() && bytes[pos] != b'e' {
                            let Some(fkey) = bencode_read_bytes(bytes, &mut pos) else {
                                break;
                            };
                            if (fkey == b"path.utf-8" || fkey == b"path")
                                && bytes.get(pos) == Some(&b'l')
                            {
                                pos += 1;
                                let mut segs = Vec::new();
                                while pos < bytes.len() && bytes[pos] != b'e' {
                                    let Some(seg) = bencode_read_bytes(bytes, &mut pos) else {
                                        break;
                                    };
                                    segs.push(String::from_utf8_lossy(seg).into_owned());
                                }
                                if bytes.get(pos) == Some(&b'e') {
                                    pos += 1;
                                }
                                if !segs.is_empty() {
                                    if fkey == b"path.utf-8" {
                                        utf8_path = Some(segs);
                                    } else {
                                        fallback_path = Some(segs);
                                    }
                                }
                            } else if bencode_skip(bytes, &mut pos, 3).is_none() {
                                break;
                            }
                        }
                        if bytes.get(pos) == Some(&b'e') {
                            pos += 1;
                        }
                        if let Some(segs) = utf8_path.or(fallback_path) {
                            files.push(segs.join("/"));
                        }
                    }
                    if bytes.get(pos) == Some(&b'e') {
                        pos += 1;
                    }
                } else if bencode_skip(bytes, &mut pos, 1).is_none() {
                    break;
                }
            }
            return (utf8_name.or(fallback_name), files);
        } else if bencode_skip(bytes, &mut pos, 0).is_none() {
            break;
        }
    }
    (None, Vec::new())
}

/// Extract the actual downloaded file or folder name (`info.name.utf-8` / `info.name`) from a .torrent file.
pub fn extract_torrent_display_name(bytes: &[u8]) -> Option<String> {
    extract_torrent_info_paths(bytes).0
}

fn file_extension_lower(name: &str) -> Option<String> {
    let base = name.rsplit('/').next().unwrap_or(name);
    let (_, ext) = base.rsplit_once('.')?;
    let ext = ext.trim();
    (!ext.is_empty() && ext.len() <= 8).then(|| ext.to_ascii_lowercase())
}

fn is_video_file_name(name: &str) -> bool {
    matches!(
        file_extension_lower(name).as_deref(),
        Some(
            "mkv" | "mp4" | "avi" | "mov" | "m4v" | "ts" | "m2ts" | "webm" | "wmv" | "flv" | "rmvb"
        )
    )
}

fn is_non_video_file_name(name: &str) -> bool {
    matches!(
        file_extension_lower(name).as_deref(),
        Some(
            "zip"
                | "tar"
                | "gz"
                | "tgz"
                | "xz"
                | "bz2"
                | "7z"
                | "rar"
                | "dmg"
                | "pkg"
                | "exe"
                | "msi"
                | "apk"
                | "ipa"
                | "deb"
                | "rpm"
                | "epub"
                | "pdf"
                | "mobi"
                | "azw3"
                | "mp3"
                | "flac"
                | "wav"
                | "aac"
                | "m4a"
                | "ogg"
                | "txt"
                | "csv"
                | "json"
                | "xml"
                | "docx"
                | "xlsx"
                | "pptx"
        )
    )
}

fn ascii_tokens_lower(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase())
        .collect()
}

fn is_season_episode_token(tok: &str) -> bool {
    let bytes = tok.as_bytes();
    // S01E01 / S1E02 / S01E01E02
    if let Some(rest) = bytes.strip_prefix(b"s") {
        let s_digits = rest.iter().take_while(|b| b.is_ascii_digit()).count();
        if (1..=2).contains(&s_digits) {
            if s_digits == rest.len() {
                // Standalone two-digit season code like S01 / S02
                return s_digits == 2;
            }
            if let Some(after_e) = rest[s_digits..].strip_prefix(b"e") {
                let e_digits = after_e.iter().take_while(|b| b.is_ascii_digit()).count();
                if (1..=3).contains(&e_digits) {
                    return true;
                }
            }
        }
    }
    // EP01 / EP12
    if let Some(rest) = bytes.strip_prefix(b"ep")
        && (1..=3).contains(&rest.len())
        && rest.iter().all(|b| b.is_ascii_digit())
    {
        return true;
    }
    // 1x01 / 02x12 (avoid resolutions like 1920x1080)
    if let Some((a, b)) = tok.split_once('x')
        && (1..=2).contains(&a.len())
        && (2..=3).contains(&b.len())
        && a.bytes().all(|c| c.is_ascii_digit())
        && b.bytes().all(|c| c.is_ascii_digit())
        && let (Ok(season), Ok(ep)) = (a.parse::<u16>(), b.parse::<u16>())
        && (1..=30).contains(&season)
        && (1..=200).contains(&ep)
    {
        return true;
    }
    false
}

pub fn looks_like_tv_title(title: &str) -> bool {
    if [
        "电视剧",
        "连续剧",
        "美剧",
        "英剧",
        "韩剧",
        "日剧",
        "国剧",
        "台剧",
        "港剧",
        "泰剧",
        "番剧",
        "全集",
        "第一季",
        "第二季",
        "第三季",
        "第四季",
        "第五季",
    ]
    .iter()
    .any(|kw| title.contains(kw))
    {
        return true;
    }
    // Chinese patterns like 第1季 / 第02集 / 全24集
    let chars: Vec<char> = title.chars().collect();
    for i in 0..chars.len() {
        if matches!(chars[i], '第' | '全') {
            let mut j = i + 1;
            let mut saw_digit = false;
            while j < chars.len() && chars[j].is_ascii_digit() {
                saw_digit = true;
                j += 1;
            }
            if saw_digit && j < chars.len() && matches!(chars[j], '季' | '集' | '话' | '期') {
                return true;
            }
        }
    }

    let tokens = ascii_tokens_lower(title);
    for (idx, tok) in tokens.iter().enumerate() {
        if is_season_episode_token(tok) || tok == "miniseries" {
            return true;
        }
        if tok == "season"
            && tokens
                .get(idx + 1)
                .is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit()) && !n.is_empty())
        {
            return true;
        }
        if matches!(tok.as_str(), "complete" | "mini")
            && tokens.get(idx + 1).map(String::as_str) == Some("series")
        {
            return true;
        }
    }
    false
}

fn looks_like_movie_or_video_title(title: &str) -> bool {
    if is_video_file_name(title) {
        return true;
    }
    let lower = title.to_ascii_lowercase();
    if lower.contains("web-dl") || lower.contains("blu-ray") || lower.contains("dts-hd") {
        return true;
    }
    ascii_tokens_lower(title).iter().any(|tok| {
        matches!(
            tok.as_str(),
            "2160p"
                | "1080p"
                | "720p"
                | "480p"
                | "4k"
                | "uhd"
                | "bluray"
                | "bdrip"
                | "brrip"
                | "remux"
                | "webdl"
                | "webrip"
                | "hdrip"
                | "dvdrip"
                | "hdtv"
                | "x264"
                | "x265"
                | "h264"
                | "h265"
                | "hevc"
                | "av1"
                | "atmos"
                | "yts"
                | "rarbg"
        )
    })
}

pub(crate) fn infer_sub_dir_from_search_hit(
    hit: &crate::torrent_search::TorrentHit,
) -> Option<&'static str> {
    match hit.category.trim().to_ascii_lowercase().as_str() {
        "tv" | "tv shows" | "television" => Some("tv"),
        "movies" | "movie" | "anime" | "documentaries" => {
            if looks_like_tv_title(&hit.title) {
                Some("tv")
            } else {
                Some("movies")
            }
        }
        "music" | "games" | "apps" | "books" | "other" | "xxx" => None,
        _ => infer_sub_dir_from_url(&hit.magnet, Some(&hit.title)),
    }
}

pub fn infer_sub_dir_from_url(url: &str, file_name: Option<&str>) -> Option<&'static str> {
    if url.starts_with("magnet:?") {
        let name = file_name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| magnet_display_name(url))?;
        if is_non_video_file_name(&name) {
            return None;
        }
        if looks_like_tv_title(&name) {
            return Some("tv");
        }
        if looks_like_movie_or_video_title(&name) {
            return Some("movies");
        }
        return None;
    }
    let name = file_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| url_file_name(url))?;
    if !is_video_file_name(&name) {
        return None;
    }
    if looks_like_tv_title(&name) {
        Some("tv")
    } else {
        Some("movies")
    }
}

fn infer_media_sub_dir_for_url(
    session_key: &str,
    url: &str,
    file_name: Option<&str>,
) -> Option<&'static str> {
    if url.starts_with("magnet:?")
        && let Some(hit) = crate::torrent_search::lookup_cached_by_magnet(session_key, url)
    {
        return infer_sub_dir_from_search_hit(&hit);
    }
    infer_sub_dir_from_url(url, file_name)
}

pub fn infer_sub_dir_from_torrent(file_name: &str, bytes: &[u8]) -> Option<&'static str> {
    let (info_name, paths) = extract_torrent_info_paths(bytes);
    let mut video_paths: Vec<&str> = paths
        .iter()
        .map(String::as_str)
        .filter(|p| is_video_file_name(p))
        .collect();
    if video_paths.is_empty()
        && let Some(ref name) = info_name
        && is_video_file_name(name)
    {
        video_paths.push(name.as_str());
    }

    if !video_paths.is_empty() {
        let non_sample_videos = video_paths
            .iter()
            .filter(|p| {
                let base = p.rsplit('/').next().unwrap_or(p).to_ascii_lowercase();
                !base.contains("sample")
            })
            .count();
        if info_name.as_deref().is_some_and(looks_like_tv_title)
            || looks_like_tv_title(file_name)
            || video_paths.iter().any(|p| looks_like_tv_title(p))
            || non_sample_videos >= 3
        {
            return Some("tv");
        }
        return Some("movies");
    }

    if info_name.as_deref().is_some_and(is_non_video_file_name) {
        return None;
    }
    if info_name.as_deref().is_some_and(looks_like_tv_title) || looks_like_tv_title(file_name) {
        return Some("tv");
    }
    if info_name
        .as_deref()
        .is_some_and(looks_like_movie_or_video_title)
    {
        return Some("movies");
    }
    None
}

impl DownloadTask {
    /// 历史遗留的磁力元数据误判记录（仅几十到几百 KB 或 `.torrent` 文件），不应污染下载列表。
    fn is_magnet_metadata_ghost(&self) -> bool {
        if self.status != TaskStatus::Completed {
            return false;
        }
        if let Some(p) = &self.saved_path
            && p.extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("torrent"))
        {
            return true;
        }
        if !self.url.trim_start().starts_with("magnet:") {
            return false;
        }
        let max_bytes = self.total_size.max(self.downloaded);
        max_bytes > 0 && max_bytes < 2 * 1024 * 1024
    }

    fn elapsed(&self) -> Duration {
        let end = self.finished_at.unwrap_or_else(now_ts);
        Duration::from_secs(end.saturating_sub(self.created_at).max(0) as u64)
    }

    pub fn display_title(&self) -> String {
        self.target_label()
    }

    fn status_icon(&self) -> &'static str {
        match self.status {
            TaskStatus::Downloading => "⬇️",
            TaskStatus::Queued => "⏳",
            TaskStatus::Paused => "⏸️",
            TaskStatus::Completed => "✅",
            TaskStatus::Failed => "❌",
            TaskStatus::Cancelled => "🚫",
        }
    }

    fn target_label(&self) -> String {
        if let Some(p) = &self.saved_path
            && p != &self.target_dir
            && let Some(name) = p.file_name().and_then(|n| n.to_str())
            && let Some(clean) = clean_display_name(name)
            && !clean.to_ascii_lowercase().ends_with(".torrent")
        {
            return clean;
        }
        if let Some(clean) = clean_display_name(&self.display_name)
            && !clean.to_ascii_lowercase().ends_with(".torrent")
        {
            return clean;
        }
        if let Some(req) = self.requested_name.as_deref().and_then(clean_display_name) {
            return req;
        }
        if let Some(dn) = magnet_display_name(&self.url) {
            return dn;
        }
        if let Some(name) = url_file_name(&self.url) {
            return name;
        }
        if self.url.starts_with("magnet:?") {
            return "磁力任务（等待解析文件名…）".to_owned();
        }
        if !self.torrent_name.is_empty() {
            let stripped = self
                .torrent_name
                .strip_suffix(".torrent")
                .or_else(|| self.torrent_name.strip_suffix(".TORRENT"))
                .unwrap_or(&self.torrent_name);
            if !stripped.is_empty() {
                return stripped.to_owned();
            }
        }
        self.url.clone()
    }

    pub fn summary_line(&self) -> String {
        let target = self.target_label();
        let extra = match self.status {
            TaskStatus::Downloading if self.downloaded > 0 || self.total_size > 0 => {
                format!(" · {} · {}", self.progress_detail(), self.speed_detail())
            }
            TaskStatus::Paused if self.downloaded > 0 || self.total_size > 0 => {
                format!(" · 已下 {}", self.progress_detail())
            }
            TaskStatus::Completed => {
                let size = self
                    .file_size
                    .map(|s| format!(" · {}", format_bytes(s)))
                    .unwrap_or_default();
                format!("{size} · 耗时 {}", format_duration(self.elapsed()))
            }
            TaskStatus::Failed => self
                .error
                .as_deref()
                .map(|e| format!(" · {e}"))
                .unwrap_or_default(),
            _ => String::new(),
        };
        format!(
            "{} {}\n   [{}] {}{}",
            self.status_icon(),
            target,
            self.id,
            self.status.label(),
            extra
        )
    }

    fn speed_detail(&self) -> String {
        if self.speed > 0 {
            format!("速度 {}/s", format_bytes(self.speed))
        } else {
            "速度 0 B/s（当前无速度）".to_owned()
        }
    }

    fn progress_detail(&self) -> String {
        if self.total_size > 0 {
            let pct = (self.downloaded as f64 * 100.0 / self.total_size as f64).min(100.0);
            format!(
                "{pct:.1}%（{} / {}）",
                format_bytes(self.downloaded),
                format_bytes(self.total_size)
            )
        } else {
            format!("已下载 {}", format_bytes(self.downloaded))
        }
    }

    pub fn detail(&self) -> String {
        let mut lines = vec![
            format!("文件：{}", self.target_label()),
            format!("任务 ID：{}", self.id),
            format!("状态：{} {}", self.status_icon(), self.status.label()),
        ];
        if self.torrent_name.is_empty()
            && !self.url.starts_with("magnet:?")
            && !self.url.starts_with("torrent:")
        {
            lines.push(format!("链接：{}", self.url));
        }
        lines.push(format!(
            "网络：{}（{} 线程并发）",
            self.proxy_label, self.connections
        ));
        if let Some(path) = &self.saved_path {
            lines.push(format!("保存路径：{}", path.display()));
            if let Some(url) = share_url_for_path(path) {
                lines.push(format!("局域网下载：{url}"));
            }
        } else {
            lines.push(format!("保存目录：{}", self.target_dir.display()));
            if let Some(base) = share_base_url() {
                lines.push(format!("下载中心：{base}/"));
            }
        }
        if self.status == TaskStatus::Completed
            && let Some(cinema_url) = crate::jellyfin::global_public_url()
        {
            lines.push(format!("家庭影院：{cinema_url}"));
        }
        if let Some(size) = self
            .file_size
            .filter(|_| self.status == TaskStatus::Completed)
        {
            lines.push(format!("文件大小：{}", format_bytes(size)));
        }
        if matches!(
            self.status,
            TaskStatus::Downloading | TaskStatus::Paused | TaskStatus::Queued
        ) && (self.downloaded > 0 || self.total_size > 0)
        {
            let speed = if self.status == TaskStatus::Downloading {
                format!(" · {}", self.speed_detail())
            } else {
                String::new()
            };
            lines.push(format!("当前进度：{}{speed}", self.progress_detail()));
        }
        if self.status.is_terminal() {
            lines.push(format!("耗时：{}", format_duration(self.elapsed())));
        }
        if let Some(err) = &self.error {
            lines.push(format!("错误：{err}"));
        }
        if !self.status.is_terminal() {
            lines.push(format!(
                "操作：/download pause {} · /download resume {} · /download cancel {}",
                self.id, self.id, self.id
            ));
        }
        lines.join("\n")
    }
}

const DB_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS download_tasks (
    id TEXT PRIMARY KEY,
    url TEXT NOT NULL,
    target_dir TEXT NOT NULL,
    requested_name TEXT,
    proxy_mode TEXT NOT NULL DEFAULT 'auto',
    proxy_label TEXT NOT NULL DEFAULT '',
    connections INTEGER NOT NULL DEFAULT 16,
    gid TEXT,
    status TEXT NOT NULL,
    downloaded INTEGER NOT NULL DEFAULT 0,
    total_size INTEGER NOT NULL DEFAULT 0,
    speed INTEGER NOT NULL DEFAULT 0,
    file_size INTEGER,
    saved_path TEXT,
    error TEXT,
    created_at INTEGER NOT NULL,
    finished_at INTEGER,
    notify INTEGER NOT NULL DEFAULT 0,
    notified INTEGER NOT NULL DEFAULT 0,
    notify_kind TEXT,
    notify_target TEXT,
    torrent_name TEXT NOT NULL DEFAULT '',
    torrent_path TEXT NOT NULL DEFAULT '',
    display_name TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS download_tasks_status ON download_tasks(status, created_at);
";

fn open_db(path: Option<&Path>) -> Result<Connection> {
    let conn = match path {
        Some(p) => Connection::open(p)?,
        None => Connection::open_in_memory()?,
    };
    conn.execute_batch("PRAGMA busy_timeout=3000; PRAGMA synchronous=NORMAL;")?;
    if path.is_some() {
        conn.execute_batch("PRAGMA journal_mode=WAL;")?;
    }
    conn.execute_batch(DB_SCHEMA)?;
    let columns = conn
        .prepare("PRAGMA table_info(download_tasks)")?
        .query_map([], |r| r.get::<_, String>(1))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if !columns.iter().any(|c| c == "torrent_name") {
        conn.execute_batch(
            "ALTER TABLE download_tasks ADD COLUMN torrent_name TEXT NOT NULL DEFAULT '';
             ALTER TABLE download_tasks ADD COLUMN torrent_path TEXT NOT NULL DEFAULT '';",
        )?;
    }
    if !columns.iter().any(|c| c == "display_name") {
        conn.execute_batch(
            "ALTER TABLE download_tasks ADD COLUMN display_name TEXT NOT NULL DEFAULT '';",
        )?;
    }
    conn.execute(
        "DELETE FROM download_tasks WHERE status IN ('completed','failed','cancelled') AND id NOT IN (
            SELECT id FROM download_tasks WHERE status IN ('completed','failed','cancelled') ORDER BY COALESCE(finished_at, created_at) DESC LIMIT 200
        )",
        [],
    )?;
    Ok(conn)
}

fn db_upsert(conn: &Connection, t: &DownloadTask) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO download_tasks (
            id, url, target_dir, requested_name, proxy_mode, proxy_label, connections, gid, status,
            downloaded, total_size, speed, file_size, saved_path, error, created_at, finished_at,
            notify, notified, notify_kind, notify_target, torrent_name, torrent_path, display_name
        ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24)",
        params![
            t.id,
            t.url,
            t.target_dir.to_string_lossy(),
            t.requested_name,
            t.proxy_mode.as_str(),
            t.proxy_label,
            t.connections,
            t.gid,
            t.status.as_str(),
            t.downloaded as i64,
            t.total_size as i64,
            t.speed as i64,
            t.file_size.map(|v| v as i64),
            t.saved_path.as_ref().map(|p| p.to_string_lossy().into_owned()),
            t.error,
            t.created_at,
            t.finished_at,
            t.notify_on_finish,
            t.notified,
            t.notify_route.as_ref().map(|r| r.kind.as_str()),
            t.notify_route.as_ref().map(|r| r.target.as_str()),
            t.torrent_name,
            t.torrent_path,
            t.display_name,
        ],
    )?;
    Ok(())
}

fn db_row_to_task(r: &rusqlite::Row<'_>) -> rusqlite::Result<DownloadTask> {
    let target_dir: String = r.get(2)?;
    let saved_path: Option<String> = r.get(13)?;
    let proxy_mode_s: String = r.get(4)?;
    let status_s: String = r.get(8)?;
    let kind: Option<String> = r.get(19)?;
    let target: Option<String> = r.get(20)?;
    Ok(DownloadTask {
        id: r.get(0)?,
        url: r.get(1)?,
        target_dir: PathBuf::from(target_dir),
        requested_name: r.get(3)?,
        saved_path: saved_path.map(PathBuf::from),
        file_size: r.get::<_, Option<i64>>(12)?.map(|v| v.max(0) as u64),
        status: TaskStatus::parse(&status_s),
        progress: String::new(),
        proxy_label: r.get(5)?,
        connections: r.get::<_, i64>(6)? as u8,
        created_at: r.get(15)?,
        finished_at: r.get(16)?,
        error: r.get(14)?,
        gid: r.get(7)?,
        downloaded: r.get::<_, i64>(9)?.max(0) as u64,
        total_size: r.get::<_, i64>(10)?.max(0) as u64,
        speed: r.get::<_, i64>(11)?.max(0) as u64,
        proxy_mode: ProxyMode::parse(&proxy_mode_s),
        notify_on_finish: r.get(17)?,
        notified: r.get(18)?,
        notify_route: kind.and_then(|kind| target.map(|target| NotifyRoute { kind, target })),
        torrent_name: r.get(21)?,
        torrent_path: r.get(22)?,
        display_name: r.get(23)?,
    })
}

const TASK_COLS: &str = "id,url,target_dir,requested_name,proxy_mode,proxy_label,connections,gid,status,downloaded,total_size,speed,file_size,saved_path,error,created_at,finished_at,notify,notified,notify_kind,notify_target,torrent_name,torrent_path,display_name";

fn query_task_rows(conn: &Connection, sql: &str) -> Vec<DownloadTask> {
    let Ok(mut stmt) = conn.prepare(sql) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map([], db_row_to_task) else {
        return Vec::new();
    };
    rows.flatten().collect()
}

fn db_load_tasks(conn: &Connection) -> Vec<DownloadTask> {
    let mut out = query_task_rows(
        conn,
        &format!(
            "SELECT {TASK_COLS} FROM download_tasks WHERE status NOT IN ('completed','failed','cancelled') ORDER BY created_at ASC"
        ),
    );
    out.extend(query_task_rows(
        conn,
        &format!(
            "SELECT {TASK_COLS} FROM download_tasks WHERE status IN ('completed','failed','cancelled') ORDER BY COALESCE(finished_at, created_at) DESC LIMIT {MAX_HISTORY}"
        ),
    ));
    out
}

struct Inner {
    tasks: HashMap<String, DownloadTask>,
    order: VecDeque<String>,
    done_txs: HashMap<String, watch::Sender<bool>>,
}

pub struct DownloadManager {
    aria2_bin: String,
    data_dir: PathBuf,
    rpc_port: u16,
    proxy_explicit: String,
    max_concurrent: usize,
    db: Arc<Mutex<Connection>>,
    inner: Arc<Mutex<Inner>>,
    kick: Arc<tokio::sync::Notify>,
    reconcile_lock: tokio::sync::Mutex<()>,
    supervisor_once: Once,
    stopped: std::sync::atomic::AtomicBool,
}

impl DownloadManager {
    #[cfg(test)]
    pub fn new(max_concurrent: usize) -> Self {
        Self::with_options(
            max_concurrent,
            "aria2c".into(),
            std::env::temp_dir().join(format!("mr-li-dl-{}", uuid::Uuid::new_v4().simple())),
            None,
            default_rpc_port(),
            String::new(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn with_options(
        max_concurrent: usize,
        aria2_bin: String,
        data_dir: PathBuf,
        db_path: Option<PathBuf>,
        rpc_port: u16,
        proxy_explicit: String,
    ) -> Self {
        let max_concurrent = max_concurrent.clamp(1, 32);
        let _ = std::fs::create_dir_all(&data_dir);
        if let Some(parent) = db_path.as_ref().and_then(|p| p.parent()) {
            let _ = std::fs::create_dir_all(parent);
        }
        let conn = open_db(db_path.as_deref()).expect("初始化下载任务数据库失败");
        let loaded = db_load_tasks(&conn);
        let mut tasks = HashMap::new();
        let mut order = VecDeque::new();
        let mut done_txs = HashMap::new();
        for t in loaded {
            let (tx, _) = watch::channel(t.status.is_terminal());
            order.push_back(t.id.clone());
            done_txs.insert(t.id.clone(), tx);
            tasks.insert(t.id.clone(), t);
        }
        Self {
            aria2_bin,
            data_dir,
            rpc_port,
            proxy_explicit,
            max_concurrent,
            db: Arc::new(Mutex::new(conn)),
            inner: Arc::new(Mutex::new(Inner {
                tasks,
                order,
                done_txs,
            })),
            kick: Arc::new(tokio::sync::Notify::new()),
            reconcile_lock: tokio::sync::Mutex::new(()),
            supervisor_once: Once::new(),
            stopped: std::sync::atomic::AtomicBool::new(false),
        }
    }

    #[cfg(test)]
    pub fn stop_supervisor(&self) {
        self.stopped
            .store(true, std::sync::atomic::Ordering::Relaxed);
        self.kick.notify_one();
    }

    pub fn ensure_supervisor(self: &Arc<Self>) {
        let me = self.clone();
        self.supervisor_once.call_once(move || {
            tokio::spawn(async move {
                me.run_loop().await;
            });
        });
    }

    pub fn get(&self, id: &str) -> Option<DownloadTask> {
        let resolved = self.resolve_id(id).ok()?;
        self.inner.lock().unwrap().tasks.get(&resolved).cloned()
    }

    pub fn list(&self) -> Vec<DownloadTask> {
        let guard = self.inner.lock().unwrap();
        let mut all: Vec<DownloadTask> = guard
            .tasks
            .values()
            .filter(|t| !t.is_magnet_metadata_ghost())
            .cloned()
            .collect();
        all.sort_by(|a, b| {
            let a_active = !a.status.is_terminal();
            let b_active = !b.status.is_terminal();
            b_active
                .cmp(&a_active)
                .then_with(|| b.created_at.cmp(&a.created_at))
                .then_with(|| a.id.cmp(&b.id))
        });
        all
    }

    pub async fn sync_now(&self) {
        let _ = tokio::time::timeout(Duration::from_secs(2), self.reconcile_once()).await;
    }

    fn resolve_id(&self, raw: &str) -> Result<String> {
        let guard = self.inner.lock().unwrap();
        let raw = raw.trim();
        if guard.tasks.contains_key(raw) {
            return Ok(raw.to_owned());
        }
        let prefixed = format!("dl-{raw}");
        if guard.tasks.contains_key(&prefixed) {
            return Ok(prefixed);
        }
        let needle = raw.strip_prefix("dl-").unwrap_or(raw);
        let matches: Vec<&String> = guard
            .tasks
            .keys()
            .filter(|id| {
                id.strip_prefix("dl-")
                    .is_some_and(|hex| !needle.is_empty() && hex.starts_with(needle))
            })
            .collect();
        match matches.len() {
            1 => Ok(matches[0].clone()),
            0 => bail!("未找到下载任务：{raw}（可用 /download list 查看任务 ID）"),
            _ => bail!("任务 ID 前缀 {raw} 不唯一，请补全几位"),
        }
    }

    fn target_ids(&self, target: &str) -> Result<Vec<String>> {
        if target.trim().eq_ignore_ascii_case("all") {
            let guard = self.inner.lock().unwrap();
            let mut ids: Vec<String> = guard
                .tasks
                .values()
                .filter(|t| !t.status.is_terminal())
                .map(|t| t.id.clone())
                .collect();
            ids.sort();
            if ids.is_empty() {
                bail!("当前没有进行中的下载任务。");
            }
            Ok(ids)
        } else {
            Ok(vec![self.resolve_id(target)?])
        }
    }

    pub fn enable_completion_notify(&self, id: &str) -> Option<DownloadTask> {
        let mut guard = self.inner.lock().unwrap();
        let task = guard.tasks.get_mut(id)?;
        if !task.status.is_terminal() {
            task.notify_on_finish = true;
            let snapshot = task.clone();
            drop(guard);
            if let Err(e) = db_upsert(&self.db.lock().unwrap(), &snapshot) {
                tracing::warn!(error = %e, task_id = %id, "保存下载通知标记失败");
            }
            return Some(snapshot);
        }
        Some(task.clone())
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn submit(
        self: &Arc<Self>,
        url: String,
        target_dir: PathBuf,
        requested_name: Option<String>,
        proxy_mode: ProxyMode,
        proxy_label: String,
        connections: u8,
        notify_route: Option<NotifyRoute>,
    ) -> Result<(String, watch::Receiver<bool>)> {
        self.ensure_supervisor();
        tokio::fs::create_dir_all(&target_dir)
            .await
            .with_context(|| format!("无法创建下载目录：{}", target_dir.display()))?;

        let id = format!("dl-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
        let (done_tx, done_rx) = watch::channel(false);
        let initial_name = requested_name
            .clone()
            .or_else(|| magnet_display_name(&url))
            .or_else(|| url_file_name(&url))
            .unwrap_or_default();
        let task = DownloadTask {
            id: id.clone(),
            url,
            target_dir,
            requested_name,
            saved_path: None,
            file_size: None,
            status: TaskStatus::Queued,
            progress: String::new(),
            proxy_label,
            connections: connections.clamp(1, 16),
            created_at: now_ts(),
            finished_at: None,
            error: None,
            gid: None,
            downloaded: 0,
            total_size: 0,
            speed: 0,
            proxy_mode,
            notify_on_finish: false,
            notified: false,
            notify_route,
            torrent_name: String::new(),
            torrent_path: String::new(),
            display_name: initial_name,
        };

        {
            let mut guard = self.inner.lock().unwrap();
            guard.tasks.insert(id.clone(), task.clone());
            guard.order.push_back(id.clone());
            guard.done_txs.insert(id.clone(), done_tx);
        }
        if let Err(e) = db_upsert(&self.db.lock().unwrap(), &task) {
            tracing::warn!(error = %e, task_id = %id, "持久化下载任务失败");
        }
        self.prune_history();
        self.kick.notify_one();
        Ok((id, done_rx))
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn submit_torrent(
        self: &Arc<Self>,
        target_dir: PathBuf,
        file_name: String,
        bytes: Vec<u8>,
        proxy_mode: ProxyMode,
        connections: u8,
        notify_route: Option<NotifyRoute>,
    ) -> Result<(String, watch::Receiver<bool>)> {
        self.ensure_supervisor();
        tokio::fs::create_dir_all(&target_dir)
            .await
            .with_context(|| format!("无法创建下载目录：{}", target_dir.display()))?;
        let torrent_dir = self.data_dir.join("torrents");
        tokio::fs::create_dir_all(&torrent_dir).await?;
        let id = format!("dl-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
        let torrent_path = torrent_dir.join(format!("{id}.torrent"));
        tokio::fs::write(&torrent_path, &bytes)
            .await
            .with_context(|| "保存种子文件失败")?;

        let parsed_display_name = extract_torrent_display_name(&bytes).unwrap_or_default();
        let (done_tx, done_rx) = watch::channel(false);
        let task = DownloadTask {
            id: id.clone(),
            url: format!("torrent:{}", file_name),
            target_dir,
            requested_name: None,
            saved_path: None,
            file_size: None,
            status: TaskStatus::Queued,
            progress: String::new(),
            proxy_label: "BT 种子下载".into(),
            connections: connections.clamp(1, 16),
            created_at: now_ts(),
            finished_at: None,
            error: None,
            gid: None,
            downloaded: 0,
            total_size: 0,
            speed: 0,
            proxy_mode,
            notify_on_finish: false,
            notified: false,
            notify_route,
            torrent_name: file_name,
            torrent_path: torrent_path.to_string_lossy().into_owned(),
            display_name: parsed_display_name,
        };
        {
            let mut guard = self.inner.lock().unwrap();
            guard.tasks.insert(id.clone(), task.clone());
            guard.order.push_back(id.clone());
            guard.done_txs.insert(id.clone(), done_tx);
        }
        if let Err(e) = db_upsert(&self.db.lock().unwrap(), &task) {
            tracing::warn!(error = %e, task_id = %id, "持久化种子下载任务失败");
        }
        self.prune_history();
        self.kick.notify_one();
        Ok((id, done_rx))
    }

    async fn rpc(&self) -> Result<rpc::Aria2Rpc> {
        rpc::ensure_daemon(
            &self.aria2_bin,
            &self.data_dir,
            self.rpc_port,
            self.max_concurrent,
        )
        .await
    }

    async fn existing_rpc(&self) -> Option<rpc::Aria2Rpc> {
        rpc::Aria2Rpc::connect_existing(self.rpc_port, &self.data_dir)
            .await
            .ok()
    }

    pub async fn pause(&self, target: &str) -> Result<String> {
        let ids = self.target_ids(target)?;
        let rpc = self.existing_rpc().await;
        let mut paused = 0usize;
        let mut skipped = Vec::new();
        for id in ids {
            let (snapshot, gid) = {
                let mut guard = self.inner.lock().unwrap();
                let Some(t) = guard.tasks.get_mut(&id) else {
                    continue;
                };
                if t.status == TaskStatus::Paused {
                    skipped.push(format!("{id} 已是暂停状态"));
                    continue;
                }
                t.status = TaskStatus::Paused;
                t.speed = 0;
                (t.clone(), t.gid.clone())
            };
            if let (Some(client), Some(gid)) = (&rpc, gid) {
                if let Ok(st) = client.tell_status(&gid).await {
                    for child in followed_gids(&st) {
                        let _ = client.pause(&child).await;
                    }
                }
                let _ = client.pause(&gid).await;
            }
            if let Err(e) = db_upsert(&self.db.lock().unwrap(), &snapshot) {
                tracing::warn!(error = %e, "更新暂停状态失败");
            }
            paused += 1;
        }
        self.kick.notify_one();
        let mut msg = if paused > 0 {
            format!("已暂停 {paused} 个下载任务，随时可用 /download resume <任务ID> 继续。")
        } else {
            "没有可暂停的任务。".to_owned()
        };
        if !skipped.is_empty() {
            msg.push_str(&format!("\n（{}）", skipped.join("；")));
        }
        Ok(msg)
    }

    pub async fn resume(&self, target: &str) -> Result<String> {
        let (ids, resume_all) = if target.trim().eq_ignore_ascii_case("all") {
            (self.target_ids("all")?, true)
        } else {
            (self.target_ids(target)?, false)
        };
        let rpc = self.existing_rpc().await;
        let mut resumed = 0usize;
        let mut retried = 0usize;
        let mut notes = Vec::new();
        for id in ids {
            enum Action {
                Unpause(Option<String>),
                Retry,
                Skip(String),
            }
            let action = {
                let mut guard = self.inner.lock().unwrap();
                let Some(t) = guard.tasks.get_mut(&id) else {
                    continue;
                };
                match t.status {
                    TaskStatus::Paused => {
                        t.status = TaskStatus::Queued;
                        t.error = None;
                        Action::Unpause(t.gid.clone())
                    }
                    TaskStatus::Failed | TaskStatus::Cancelled if !resume_all => {
                        t.status = TaskStatus::Queued;
                        t.error = None;
                        t.gid = None;
                        t.saved_path = None;
                        t.file_size = None;
                        t.downloaded = 0;
                        t.total_size = 0;
                        t.speed = 0;
                        t.progress.clear();
                        t.finished_at = None;
                        t.notified = false;
                        t.notify_on_finish = false;
                        let (tx, _) = watch::channel(false);
                        guard.done_txs.insert(id.clone(), tx);
                        Action::Retry
                    }
                    TaskStatus::Failed | TaskStatus::Cancelled => Action::Skip(format!(
                        "{id} 已结束，如需重试请单独执行 /download resume {id}"
                    )),
                    TaskStatus::Completed => Action::Skip(format!("{id} 已完成，无需继续")),
                    TaskStatus::Queued | TaskStatus::Downloading => {
                        Action::Skip(format!("{id} 正在下载或排队中"))
                    }
                }
            };
            match action {
                Action::Unpause(gid) => {
                    if let (Some(client), Some(gid)) = (&rpc, gid)
                        && client.unpause(&gid).await.is_err()
                    {
                        let mut guard = self.inner.lock().unwrap();
                        if let Some(t) = guard.tasks.get_mut(&id) {
                            t.gid = None;
                        }
                    }
                    self.persist_one(&id);
                    resumed += 1;
                }
                Action::Retry => {
                    self.persist_one(&id);
                    retried += 1;
                }
                Action::Skip(note) => notes.push(note),
            }
        }
        self.kick.notify_one();
        let mut parts = Vec::new();
        if resumed > 0 {
            parts.push(format!("已继续 {resumed} 个暂停任务"));
        }
        if retried > 0 {
            parts.push(format!("已重新排队 {retried} 个任务（自动断点续传）"));
        }
        let mut msg = if parts.is_empty() {
            "没有需要继续的任务。".to_owned()
        } else {
            format!("{}。", parts.join("，"))
        };
        if !notes.is_empty() {
            msg.push_str(&format!("\n{}", notes.join("\n")));
        }
        Ok(msg)
    }

    pub async fn cancel(&self, target: &str) -> Result<String> {
        let ids = self.target_ids(target)?;
        let mut to_remove = Vec::new();
        let mut cancelled = 0usize;
        let mut notes = Vec::new();
        for id in ids {
            let snapshot = {
                let mut guard = self.inner.lock().unwrap();
                let Some(t) = guard.tasks.get_mut(&id) else {
                    continue;
                };
                if t.status.is_terminal() {
                    notes.push(format!("{id} 已处于「{}」状态，无需取消", t.status.label()));
                    continue;
                }
                t.status = TaskStatus::Cancelled;
                t.speed = 0;
                t.finished_at = Some(now_ts());
                let snapshot = t.clone();
                if let Some(tx) = guard.done_txs.get(&id) {
                    let _ = tx.send(true);
                }
                if let Some(gid) = snapshot.gid.clone() {
                    to_remove.push(gid);
                }
                snapshot
            };
            if let Err(e) = db_upsert(&self.db.lock().unwrap(), &snapshot) {
                tracing::warn!(error = %e, "更新取消状态失败");
            }
            cancelled += 1;
        }
        if !to_remove.is_empty()
            && let Some(client) = self.existing_rpc().await
        {
            for gid in &to_remove {
                if let Ok(st) = client.tell_status(gid).await {
                    for child in followed_gids(&st) {
                        let _ = client.remove(&child).await;
                        let _ = client.remove_result(&child).await;
                    }
                }
                let _ = client.remove(gid).await;
                let _ = client.remove_result(gid).await;
            }
        }
        self.kick.notify_one();
        let mut msg = if cancelled > 0 {
            format!("已取消 {cancelled} 个下载任务（已下载的部分文件保留在磁盘上）。")
        } else {
            "没有可取消的任务。".to_owned()
        };
        if !notes.is_empty() {
            msg.push_str(&format!("\n{}", notes.join("\n")));
        }
        Ok(msg)
    }

    fn persist_one(&self, id: &str) {
        let snapshot = self.inner.lock().unwrap().tasks.get(id).cloned();
        if let Some(t) = snapshot
            && let Err(e) = db_upsert(&self.db.lock().unwrap(), &t)
        {
            tracing::warn!(error = %e, task_id = %id, "保存下载任务状态失败");
        }
    }

    fn persist_batch(&self, snapshots: &[DownloadTask], removed_ids: &[String]) {
        let mut conn = self.db.lock().unwrap();
        if let Ok(tx) = conn.transaction() {
            for t in snapshots {
                let _ = db_upsert(&tx, t);
            }
            for id in removed_ids {
                let _ = tx.execute("DELETE FROM download_tasks WHERE id=?1", params![id]);
            }
            let _ = tx.commit();
        }
    }

    fn prune_history(&self) {
        let (pruned, _) = {
            let mut guard = self.inner.lock().unwrap();
            let mut to_remove = Vec::new();
            while guard.order.len() > MAX_HISTORY * 2 {
                let pos = guard
                    .order
                    .iter()
                    .position(|id| guard.tasks.get(id).is_some_and(|t| t.status.is_terminal()));
                let Some(pos) = pos else { break };
                if let Some(old_id) = guard.order.remove(pos) {
                    guard.tasks.remove(&old_id);
                    guard.done_txs.remove(&old_id);
                    to_remove.push(old_id);
                }
            }
            (to_remove, ())
        };
        if !pruned.is_empty() {
            let conn = self.db.lock().unwrap();
            for id in &pruned {
                let _ = conn.execute("DELETE FROM download_tasks WHERE id=?1", params![id]);
            }
        }
    }

    fn signal_done(&self, id: &str) {
        let guard = self.inner.lock().unwrap();
        if let Some(tx) = guard.done_txs.get(id) {
            let _ = tx.send(true);
        }
    }

    fn update_field<F>(&self, id: &str, f: F) -> Option<DownloadTask>
    where
        F: FnOnce(&mut DownloadTask),
    {
        let mut guard = self.inner.lock().unwrap();
        let t = guard.tasks.get_mut(id)?;
        f(t);
        Some(t.clone())
    }

    fn update_active<F>(&self, id: &str, f: F) -> Option<DownloadTask>
    where
        F: FnOnce(&mut DownloadTask),
    {
        let mut guard = self.inner.lock().unwrap();
        let t = guard.tasks.get_mut(id)?;
        if t.status.is_terminal() {
            return None;
        }
        f(t);
        Some(t.clone())
    }

    async fn run_loop(self: Arc<Self>) {
        loop {
            if self.stopped.load(std::sync::atomic::Ordering::Relaxed) {
                break;
            }
            if let Err(e) = self.reconcile_once().await {
                tracing::warn!(error = %e, "下载状态同步异常");
            }
            if self.stopped.load(std::sync::atomic::Ordering::Relaxed) {
                break;
            }
            let has_active = self
                .inner
                .lock()
                .unwrap()
                .tasks
                .values()
                .any(|t| !t.status.is_terminal());
            let interval = if has_active {
                Duration::from_secs(2)
            } else {
                Duration::from_secs(15)
            };
            tokio::select! {
                _ = tokio::time::sleep(interval) => {},
                _ = self.kick.notified() => {},
            }
        }
    }

    fn reconcile_live_aria2_entries(&self, live_entries: &[Value]) -> Vec<DownloadTask> {
        if live_entries.is_empty() {
            return Vec::new();
        }
        let mut to_save = Vec::new();
        let mut guard = self.inner.lock().unwrap();

        for entry in live_entries {
            let Some(entry_gid) = entry["gid"].as_str().filter(|s| !s.is_empty()) else {
                continue;
            };
            if is_bt_metadata_task(entry, "") {
                continue;
            }
            let entry_status = entry["status"].as_str().unwrap_or("");
            if !matches!(entry_status, "active" | "waiting" | "paused") {
                continue;
            }
            let entry_hash = entry["infoHash"]
                .as_str()
                .unwrap_or("")
                .to_ascii_lowercase();
            let entry_following = entry["following"].as_str().unwrap_or("");
            let entry_total = parse_u64_field(entry, "totalLength");
            let entry_completed = parse_u64_field(entry, "completedLength");
            let entry_speed = parse_u64_field(entry, "downloadSpeed");
            let entry_seeding_done =
                !entry_hash.is_empty() && entry_total > 0 && entry_completed >= entry_total;

            // 1. 已由某个活跃任务直接追踪
            if guard
                .tasks
                .values()
                .any(|t| !t.status.is_terminal() && t.gid.as_deref() == Some(entry_gid))
            {
                continue;
            }

            // 2. 某个活跃任务正停在它的父元数据 GID 上 → 直接切到正文子 GID
            if !entry_following.is_empty()
                && let Some(id) = guard
                    .tasks
                    .values()
                    .find(|t| !t.status.is_terminal() && t.gid.as_deref() == Some(entry_following))
                    .map(|t| t.id.clone())
                && let Some(t) = guard.tasks.get_mut(&id)
            {
                t.gid = Some(entry_gid.to_owned());
                to_save.push(t.clone());
                continue;
            }

            // 3. 历史误判为 Completed 的磁力元数据记录（如 20 KB 已完成），而 aria2 里正文仍在下 → 复活为真实进行中任务
            let revive_id = guard
                .tasks
                .values()
                .filter(|t| t.status == TaskStatus::Completed)
                .filter(|t| {
                    let gid_match =
                        !entry_following.is_empty() && t.gid.as_deref() == Some(entry_following);
                    let hash_match = !entry_hash.is_empty()
                        && extract_magnet_infohash(&t.url).as_deref() == Some(entry_hash.as_str());
                    if !gid_match && !hash_match {
                        return false;
                    }
                    let old_bytes = t.total_size.max(t.downloaded);
                    t.is_magnet_metadata_ghost()
                        || (old_bytes < 10 * 1024 * 1024
                            && (entry_total > old_bytes.saturating_mul(2)
                                || entry_completed < entry_total
                                || entry_total == 0))
                })
                .max_by_key(|t| t.created_at)
                .map(|t| t.id.clone());

            if let Some(id) = revive_id {
                let revived_snapshot = if let Some(t) = guard.tasks.get_mut(&id) {
                    t.gid = Some(entry_gid.to_owned());
                    t.status = match entry_status {
                        "paused" => TaskStatus::Paused,
                        "waiting" => TaskStatus::Queued,
                        _ => TaskStatus::Downloading,
                    };
                    t.finished_at = None;
                    t.error = None;
                    t.notified = false;
                    t.notify_on_finish = t.notify_route.is_some();
                    t.downloaded = entry_completed;
                    if entry_total > 0 {
                        t.total_size = entry_total;
                    }
                    t.speed = if t.status == TaskStatus::Downloading {
                        entry_speed
                    } else {
                        0
                    };
                    let (live_name, live_path) = extract_aria2_name_and_path(entry, t);
                    if let Some(name) = live_name {
                        t.display_name = name;
                    }
                    if let Some(p) = live_path {
                        t.saved_path = Some(p);
                    }
                    t.file_size = None;
                    t.progress = t.progress_detail();
                    Some(t.clone())
                } else {
                    None
                };
                if let Some(snap) = revived_snapshot {
                    let (tx, _) = watch::channel(false);
                    guard.done_txs.insert(id, tx);
                    to_save.push(snap);
                }
                continue;
            }

            // 4. 若已有已取消/已完成的真实任务对应同 GID 或同 infoHash，不重复收养
            let already_known = guard.tasks.values().any(|t| {
                t.gid.as_deref() == Some(entry_gid)
                    || (!entry_hash.is_empty()
                        && !t.is_magnet_metadata_ghost()
                        && matches!(t.status, TaskStatus::Completed | TaskStatus::Cancelled)
                        && extract_magnet_infohash(&t.url).as_deref() == Some(entry_hash.as_str()))
            });
            if already_known || entry_seeding_done {
                continue;
            }

            // 5. 收养 aria2 中未被记录的活跃/排队/暂停任务，避免 /download list 和 status 漏报
            let short_gid: String = entry_gid.chars().take(8).collect();
            let adopt_id = format!("dl-a2-{short_gid}");
            if guard.tasks.contains_key(&adopt_id) {
                continue;
            }
            let target_dir = entry["dir"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| self.data_dir.clone());
            let url = if !entry_hash.is_empty() {
                format!("magnet:?xt=urn:btih:{entry_hash}")
            } else {
                entry
                    .pointer("/files/0/uris/0/uri")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned()
            };
            let status = match entry_status {
                "paused" => TaskStatus::Paused,
                "waiting" => TaskStatus::Queued,
                _ => TaskStatus::Downloading,
            };
            let mut adopted = DownloadTask {
                id: adopt_id.clone(),
                url,
                target_dir,
                requested_name: None,
                saved_path: None,
                file_size: None,
                status,
                progress: String::new(),
                proxy_label: "直连".into(),
                connections: 16,
                created_at: now_ts(),
                finished_at: None,
                error: None,
                gid: Some(entry_gid.to_owned()),
                downloaded: entry_completed,
                total_size: entry_total,
                speed: if status == TaskStatus::Downloading {
                    entry_speed
                } else {
                    0
                },
                proxy_mode: ProxyMode::Auto,
                notify_on_finish: false,
                notified: false,
                notify_route: None,
                torrent_name: String::new(),
                torrent_path: String::new(),
                display_name: String::new(),
            };
            let (live_name, live_path) = extract_aria2_name_and_path(entry, &adopted);
            if let Some(name) = live_name {
                adopted.display_name = name;
            }
            if let Some(p) = live_path {
                adopted.saved_path = Some(p);
            }
            adopted.progress = adopted.progress_detail();
            let (tx, _) = watch::channel(false);
            guard.done_txs.insert(adopt_id.clone(), tx);
            guard.tasks.insert(adopt_id.clone(), adopted.clone());
            guard.order.push_back(adopt_id);
            to_save.push(adopted);
        }

        to_save
    }

    async fn reconcile_once(&self) -> Result<()> {
        let Ok(_guard) = self.reconcile_lock.try_lock() else {
            return Ok(());
        };
        let initial_active: Vec<DownloadTask> = {
            let guard = self.inner.lock().unwrap();
            guard
                .tasks
                .values()
                .filter(|t| !t.status.is_terminal())
                .cloned()
                .collect()
        };

        let client = if initial_active.is_empty() {
            match self.existing_rpc().await {
                Some(c) => c,
                None => {
                    self.prune_history();
                    return Ok(());
                }
            }
        } else {
            match self.rpc().await {
                Ok(c) => c,
                Err(e) => {
                    if resolve_aria2_bin(&self.aria2_bin).is_err() {
                        let msg = format!("无法启动 aria2：{e:#}");
                        let mut changed = Vec::new();
                        for t in initial_active {
                            if let Some(t) = self.update_field(&t.id, |t| {
                                t.status = TaskStatus::Failed;
                                t.error = Some(msg.clone());
                                t.finished_at = Some(now_ts());
                                t.speed = 0;
                            }) {
                                self.signal_done(&t.id);
                                changed.push(t);
                            }
                        }
                        self.persist_batch(&changed, &[]);
                    } else {
                        tracing::warn!(error = %e, "aria2 RPC 守护进程暂不可用，稍后重试");
                    }
                    return Ok(());
                }
            }
        };

        let mut live_entries: Vec<Value> = Vec::new();
        if let Ok(active_list) = client.tell_active().await {
            live_entries.extend(active_list);
        }
        if let Ok(waiting_list) = client.tell_waiting(0, 100).await {
            live_entries.extend(waiting_list);
        }

        let mut to_save: Vec<DownloadTask> = self.reconcile_live_aria2_entries(&live_entries);
        let mut to_notify: Vec<DownloadTask> = Vec::new();

        let active: Vec<DownloadTask> = {
            let guard = self.inner.lock().unwrap();
            guard
                .tasks
                .values()
                .filter(|t| !t.status.is_terminal())
                .cloned()
                .collect()
        };
        if active.is_empty() {
            if !to_save.is_empty() {
                self.persist_batch(&to_save, &[]);
            }
            self.prune_history();
            return Ok(());
        }

        for task in active {
            let Some(cur) = self.inner.lock().unwrap().tasks.get(&task.id).cloned() else {
                continue;
            };
            if cur.status.is_terminal() || cur.status == TaskStatus::Cancelled {
                continue;
            }

            if cur.gid.is_none() {
                let is_torrent = !cur.torrent_path.is_empty();
                let (proxy_url, proxy_label) = if is_torrent {
                    (None, cur.proxy_label.clone())
                } else {
                    match resolve_proxy(cur.proxy_mode, &cur.url, &self.proxy_explicit).await {
                        Ok(p) => p,
                        Err(e) => {
                            if let Some(t) = self.update_active(&cur.id, |t| {
                                t.status = TaskStatus::Failed;
                                t.error = Some(e.to_string());
                                t.finished_at = Some(now_ts());
                            }) {
                                self.signal_done(&t.id);
                                to_save.push(t.clone());
                                if t.notify_on_finish {
                                    to_notify.push(t);
                                }
                            }
                            continue;
                        }
                    }
                };
                let mut options = json!({
                    "dir": cur.target_dir.to_string_lossy(),
                    "max-connection-per-server": cur.connections.to_string(),
                    "split": cur.connections.to_string(),
                    "continue": "true",
                    "pause": if cur.status == TaskStatus::Paused { "true" } else { "false" },
                });
                if !is_torrent {
                    options["all-proxy"] = json!(proxy_url.unwrap_or_default());
                }
                if let Some(name) = &cur.requested_name {
                    options["out"] = json!(name);
                }
                let add_result = if is_torrent {
                    use base64::Engine;
                    match tokio::fs::read(&cur.torrent_path).await {
                        Ok(bytes) => {
                            let b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
                            client.add_torrent(&b64, options).await
                        }
                        Err(e) => Err(anyhow::anyhow!("读取缓存的种子文件失败：{e}")),
                    }
                } else {
                    client.add_uri(&cur.url, options).await
                };
                match add_result {
                    Ok(gid) => {
                        if let Some(updated) = self.update_active(&cur.id, |t| {
                            t.gid = Some(gid.clone());
                            t.proxy_label = proxy_label;
                        }) {
                            to_save.push(updated);
                        } else {
                            let _ = client.remove(&gid).await;
                            let _ = client.remove_result(&gid).await;
                        }
                    }
                    Err(e) => {
                        let err_str = e.to_string();
                        let mut attached = false;
                        let mut duplicate_id: Option<String> = None;
                        if err_str.contains("already registered")
                            && let Some(hash) = extract_magnet_infohash(&cur.url)
                            && let Some(existing_gid) =
                                find_followed_child_gid(&live_entries, "", &hash)
                        {
                            let owner = self
                                .inner
                                .lock()
                                .unwrap()
                                .tasks
                                .values()
                                .find(|t| {
                                    t.id != cur.id
                                        && !t.status.is_terminal()
                                        && t.gid.as_deref() == Some(existing_gid.as_str())
                                })
                                .map(|t| t.id.clone());
                            if let Some(other_id) = owner {
                                duplicate_id = Some(other_id);
                            } else if let Some(updated) = self.update_active(&cur.id, |t| {
                                t.gid = Some(existing_gid);
                                t.proxy_label = proxy_label;
                            }) {
                                to_save.push(updated);
                                attached = true;
                            }
                        }
                        if !attached
                            && let Some(t) = self.update_active(&cur.id, |t| {
                                t.status = TaskStatus::Failed;
                                t.error = Some(match duplicate_id {
                                    Some(ref oid) => format!(
                                        "该种子已在下载中（任务 ID：{oid}），可用 /download status {oid} 查看进度"
                                    ),
                                    None => err_str,
                                });
                                t.finished_at = Some(now_ts());
                            })
                        {
                            self.signal_done(&t.id);
                            to_save.push(t.clone());
                            if t.notify_on_finish {
                                to_notify.push(t);
                            }
                        }
                    }
                }
                continue;
            }

            let gid = cur.gid.clone().unwrap();
            let st = match client.tell_status(&gid).await {
                Ok(st) => st,
                Err(e) => {
                    let msg = e.to_string();
                    if msg.contains("not found") {
                        if let Some(updated) = self.update_active(&cur.id, |t| {
                            t.gid = None;
                        }) {
                            to_save.push(updated);
                        }
                    } else {
                        tracing::debug!(task_id = %cur.id, error = %msg, "查询 aria2 任务状态失败");
                    }
                    continue;
                }
            };

            let next_gids = followed_gids(&st);
            if !next_gids.is_empty() {
                let next_gid = next_gids[next_gids.len() - 1].clone();
                if cur.status == TaskStatus::Paused {
                    let _ = client.pause(&next_gid).await;
                }
                let _ = client.remove_result(&gid).await;
                if let Some(updated) = self.update_active(&cur.id, |t| {
                    t.gid = Some(next_gid);
                }) {
                    to_save.push(updated);
                }
                continue;
            }

            let aria_status = st["status"].as_str().unwrap_or("");
            let total = parse_u64_field(&st, "totalLength");
            let completed = parse_u64_field(&st, "completedLength");
            let speed = parse_u64_field(&st, "downloadSpeed");
            let info_hash = st["infoHash"].as_str().unwrap_or("");
            let is_meta = is_bt_metadata_task(&st, &cur.url);

            // 磁力链接在拉取 .torrent 元数据阶段绝不能判定为已完成，必须跟随到正文子 GID
            if is_meta {
                if matches!(aria_status, "complete" | "active")
                    && (aria_status == "complete" || (total > 0 && completed >= total))
                {
                    let mut child = find_followed_child_gid(&live_entries, &gid, info_hash);
                    if child.is_none()
                        && aria_status == "complete"
                        && let Ok(stopped) = client.tell_stopped(0, 20).await
                    {
                        child = find_followed_child_gid(&stopped, &gid, info_hash);
                    }
                    if let Some(child_gid) = child {
                        if cur.status == TaskStatus::Paused {
                            let _ = client.pause(&child_gid).await;
                        }
                        let _ = client.remove_result(&gid).await;
                        if let Some(updated) = self.update_active(&cur.id, |t| {
                            t.gid = Some(child_gid);
                        }) {
                            to_save.push(updated);
                        }
                        continue;
                    }
                    if aria_status == "complete" && now_ts().saturating_sub(cur.created_at) > 120 {
                        if let Some(t) = self.update_active(&cur.id, |t| {
                            t.status = TaskStatus::Failed;
                            t.finished_at = Some(now_ts());
                            t.speed = 0;
                            t.error = Some("磁力元数据已拉取，但未生成正文下载任务".into());
                        }) {
                            let _ = client.remove_result(&gid).await;
                            self.signal_done(&cur.id);
                            to_save.push(t.clone());
                            if t.notify_on_finish && !t.notified {
                                to_notify.push(t);
                            }
                        }
                        continue;
                    }
                }
                if matches!(aria_status, "active" | "waiting" | "paused" | "complete") {
                    let meta_status = match aria_status {
                        "paused" => TaskStatus::Paused,
                        "waiting" if cur.status == TaskStatus::Paused => TaskStatus::Paused,
                        "waiting" => TaskStatus::Queued,
                        _ => TaskStatus::Downloading,
                    };
                    if let Some(updated) = self.update_active(&cur.id, |t| {
                        t.status = meta_status;
                        t.speed = if meta_status == TaskStatus::Downloading {
                            speed
                        } else {
                            0
                        };
                        t.progress = if aria_status == "complete" {
                            "正在解析种子元数据…".into()
                        } else {
                            "正在获取种子元数据…".into()
                        };
                    }) {
                        to_save.push(updated);
                    }
                    continue;
                }
            }

            let bt_done = !is_meta && !info_hash.is_empty() && total > 0 && completed >= total;

            let next_status = match aria_status {
                "complete" => Some(TaskStatus::Completed),
                "active" if bt_done => Some(TaskStatus::Completed),
                "active" => Some(TaskStatus::Downloading),
                "waiting" if cur.status == TaskStatus::Paused => Some(TaskStatus::Paused),
                "waiting" => Some(TaskStatus::Queued),
                "paused" => Some(TaskStatus::Paused),
                "removed" => Some(TaskStatus::Cancelled),
                "error" => Some(TaskStatus::Failed),
                _ => None,
            };

            let Some(next) = next_status else { continue };
            let terminal_now = next.is_terminal();
            let (live_name, live_path) = extract_aria2_name_and_path(&st, &cur);

            if terminal_now {
                let saved_path = if next == TaskStatus::Completed {
                    Some(live_path.unwrap_or_else(|| resolve_saved_path(&st, &cur)))
                } else {
                    live_path
                };
                let fs_size = match &saved_path {
                    Some(p) => tokio::fs::metadata(p)
                        .await
                        .ok()
                        .filter(|m| m.is_file())
                        .map(|m| m.len()),
                    None => None,
                };
                let err_msg = st["errorMessage"].as_str().unwrap_or("").to_string();
                let err_code = st["errorCode"].as_str().unwrap_or("");
                let updated = self.update_active(&cur.id, |t| {
                    t.status = next;
                    t.finished_at = Some(now_ts());
                    t.speed = 0;
                    t.downloaded = completed;
                    if total > 0 {
                        t.total_size = total;
                    }
                    if let Some(name) = live_name {
                        t.display_name = name;
                    }
                    if let Some(p) = saved_path {
                        t.saved_path = Some(p);
                    }
                    t.file_size = fs_size.or((total > 0).then_some(total));
                    t.progress = if next == TaskStatus::Completed {
                        "100%".into()
                    } else {
                        String::new()
                    };
                    if next == TaskStatus::Failed {
                        t.error = Some(if err_msg.is_empty() {
                            format!("aria2 错误码 {err_code}")
                        } else {
                            err_msg
                        });
                    }
                });
                if let Some(t) = updated {
                    if next == TaskStatus::Completed || next == TaskStatus::Failed {
                        let _ = client.remove(&gid).await;
                        let _ = client.remove_result(&gid).await;
                    }
                    self.signal_done(&cur.id);
                    to_save.push(t.clone());
                    if next != TaskStatus::Cancelled && t.notify_on_finish && !t.notified {
                        to_notify.push(t);
                    }
                }
            } else {
                if let Some(updated) = self.update_active(&cur.id, |t| {
                    t.status = next;
                    t.downloaded = completed;
                    if total > 0 {
                        t.total_size = total;
                    }
                    if let Some(name) = live_name {
                        t.display_name = name;
                    }
                    if let Some(p) = live_path {
                        t.saved_path = Some(p);
                    }
                    t.speed = if next == TaskStatus::Downloading {
                        speed
                    } else {
                        0
                    };
                    t.progress = t.progress_detail();
                }) {
                    to_save.push(updated);
                }
            }
        }

        // 节流写入：批量事务落库本轮所有变更
        self.persist_batch(&to_save, &[]);

        let completed_paths: Vec<PathBuf> = to_save
            .iter()
            .filter(|t| t.status == TaskStatus::Completed)
            .filter_map(|t| t.saved_path.clone())
            .collect();
        let any_completed = to_save.iter().any(|t| t.status == TaskStatus::Completed);
        // 1. 先用原始文件名（含 BluRay/WEB-DL 等标签）跑迅雷补字幕，匹配精度最高。
        let subtitle_note = if !completed_paths.is_empty() {
            match tokio::time::timeout(
                Duration::from_secs(20),
                crate::subtitles::ensure_subtitles_for_paths(&completed_paths),
            )
            .await
            {
                Ok(summary) => summary.short_note(),
                Err(_) => {
                    tracing::warn!(
                        "下载完成后自动补齐中文字幕超时（>20s），后续可运行 /download subs 补齐"
                    );
                    Some("中文字幕：自动匹配超时，可发送 /download subs 手动补齐".to_owned())
                }
            }
        } else {
            None
        };
        // 2. 再把 movies/ 与 tv/ 下的目录、视频和同名字幕一并整理成 Jellyfin 标准命名。
        let (rename_note, remapped_paths) = if !completed_paths.is_empty() {
            let paths_for_rename = completed_paths.clone();
            match tokio::task::spawn_blocking(move || {
                crate::media_rename::format_completed_paths_auto(&paths_for_rename)
            })
            .await
            {
                Ok((summary, remapped)) => (summary.short_note(), remapped),
                Err(_) => (None, Vec::new()),
            }
        } else {
            (None, Vec::new())
        };
        if !remapped_paths.is_empty() {
            let mut renamed_updates = Vec::new();
            for task in &mut to_notify {
                if let Some(old) = &task.saved_path
                    && let Some((_, new_path)) = remapped_paths.iter().find(|(o, _)| o == old)
                {
                    let new_name = new_path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .map(str::to_owned);
                    task.saved_path = Some(new_path.clone());
                    if let Some(name) = &new_name {
                        task.display_name = name.clone();
                    }
                    if let Some(updated) = self.update_field(&task.id, |t| {
                        t.saved_path = Some(new_path.clone());
                        if let Some(name) = &new_name {
                            t.display_name = name.clone();
                        }
                    }) {
                        renamed_updates.push(updated);
                    }
                }
            }
            if !renamed_updates.is_empty() {
                self.persist_batch(&renamed_updates, &[]);
            }
        }
        // 3. 最后触发 Jellyfin 刷新媒体库。
        let jellyfin_note = if any_completed {
            crate::jellyfin::notify_library_refresh().await
        } else {
            None
        };

        for task in to_notify {
            let mut text = format!(
                "{}\n{}",
                if task.status == TaskStatus::Completed {
                    "后台下载完成"
                } else {
                    "后台下载失败"
                },
                task.detail()
            );
            if task.status == TaskStatus::Completed
                && let Some(note) = &subtitle_note
            {
                text.push('\n');
                text.push_str(note);
            }
            if task.status == TaskStatus::Completed
                && let Some(note) = &rename_note
            {
                text.push('\n');
                text.push_str(note);
            }
            if task.status == TaskStatus::Completed
                && let Some(note) = &jellyfin_note
            {
                text.push('\n');
                text.push_str(note);
            }
            if let (Some(route), Some(sender)) = (&task.notify_route, NOTIFY_SENDER.get()) {
                sender(route.kind.clone(), route.target.clone(), text).await;
                let marked = self.update_field(&task.id, |t| {
                    t.notified = true;
                });
                if let Some(marked) = marked {
                    self.persist_batch(&[marked], &[]);
                }
            }
        }

        Ok(())
    }
}

fn parse_u64_field(st: &Value, key: &str) -> u64 {
    st[key]
        .as_str()
        .and_then(|s| s.parse::<u64>().ok())
        .or_else(|| st[key].as_u64())
        .unwrap_or(0)
}

fn extract_magnet_infohash(url: &str) -> Option<String> {
    let query = url.trim().strip_prefix("magnet:?")?;
    for part in query.split('&') {
        if let Some(val) = part.strip_prefix("xt=") {
            let lower = val.to_ascii_lowercase();
            if let Some(hash) = lower.strip_prefix("urn:btih:") {
                let trimmed = hash.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_owned());
                }
            }
        }
    }
    None
}

fn is_bt_metadata_task(st: &Value, cur_url: &str) -> bool {
    if st
        .pointer("/bittorrent/info")
        .is_some_and(|v| v.is_object())
    {
        return false;
    }
    let files = st["files"].as_array();
    let has_real_file = files.is_some_and(|arr| {
        arr.iter().any(|f| {
            let p = f["path"].as_str().unwrap_or("").trim();
            !p.is_empty() && !p.starts_with('[') && !p.contains("[METADATA]")
        })
    });
    if has_real_file {
        return false;
    }
    let has_metadata_path = files.is_some_and(|arr| {
        arr.iter().any(|f| {
            let p = f["path"].as_str().unwrap_or("");
            p.starts_with("[METADATA]") || p.contains("[METADATA]")
        })
    });
    if has_metadata_path {
        return true;
    }
    let has_info_hash = !st["infoHash"].as_str().unwrap_or("").is_empty();
    has_info_hash || cur_url.trim_start().starts_with("magnet:")
}

fn find_followed_child_gid(entries: &[Value], parent_gid: &str, info_hash: &str) -> Option<String> {
    let hash_lower = info_hash.to_ascii_lowercase();
    for entry in entries {
        let Some(gid) = entry["gid"].as_str().filter(|s| !s.is_empty()) else {
            continue;
        };
        if !parent_gid.is_empty() && gid == parent_gid {
            continue;
        }
        if is_bt_metadata_task(entry, "") {
            continue;
        }
        let following = entry["following"].as_str().unwrap_or("");
        if !parent_gid.is_empty() && following == parent_gid {
            return Some(gid.to_owned());
        }
        if !hash_lower.is_empty()
            && entry["infoHash"]
                .as_str()
                .is_some_and(|h| h.eq_ignore_ascii_case(&hash_lower))
        {
            return Some(gid.to_owned());
        }
    }
    None
}

fn followed_gids(st: &Value) -> Vec<String> {
    st["followedBy"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn extract_aria2_name_and_path(
    st: &Value,
    cur: &DownloadTask,
) -> (Option<String>, Option<PathBuf>) {
    let bt_name = st["bittorrent"]["info"]["name"]
        .as_str()
        .and_then(clean_display_name);
    let files: Vec<(PathBuf, u64)> = st["files"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|f| {
                    let s = f["path"].as_str()?;
                    if s.is_empty() || s.starts_with('[') || s.contains("[METADATA]") {
                        return None;
                    }
                    let len = f["length"]
                        .as_str()
                        .and_then(|v| v.parse::<u64>().ok())
                        .unwrap_or(0);
                    let p = PathBuf::from(s);
                    let abs = if p.is_absolute() {
                        p
                    } else {
                        cur.target_dir.join(p)
                    };
                    Some((abs, len))
                })
                .collect()
        })
        .unwrap_or_default();

    if files.len() == 1 {
        let p = files[0].0.clone();
        let fname = p
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(clean_display_name);
        return (bt_name.or(fname), Some(p));
    }
    if files.len() > 1 {
        let paths: Vec<PathBuf> = files.iter().map(|(p, _)| p.clone()).collect();
        let common = common_dir(&paths, &cur.target_dir);
        if common != cur.target_dir {
            let dir_name = common
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(clean_display_name);
            return (bt_name.or(dir_name), Some(common));
        }
        let largest_name = files
            .iter()
            .max_by_key(|(_, len)| *len)
            .and_then(|(p, _)| p.file_name())
            .and_then(|n| n.to_str())
            .and_then(clean_display_name);
        return (bt_name.or(largest_name), None);
    }
    (bt_name, None)
}

fn resolve_saved_path(st: &Value, cur: &DownloadTask) -> PathBuf {
    let paths: Vec<PathBuf> = st["files"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|f| f["path"].as_str())
                .filter(|s| !s.is_empty() && !s.starts_with('['))
                .map(PathBuf::from)
                .collect()
        })
        .unwrap_or_default();
    if paths.len() == 1 {
        let p = &paths[0];
        if p.is_absolute() {
            return p.clone();
        }
        return cur.target_dir.join(p);
    }
    if paths.len() > 1 {
        return common_dir(&paths, &cur.target_dir);
    }
    cur.requested_name
        .as_ref()
        .map(|name| cur.target_dir.join(name))
        .unwrap_or_else(|| cur.target_dir.clone())
}

fn common_dir(paths: &[PathBuf], fallback: &Path) -> PathBuf {
    let Some(first) = paths.first() else {
        return fallback.to_path_buf();
    };
    let mut candidate = first.parent().unwrap_or(fallback).to_path_buf();
    while candidate != fallback && candidate.components().count() >= fallback.components().count() {
        if paths.iter().all(|p| p.starts_with(&candidate)) {
            return candidate;
        }
        if !candidate.pop() {
            break;
        }
    }
    fallback.to_path_buf()
}

fn default_rpc_port() -> u16 {
    std::env::var("MR_LI_ARIA2_RPC_PORT")
        .ok()
        .and_then(|s| s.trim().parse::<u16>().ok())
        .filter(|p| *p > 0)
        .unwrap_or(DEFAULT_RPC_PORT)
}

static GLOBAL_MANAGER: OnceLock<Arc<DownloadManager>> = OnceLock::new();

pub fn try_global_manager() -> Option<Arc<DownloadManager>> {
    GLOBAL_MANAGER.get().cloned()
}

pub fn global_manager(cfg: &Config) -> Arc<DownloadManager> {
    let mgr = GLOBAL_MANAGER
        .get_or_init(|| {
            let mgr = Arc::new(DownloadManager::with_options(
                cfg.download_max_concurrent,
                cfg.aria2_bin.clone(),
                cfg.data_dir.clone(),
                Some(cfg.data_dir.join("downloads.db")),
                default_rpc_port(),
                cfg.download_proxy.clone(),
            ));
            mgr.ensure_supervisor();
            mgr
        })
        .clone();
    mgr.ensure_supervisor();
    mgr
}

pub async fn maintain(
    cfg: Arc<Config>,
    feishu: Arc<crate::feishu::Feishu>,
    store: Arc<crate::store::Store>,
) {
    let wechat_client = cfg.wechat.as_ref().map(|w| w.client.clone());
    set_notify_sender(Arc::new(move |kind, target, text| {
        let feishu = feishu.clone();
        let store = store.clone();
        let wechat_client = wechat_client.clone();
        Box::pin(async move {
            if kind == "wechat" {
                let Ok(Some(token)) = store.wechat_context(&target) else {
                    tracing::warn!(target = %target, "找不到微信会话 token，跳过下载完成通知");
                    return;
                };
                if let Some(client) = wechat_client
                    && let Err(e) = client.send_text(&target, &token, &text).await
                {
                    tracing::warn!(error = %e, "发送微信下载完成通知失败");
                }
            } else if let Err(e) = feishu
                .reply(&target, &text, &uuid::Uuid::new_v4().to_string(), false)
                .await
            {
                tracing::warn!(error = %e, "发送飞书下载完成通知失败");
            }
        })
    }));
    global_manager(&cfg);
    // 启动后后台轻量巡检一次下载目录：先补齐/修复迅雷中文字幕，再自动规范 movies/ 与 tv/ 命名。
    let backfill_dir =
        resolve_download_dir(&cfg, None).unwrap_or_else(|_| cfg.download_dir.clone());
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(5)).await;
        if !backfill_dir.exists() {
            tracing::warn!(dir = %backfill_dir.display(), "启动巡检跳过：下载目录不存在");
            return;
        }
        let sub_summary = crate::subtitles::ensure_subtitles_for_path(&backfill_dir).await;
        let dir_for_rename = backfill_dir.clone();
        let rename_summary = tokio::task::spawn_blocking(move || {
            crate::media_rename::format_media_library(&dir_for_rename)
        })
        .await
        .unwrap_or_default();
        if sub_summary.changed_count() > 0 || rename_summary.changed_count() > 0 {
            tracing::info!(
                scanned = sub_summary.scanned,
                downloaded = sub_summary.downloaded,
                repaired = sub_summary.repaired,
                renamed = rename_summary.renamed.len(),
                cleaned_junk = rename_summary.cleaned_junk,
                "启动巡检已完成中文字幕补齐与影视命名整理"
            );
            let _ = crate::jellyfin::notify_library_refresh().await;
        }
    });
    std::future::pending::<()>().await
}

pub fn resolve_aria2_bin(configured: &str) -> Result<PathBuf> {
    let trimmed = configured.trim();
    let candidate = if trimmed.is_empty() {
        "aria2c"
    } else {
        trimmed
    };
    let path = Path::new(candidate);
    if path.components().count() > 1 {
        ensure!(
            path.is_file(),
            "未找到 aria2c 可执行文件：{}",
            path.display()
        );
        return Ok(path.to_path_buf());
    }
    if let Ok(path_env) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_env) {
            let full = dir.join(candidate);
            if full.is_file() {
                return Ok(full);
            }
        }
    }
    for fallback in [
        "/opt/homebrew/bin/aria2c",
        "/usr/local/bin/aria2c",
        "/usr/bin/aria2c",
    ] {
        let p = Path::new(fallback);
        if p.is_file() {
            return Ok(p.to_path_buf());
        }
    }
    bail!("未找到 aria2c，请先安装 aria2（macOS 可执行 brew install aria2）");
}

pub fn validate_url(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    ensure!(!trimmed.is_empty(), "请提供下载链接");
    ensure!(
        !trimmed.chars().any(char::is_control),
        "下载链接不能包含控制字符"
    );
    if trimmed.starts_with("magnet:?") {
        ensure!(trimmed.len() <= 4096, "磁力链接过长");
        return Ok(trimmed.to_owned());
    }
    let url = Url::parse(trimmed).with_context(|| format!("无效的下载链接：{trimmed}"))?;
    ensure!(
        matches!(url.scheme(), "http" | "https" | "ftp" | "sftp"),
        "仅支持 http / https / ftp / sftp / magnet 链接，不支持 {}",
        url.scheme()
    );
    ensure!(url.host_str().is_some(), "下载链接缺少主机名");
    Ok(trimmed.to_owned())
}

const DIRECT_DOMAINS: &[&str] = &[
    "cn",
    "baidu.com",
    "bdstatic.com",
    "qq.com",
    "gtimg.com",
    "aliyuncs.com",
    "aliyun.com",
    "alicdn.com",
    "taobao.com",
    "tmall.com",
    "jd.com",
    "360buyimg.com",
    "163.com",
    "126.net",
    "bilibili.com",
    "bilivideo.com",
    "hdslb.com",
    "douyin.com",
    "byteimg.com",
    "feishu.cn",
    "larkoffice.com",
    "gitee.com",
    "zhihu.com",
    "zhimg.com",
    "douban.com",
    "xiaomi.com",
    "mi.com",
    "huawei.com",
    "huaweicloud.com",
    "myqcloud.com",
    "qiniucdn.com",
    "upyun.com",
    "weibo.com",
    "dingtalk.com",
    "cyeam.com",
];

fn is_local_or_private_host(host: &str) -> bool {
    let host = host
        .trim_matches(|c| c == '[' || c == ']')
        .to_ascii_lowercase();
    if host == "localhost"
        || host.ends_with(".local")
        || host.ends_with(".lan")
        || host.ends_with(".internal")
        || host.ends_with(".home.arpa")
    {
        return true;
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        return match ip {
            IpAddr::V4(v4) => {
                v4.is_loopback() || v4.is_private() || v4.is_link_local() || v4.is_unspecified()
            }
            IpAddr::V6(v6) => {
                v6.is_loopback()
                    || v6.is_unspecified()
                    || (v6.segments()[0] & 0xfe00) == 0xfc00
                    || (v6.segments()[0] & 0xffc0) == 0xfe80
            }
        };
    }
    false
}

/// Returns `true` when the URL should bypass proxy in `Auto` mode (LAN or known domestic CN site).
pub fn is_direct_url(raw: &str) -> bool {
    if raw.starts_with("magnet:?") {
        return false;
    }
    let Ok(url) = Url::parse(raw) else {
        return false;
    };
    let Some(host) = url.host_str() else {
        return false;
    };
    if is_local_or_private_host(host) {
        return true;
    }
    let lower = host.to_ascii_lowercase();
    DIRECT_DOMAINS
        .iter()
        .any(|suffix| lower == *suffix || lower.ends_with(&format!(".{suffix}")))
}

/// Detect a usable local Clash/Mihomo HTTP proxy URL.
pub async fn detect_clash_proxy(explicit: &str) -> Option<String> {
    let explicit = explicit.trim();
    if !explicit.is_empty() {
        return Some(explicit.to_owned());
    }

    if let Some(proxy) = detect_from_mihomo_controller().await {
        return Some(proxy);
    }

    for key in [
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "ALL_PROXY",
        "all_proxy",
    ] {
        if let Ok(val) = std::env::var(key)
            && let trimmed = val.trim()
            && let Ok(u) = Url::parse(trimmed)
            && matches!(u.scheme(), "http" | "https")
        {
            return Some(trimmed.to_owned());
        }
    }

    for port in [7890u16, 7897, 17890, 7891] {
        if tokio::time::timeout(
            Duration::from_millis(150),
            tokio::net::TcpStream::connect(("127.0.0.1", port)),
        )
        .await
        .is_ok_and(|r| r.is_ok())
        {
            return Some(format!("http://127.0.0.1:{port}"));
        }
    }

    None
}

async fn detect_from_mihomo_controller() -> Option<String> {
    let base =
        std::env::var("MR_LI_PROXY_CONTROLLER").unwrap_or_else(|_| "http://127.0.0.1:17990".into());
    let url = Url::parse(&base).ok()?;
    if url.scheme() != "http"
        || !matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))
    {
        return None;
    }
    let client = Client::builder()
        .no_proxy()
        .timeout(Duration::from_millis(1500))
        .build()
        .ok()?;
    let mut configs_url = url;
    configs_url.set_path("/configs");
    let mut req = client.get(configs_url);
    if let Ok(secret) = std::env::var("MR_LI_PROXY_SECRET")
        && !secret.is_empty()
    {
        req = req.bearer_auth(secret);
    }
    let resp = req.send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let body: Value = resp.json().await.ok()?;
    let port = body["mixed-port"]
        .as_u64()
        .filter(|p| *p > 0 && *p <= 65535)
        .or_else(|| body["port"].as_u64().filter(|p| *p > 0 && *p <= 65535))?;
    Some(format!("http://127.0.0.1:{port}"))
}

pub async fn resolve_proxy(
    mode: ProxyMode,
    url: &str,
    explicit_proxy: &str,
) -> Result<(Option<String>, String)> {
    match mode {
        ProxyMode::Off => Ok((None, "直连（已禁用代理）".into())),
        ProxyMode::On => {
            let proxy = detect_clash_proxy(explicit_proxy).await.context(
                "未检测到可用的 Clash 代理端口；请确认 Clash/Mihomo 已启动，或配置 MR_LI_DOWNLOAD_PROXY",
            )?;
            let label = format!("Clash 代理（{proxy}）");
            Ok((Some(proxy), label))
        }
        ProxyMode::Auto => {
            if is_direct_url(url) {
                Ok((None, "直连（内网/国内）".into()))
            } else if let Some(proxy) = detect_clash_proxy(explicit_proxy).await {
                let label = format!("Clash 代理（{proxy}）");
                Ok((Some(proxy), label))
            } else {
                Ok((None, "直连（未检测到 Clash，已回退直连）".into()))
            }
        }
    }
}

pub fn resolve_safe_subpath(base: &Path, sub_dir: Option<&str>) -> Result<PathBuf> {
    let Some(sub) = sub_dir.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(base.to_path_buf());
    };
    ensure!(sub.len() <= 240, "子目录路径过长（最多 240 字符）");
    ensure!(
        !sub.starts_with('/') && !sub.starts_with('\\') && !sub.contains('\0'),
        "子目录必须是相对路径"
    );
    let mut target = base.to_path_buf();
    let mut depth = 0usize;
    for comp in Path::new(sub).components() {
        match comp {
            std::path::Component::Normal(part) => {
                depth += 1;
                ensure!(depth <= 8, "子目录最多支持 8 层嵌套");
                let s = part.to_str().context("子目录包含无效字符")?;
                ensure!(!s.chars().any(char::is_control), "子目录包含控制字符");
                target.push(part);
            }
            std::path::Component::CurDir => {}
            _ => bail!("子目录不允许包含 .. 或绝对路径"),
        }
    }
    Ok(target)
}

pub fn resolve_download_dir(cfg: &Config, sub_dir: Option<&str>) -> Result<PathBuf> {
    let base = if cfg.download_dir.is_absolute() {
        cfg.download_dir.clone()
    } else {
        cfg.workspace.join(&cfg.download_dir)
    };
    resolve_safe_subpath(&base, sub_dir)
}

pub fn parse_subs_args(rest: &str) -> (bool, Option<String>) {
    let trimmed = rest.trim();
    if trimmed.is_empty() {
        return (false, None);
    }
    for flag in ["--force", "-f"] {
        if trimmed == flag {
            return (true, None);
        }
        if let Some(after) = trimmed.strip_prefix(flag)
            && after.chars().next().is_some_and(char::is_whitespace)
        {
            let target = after.trim();
            return (true, (!target.is_empty()).then(|| target.to_owned()));
        }
        if let Some(before) = trimmed.strip_suffix(flag)
            && before.chars().last().is_some_and(char::is_whitespace)
        {
            let target = before.trim();
            return (true, (!target.is_empty()).then(|| target.to_owned()));
        }
    }
    (false, Some(trimmed.to_owned()))
}

pub async fn backfill_subtitles_for_dir(
    base_dir: &Path,
    sub_dir: Option<&str>,
    force: bool,
) -> Result<String> {
    let target = resolve_safe_subpath(base_dir, sub_dir)?;
    ensure!(target.exists(), "未找到目标路径：{}", target.display());
    let label = sub_dir
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("全部下载目录");
    let summary = crate::subtitles::ensure_subtitles_for_path_opts(&target, force).await;
    let refreshed = if summary.changed_count() > 0 {
        crate::jellyfin::notify_library_refresh().await.is_some()
    } else {
        false
    };
    Ok(summary.detailed_report(label, refreshed))
}

pub async fn tidy_media_for_dir(base_dir: &Path) -> Result<String> {
    ensure!(base_dir.exists(), "未找到下载目录：{}", base_dir.display());
    let dir = base_dir.to_path_buf();
    let summary =
        tokio::task::spawn_blocking(move || crate::media_rename::format_media_library(&dir))
            .await
            .context("媒体命名整理任务异常")?;
    let refreshed = if summary.changed_count() > 0 {
        crate::jellyfin::notify_library_refresh().await.is_some()
    } else {
        false
    };
    Ok(summary.detailed_report(refreshed))
}

#[derive(Debug, PartialEq, Eq)]
pub enum ParsedCommand {
    Help,
    Search(String),
    Preview(usize),
    Subtitles {
        sub_dir: Option<String>,
        force: bool,
    },
    Tidy,
    List,
    Status(Option<String>),
    Pause(String),
    Resume(String),
    Cancel(String),
    Start {
        urls: Vec<String>,
        proxy: ProxyMode,
        file_name: Option<String>,
        sub_dir: Option<String>,
        connections: Option<u8>,
    },
}

pub fn parse_command(raw: &str) -> Result<ParsedCommand> {
    parse_command_for("", raw)
}

pub fn parse_command_for(session_key: &str, raw: &str) -> Result<ParsedCommand> {
    let trimmed = raw.trim();
    let tokens = split_args(trimmed)?;
    if tokens.is_empty() {
        return Ok(ParsedCommand::Help);
    }
    if tokens[0] == "search" || tokens[0] == "so" {
        let rest = trimmed[tokens[0].len()..].trim();
        return Ok(ParsedCommand::Search(rest.to_owned()));
    }
    if let Some(idx) = crate::torrent_search::parse_preview_arg(trimmed) {
        return Ok(ParsedCommand::Preview(idx));
    }
    match tokens[0].as_str() {
        "help" | "-h" | "--help" => return Ok(ParsedCommand::Help),
        "subs" | "sub" | "subtitle" | "subtitles" => {
            let rest = trimmed[tokens[0].len()..].trim();
            let (force, sub_dir) = parse_subs_args(rest);
            return Ok(ParsedCommand::Subtitles { sub_dir, force });
        }
        "tidy" | "rename" | "format" => return Ok(ParsedCommand::Tidy),
        "list" | "ls" => return Ok(ParsedCommand::List),
        "status" | "ps" => return Ok(ParsedCommand::Status(tokens.get(1).cloned())),
        "pause" => {
            let id = tokens
                .get(1)
                .map(String::as_str)
                .unwrap_or("all")
                .to_owned();
            return Ok(ParsedCommand::Pause(id));
        }
        "resume" | "retry" => {
            let id = tokens
                .get(1)
                .map(String::as_str)
                .unwrap_or("all")
                .to_owned();
            return Ok(ParsedCommand::Resume(id));
        }
        "cancel" | "stop" | "kill" => {
            let id = tokens
                .get(1)
                .cloned()
                .context("请提供要取消的任务 ID（或 all），例如 /download cancel dl-12345678")?;
            return Ok(ParsedCommand::Cancel(id));
        }
        _ => {}
    }

    let mut start_idx = 0;
    if tokens[0] == "start" || tokens[0] == "add" {
        start_idx = 1;
    }

    let mut urls = Vec::new();
    let mut proxy = ProxyMode::Auto;
    let mut file_name = None;
    let mut sub_dir = None;
    let mut connections = None;

    let mut i = start_idx;
    while i < tokens.len() {
        match tokens[i].as_str() {
            "--proxy" | "--clash" => {
                proxy = ProxyMode::On;
                i += 1;
            }
            "--direct" | "--no-proxy" => {
                proxy = ProxyMode::Off;
                i += 1;
            }
            "--auto-proxy" => {
                proxy = ProxyMode::Auto;
                i += 1;
            }
            "--name" | "-o" => {
                let v = tokens.get(i + 1).context("--name 缺少文件名参数")?;
                crate::files::validate_name(v)?;
                file_name = Some(v.clone());
                i += 2;
            }
            "--dir" | "-d" => {
                let v = tokens.get(i + 1).context("--dir 缺少子目录参数")?;
                sub_dir = Some(v.clone());
                i += 2;
            }
            "-x" | "--connections" => {
                let v = tokens.get(i + 1).context("-x 缺少并发连接数参数")?;
                let n: u8 = v.parse().context("并发连接数必须是 1–16 的整数")?;
                ensure!((1..=16).contains(&n), "并发连接数支持 1–16");
                connections = Some(n);
                i += 2;
            }
            other if other.starts_with('-') => {
                bail!("未知选项：{other}\n{HELP}");
            }
            url => {
                let resolved = if let Some(idx) = crate::torrent_search::parse_index(url) {
                    crate::torrent_search::resolve_cached_index(session_key, idx)?.magnet
                } else {
                    url.to_owned()
                };
                urls.push(validate_url(&resolved)?);
                i += 1;
            }
        }
    }

    ensure!(!urls.is_empty(), "请提供至少一个下载链接。\n{HELP}");
    if urls.len() > 1 && file_name.is_some() {
        bail!("同时下载多个链接时不能指定 --name");
    }

    Ok(ParsedCommand::Start {
        urls,
        proxy,
        file_name,
        sub_dir,
        connections,
    })
}

fn split_args(input: &str) -> Result<Vec<String>> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut chars = input.chars().peekable();

    while let Some(c) = chars.next() {
        if let Some(q) = quote {
            if c == q {
                quote = None;
            } else if c == '\\' && q == '"' {
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            } else {
                current.push(c);
            }
        } else if c == '\'' || c == '"' {
            quote = Some(c);
        } else if c.is_whitespace() {
            if !current.is_empty() {
                args.push(std::mem::take(&mut current));
            }
        } else {
            current.push(c);
        }
    }
    ensure!(quote.is_none(), "命令引号未闭合");
    if !current.is_empty() {
        args.push(current);
    }
    Ok(args)
}

pub async fn submit_direct_download(
    cfg: &Config,
    session_key: &str,
    url: &str,
    sub_dir: Option<&str>,
    notify: Option<NotifyRoute>,
) -> Result<DownloadTask> {
    let url = validate_url(url)?;
    let (_proxy_url, proxy_label) =
        resolve_proxy(ProxyMode::Auto, &url, &cfg.download_proxy).await?;
    let target_dir = match sub_dir.map(str::trim).filter(|s| !s.is_empty()) {
        Some(dir) => resolve_download_dir(cfg, Some(dir))?,
        None => {
            let auto_sub = infer_media_sub_dir_for_url(session_key, &url, None);
            resolve_download_dir(cfg, auto_sub)?
        }
    };
    let conns = cfg.download_connections.clamp(1, 16);
    let mgr = global_manager(cfg);
    let (id, mut done_rx) = mgr
        .submit(
            url,
            target_dir,
            None,
            ProxyMode::Auto,
            proxy_label,
            conns,
            notify,
        )
        .await?;
    let _ = tokio::time::timeout(QUICK_WAIT, done_rx.wait_for(|done| *done)).await;
    let task = mgr
        .enable_completion_notify(&id)
        .or_else(|| mgr.get(&id))
        .context("下载任务提交后未找到记录")?;
    Ok(task)
}

pub async fn command(
    cfg: &Config,
    args: &str,
    wait_until_done: bool,
    notify: Option<NotifyRoute>,
) -> Result<String> {
    command_for(cfg, "", args, wait_until_done, notify).await
}

pub async fn command_for(
    cfg: &Config,
    session_key: &str,
    args: &str,
    wait_until_done: bool,
    notify: Option<NotifyRoute>,
) -> Result<String> {
    let parsed = parse_command_for(session_key, args)?;
    if let ParsedCommand::Search(q) = &parsed {
        return crate::torrent_search::command_for(cfg, session_key, q).await;
    }
    if let ParsedCommand::Preview(idx) = &parsed {
        let hit = crate::torrent_search::resolve_cached_index(session_key, *idx)?;
        let detail = crate::torrent_search::fetch_detail(cfg, &hit).await?;
        return Ok(crate::torrent_search::format_detail_text(&detail, 0, false));
    }
    if let ParsedCommand::Subtitles { sub_dir, force } = &parsed {
        let root = resolve_download_dir(cfg, None)?;
        return backfill_subtitles_for_dir(&root, sub_dir.as_deref(), *force).await;
    }
    if matches!(parsed, ParsedCommand::Tidy) {
        let root = resolve_download_dir(cfg, None)?;
        return tidy_media_for_dir(&root).await;
    }
    let mgr = global_manager(cfg);
    match parsed {
        ParsedCommand::Help => Ok(HELP.into()),
        ParsedCommand::Search(_)
        | ParsedCommand::Preview(_)
        | ParsedCommand::Subtitles { .. }
        | ParsedCommand::Tidy => {
            unreachable!()
        }
        ParsedCommand::List => {
            mgr.sync_now().await;
            let tasks = mgr.list();
            if tasks.is_empty() {
                return Ok("暂无下载任务。直接发送 /download <链接> 即可下载。".into());
            }
            let active = tasks.iter().filter(|t| !t.status.is_terminal()).count();
            let paused = tasks
                .iter()
                .filter(|t| t.status == TaskStatus::Paused)
                .count();
            let mut lines = vec![format!(
                "下载任务（进行中 {active} · 暂停 {paused} / 并发上限 {}）：",
                mgr.max_concurrent
            )];
            for task in tasks.iter().filter(|t| !t.status.is_terminal()) {
                lines.push(task.summary_line());
            }
            let mut recent: Vec<_> = tasks.iter().filter(|t| t.status.is_terminal()).collect();
            recent.sort_by_key(|t| !matches!(t.status, TaskStatus::Failed | TaskStatus::Cancelled));
            for task in recent.iter().take(8) {
                lines.push(task.summary_line());
            }
            if let Some(base) = share_base_url() {
                lines.push(format!("文件目录：{base}/"));
            }
            lines.push("管理：/download pause <ID|all> · resume <ID|all> · cancel <ID>".into());
            Ok(lines.join("\n"))
        }
        ParsedCommand::Status(Some(id)) => {
            mgr.sync_now().await;
            let task = mgr
                .get(&id)
                .with_context(|| format!("未找到下载任务：{id}"))?;
            Ok(task.detail())
        }
        ParsedCommand::Status(None) => {
            mgr.sync_now().await;
            let tasks = mgr.list();
            let active: Vec<_> = tasks.iter().filter(|t| !t.status.is_terminal()).collect();
            if active.is_empty() {
                if let Some(last) = tasks.iter().find(|t| t.status.is_terminal()) {
                    return Ok(format!("当前无进行中的下载，最近一条：\n{}", last.detail()));
                }
                return Ok("当前没有下载任务。".into());
            }
            let mut lines = vec![format!("进行中任务 {} 个：", active.len())];
            for t in active.iter() {
                lines.push(t.summary_line());
            }
            let mut recent: Vec<_> = tasks.iter().filter(|t| t.status.is_terminal()).collect();
            recent.sort_by_key(|t| !matches!(t.status, TaskStatus::Failed | TaskStatus::Cancelled));
            if !recent.is_empty() {
                lines.push("最近记录：".to_owned());
                for t in recent.iter().take(6) {
                    lines.push(t.summary_line());
                }
            }
            Ok(lines.join("\n"))
        }
        ParsedCommand::Pause(id) => mgr.pause(&id).await,
        ParsedCommand::Resume(id) => mgr.resume(&id).await,
        ParsedCommand::Cancel(id) => mgr.cancel(&id).await,
        ParsedCommand::Start {
            urls,
            proxy,
            file_name,
            sub_dir,
            connections,
        } => {
            let explicit_target_dir = if sub_dir.is_some() {
                Some(resolve_download_dir(cfg, sub_dir.as_deref())?)
            } else {
                None
            };
            let conns = connections.unwrap_or(cfg.download_connections).clamp(1, 16);
            let mut submitted = Vec::with_capacity(urls.len());
            for (idx, url) in urls.into_iter().enumerate() {
                let (_proxy_url, proxy_label) =
                    resolve_proxy(proxy, &url, &cfg.download_proxy).await?;
                let req_name = if idx == 0 { file_name.clone() } else { None };
                let target_dir = match &explicit_target_dir {
                    Some(dir) => dir.clone(),
                    None => {
                        let auto_sub =
                            infer_media_sub_dir_for_url(session_key, &url, req_name.as_deref());
                        resolve_download_dir(cfg, auto_sub)?
                    }
                };
                let (id, notify_rx) = mgr
                    .submit(
                        url,
                        target_dir,
                        req_name,
                        proxy,
                        proxy_label,
                        conns,
                        notify.clone(),
                    )
                    .await?;
                submitted.push((id, notify_rx));
            }

            if wait_until_done {
                for (_, done_rx) in &mut submitted {
                    let _ = done_rx.wait_for(|done| *done).await;
                }
            } else {
                let deadline = Instant::now() + QUICK_WAIT;
                for (_, done_rx) in &mut submitted {
                    if *done_rx.borrow() {
                        continue;
                    }
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        break;
                    }
                    let _ = tokio::time::timeout(remaining, done_rx.wait_for(|done| *done)).await;
                }
            }

            let tasks: Vec<DownloadTask> = submitted
                .iter()
                .filter_map(|(id, _)| {
                    if wait_until_done {
                        mgr.get(id)
                    } else {
                        mgr.enable_completion_notify(id)
                    }
                })
                .collect();

            if tasks.len() == 1 {
                let task = &tasks[0];
                if task.status.is_terminal() {
                    return Ok(task.detail());
                }
                return Ok(format!(
                    "已开始后台下载（完成后自动通知）：\n{}\n可用 /download status {} 查看进度。",
                    task.detail(),
                    task.id
                ));
            }

            let all_done = tasks.iter().all(|t| t.status.is_terminal());
            let header = if all_done {
                format!("批量下载已结束（共 {} 项）：", tasks.len())
            } else {
                format!(
                    "已提交 {} 项后台下载（单文件 {} 线程，完成后自动通知）：",
                    tasks.len(),
                    conns
                )
            };
            let mut lines = vec![header];
            for t in &tasks {
                lines.push(t.summary_line());
            }
            if !all_done {
                lines.push("可用 /download list 查看全部任务，/download pause <ID> 暂停。".into());
            }
            Ok(lines.join("\n"))
        }
    }
}

pub fn looks_like_torrent(bytes: &[u8]) -> bool {
    bytes.len() >= 32
        && bytes.len() <= 20 * 1024 * 1024
        && bytes.first() == Some(&b'd')
        && bytes.windows(6).any(|w| w == b"pieces")
}

/// Entry point when the user sends a file attachment (expected .torrent) in Feishu.
pub async fn submit_torrent_file(
    cfg: &Config,
    file_name: &str,
    bytes: &[u8],
    proxy: ProxyMode,
    notify: Option<NotifyRoute>,
) -> Result<String> {
    if !looks_like_torrent(bytes) {
        if file_name.to_ascii_lowercase().ends_with(".torrent") {
            return Ok(format!(
                "文件「{file_name}」不是有效的 BT 种子文件（缺少标准种子结构），请确认文件未损坏后重新发送。"
            ));
        }
        return Ok(format!(
            "收到文件「{file_name}」。目前直接发文件只支持 .torrent 种子自动下载；普通文件请直接发送下载链接。"
        ));
    }

    let mgr = global_manager(cfg);
    let auto_sub = infer_sub_dir_from_torrent(file_name, bytes);
    let target_dir = resolve_download_dir(cfg, auto_sub)?;
    let conns = cfg.download_connections.clamp(1, 16);
    let (id, mut done_rx) = mgr
        .submit_torrent(
            target_dir,
            file_name.to_owned(),
            bytes.to_vec(),
            proxy,
            conns,
            notify,
        )
        .await?;

    let _ = tokio::time::timeout(QUICK_WAIT, done_rx.wait_for(|done| *done)).await;
    let task = mgr
        .enable_completion_notify(&id)
        .unwrap_or_else(|| mgr.get(&id).unwrap());
    if task.status.is_terminal() {
        return Ok(task.detail());
    }
    Ok(format!(
        "已开始后台下载「{}」（完成后自动通知）：\n{}\n可用 /download list 查看与控制进度。",
        task.display_title(),
        task.detail()
    ))
}

pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut size = bytes as f64;
    let mut unit = 0;
    while size >= 1024.0 && unit < UNITS.len() - 1 {
        size /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{size:.2} {}", UNITS[unit])
    }
}

pub fn format_duration(d: Duration) -> String {
    let secs = d.as_secs();
    if secs < 60 {
        format!("{:.1}s", d.as_secs_f64())
    } else if secs < 3600 {
        format!("{}m{}s", secs / 60, secs % 60)
    } else {
        format!("{}h{}m{}s", secs / 3600, (secs % 3600) / 60, secs % 60)
    }
}

// ---------------------------------------------------------------------------
// LAN HTTP file sharing + read-only WebDAV on the unchanged /downloads entry
// ---------------------------------------------------------------------------

use axum::http::HeaderValue;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

static SHARE_ROOT: OnceLock<PathBuf> = OnceLock::new();

pub fn set_share_root(root: PathBuf) {
    let _ = SHARE_ROOT.set(root);
}

pub(crate) fn lan_ip() -> Option<String> {
    if let Some(ip) = private_lan_ip() {
        return Some(ip);
    }
    let sock = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("1.1.1.1:80").ok()?;
    match sock.local_addr().ok()?.ip() {
        IpAddr::V4(v4) if !v4.is_loopback() => Some(v4.to_string()),
        _ => None,
    }
}

fn private_lan_ip() -> Option<String> {
    unsafe {
        let mut ifaddrs: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut ifaddrs) != 0 || ifaddrs.is_null() {
            return None;
        }
        struct Guard(*mut libc::ifaddrs);
        impl Drop for Guard {
            fn drop(&mut self) {
                unsafe { libc::freeifaddrs(self.0) };
            }
        }
        let _guard = Guard(ifaddrs);
        let mut candidates: Vec<(u8, String)> = Vec::new();
        let mut cur = ifaddrs;
        while !cur.is_null() {
            let entry = &*cur;
            let flags = entry.ifa_flags as u32;
            if !entry.ifa_addr.is_null()
                && flags & (libc::IFF_UP as u32) != 0
                && flags & (libc::IFF_LOOPBACK as u32) == 0
            {
                let family = (*entry.ifa_addr).sa_family as libc::c_int;
                if family == libc::AF_INET {
                    let sa = &*(entry.ifa_addr as *const libc::sockaddr_in);
                    let ip = std::net::Ipv4Addr::from(sa.sin_addr.s_addr.to_ne_bytes());
                    if ip.is_private() && !ip.is_link_local() {
                        let name = std::ffi::CStr::from_ptr(entry.ifa_name)
                            .to_string_lossy()
                            .into_owned();
                        let rank = if name.starts_with("utun") {
                            2
                        } else if name.starts_with("en") {
                            0
                        } else {
                            1
                        };
                        candidates.push((rank, ip.to_string()));
                    }
                }
            }
            cur = entry.ifa_next;
        }
        candidates.sort_by_key(|(rank, _)| *rank);
        candidates.into_iter().next().map(|(_, ip)| ip)
    }
}

pub fn share_base_url() -> Option<String> {
    if let Ok(explicit) = std::env::var("MR_LI_DOWNLOAD_PUBLIC_URL") {
        let trimmed = explicit.trim().trim_end_matches('/');
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
    }
    let listen = crate::trace::listen_addr();
    let port = listen
        .rsplit_once(':')
        .and_then(|(_, p)| p.parse::<u16>().ok())
        .unwrap_or(18081);
    let ip = lan_ip()?;
    Some(format!("http://{ip}:{port}/downloads"))
}

pub fn share_url_for_path(saved: &Path) -> Option<String> {
    let root = SHARE_ROOT.get()?;
    let root_canon = std::fs::canonicalize(root).unwrap_or_else(|_| root.clone());
    let saved_canon = std::fs::canonicalize(saved).unwrap_or_else(|_| saved.to_path_buf());
    let rel = saved_canon.strip_prefix(&root_canon).ok()?;
    let base = share_base_url()?;
    let mut encoded = String::new();
    for comp in rel.components() {
        if let std::path::Component::Normal(part) = comp {
            if !encoded.is_empty() {
                encoded.push('/');
            }
            encoded.push_str(&percent_encode_segment(&part.to_string_lossy()));
        }
    }
    Some(format!("{base}/{encoded}"))
}

fn percent_encode_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(*b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

pub fn router(download_root: PathBuf) -> Router {
    set_share_root(download_root.clone());
    let state = Arc::new(download_root);
    Router::new()
        .route("/downloads", any(serve_root))
        .route("/downloads/", any(serve_root))
        .route("/downloads/{*path}", any(serve_subpath))
        .route("/api/downloads/tasks", get(api_list_tasks))
        .route("/api/downloads/tasks/{id}/{action}", post(api_task_action))
        .route("/api/downloads/files", get(api_list_files))
        .with_state(state)
}

#[derive(serde::Deserialize)]
struct FilesQuery {
    #[serde(default)]
    path: String,
}

fn rel_download_href(saved: &Path) -> Option<String> {
    let root = SHARE_ROOT.get()?;
    let root_canon = std::fs::canonicalize(root).unwrap_or_else(|_| root.clone());
    let saved_canon = std::fs::canonicalize(saved).unwrap_or_else(|_| saved.to_path_buf());
    let rel = saved_canon.strip_prefix(&root_canon).ok()?;
    let mut encoded = String::new();
    for comp in rel.components() {
        if let std::path::Component::Normal(part) = comp {
            if !encoded.is_empty() {
                encoded.push('/');
            }
            encoded.push_str(&percent_encode_segment(&part.to_string_lossy()));
        }
    }
    if encoded.is_empty() {
        return None;
    }
    let suffix = if saved_canon.is_dir() { "/" } else { "" };
    Some(format!("/downloads/{encoded}{suffix}"))
}

fn task_to_json(t: &DownloadTask) -> Value {
    let pct = if t.status == TaskStatus::Completed {
        100.0
    } else if t.total_size > 0 {
        (t.downloaded as f64 * 100.0 / t.total_size as f64).min(100.0)
    } else {
        0.0
    };
    let speed_text = if t.status == TaskStatus::Downloading {
        if t.speed > 0 {
            format!("{}/s", format_bytes(t.speed))
        } else {
            "0 B/s".to_owned()
        }
    } else {
        String::new()
    };
    let download_url = t
        .saved_path
        .as_ref()
        .filter(|p| *p != &t.target_dir && t.status == TaskStatus::Completed)
        .and_then(|p| rel_download_href(p));
    json!({
        "id": t.id,
        "name": t.display_title(),
        "status": t.status.as_str(),
        "status_label": t.status.label(),
        "downloaded": t.downloaded,
        "total_size": t.total_size,
        "percent": (pct * 10.0).round() / 10.0,
        "progress_text": t.progress_detail(),
        "speed": t.speed,
        "speed_text": speed_text,
        "file_size": t.file_size,
        "file_size_text": t.file_size.map(format_bytes).unwrap_or_default(),
        "elapsed_text": format_duration(t.elapsed()),
        "error": t.error,
        "download_url": download_url,
        "can_pause": matches!(t.status, TaskStatus::Downloading | TaskStatus::Queued),
        "can_resume": matches!(t.status, TaskStatus::Paused | TaskStatus::Failed | TaskStatus::Cancelled),
        "can_cancel": !t.status.is_terminal(),
    })
}

async fn api_list_tasks() -> Json<Value> {
    let (tasks, max_concurrent) = match try_global_manager() {
        Some(mgr) => {
            mgr.sync_now().await;
            (mgr.list(), mgr.max_concurrent)
        }
        None => (Vec::new(), DEFAULT_MAX_CONCURRENT),
    };
    let active_count = tasks.iter().filter(|t| !t.status.is_terminal()).count();
    let paused_count = tasks
        .iter()
        .filter(|t| t.status == TaskStatus::Paused)
        .count();
    let completed_count = tasks
        .iter()
        .filter(|t| t.status == TaskStatus::Completed)
        .count();
    let total_speed: u64 = tasks
        .iter()
        .filter(|t| t.status == TaskStatus::Downloading)
        .map(|t| t.speed)
        .sum();
    let items: Vec<Value> = tasks.iter().map(task_to_json).collect();
    Json(json!({
        "max_concurrent": max_concurrent,
        "active_count": active_count,
        "paused_count": paused_count,
        "completed_count": completed_count,
        "total_speed": total_speed,
        "total_speed_text": if total_speed > 0 { format!("{}/s", format_bytes(total_speed)) } else { "0 B/s".into() },
        "cinema_url": crate::jellyfin::global_public_url(),
        "mount_url": share_base_url().map(|u| format!("{u}/")),
        "tasks": items,
    }))
}

async fn api_task_action(
    AxumPath((id, action)): AxumPath<(String, String)>,
) -> (StatusCode, Json<Value>) {
    let Some(mgr) = try_global_manager() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"ok": false, "message": "下载管理器尚未初始化"})),
        );
    };
    let res = match action.as_str() {
        "pause" => mgr.pause(&id).await,
        "resume" => mgr.resume(&id).await,
        "cancel" => mgr.cancel(&id).await,
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"ok": false, "message": "不支持的操作"})),
            );
        }
    };
    match res {
        Ok(msg) => (StatusCode::OK, Json(json!({"ok": true, "message": msg}))),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "message": e.to_string()})),
        ),
    }
}

struct DirEntryInfo {
    is_dir: bool,
    modified: u64,
    name: String,
    size: u64,
}

async fn read_dir_entries(dir: &Path) -> Vec<DirEntryInfo> {
    let mut entries = Vec::new();
    if let Ok(mut rd) = tokio::fs::read_dir(dir).await {
        while let Ok(Some(entry)) = rd.next_entry().await {
            let name = entry.file_name().to_string_lossy().into_owned();
            let lower = name.to_ascii_lowercase();
            if name.starts_with('.') || lower.ends_with(".aria2") || lower.ends_with(".torrent") {
                continue;
            }
            let Ok(meta) = entry.metadata().await else {
                continue;
            };
            let is_dir = meta.is_dir();
            let size = if is_dir { 0 } else { meta.len() };
            let modified = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            entries.push(DirEntryInfo {
                is_dir,
                modified,
                name,
                size,
            });
        }
    }
    entries.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then(b.modified.cmp(&a.modified))
            .then(a.name.cmp(&b.name))
    });
    entries
}

async fn api_list_files(
    State(root): State<Arc<PathBuf>>,
    Query(query): Query<FilesQuery>,
) -> Response {
    if let Err(e) = tokio::fs::create_dir_all(root.as_ref()).await {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "message": format!("下载目录不可用：{e}")})),
        )
            .into_response();
    }
    let decoded_path = percent_decode(&query.path, false);
    let (target_canon, _, rel_segments) = match resolve_share_target(&root, &decoded_path) {
        Ok(v) => v,
        Err((status, msg)) => {
            return (status, Json(json!({"ok": false, "message": msg}))).into_response();
        }
    };
    let Ok(meta) = tokio::fs::metadata(&target_canon).await else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"ok": false, "message": "目录不存在"})),
        )
            .into_response();
    };
    if !meta.is_dir() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "message": "目标不是目录"})),
        )
            .into_response();
    }

    let entries = read_dir_entries(&target_canon).await;
    let current_rel = rel_segments.join("/");
    let href_prefix = if rel_segments.is_empty() {
        "/downloads".to_owned()
    } else {
        let enc: Vec<String> = rel_segments
            .iter()
            .map(|s| percent_encode_segment(s))
            .collect();
        format!("/downloads/{}", enc.join("/"))
    };
    let parent_path = if rel_segments.is_empty() {
        None
    } else if rel_segments.len() == 1 {
        Some(String::new())
    } else {
        Some(rel_segments[..rel_segments.len() - 1].join("/"))
    };
    let items: Vec<Value> = entries
        .into_iter()
        .map(|e| {
            let sub_rel = if current_rel.is_empty() {
                e.name.clone()
            } else {
                format!("{current_rel}/{}", e.name)
            };
            let href = if e.is_dir {
                format!("{href_prefix}/{}/", percent_encode_segment(&e.name))
            } else {
                format!("{href_prefix}/{}", percent_encode_segment(&e.name))
            };
            let time_str = chrono::DateTime::from_timestamp((e.modified as i64) + 8 * 3600, 0)
                .map(|dt| dt.format("%Y-%m-%d %H:%M").to_string())
                .unwrap_or_else(|| "-".into());
            json!({
                "name": e.name,
                "is_dir": e.is_dir,
                "size": e.size,
                "size_text": if e.is_dir { "目录".to_owned() } else { format_bytes(e.size) },
                "modified": e.modified,
                "modified_text": time_str,
                "path": sub_rel,
                "href": href,
            })
        })
        .collect();

    Json(json!({
        "ok": true,
        "path": current_rel,
        "segments": rel_segments,
        "parent_path": parent_path,
        "entries": items,
    }))
    .into_response()
}

fn md_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if matches!(
            c,
            '\\' | '`' | '*' | '_' | '[' | ']' | '~' | '>' | '#' | '$' | '|'
        ) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

fn feishu_panel_btn(label: &str, kind: &str, value: Value) -> Value {
    json!({
        "tag": "button",
        "text": {"tag": "plain_text", "content": label},
        "type": kind,
        "width": "fill",
        "behaviors": [{"type": "callback", "value": value}]
    })
}

/// Build an interactive Feishu Card 2.0 download panel that fetches live server data on every click.
pub async fn feishu_panel_card(
    cfg: &Config,
    token: &str,
    view: &str,
    dir: &str,
    notice: Option<&str>,
) -> Result<Value> {
    let now_str = chrono::DateTime::from_timestamp(now_ts() + 8 * 3600, 0)
        .map(|dt| dt.format("%H:%M:%S").to_string())
        .unwrap_or_default();
    let mut elements: Vec<Value> = Vec::new();
    let header_title;
    let template_color;

    if view == "files" {
        header_title = "📁 下载中心 · 共享文件";
        template_color = "blue";
        let root = resolve_download_dir(cfg, None)?;
        let _ = tokio::fs::create_dir_all(&root).await;
        let (target_canon, _, rel_segments) = resolve_share_target(&root, dir)
            .or_else(|_| resolve_share_target(&root, ""))
            .map_err(|(_, m)| anyhow::anyhow!(m))?;
        let current_rel = rel_segments.join("/");
        let current_display = if rel_segments.is_empty() {
            "/".to_owned()
        } else {
            format!("/{}/", rel_segments.join("/"))
        };
        let entries = read_dir_entries(&target_canon).await;
        let mut summary = format!(
            "当前目录：`{}` · 共 {} 项 · 更新于 {}",
            md_escape(&current_display),
            entries.len(),
            now_str
        );
        if let Some(n) = notice.filter(|s| !s.is_empty()) {
            summary.push_str(&format!("\n> {}", md_escape(n)));
        }
        elements.push(json!({
            "tag": "column_set",
            "flex_mode": "none",
            "background_style": "blue-50",
            "columns": [{
                "tag": "column",
                "width": "weighted",
                "weight": 1,
                "elements": [{"tag": "markdown", "content": summary}]
            }]
        }));

        if entries.is_empty() {
            elements.push(json!({
                "tag": "markdown",
                "content": "目录为空。发送 `/download <链接>` 或直接发 `.torrent` 种子文件即可开始下载。"
            }));
        } else {
            let mut lines = Vec::new();
            let mut subdirs: Vec<(String, String)> = Vec::new();
            for e in entries.iter().take(20) {
                let icon = if e.is_dir { "📁" } else { "📄" };
                let size_s = if e.is_dir {
                    "目录".to_owned()
                } else {
                    format_bytes(e.size)
                };
                let time_s = chrono::DateTime::from_timestamp((e.modified as i64) + 8 * 3600, 0)
                    .map(|dt| dt.format("%m-%d %H:%M").to_string())
                    .unwrap_or_default();
                lines.push(format!(
                    "{icon} **{}** · {} · {}",
                    md_escape(&e.name),
                    size_s,
                    time_s
                ));
                if e.is_dir && subdirs.len() < 4 {
                    let next_rel = if current_rel.is_empty() {
                        e.name.clone()
                    } else {
                        format!("{current_rel}/{}", e.name)
                    };
                    subdirs.push((e.name.clone(), next_rel));
                }
            }
            if entries.len() > 20 {
                lines.push(format!("… 其余 {} 项未展开", entries.len() - 20));
            }
            elements.push(json!({"tag": "markdown", "content": lines.join("\n")}));

            if !subdirs.is_empty() {
                let cols: Vec<Value> = subdirs
                    .into_iter()
                    .map(|(name, next_rel)| {
                        let short: String = name.chars().take(12).collect();
                        json!({
                            "tag": "column",
                            "width": "weighted",
                            "weight": 1,
                            "elements": [feishu_panel_btn(
                                &format!("📁 {short}"),
                                "default",
                                json!({"action": "download_panel", "token": token, "op": "files", "dir": next_rel})
                            )]
                        })
                    })
                    .collect();
                elements.push(json!({"tag": "column_set", "flex_mode": "none", "columns": cols}));
            }
        }

        let mut nav_cols = vec![
            json!({
                "tag": "column",
                "width": "weighted",
                "weight": 1,
                "elements": [feishu_panel_btn(
                    "🔄 刷新目录",
                    "primary",
                    json!({"action": "download_panel", "token": token, "op": "files", "dir": current_rel})
                )]
            }),
            json!({
                "tag": "column",
                "width": "weighted",
                "weight": 1,
                "elements": [feishu_panel_btn(
                    "📋 下载任务",
                    "default",
                    json!({"action": "download_panel", "token": token, "op": "tasks"})
                )]
            }),
        ];
        if !rel_segments.is_empty() {
            let parent = if rel_segments.len() == 1 {
                String::new()
            } else {
                rel_segments[..rel_segments.len() - 1].join("/")
            };
            nav_cols.push(json!({
                "tag": "column",
                "width": "weighted",
                "weight": 1,
                "elements": [feishu_panel_btn(
                    "⬆️ 上一级",
                    "default",
                    json!({"action": "download_panel", "token": token, "op": "files", "dir": parent})
                )]
            }));
        }
        elements.push(json!({"tag": "column_set", "flex_mode": "none", "columns": nav_cols}));
    } else {
        header_title = "📦 下载中心";
        let mgr = global_manager(cfg);
        mgr.sync_now().await;
        let tasks = mgr.list();
        let active: Vec<&DownloadTask> = tasks.iter().filter(|t| !t.status.is_terminal()).collect();
        let finished: Vec<&DownloadTask> =
            tasks.iter().filter(|t| t.status.is_terminal()).collect();
        let downloading_cnt = active
            .iter()
            .filter(|t| matches!(t.status, TaskStatus::Downloading | TaskStatus::Queued))
            .count();
        let paused_cnt = active
            .iter()
            .filter(|t| t.status == TaskStatus::Paused)
            .count();
        let total_speed: u64 = active
            .iter()
            .filter(|t| t.status == TaskStatus::Downloading)
            .map(|t| t.speed)
            .sum();

        template_color = if downloading_cnt > 0 {
            "blue"
        } else if paused_cnt > 0 {
            "yellow"
        } else {
            "green"
        };

        let speed_text = if total_speed > 0 {
            format!(" · 总速度 {}/s", format_bytes(total_speed))
        } else {
            String::new()
        };
        let mut summary = format!(
            "进行中 **{}** · 暂停 **{}**{speed_text} · 更新于 {}",
            active.len(),
            paused_cnt,
            now_str
        );
        if let Some(n) = notice.filter(|s| !s.is_empty()) {
            summary.push_str(&format!("\n> {}", md_escape(n)));
        }
        elements.push(json!({
            "tag": "column_set",
            "flex_mode": "none",
            "background_style": format!("{template_color}-50"),
            "columns": [{
                "tag": "column",
                "width": "weighted",
                "weight": 1,
                "elements": [{"tag": "markdown", "content": summary}]
            }]
        }));

        if active.is_empty() && finished.is_empty() {
            elements.push(json!({
                "tag": "markdown",
                "content": "暂无下载任务。直接发送 `/download <链接>` 或 `.torrent` 种子文件即可开始下载。"
            }));
        }

        for t in active.iter() {
            let name = md_escape(&t.display_title());
            let mut meta = format!("{} {} · `{}`", t.status_icon(), t.status.label(), t.id);
            if t.downloaded > 0 || t.total_size > 0 {
                meta.push_str(&format!(" · {}", t.progress_detail()));
            }
            if t.status == TaskStatus::Downloading {
                meta.push_str(&format!(" · {}", t.speed_detail()));
            }
            let (btn_label, btn_op) = if t.status == TaskStatus::Paused {
                ("▶️ 继续", "resume")
            } else {
                ("⏸ 暂停", "pause")
            };
            elements.push(json!({
                "tag": "column_set",
                "flex_mode": "none",
                "background_style": "grey-50",
                "columns": [
                    {
                        "tag": "column",
                        "width": "weighted",
                        "weight": 4,
                        "elements": [{"tag": "markdown", "content": format!("**{name}**\n{meta}")}]
                    },
                    {
                        "tag": "column",
                        "width": "weighted",
                        "weight": 1,
                        "vertical_align": "center",
                        "elements": [feishu_panel_btn(
                            btn_label,
                            "default",
                            json!({"action": "download_panel", "token": token, "op": btn_op, "task_id": t.id})
                        )]
                    }
                ]
            }));
        }

        if !finished.is_empty() {
            let mut recent_lines = vec!["**最近记录**".to_owned()];
            let mut recent = finished.clone();
            recent.sort_by_key(|t| !matches!(t.status, TaskStatus::Failed | TaskStatus::Cancelled));
            for t in recent.iter().take(6) {
                let name = md_escape(&t.display_title());
                let extra = match t.status {
                    TaskStatus::Completed => {
                        let size = t
                            .file_size
                            .map(|s| format!(" · {}", format_bytes(s)))
                            .unwrap_or_default();
                        format!("{size} · 耗时 {}", format_duration(t.elapsed()))
                    }
                    TaskStatus::Failed => t
                        .error
                        .as_deref()
                        .map(|e| format!(" · {}", md_escape(e)))
                        .unwrap_or_default(),
                    _ => String::new(),
                };
                recent_lines.push(format!("{} **{}**{}", t.status_icon(), name, extra));
            }
            elements.push(json!({"tag": "markdown", "content": recent_lines.join("\n")}));
        }

        if let Some(base) = share_base_url() {
            let mut footer = format!("局域网页面：`{base}/`");
            if let Some(cinema) = crate::jellyfin::global_public_url() {
                footer.push_str(&format!(" · 家庭影院：`{cinema}`"));
            }
            elements.push(json!({"tag": "markdown", "content": footer}));
        }

        let mut bar_cols = vec![
            json!({
                "tag": "column",
                "width": "weighted",
                "weight": 1,
                "elements": [feishu_panel_btn(
                    "🔄 刷新进度",
                    "primary",
                    json!({"action": "download_panel", "token": token, "op": "refresh"})
                )]
            }),
            json!({
                "tag": "column",
                "width": "weighted",
                "weight": 1,
                "elements": [feishu_panel_btn(
                    "📁 已下载文件",
                    "default",
                    json!({"action": "download_panel", "token": token, "op": "files", "dir": ""})
                )]
            }),
        ];
        if downloading_cnt > 0 {
            bar_cols.push(json!({
                "tag": "column",
                "width": "weighted",
                "weight": 1,
                "elements": [feishu_panel_btn(
                    "⏸ 全部暂停",
                    "default",
                    json!({"action": "download_panel", "token": token, "op": "pause_all"})
                )]
            }));
        } else if paused_cnt > 0 {
            bar_cols.push(json!({
                "tag": "column",
                "width": "weighted",
                "weight": 1,
                "elements": [feishu_panel_btn(
                    "▶️ 全部继续",
                    "default",
                    json!({"action": "download_panel", "token": token, "op": "resume_all"})
                )]
            }));
        }
        elements.push(json!({"tag": "column_set", "flex_mode": "none", "columns": bar_cols}));
    }

    Ok(json!({
        "schema": "2.0",
        "config": {
            "update_multi": true,
            "enable_forward": false,
            "width_mode": "default"
        },
        "header": {
            "title": {"tag": "plain_text", "content": header_title},
            "template": template_color,
            "icon": {"tag": "standard_icon", "token": "notice_colorful"}
        },
        "body": {
            "vertical_spacing": "medium",
            "elements": elements
        }
    }))
}

pub async fn feishu_panel_output(cfg: &Config, token: &str) -> Result<crate::reply::Output> {
    let card = feishu_panel_card(cfg, token, "tasks", "", None).await?;
    Ok(crate::reply::Output {
        packets: vec![crate::reply::Packet {
            kind: "interactive".into(),
            content: card,
            token: token.to_owned(),
        }],
        fallback: "下载中心卡片".into(),
    })
}

pub async fn feishu_panel_action(cfg: &Config, token: &str, op: &str, arg: &str) -> Result<Value> {
    let mgr = global_manager(cfg);
    match op {
        "files" => feishu_panel_card(cfg, token, "files", arg, None).await,
        "tasks" | "refresh" => feishu_panel_card(cfg, token, "tasks", "", None).await,
        "pause" => {
            let note = match mgr.pause(arg).await {
                Ok(m) => m,
                Err(e) => e.to_string(),
            };
            feishu_panel_card(cfg, token, "tasks", "", Some(&note)).await
        }
        "resume" => {
            let note = match mgr.resume(arg).await {
                Ok(m) => m,
                Err(e) => e.to_string(),
            };
            feishu_panel_card(cfg, token, "tasks", "", Some(&note)).await
        }
        "pause_all" => {
            let note = match mgr.pause("all").await {
                Ok(m) => m,
                Err(e) => e.to_string(),
            };
            feishu_panel_card(cfg, token, "tasks", "", Some(&note)).await
        }
        "resume_all" => {
            let note = match mgr.resume("all").await {
                Ok(m) => m,
                Err(e) => e.to_string(),
            };
            feishu_panel_card(cfg, token, "tasks", "", Some(&note)).await
        }
        _ => feishu_panel_card(cfg, token, "tasks", "", None).await,
    }
}

async fn serve_root(
    State(root): State<Arc<PathBuf>>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    dispatch_download_request(&root, "", &method, &headers).await
}

async fn serve_subpath(
    State(root): State<Arc<PathBuf>>,
    AxumPath(subpath): AxumPath<String>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    dispatch_download_request(&root, &subpath, &method, &headers).await
}

async fn dispatch_download_request(
    root: &Path,
    subpath: &str,
    method: &Method,
    headers: &HeaderMap,
) -> Response {
    match *method {
        Method::GET => serve_path(root, subpath, headers, false).await,
        Method::HEAD => serve_path(root, subpath, headers, true).await,
        Method::OPTIONS => webdav_options(),
        _ if method.as_str() == "PROPFIND" => webdav_propfind(root, subpath, headers).await,
        _ => {
            let mut resp = (StatusCode::METHOD_NOT_ALLOWED, "不支持的操作").into_response();
            resp.headers_mut().insert(
                header::ALLOW,
                HeaderValue::from_static("OPTIONS, GET, HEAD, PROPFIND"),
            );
            resp
        }
    }
}

fn resolve_share_target(
    root: &Path,
    subpath: &str,
) -> std::result::Result<(PathBuf, PathBuf, Vec<String>), (StatusCode, &'static str)> {
    let root_canon = std::fs::canonicalize(root)
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "无法解析下载根目录"))?;
    let mut target = root_canon.clone();
    let mut rel_segments: Vec<String> = Vec::new();
    for seg in subpath.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." || seg.contains('\\') || seg.contains('\0') {
            return Err((StatusCode::BAD_REQUEST, "非法路径"));
        }
        target.push(seg);
        rel_segments.push(seg.to_owned());
    }
    let target_canon =
        std::fs::canonicalize(&target).map_err(|_| (StatusCode::NOT_FOUND, "文件或目录不存在"))?;
    if !target_canon.starts_with(&root_canon) {
        return Err((StatusCode::FORBIDDEN, "禁止访问目录之外的文件"));
    }
    Ok((target_canon, root_canon, rel_segments))
}

async fn serve_path(root: &Path, subpath: &str, headers: &HeaderMap, head_only: bool) -> Response {
    if let Err(e) = tokio::fs::create_dir_all(root).await {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("下载目录不可用：{e}"),
        )
            .into_response();
    }
    let (target_canon, _, rel_segments) = match resolve_share_target(root, subpath) {
        Ok(v) => v,
        Err((status, msg)) => return (status, msg).into_response(),
    };
    let Ok(meta) = tokio::fs::metadata(&target_canon).await else {
        return (StatusCode::NOT_FOUND, "无法读取文件信息").into_response();
    };

    if meta.is_dir() {
        if head_only {
            let mut resp = StatusCode::OK.into_response();
            resp.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/html; charset=utf-8"),
            );
            return resp;
        }
        return render_directory(&target_canon, &rel_segments).await;
    }
    if meta.is_file() {
        if head_only {
            let builder = Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "application/octet-stream")
                .header(header::ACCEPT_RANGES, "bytes")
                .header(header::CONTENT_LENGTH, meta.len());
            return builder
                .body(Body::empty())
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
        }
        return stream_file(&target_canon, meta.len(), headers).await;
    }
    (StatusCode::NOT_FOUND, "不支持的文件类型").into_response()
}

async fn render_directory(_dir: &Path, _rel_segments: &[String]) -> Response {
    Html(DOWNLOADS_HTML).into_response()
}

const DOWNLOADS_HTML: &str = r##"<!doctype html>
<html lang="zh-CN">
<head>
<meta charset="utf-8"/>
<meta name="viewport" content="width=device-width,initial-scale=1"/>
<title>李老师下载中心</title>
<style>
  :root {
    --bg:#0d1117; --card:#161b22; --card2:#1c2128; --border:#30363d;
    --text:#e6edf3; --muted:#8b949e; --dim:#6e7681;
    --blue:#58a6ff; --green:#3fb950; --yellow:#d29922; --red:#f85149;
  }
  * { box-sizing:border-box; }
  body { margin:0; padding:20px; background:var(--bg); color:var(--text); font-family:-apple-system,BlinkMacSystemFont,"SF Pro Text","PingFang SC",sans-serif; }
  .wrap { max-width:980px; margin:0 auto; }
  header { display:flex; align-items:flex-start; justify-content:space-between; gap:12px; flex-wrap:wrap; margin-bottom:16px; }
  h1 { font-size:20px; margin:0 0 4px; display:flex; align-items:center; gap:8px; }
  .sub { color:var(--muted); font-size:13px; }
  .sub a { color:var(--blue); text-decoration:none; }
  .sub a:hover { text-decoration:underline; }
  .toolbar { display:flex; align-items:center; gap:8px; flex-wrap:wrap; }
  .btn { background:var(--card2); color:var(--text); border:1px solid var(--border); padding:6px 12px; border-radius:8px; font-size:13px; cursor:pointer; }
  .btn:hover { border-color:var(--blue); }
  .btn-primary { background:#1f6feb; border-color:#1f6feb; color:#fff; }
  .btn-sm { padding:4px 10px; font-size:12px; border-radius:6px; }
  .btn-danger:hover { border-color:var(--red); color:var(--red); }
  .stats { display:flex; gap:10px; flex-wrap:wrap; margin-bottom:16px; }
  .stat { background:var(--card); border:1px solid var(--border); border-radius:8px; padding:8px 12px; font-size:13px; color:var(--muted); }
  .stat b { color:var(--text); margin-left:4px; }
  .section-head { display:flex; align-items:center; justify-content:space-between; gap:8px; margin:18px 0 10px; flex-wrap:wrap; }
  .section-head h2 { font-size:15px; margin:0; color:var(--text); }
  .chips { display:flex; gap:6px; }
  .chip { background:var(--card); border:1px solid var(--border); color:var(--muted); padding:4px 10px; border-radius:999px; font-size:12px; cursor:pointer; }
  .chip.active { color:var(--text); border-color:var(--blue); background:rgba(88,166,255,.12); }
  .task-list { display:flex; flex-direction:column; gap:10px; }
  .task { background:var(--card); border:1px solid var(--border); border-radius:10px; padding:12px 14px; }
  .task-top { display:flex; align-items:flex-start; justify-content:space-between; gap:10px; margin-bottom:6px; }
  .task-name { font-size:14px; font-weight:600; word-break:break-all; line-height:1.4; }
  .badge { display:inline-block; padding:2px 8px; border-radius:999px; font-size:11px; font-weight:600; white-space:nowrap; }
  .st-downloading { background:rgba(88,166,255,.18); color:var(--blue); }
  .st-queued { background:rgba(210,153,34,.18); color:var(--yellow); }
  .st-paused { background:rgba(210,153,34,.18); color:var(--yellow); }
  .st-completed { background:rgba(63,185,80,.18); color:var(--green); }
  .st-failed { background:rgba(248,81,73,.18); color:var(--red); }
  .st-cancelled { background:rgba(139,148,158,.18); color:var(--muted); }
  .bar-bg { height:6px; background:#21262d; border-radius:999px; overflow:hidden; margin:8px 0; }
  .bar-fill { height:100%; background:var(--blue); border-radius:999px; transition:width .3s ease; }
  .bar-fill.done { background:var(--green); }
  .bar-fill.paused { background:var(--yellow); }
  .bar-fill.failed { background:var(--red); }
  .task-foot { display:flex; align-items:center; justify-content:space-between; gap:8px; flex-wrap:wrap; font-size:12px; color:var(--muted); }
  .task-actions { display:flex; gap:6px; flex-wrap:wrap; }
  .err { color:var(--red); margin-top:4px; font-size:12px; }
  .crumb { display:flex; align-items:center; gap:6px; flex-wrap:wrap; font-size:13px; color:var(--muted); margin-bottom:10px; }
  .crumb a { color:var(--blue); text-decoration:none; cursor:pointer; }
  .crumb a:hover { text-decoration:underline; }
  table { width:100%; border-collapse:collapse; background:var(--card); border:1px solid var(--border); border-radius:10px; overflow:hidden; }
  th, td { padding:10px 14px; text-align:left; border-bottom:1px solid #21262d; font-size:14px; }
  th { color:var(--muted); font-weight:600; background:var(--card2); font-size:12px; }
  tr:last-child td { border-bottom:none; }
  td a { color:var(--blue); text-decoration:none; word-break:break-all; }
  td a:hover { text-decoration:underline; }
  .empty { color:var(--muted); text-align:center; padding:28px 16px; font-size:13px; }
  .hint { color:var(--dim); font-size:12px; margin-top:12px; word-break:break-all; }
  .toast { position:fixed; bottom:20px; right:20px; background:var(--card2); border:1px solid var(--border); color:var(--text); padding:10px 14px; border-radius:8px; font-size:13px; display:none; z-index:99; }
</style>
</head>
<body>
<div class="wrap">
  <header>
    <div>
      <h1>📦 李老师下载中心</h1>
      <div class="sub" id="subLine">实时从服务端同步下载进度与共享文件</div>
    </div>
    <div class="toolbar">
      <span class="sub" id="syncTime">加载中…</span>
      <button class="btn btn-primary" onclick="refreshAll()">🔄 刷新</button>
    </div>
  </header>

  <div class="stats" id="statsBar"></div>

  <div class="section-head">
    <h2>下载任务</h2>
    <div class="chips">
      <button class="chip active" data-f="all" onclick="setFilter('all')">全部</button>
      <button class="chip" data-f="active" onclick="setFilter('active')">进行中</button>
      <button class="chip" data-f="done" onclick="setFilter('done')">已结束</button>
    </div>
  </div>
  <div class="task-list" id="taskList"><div class="task empty">正在从服务端获取下载任务…</div></div>

  <div class="section-head">
    <h2>共享文件</h2>
  </div>
  <div class="crumb" id="crumb"></div>
  <table>
    <thead><tr><th>名称</th><th style="width:110px">大小</th><th style="width:150px">修改时间</th></tr></thead>
    <tbody id="fileRows"><tr><td colspan="3" class="empty">正在加载文件列表…</td></tr></tbody>
  </table>
  <div class="hint" id="mountHint"></div>
</div>
<div class="toast" id="toast"></div>
<script>
let taskData = null;
let taskFilter = 'all';
let currentDir = pathFromLocation();
let pollTimer = null;

function pathFromLocation() {
  const p = decodeURIComponent(window.location.pathname || '');
  const stripped = p.replace(/^\/downloads\/?/, '').replace(/\/+$/, '');
  return stripped;
}

function esc(s) {
  return String(s ?? '').replace(/[&<>"']/g, c => ({'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;',"'":'&#39;'}[c]));
}

function showToast(msg) {
  const el = document.getElementById('toast');
  el.textContent = msg;
  el.style.display = 'block';
  clearTimeout(el._t);
  el._t = setTimeout(() => { el.style.display = 'none'; }, 3000);
}

function setFilter(f) {
  taskFilter = f;
  document.querySelectorAll('.chip').forEach(c => c.classList.toggle('active', c.dataset.f === f));
  renderTasks();
}

function renderTasks() {
  const statsEl = document.getElementById('statsBar');
  const listEl = document.getElementById('taskList');
  if (!taskData) return;

  statsEl.innerHTML =
    `<div class="stat">进行中<b>${taskData.active_count}</b></div>` +
    `<div class="stat">已暂停<b>${taskData.paused_count}</b></div>` +
    `<div class="stat">总速度<b>${esc(taskData.total_speed_text)}</b></div>` +
    `<div class="stat">已完成<b>${taskData.completed_count}</b></div>`;

  let sub = '实时从服务端同步下载进度与共享文件';
  if (taskData.cinema_url) {
    sub += ` · <a href="${esc(taskData.cinema_url)}" target="_blank" rel="noopener">🎬 打开家庭影院 (Jellyfin)</a>`;
  }
  document.getElementById('subLine').innerHTML = sub;
  document.getElementById('mountHint').textContent = taskData.mount_url
    ? `macOS 挂载：访达 → 前往 → 连接服务器 → ${taskData.mount_url}`
    : '';

  const all = taskData.tasks || [];
  const shown = all.filter(t => {
    const terminal = ['completed', 'failed', 'cancelled'].includes(t.status);
    if (taskFilter === 'active') return !terminal;
    if (taskFilter === 'done') return terminal;
    return true;
  });

  if (!shown.length) {
    listEl.innerHTML = '<div class="task empty">暂无下载任务</div>';
    return;
  }

  listEl.innerHTML = shown.map(t => {
    const barCls = t.status === 'completed' ? 'done' : (t.status === 'paused' ? 'paused' : (t.status === 'failed' ? 'failed' : ''));
    const showBar = ['downloading', 'paused', 'queued', 'completed'].includes(t.status);
    let meta = `<span>${esc(t.id)}</span>`;
    if (t.status === 'downloading') {
      meta += ` · <span>${esc(t.progress_text)}</span> · <span>速度 ${esc(t.speed_text)}</span>`;
    } else if (t.status === 'paused') {
      meta += ` · <span>已下 ${esc(t.progress_text)}</span>`;
    } else if (t.status === 'completed') {
      if (t.file_size_text) meta += ` · <span>${esc(t.file_size_text)}</span>`;
      meta += ` · <span>耗时 ${esc(t.elapsed_text)}</span>`;
    }
    let actions = '';
    if (t.can_pause) actions += `<button class="btn btn-sm" onclick="doAction('${esc(t.id)}','pause')">⏸ 暂停</button>`;
    if (t.can_resume) actions += `<button class="btn btn-sm" onclick="doAction('${esc(t.id)}','resume')">▶️ 继续</button>`;
    if (t.can_cancel) actions += `<button class="btn btn-sm btn-danger" onclick="doAction('${esc(t.id)}','cancel')">取消</button>`;
    if (t.download_url) actions += `<a class="btn btn-sm" href="${esc(t.download_url)}">⬇️ 下载</a>`;
    const errHtml = t.error ? `<div class="err">错误：${esc(t.error)}</div>` : '';
    return `<div class="task">
      <div class="task-top">
        <div class="task-name">${esc(t.name)}</div>
        <span class="badge st-${esc(t.status)}">${esc(t.status_label)}</span>
      </div>
      ${showBar ? `<div class="bar-bg"><div class="bar-fill ${barCls}" style="width:${t.percent}%"></div></div>` : ''}
      <div class="task-foot">
        <div>${meta}</div>
        <div class="task-actions">${actions}</div>
      </div>
      ${errHtml}
    </div>`;
  }).join('');
}

async function doAction(id, action) {
  try {
    const r = await fetch(`/api/downloads/tasks/${encodeURIComponent(id)}/${action}`, { method: 'POST' });
    const data = await r.json();
    showToast(data.message || (data.ok ? '操作成功' : '操作失败'));
    await loadTasks();
  } catch (e) {
    showToast('请求失败：' + e.message);
  }
}

async function loadTasks() {
  try {
    const r = await fetch('/api/downloads/tasks', { cache: 'no-store' });
    taskData = await r.json();
    renderTasks();
    document.getElementById('syncTime').textContent = '已同步 ' + new Date().toLocaleTimeString();
  } catch (e) {
    document.getElementById('syncTime').textContent = '同步失败';
  }
  schedulePoll();
}

async function loadFiles(dir, pushUrl) {
  currentDir = dir || '';
  if (pushUrl) {
    const nextUrl = currentDir
      ? '/downloads/' + currentDir.split('/').map(encodeURIComponent).join('/') + '/'
      : '/downloads/';
    history.pushState({ dir: currentDir }, '', nextUrl);
  }
  const tbody = document.getElementById('fileRows');
  try {
    const r = await fetch('/api/downloads/files?path=' + encodeURIComponent(currentDir), { cache: 'no-store' });
    const data = await r.json();
    if (!data.ok) {
      tbody.innerHTML = `<tr><td colspan="3" class="empty">${esc(data.message || '加载失败')}</td></tr>`;
      return;
    }
    const segs = data.segments || [];
    let crumbHtml = `<a onclick="loadFiles('', true)">根目录</a>`;
    let acc = '';
    segs.forEach(s => {
      acc = acc ? (acc + '/' + s) : s;
      const target = acc;
      crumbHtml += ` / <a onclick="loadFiles('${esc(target)}', true)">${esc(s)}</a>`;
    });
    document.getElementById('crumb').innerHTML = crumbHtml;

    let rows = '';
    if (data.parent_path !== null && data.parent_path !== undefined) {
      rows += `<tr><td><a href="#" onclick="event.preventDefault();loadFiles('${esc(data.parent_path)}', true)">⬆️ 返回上一级</a></td><td>-</td><td>-</td></tr>`;
    }
    for (const e of (data.entries || [])) {
      if (e.is_dir) {
        rows += `<tr><td><a href="${esc(e.href)}" onclick="event.preventDefault();loadFiles('${esc(e.path)}', true)">📁 ${esc(e.name)}</a></td><td>目录</td><td>${esc(e.modified_text)}</td></tr>`;
      } else {
        rows += `<tr><td><a href="${esc(e.href)}">📄 ${esc(e.name)}</a></td><td>${esc(e.size_text)}</td><td>${esc(e.modified_text)}</td></tr>`;
      }
    }
    if (!rows) {
      rows = '<tr><td colspan="3" class="empty">目录为空，在飞书发送 /download &lt;链接&gt; 或 .torrent 种子即可下载到此目录</td></tr>';
    }
    tbody.innerHTML = rows;
  } catch (e) {
    tbody.innerHTML = `<tr><td colspan="3" class="empty">加载文件列表失败：${esc(e.message)}</td></tr>`;
  }
}

function schedulePoll() {
  clearTimeout(pollTimer);
  if (document.hidden) return;
  const interval = (taskData && taskData.active_count > 0) ? 2500 : 10000;
  pollTimer = setTimeout(loadTasks, interval);
}

function refreshAll() {
  loadTasks();
  loadFiles(currentDir, false);
}

window.addEventListener('popstate', () => {
  loadFiles(pathFromLocation(), false);
});
document.addEventListener('visibilitychange', () => {
  if (!document.hidden) refreshAll();
});

refreshAll();
</script>
</body>
</html>"##;

fn webdav_options() -> Response {
    let mut resp = StatusCode::OK.into_response();
    let headers = resp.headers_mut();
    headers.insert(
        header::ALLOW,
        HeaderValue::from_static("OPTIONS, GET, HEAD, PROPFIND"),
    );
    headers.insert("DAV", HeaderValue::from_static("1"));
    headers.insert("MS-Author-Via", HeaderValue::from_static("DAV"));
    headers.insert(header::CONTENT_LENGTH, HeaderValue::from_static("0"));
    resp
}

fn http_date(secs: u64) -> String {
    chrono::DateTime::from_timestamp(secs as i64, 0)
        .map(|dt| dt.format("%a, %d %b %Y %H:%M:%S GMT").to_string())
        .unwrap_or_else(|| "Thu, 01 Jan 1970 00:00:00 GMT".into())
}

fn prop_entry(href: &str, name: &str, is_dir: bool, size: u64, modified: u64) -> String {
    let resourcetype = if is_dir {
        "<D:resourcetype><D:collection/></D:resourcetype>"
    } else {
        "<D:resourcetype/>"
    };
    format!(
        "<D:response><D:href>{}</D:href><D:propstat><D:prop><D:displayname>{}</D:displayname>{}<D:getcontentlength>{}</D:getcontentlength><D:getlastmodified>{}</D:getlastmodified></D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>",
        html_escape(href),
        html_escape(name),
        resourcetype,
        size,
        http_date(modified)
    )
}

async fn webdav_propfind(root: &Path, subpath: &str, headers: &HeaderMap) -> Response {
    let (target_canon, _, rel_segments) = match resolve_share_target(root, subpath) {
        Ok(v) => v,
        Err((status, msg)) => return (status, msg).into_response(),
    };
    let Ok(meta) = tokio::fs::metadata(&target_canon).await else {
        return (StatusCode::NOT_FOUND, "无法读取文件信息").into_response();
    };
    let depth_zero = headers
        .get("Depth")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim() == "0");

    let rel_encoded = rel_segments
        .iter()
        .map(|s| percent_encode_segment(s))
        .collect::<Vec<_>>()
        .join("/");
    let mut xml = String::new();
    if meta.is_dir() {
        let self_href = if rel_encoded.is_empty() {
            "/downloads/".to_owned()
        } else {
            format!("/downloads/{rel_encoded}/")
        };
        xml.push_str(&prop_entry(
            &self_href,
            &rel_segments.last().cloned().unwrap_or_default(),
            true,
            0,
            0,
        ));
        if !depth_zero && let Ok(mut rd) = tokio::fs::read_dir(&target_canon).await {
            let mut children = Vec::new();
            while let Ok(Some(entry)) = rd.next_entry().await {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.starts_with('.') {
                    continue;
                }
                let Ok(m) = entry.metadata().await else {
                    continue;
                };
                children.push((
                    m.is_dir(),
                    name,
                    if m.is_dir() { 0 } else { m.len() },
                    m.modified()
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_secs())
                        .unwrap_or(0),
                ));
            }
            children.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
            for (is_dir, name, size, modified) in children {
                let href = if is_dir {
                    format!("{self_href}{}/", percent_encode_segment(&name))
                } else {
                    format!("{self_href}{}", percent_encode_segment(&name))
                };
                xml.push_str(&prop_entry(&href, &name, is_dir, size, modified));
            }
        }
    } else {
        let name = target_canon
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let modified = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let href = format!("/downloads/{rel_encoded}");
        xml.push_str(&prop_entry(&href, &name, false, meta.len(), modified));
    }

    let body = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?><D:multistatus xmlns:D=\"DAV:\">{xml}</D:multistatus>"
    );
    Response::builder()
        .status(StatusCode::MULTI_STATUS)
        .header(header::CONTENT_TYPE, "application/xml; charset=utf-8")
        .header("DAV", "1")
        .header("MS-Author-Via", "DAV")
        .body(Body::from(body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn parse_byte_range(header_val: &str, total: u64) -> Option<(u64, u64)> {
    if total == 0 {
        return None;
    }
    let spec = header_val.strip_prefix("bytes=")?;
    let first = spec.split(',').next()?.trim();
    let (start_s, end_s) = first.split_once('-')?;
    if start_s.is_empty() {
        let suffix: u64 = end_s.parse().ok()?;
        if suffix == 0 {
            return None;
        }
        let start = total.saturating_sub(suffix);
        return Some((start, total - 1));
    }
    let start: u64 = start_s.parse().ok()?;
    if start >= total {
        return None;
    }
    let end = if end_s.is_empty() {
        total - 1
    } else {
        end_s.parse::<u64>().ok()?.min(total - 1)
    };
    if start > end {
        return None;
    }
    Some((start, end))
}

async fn stream_file(path: &Path, total_len: u64, headers: &HeaderMap) -> Response {
    let Ok(mut file) = tokio::fs::File::open(path).await else {
        return (StatusCode::NOT_FOUND, "无法打开文件").into_response();
    };

    let (status, start, end) = match headers.get(header::RANGE).and_then(|v| v.to_str().ok()) {
        Some(range_str) => match parse_byte_range(range_str, total_len) {
            Some((s, e)) => (StatusCode::PARTIAL_CONTENT, s, e),
            None => {
                let mut resp =
                    (StatusCode::RANGE_NOT_SATISFIABLE, "无效的 Range 请求").into_response();
                if let Ok(v) = HeaderValue::from_str(&format!("bytes */{total_len}")) {
                    resp.headers_mut().insert(header::CONTENT_RANGE, v);
                }
                return resp;
            }
        },
        None => (StatusCode::OK, 0, total_len.saturating_sub(1)),
    };

    let content_len = if total_len == 0 { 0 } else { end - start + 1 };
    if start > 0 && file.seek(std::io::SeekFrom::Start(start)).await.is_err() {
        return (StatusCode::INTERNAL_SERVER_ERROR, "文件定位失败").into_response();
    }

    let file_stream = stream::try_unfold((file, content_len), |(mut f, remaining)| async move {
        if remaining == 0 {
            return Ok::<_, std::io::Error>(None);
        }
        let chunk_size = remaining.min(64 * 1024) as usize;
        let mut buf = vec![0u8; chunk_size];
        let n = f.read(&mut buf).await?;
        if n == 0 {
            return Ok(None);
        }
        buf.truncate(n);
        Ok(Some((buf, (f, remaining - n as u64))))
    });

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("download.bin");
    let encoded_name = percent_encode_segment(file_name);

    let mut builder = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_LENGTH, content_len.to_string())
        .header(
            header::CONTENT_DISPOSITION,
            format!("attachment; filename*=UTF-8''{encoded_name}"),
        );

    if status == StatusCode::PARTIAL_CONTENT {
        builder = builder.header(
            header::CONTENT_RANGE,
            format!("bytes {start}-{end}/{total_len}"),
        );
    }

    builder
        .body(Body::from_stream(file_stream))
        .unwrap_or_else(|_| (StatusCode::INTERNAL_SERVER_ERROR, "响应构建失败").into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::get;

    fn free_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    fn sample_torrent_bytes() -> Vec<u8> {
        let announce = "http://127.0.0.1:9/announce";
        let pieces = [0x11u8; 20];
        let mut out = Vec::new();
        out.extend_from_slice(b"d8:announce");
        out.extend_from_slice(format!("{}:", announce.len()).as_bytes());
        out.extend_from_slice(announce.as_bytes());
        out.extend_from_slice(
            b"4:infod6:lengthi1024e4:name8:demo.txt12:piece lengthi16384e6:pieces",
        );
        out.extend_from_slice(format!("{}:", pieces.len()).as_bytes());
        out.extend_from_slice(&pieces);
        out.extend_from_slice(b"ee");
        out
    }

    #[tokio::test]
    async fn non_torrent_files_get_friendly_prompt() -> Result<()> {
        let cfg = Config::fixture();
        let msg = submit_torrent_file(
            &cfg,
            "报告.pdf",
            b"%PDF-1.7 not a torrent",
            ProxyMode::Off,
            None,
        )
        .await?;
        assert!(msg.contains("只支持 .torrent 种子"), "{msg}");
        let bad =
            submit_torrent_file(&cfg, "bad.torrent", b"d3:foo3:bare", ProxyMode::Off, None).await?;
        assert!(bad.contains("不是有效的 BT 种子文件"), "{bad}");
        assert!(looks_like_torrent(&sample_torrent_bytes()));
        let common = common_dir(
            &[
                PathBuf::from("/tmp/dl/剧名A/第01集.mp4"),
                PathBuf::from("/tmp/dl/剧名A/第02集.mp4"),
            ],
            Path::new("/tmp/dl"),
        );
        assert_eq!(common, PathBuf::from("/tmp/dl/剧名A"));
        let loose = common_dir(
            &[
                PathBuf::from("/tmp/dl/a.mp4"),
                PathBuf::from("/tmp/dl/b.mp4"),
            ],
            Path::new("/tmp/dl"),
        );
        assert_eq!(loose, PathBuf::from("/tmp/dl"));
        Ok(())
    }

    #[tokio::test]
    async fn torrent_file_submits_via_add_torrent_and_persists() -> Result<()> {
        if resolve_aria2_bin("aria2c").is_err() {
            return Ok(());
        }
        let root = std::env::temp_dir().join(format!(
            "mr-li-torrent-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let data_dir = root.join("data");
        let target_dir = root.join("downloads");
        tokio::fs::create_dir_all(&data_dir).await?;
        std::fs::create_dir_all(&target_dir)?;
        let rpc_port = free_port();

        let res: Result<()> = async {
            let mgr = Arc::new(DownloadManager::with_options(
                2,
                "aria2c".into(),
                data_dir.clone(),
                Some(data_dir.join("downloads.db")),
                rpc_port,
                String::new(),
            ));
            mgr.ensure_supervisor();
            let (id, _) = mgr
                .submit_torrent(
                    target_dir.clone(),
                    "demo.torrent".into(),
                    sample_torrent_bytes(),
                    ProxyMode::Off,
                    4,
                    None,
                )
                .await?;
            mgr.reconcile_once().await?;
            tokio::time::sleep(Duration::from_millis(500)).await;
            let t = mgr.get(&id).context("缺少种子任务")?;
            assert!(
                t.gid.is_some(),
                "addTorrent 未返回 GID，状态={:?} 错误={:?}",
                t.status,
                t.error
            );
            assert_ne!(t.status, TaskStatus::Failed);
            assert!(
                data_dir
                    .join("torrents")
                    .join(format!("{id}.torrent"))
                    .is_file()
            );

            let paused = mgr.pause(&id).await?;
            assert!(paused.contains("已暂停"), "{paused}");
            assert!(mgr.get(&id).unwrap().torrent_name == "demo.torrent");
            Ok(())
        }
        .await;

        if let Ok(secret) = rpc::load_or_create_secret(&data_dir)
            && let Ok(client) = rpc::Aria2Rpc::new(rpc_port, &secret)
        {
            let _ = client.call("aria2.shutdown", json!([])).await;
        }
        tokio::time::sleep(Duration::from_millis(400)).await;
        let _ = std::fs::remove_dir_all(&root);
        res
    }

    #[tokio::test]
    async fn magnet_metadata_follows_child_gid_before_completing() -> Result<()> {
        use std::sync::{Arc as StdArc, Mutex as StdMutex};

        #[derive(Default)]
        struct MockState {
            meta_done: bool,
            child_done: bool,
        }

        let state = StdArc::new(StdMutex::new(MockState::default()));
        let closure_state = state.clone();
        let app = axum::Router::new().route(
            "/jsonrpc",
            axum::routing::post(move |body: axum::Json<Value>| {
                let body = body.0;
                let method = body["method"].as_str().unwrap_or("").to_owned();
                let params = body["params"].clone();
                let st = closure_state.clone();
                async move {
                    let result = match method.as_str() {
                        "aria2.getVersion" => json!("1.37.0"),
                        "aria2.tellStatus" => {
                            let gid = params[1].as_str().unwrap_or("");
                            let s = st.lock().unwrap();
                            if gid == "meta-gid" {
                                if s.meta_done {
                                    json!({
                                        "gid": "meta-gid",
                                        "status": "complete",
                                        "totalLength": "8128",
                                        "completedLength": "8128",
                                        "infoHash": "74c36821bf9766649ea51d082ed330b99047f5b6",
                                        "followedBy": ["child-gid"]
                                    })
                                } else {
                                    json!({
                                        "gid": "meta-gid",
                                        "status": "active",
                                        "totalLength": "8128",
                                        "completedLength": "0",
                                        "infoHash": "74c36821bf9766649ea51d082ed330b99047f5b6"
                                    })
                                }
                            } else if gid == "child-gid" {
                                if s.child_done {
                                    json!({
                                        "gid": "child-gid",
                                        "status": "active",
                                        "totalLength": "3354917144",
                                        "completedLength": "3354917144",
                                        "downloadSpeed": "0",
                                        "infoHash": "74c36821bf9766649ea51d082ed330b99047f5b6",
                                        "following": "meta-gid",
                                        "files": [{"path": "/tmp/movie.mkv"}]
                                    })
                                } else {
                                    json!({
                                        "gid": "child-gid",
                                        "status": "active",
                                        "totalLength": "3354917144",
                                        "completedLength": "12451840",
                                        "downloadSpeed": "14834",
                                        "infoHash": "74c36821bf9766649ea51d082ed330b99047f5b6",
                                        "following": "meta-gid",
                                        "files": [{"path": "/tmp/movie.mkv"}]
                                    })
                                }
                            } else {
                                json!({})
                            }
                        }
                        _ => json!("OK"),
                    };
                    axum::Json(json!({"jsonrpc": "2.0", "id": body["id"], "result": result}))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let rpc_port = listener.local_addr()?.port();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let root = std::env::temp_dir().join(format!(
            "mr-li-magnet-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let data_dir = root.join("data");
        tokio::fs::create_dir_all(&data_dir).await?;
        rpc::load_or_create_secret(&data_dir)?;

        let mgr = DownloadManager::with_options(
            2,
            "aria2c".into(),
            data_dir.clone(),
            Some(data_dir.join("downloads.db")),
            rpc_port,
            String::new(),
        );
        let id = "dl-magnet01".to_owned();
        let (tx, done_rx) = watch::channel(false);
        let task = DownloadTask {
            id: id.clone(),
            url: "magnet:?xt=urn:btih:74c36821bf9766649ea51d082ed330b99047f5b6".into(),
            target_dir: root.join("downloads"),
            requested_name: None,
            saved_path: None,
            file_size: None,
            status: TaskStatus::Queued,
            progress: String::new(),
            proxy_label: String::new(),
            connections: 16,
            created_at: now_ts(),
            finished_at: None,
            error: None,
            gid: Some("meta-gid".into()),
            downloaded: 0,
            total_size: 0,
            speed: 0,
            proxy_mode: ProxyMode::Off,
            notify_on_finish: false,
            notified: false,
            notify_route: None,
            torrent_name: String::new(),
            torrent_path: String::new(),
            display_name: String::new(),
        };
        mgr.inner.lock().unwrap().tasks.insert(id.clone(), task);
        mgr.inner.lock().unwrap().done_txs.insert(id.clone(), tx);

        mgr.reconcile_once().await?;
        let t = mgr.get(&id).unwrap();
        assert_eq!(t.gid.as_deref(), Some("meta-gid"));
        assert!(!*done_rx.borrow());

        state.lock().unwrap().meta_done = true;
        mgr.reconcile_once().await?;
        let t = mgr.get(&id).unwrap();
        assert_ne!(
            t.status,
            TaskStatus::Completed,
            "元数据完成不能标记整部电影完成"
        );
        assert_eq!(t.gid.as_deref(), Some("child-gid"));
        assert!(!*done_rx.borrow());

        mgr.reconcile_once().await?;
        let t = mgr.get(&id).unwrap();
        assert_eq!(t.status, TaskStatus::Downloading);
        assert_eq!(t.downloaded, 12_451_840);
        assert_eq!(t.total_size, 3_354_917_144);
        assert_eq!(t.speed, 14_834);
        assert!(!*done_rx.borrow());

        state.lock().unwrap().child_done = true;
        mgr.reconcile_once().await?;
        let t = mgr.get(&id).unwrap();
        assert_eq!(t.status, TaskStatus::Completed);
        assert!(*done_rx.borrow());

        server.abort();
        let _ = std::fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn lan_ip_prefers_real_private_lan() {
        if let Some(ip) = private_lan_ip() {
            let v4: std::net::Ipv4Addr = ip.parse().unwrap();
            assert!(v4.is_private(), "{ip} 应为私有局域网地址");
        }
    }

    #[test]
    fn direct_vs_proxy_domain_rules() {
        assert!(is_direct_url("http://127.0.0.1:8080/file.bin"));
        assert!(is_direct_url("http://localhost:3000/a.zip"));
        assert!(is_direct_url("http://192.168.1.10/nas.iso"));
        assert!(is_direct_url(
            "https://mirrors.tuna.tsinghua.edu.cn/ubuntu.iso"
        ));
        assert!(is_direct_url("https://dldir1.qq.com/weixin/mac.dmg"));
        assert!(is_direct_url(
            "https://gitee.com/user/repo/archive/main.zip"
        ));

        assert!(!is_direct_url(
            "https://github.com/rust-lang/rust/releases/download/1.0/a.tar.gz"
        ));
        assert!(!is_direct_url(
            "https://huggingface.co/model/resolve/main/weights.bin"
        ));
        assert!(!is_direct_url(
            "https://dl.google.com/chrome/mac/stable/GGRO/googlechrome.dmg"
        ));
        assert!(!is_direct_url("magnet:?xt=urn:btih:0123456789abcdef"));
    }

    #[test]
    fn parse_command_supports_urls_flags_and_subcommands() -> Result<()> {
        assert_eq!(parse_command("")?, ParsedCommand::Help);
        assert_eq!(parse_command("help")?, ParsedCommand::Help);
        assert_eq!(
            parse_command("subs")?,
            ParsedCommand::Subtitles {
                sub_dir: None,
                force: false,
            }
        );
        assert_eq!(
            parse_command("subs tv/WandaVision")?,
            ParsedCommand::Subtitles {
                sub_dir: Some("tv/WandaVision".into()),
                force: false,
            }
        );
        assert_eq!(
            parse_command("subs --force movies/Doctor Strange")?,
            ParsedCommand::Subtitles {
                sub_dir: Some("movies/Doctor Strange".into()),
                force: true,
            }
        );
        assert_eq!(parse_command("tidy")?, ParsedCommand::Tidy);
        assert_eq!(parse_command("rename")?, ParsedCommand::Tidy);
        assert_eq!(parse_command("list")?, ParsedCommand::List);
        assert_eq!(parse_command("status")?, ParsedCommand::Status(None));
        assert_eq!(
            parse_command("status dl-abc12345")?,
            ParsedCommand::Status(Some("dl-abc12345".into()))
        );
        assert_eq!(
            parse_command("pause dl-abc12345")?,
            ParsedCommand::Pause("dl-abc12345".into())
        );
        assert_eq!(parse_command("pause")?, ParsedCommand::Pause("all".into()));
        assert_eq!(
            parse_command("resume 12345678")?,
            ParsedCommand::Resume("12345678".into())
        );
        assert_eq!(
            parse_command("cancel dl-abc12345")?,
            ParsedCommand::Cancel("dl-abc12345".into())
        );

        let parsed = parse_command(
            "https://github.com/a/b.tar.gz --proxy --name out.tar.gz --dir movies/2026 -x 16",
        )?;
        assert_eq!(
            parsed,
            ParsedCommand::Start {
                urls: vec!["https://github.com/a/b.tar.gz".into()],
                proxy: ProxyMode::On,
                file_name: Some("out.tar.gz".into()),
                sub_dir: Some("movies/2026".into()),
                connections: Some(16),
            }
        );

        assert!(parse_command("file:///etc/passwd").is_err());
        assert!(parse_command("https://a.com/1 https://a.com/2 --name x.bin").is_err());
        assert!(parse_command("https://a.com/1 -x 32").is_err());
        Ok(())
    }

    #[test]
    fn resolve_download_dir_blocks_path_traversal() {
        let cfg = Config::fixture();
        assert!(resolve_download_dir(&cfg, Some("../escape")).is_err());
        assert!(resolve_download_dir(&cfg, Some("/etc")).is_err());
        assert!(resolve_download_dir(&cfg, Some("a/b/c/d/e/f/g/h/i")).is_err());
        let ok = resolve_download_dir(&cfg, Some("movies/2026")).unwrap();
        assert!(ok.ends_with("downloads/movies/2026"));
    }

    #[tokio::test]
    async fn download_pause_resume_and_persist_across_manager_restart() -> Result<()> {
        if resolve_aria2_bin("aria2c").is_err() {
            return Ok(());
        }
        let total_bytes = 8 * 1024 * 1024usize;
        let chunk_size = 32 * 1024usize;
        let app = Router::new().route(
            "/big.bin",
            get(move |headers: HeaderMap| async move {
                let range_start = headers
                    .get(header::RANGE)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.strip_prefix("bytes="))
                    .and_then(|v| v.split('-').next())
                    .and_then(|s| s.parse::<usize>().ok());
                let start = range_start.unwrap_or(0).min(total_bytes);
                let s = futures_util::stream::unfold(start, move |offset| async move {
                    if offset >= total_bytes {
                        return None;
                    }
                    tokio::time::sleep(Duration::from_millis(30)).await;
                    let end = (offset + chunk_size).min(total_bytes);
                    Some((Ok::<_, std::io::Error>(vec![b'A'; end - offset]), end))
                });
                let mut builder = axum::response::Response::builder()
                    .header(header::ACCEPT_RANGES, "bytes")
                    .header(header::CONTENT_LENGTH, (total_bytes - start).to_string());
                if range_start.is_some() {
                    builder = builder.status(StatusCode::PARTIAL_CONTENT).header(
                        header::CONTENT_RANGE,
                        format!("bytes {start}-{}/{total_bytes}", total_bytes - 1),
                    );
                }
                builder.body(Body::from_stream(s)).unwrap()
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let root =
            std::env::temp_dir().join(format!("mr-li-dl-rpc-{}", uuid::Uuid::new_v4().simple()));
        let data_dir = root.join("data");
        let download_dir = root.join("downloads");
        tokio::fs::create_dir_all(&data_dir).await?;
        std::fs::create_dir_all(&download_dir)?;
        let db_path = data_dir.join("downloads.db");
        let rpc_port = free_port();

        let body_res: Result<()> = async {
            let mgr = Arc::new(DownloadManager::with_options(
                4,
                "aria2c".into(),
                data_dir.clone(),
                Some(db_path.clone()),
                rpc_port,
                String::new(),
            ));
            mgr.ensure_supervisor();

            let url = format!("http://{addr}/big.bin");
            let (id, _) = mgr
                .submit(
                    url.clone(),
                    download_dir.join("movies/2026"),
                    Some("big.bin".into()),
                    ProxyMode::Off,
                    "直连".into(),
                    1,
                    None,
                )
                .await?;

            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if mgr.get(&id).is_some_and(|t| t.downloaded > 0) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            })
            .await
            .context("暂停前等待已下载进度超时")?;
            let p1 = mgr.pause(&id).await?;
            assert!(p1.contains("已暂停"), "{p1}");
            tokio::time::sleep(Duration::from_millis(300)).await;
            let paused_snap = mgr.get(&id).unwrap();
            assert_eq!(paused_snap.status, TaskStatus::Paused);
            assert!(paused_snap.downloaded > 0, "暂停前应已下载部分内容");
            mgr.stop_supervisor();

            // Simulate mr-li restart: a fresh manager reads SQLite and takes over via RPC.
            let restored = Arc::new(DownloadManager::with_options(
                4,
                "aria2c".into(),
                data_dir.clone(),
                Some(db_path.clone()),
                rpc_port,
                String::new(),
            ));
            restored.ensure_supervisor();
            let restored_task = restored.get(&id).context("任务未从 SQLite 恢复")?;
            assert_eq!(restored_task.status, TaskStatus::Paused);

            let p2 = restored.resume(&id).await?;
            assert!(p2.contains("已继续"), "{p2}");
            tokio::time::timeout(Duration::from_secs(30), async {
                loop {
                    let t = restored.get(&id).unwrap();
                    if t.status == TaskStatus::Completed {
                        break;
                    }
                    assert_ne!(t.status, TaskStatus::Failed, "下载失败: {:?}", t.error);
                    tokio::time::sleep(Duration::from_millis(300)).await;
                }
            })
            .await
            .with_context(|| format!("等待续传完成超时，当前状态：{:?}", restored.get(&id)))?;

            let saved = download_dir.join("movies/2026/big.bin");
            assert_eq!(tokio::fs::read(&saved).await?.len(), total_bytes);

            assert!(restored.cancel("nonexistent").await.is_err());
            let cancel_done = restored.cancel(&id).await?;
            assert!(cancel_done.contains("无需取消"), "{cancel_done}");
            restored.stop_supervisor();
            Ok(())
        }
        .await;

        // Shut down the test-only aria2 daemon so no background processes leak.
        if let Ok(secret) = rpc::load_or_create_secret(&data_dir)
            && let Ok(client) = rpc::Aria2Rpc::new(rpc_port, &secret)
        {
            let _ = client.call("aria2.shutdown", json!([])).await;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        server.abort();
        let _ = std::fs::remove_dir_all(&root);
        body_res
    }

    #[tokio::test]
    async fn task_id_prefix_resolution_and_resume_failed() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("mr-li-dl-unit-{}", uuid::Uuid::new_v4()));
        let mgr = DownloadManager::new(2);
        let t = DownloadTask {
            id: "dl-abcd1234".into(),
            url: "https://example.com/a.bin".into(),
            target_dir: dir.clone(),
            requested_name: None,
            saved_path: None,
            file_size: None,
            status: TaskStatus::Failed,
            progress: String::new(),
            proxy_label: "直连".into(),
            connections: 16,
            created_at: 100,
            finished_at: Some(200),
            error: Some("timeout".into()),
            gid: None,
            downloaded: 10,
            total_size: 100,
            speed: 0,
            proxy_mode: ProxyMode::Off,
            notify_on_finish: false,
            notified: false,
            notify_route: None,
            torrent_name: String::new(),
            torrent_path: String::new(),
            display_name: String::new(),
        };
        mgr.inner.lock().unwrap().tasks.insert(t.id.clone(), t);
        assert_eq!(mgr.resolve_id("dl-abcd")?, "dl-abcd1234");
        assert_eq!(mgr.resolve_id("abcd")?, "dl-abcd1234");
        assert!(mgr.resolve_id("missing").is_err());

        let msg = mgr.resume("abcd").await?;
        assert!(msg.contains("重新排队"), "{msg}");
        let after = mgr.get("abcd").unwrap();
        assert_eq!(after.status, TaskStatus::Queued);
        assert_eq!(after.error, None);
        assert_eq!(after.finished_at, None);
        assert_eq!(after.downloaded, 0);
        Ok(())
    }

    #[test]
    fn search_subcommand_preserves_full_query() -> Result<()> {
        assert_eq!(
            parse_command("search Pirates Caribbean 2017")?,
            ParsedCommand::Search("Pirates Caribbean 2017".into())
        );
        assert_eq!(
            parse_command("so tt0133093")?,
            ParsedCommand::Search("tt0133093".into())
        );
        assert_eq!(
            parse_command("search")?,
            ParsedCommand::Search(String::new())
        );
        Ok(())
    }

    #[test]
    fn zero_speed_is_shown_in_detail_and_summary() {
        let mut t = DownloadTask {
            id: "dl-speed01".into(),
            url: "torrent:demo.torrent".into(),
            target_dir: PathBuf::from("/tmp/dl"),
            requested_name: None,
            saved_path: None,
            file_size: None,
            status: TaskStatus::Downloading,
            progress: "95.7%（4.25 GB / 4.44 GB）".into(),
            proxy_label: "BT 种子下载".into(),
            connections: 16,
            created_at: 100,
            finished_at: None,
            error: None,
            gid: Some("abc".into()),
            downloaded: 95,
            total_size: 100,
            speed: 0,
            proxy_mode: ProxyMode::Auto,
            notify_on_finish: false,
            notified: false,
            notify_route: None,
            torrent_name: "demo.torrent".into(),
            torrent_path: String::new(),
            display_name: "demo.mkv".into(),
        };
        assert!(t.detail().contains("速度 0 B/s（当前无速度）"));
        assert!(t.detail().contains("文件：demo.mkv"));
        assert!(!t.detail().contains("demo.torrent"));
        assert!(t.summary_line().contains("demo.mkv"));
        assert!(!t.summary_line().contains("demo.torrent"));
        assert!(t.summary_line().contains("速度 0 B/s（当前无速度）"));
        t.progress.clear();
        assert!(t.summary_line().contains("95.0%"));
        assert!(t.summary_line().contains("速度 0 B/s（当前无速度）"));

        t.speed = 2 * 1024 * 1024;
        assert!(t.detail().contains("速度 2.00 MB/s"));
        assert!(t.summary_line().contains("速度 2.00 MB/s"));
    }

    #[tokio::test]
    async fn lan_share_router_lists_streams_and_supports_webdav() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("mr-li-share-test-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir_all(dir.join("movies/2026")).await?;
        tokio::fs::write(dir.join("movies/2026/测试 视频.mp4"), b"0123456789abcdef").await?;

        let app = router(dir.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = Client::builder().no_proxy().build()?;
        let listing = client
            .get(format!("http://{addr}/downloads/"))
            .send()
            .await?
            .text()
            .await?;
        assert!(listing.contains("/api/downloads/tasks"));
        assert!(listing.contains("/api/downloads/files"));

        let files_api: Value = client
            .get(format!("http://{addr}/api/downloads/files"))
            .send()
            .await?
            .json()
            .await?;
        assert_eq!(files_api["ok"], true);
        assert!(
            files_api["entries"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["name"] == "movies")
        );

        let tasks_api: Value = client
            .get(format!("http://{addr}/api/downloads/tasks"))
            .send()
            .await?
            .json()
            .await?;
        assert!(tasks_api["tasks"].is_array());

        let partial = client
            .get(format!(
                "http://{addr}/downloads/movies/2026/测试%20视频.mp4"
            ))
            .header(header::RANGE, "bytes=4-9")
            .send()
            .await?;
        assert_eq!(partial.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(&partial.bytes().await?[..], b"456789");

        let traversal = client
            .get(format!("http://{addr}/downloads/..%2Fetc%2Fpasswd"))
            .send()
            .await?;
        assert!(traversal.status().is_client_error());

        let propfind = client
            .request(
                Method::from_bytes(b"PROPFIND").unwrap(),
                format!("http://{addr}/downloads/movies/2026/"),
            )
            .header("Depth", "1")
            .send()
            .await?;
        assert_eq!(propfind.status(), StatusCode::MULTI_STATUS);
        let xml = propfind.text().await?;
        assert!(xml.contains("<D:collection/>"));
        assert!(
            xml.contains("%E6%B5%8B%E8%AF%95%20%E8%A7%86%E9%A2%91.mp4"),
            "{xml}"
        );

        let options = client
            .request(Method::OPTIONS, format!("http://{addr}/downloads/"))
            .send()
            .await?;
        assert_eq!(options.status(), StatusCode::OK);
        assert!(options.headers().get("DAV").is_some());

        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn parse_command_for_resolves_cached_search_index() -> Result<()> {
        let key = "test-download-index-session";
        crate::torrent_search::cache_results(
            key,
            &[
                crate::torrent_search::TorrentHit {
                    pk: "pkA".into(),
                    title: "Movie A".into(),
                    infohash: "74C36821BF9766649EA51D082ED330B99047F5B6".into(),
                    size: 1_000_000,
                    seeders: 10,
                    leechers: 2,
                    category: "Movies".into(),
                    thumbnail: String::new(),
                    magnet: "magnet:?xt=urn:btih:74C36821BF9766649EA51D082ED330B99047F5B6".into(),
                    source: "torrentGalaxy".into(),
                },
                crate::torrent_search::TorrentHit {
                    pk: "pkB".into(),
                    title: "Movie B".into(),
                    infohash: "604461F80B48E0C2957ECA9DBDC4EAFCF48BE6C0".into(),
                    size: 2_000_000,
                    seeders: 20,
                    leechers: 1,
                    category: "Movies".into(),
                    thumbnail: String::new(),
                    magnet: "magnet:?xt=urn:btih:604461F80B48E0C2957ECA9DBDC4EAFCF48BE6C0".into(),
                    source: "TheRarBg".into(),
                },
            ],
        );

        let parsed = parse_command_for(key, "#2 --dir movies")?;
        assert_eq!(
            parsed,
            ParsedCommand::Start {
                urls: vec!["magnet:?xt=urn:btih:604461F80B48E0C2957ECA9DBDC4EAFCF48BE6C0".into()],
                proxy: ProxyMode::Auto,
                file_name: None,
                sub_dir: Some("movies".into()),
                connections: None,
            }
        );
        assert!(parse_command_for(key, "9").is_err());
        Ok(())
    }

    #[test]
    fn filename_resolution_prefers_real_file_over_torrent_and_magnet() {
        assert_eq!(
            extract_torrent_display_name(&sample_torrent_bytes()).as_deref(),
            Some("demo.txt")
        );
        let magnet_task = DownloadTask {
            id: "dl-mag1".into(),
            url: "magnet:?xt=urn:btih:74c36821bf9766649ea51d082ed330b99047f5b6&dn=Inception.2010.1080p.mkv".into(),
            target_dir: PathBuf::from("/tmp/dl"),
            requested_name: None,
            saved_path: None,
            file_size: None,
            status: TaskStatus::Downloading,
            progress: String::new(),
            proxy_label: "Clash".into(),
            connections: 16,
            created_at: 100,
            finished_at: None,
            error: None,
            gid: None,
            downloaded: 0,
            total_size: 0,
            speed: 0,
            proxy_mode: ProxyMode::Auto,
            notify_on_finish: false,
            notified: false,
            notify_route: None,
            torrent_name: String::new(),
            torrent_path: String::new(),
            display_name: String::new(),
        };
        assert_eq!(magnet_task.display_title(), "Inception.2010.1080p.mkv");
        assert!(!magnet_task.detail().contains("magnet:?"));

        let mut torrent_task = magnet_task.clone();
        torrent_task.url = "torrent:random_hash_123.torrent".into();
        torrent_task.torrent_name = "random_hash_123.torrent".into();
        torrent_task.display_name = "Real.Movie.2026.mp4".into();
        assert_eq!(torrent_task.display_title(), "Real.Movie.2026.mp4");
        assert!(
            !torrent_task
                .summary_line()
                .contains("random_hash_123.torrent")
        );

        torrent_task.saved_path = Some(PathBuf::from("/tmp/dl/Real.Movie.2026.1080p.mkv"));
        assert_eq!(torrent_task.display_title(), "Real.Movie.2026.1080p.mkv");
    }

    #[tokio::test]
    async fn feishu_panel_card_renders_tasks_and_files_views() -> Result<()> {
        let mut cfg = Config::fixture();
        let dir = std::env::temp_dir().join(format!("mr-li-card-test-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir_all(dir.join("movies")).await?;
        tokio::fs::write(dir.join("movies/demo.mp4"), b"hello").await?;
        cfg.download_dir = dir.clone();

        let tasks_card = feishu_panel_card(&cfg, "tok123", "tasks", "", None).await?;
        assert_eq!(tasks_card["schema"], "2.0");
        assert!(tasks_card.to_string().contains("刷新进度"));
        assert!(tasks_card.to_string().contains("download_panel"));

        let files_card = feishu_panel_card(&cfg, "tok123", "files", "", None).await?;
        assert!(files_card.to_string().contains("movies"));
        assert!(files_card.to_string().contains("下载任务"));

        let sub_card = feishu_panel_card(&cfg, "tok123", "files", "movies", None).await?;
        assert!(sub_card.to_string().contains("demo.mp4"));
        assert!(sub_card.to_string().contains("上一级"));

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn auto_routes_movies_and_tv_downloads_by_title_category_and_torrent() {
        // TV title patterns
        assert!(looks_like_tv_title(
            "Servant.of.the.People.S01.1080p.NF.WEB-DL.AAC2.0.H.264-EniaHD"
        ));
        assert!(looks_like_tv_title("Sluga.naroda.S02E18.2017.WEB-DL.mkv"));
        assert!(looks_like_tv_title(
            "Breaking Bad Season 1-5 Complete Series"
        ));
        assert!(looks_like_tv_title("人民公仆 第一季 全24集"));
        assert!(!looks_like_tv_title(
            "Thor Love and Thunder (2022) 1080p BluRay"
        ));
        assert!(!looks_like_tv_title("Superman 2025 1080p WEB-DL HEVC x265"));
        assert!(!looks_like_tv_title("Top Gun Maverick 2022 1920x1080"));

        // Direct URL / magnet routing
        assert_eq!(
            infer_sub_dir_from_url(
                "magnet:?xt=urn:btih:74c36821bf9766649ea51d082ed330b99047f5b6&dn=Thor.Love.and.Thunder.2022.1080p.BluRay.x264",
                None
            ),
            Some("movies")
        );
        assert_eq!(
            infer_sub_dir_from_url(
                "magnet:?xt=urn:btih:74c36821bf9766649ea51d082ed330b99047f5b6&dn=Servant.of.the.People.S01.1080p.WEB-DL",
                None
            ),
            Some("tv")
        );
        assert_eq!(
            infer_sub_dir_from_url("https://example.com/CNote-0.5.14-macOS-arm64.zip", None),
            None
        );
        assert_eq!(
            infer_sub_dir_from_url("https://example.com/The.Odyssey.2026.mp4", None),
            Some("movies")
        );
        assert_eq!(
            infer_sub_dir_from_url("https://example.com/Show.S01E03.mkv", None),
            Some("tv")
        );

        // Cached search category routing
        let key = "test-auto-route-session";
        crate::torrent_search::cache_results(
            key,
            &[
                crate::torrent_search::TorrentHit {
                    pk: "pk1".into(),
                    title: "Servant of the People".into(),
                    infohash: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".into(),
                    size: 10_000_000,
                    seeders: 10,
                    leechers: 1,
                    category: "TV".into(),
                    thumbnail: String::new(),
                    magnet: "magnet:?xt=urn:btih:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".into(),
                    source: "torrentGalaxy".into(),
                },
                crate::torrent_search::TorrentHit {
                    pk: "pk2".into(),
                    title: "Superman 2025".into(),
                    infohash: "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB".into(),
                    size: 2_000_000,
                    seeders: 50,
                    leechers: 2,
                    category: "Movies".into(),
                    thumbnail: String::new(),
                    magnet: "magnet:?xt=urn:btih:BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB".into(),
                    source: "TheRarBg".into(),
                },
                crate::torrent_search::TorrentHit {
                    pk: "pk3".into(),
                    title: "Some App v1.0".into(),
                    infohash: "CCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCC".into(),
                    size: 500_000,
                    seeders: 5,
                    leechers: 0,
                    category: "Apps".into(),
                    thumbnail: String::new(),
                    magnet: "magnet:?xt=urn:btih:CCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCC".into(),
                    source: "torrentGalaxy".into(),
                },
            ],
        );
        assert_eq!(
            infer_media_sub_dir_for_url(
                key,
                "magnet:?xt=urn:btih:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
                None
            ),
            Some("tv")
        );
        assert_eq!(
            infer_media_sub_dir_for_url(
                key,
                "magnet:?xt=urn:btih:BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB",
                None
            ),
            Some("movies")
        );
        assert_eq!(
            infer_media_sub_dir_for_url(
                key,
                "magnet:?xt=urn:btih:CCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCC",
                None
            ),
            None
        );

        // Torrent bencode inspection (single movie, multi-file movie + sample, multi-episode TV, non-video)
        let bencode_str = |s: &str| format!("{}:{s}", s.len());
        let movie_torrent = format!(
            "d4:infod6:lengthi100e4:name{}12:piece lengthi16384e6:pieces20:01234567890123456789ee",
            bencode_str("Superman.2025.1080p.mkv")
        );
        assert_eq!(
            infer_sub_dir_from_torrent("random.torrent", movie_torrent.as_bytes()),
            Some("movies")
        );

        let movie_with_sample = format!(
            "d4:infod5:filesld6:lengthi100e4:pathl{}eed6:lengthi10e4:pathl{}eed6:lengthi5e4:pathl{}eee4:name{}12:piece lengthi16384e6:pieces20:01234567890123456789ee",
            bencode_str("Pirates.2017.1080p.mkv"),
            bencode_str("sample.mkv"),
            bencode_str("RARBG.txt"),
            bencode_str("Pirates.2017.1080p")
        );
        assert_eq!(
            infer_sub_dir_from_torrent("random.torrent", movie_with_sample.as_bytes()),
            Some("movies")
        );

        let tv_torrent = format!(
            "d4:infod5:filesld6:lengthi100e4:pathl{}{}eed6:lengthi100e4:pathl{}{}eed6:lengthi100e4:pathl{}{}eee4:name{}12:piece lengthi16384e6:pieces20:01234567890123456789ee",
            bencode_str("Season 1"),
            bencode_str("Ep1.mkv"),
            bencode_str("Season 1"),
            bencode_str("Ep2.mkv"),
            bencode_str("Season 1"),
            bencode_str("Ep3.mkv"),
            bencode_str("Servant.of.the.People")
        );
        assert_eq!(
            infer_sub_dir_from_torrent("random.torrent", tv_torrent.as_bytes()),
            Some("tv")
        );

        assert_eq!(
            infer_sub_dir_from_torrent("demo.torrent", &sample_torrent_bytes()),
            None
        );
    }

    #[test]
    fn metadata_detection_and_infohash_extraction_distinguish_metadata_from_content() {
        assert_eq!(
            extract_magnet_infohash(
                "magnet:?xt=urn:btih:74C36821BF9766649EA51D082ED330B99047F5B6&dn=WandaVision"
            )
            .as_deref(),
            Some("74c36821bf9766649ea51d082ed330b99047f5b6")
        );

        let meta_active_100 = json!({
            "gid": "meta01",
            "status": "active",
            "totalLength": "20622",
            "completedLength": "20622",
            "infoHash": "74c36821bf9766649ea51d082ed330b99047f5b6",
            "files": [{"path": "[METADATA]WandaVision S01 1080p"}]
        });
        assert!(is_bt_metadata_task(
            &meta_active_100,
            "magnet:?xt=urn:btih:74C36821BF9766649EA51D082ED330B99047F5B6"
        ));

        let real_bt = json!({
            "gid": "child01",
            "status": "active",
            "totalLength": "6500000000",
            "completedLength": "1200000000",
            "infoHash": "74c36821bf9766649ea51d082ed330b99047f5b6",
            "bittorrent": {"info": {"name": "WandaVision.S01.1080p"}},
            "files": [{"path": "/tmp/tv/WandaVision.S01.1080p/E01.mkv"}]
        });
        assert!(!is_bt_metadata_task(&real_bt, ""));

        let http_dl = json!({
            "gid": "http01",
            "status": "active",
            "totalLength": "1048576",
            "completedLength": "524288",
            "files": [{"path": ""}]
        });
        assert!(!is_bt_metadata_task(&http_dl, "https://example.com/a.zip"));
    }

    #[test]
    fn list_filters_legacy_magnet_metadata_ghosts_and_revives_or_adopts_live_aria2() -> Result<()> {
        let root = std::env::temp_dir().join(format!(
            "mr-li-reconcile-live-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let data_dir = root.join("data");
        std::fs::create_dir_all(&data_dir)?;
        let mgr = DownloadManager::with_options(
            4,
            "aria2c".into(),
            data_dir.clone(),
            Some(data_dir.join("downloads.db")),
            16998,
            String::new(),
        );

        let make_task = |id: &str, url: &str, size: u64, status: TaskStatus| DownloadTask {
            id: id.into(),
            url: url.into(),
            target_dir: root.join("downloads/tv"),
            requested_name: None,
            saved_path: None,
            file_size: Some(size),
            status,
            progress: "100%".into(),
            proxy_label: "直连".into(),
            connections: 16,
            created_at: now_ts(),
            finished_at: (status.is_terminal()).then(now_ts),
            error: None,
            gid: Some(format!("old-{id}")),
            downloaded: size,
            total_size: size,
            speed: 0,
            proxy_mode: ProxyMode::Auto,
            notify_on_finish: false,
            notified: true,
            notify_route: Some(NotifyRoute {
                kind: "feishu".into(),
                target: "oc_test".into(),
            }),
            torrent_name: String::new(),
            torrent_path: String::new(),
            display_name: id.into(),
        };

        {
            let mut guard = mgr.inner.lock().unwrap();
            // 1. 历史误判为已完成的旺达幻视（20 KB 元数据）
            guard.tasks.insert(
                "dl-wanda".into(),
                make_task(
                    "dl-wanda",
                    "magnet:?xt=urn:btih:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA&dn=WandaVision",
                    20_622,
                    TaskStatus::Completed,
                ),
            );
            // 2. 另一个已经不存在活跃子任务的元数据误判残骸（应从列表过滤）
            guard.tasks.insert(
                "dl-ghost".into(),
                make_task(
                    "dl-ghost",
                    "magnet:?xt=urn:btih:BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB&dn=OldGhost",
                    19_510,
                    TaskStatus::Completed,
                ),
            );
            // 3. 真实已完成的大文件磁力下载（应保留）
            guard.tasks.insert(
                "dl-real".into(),
                make_task(
                    "dl-real",
                    "magnet:?xt=urn:btih:CCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCC&dn=ShangChi",
                    2_600_000_000,
                    TaskStatus::Completed,
                ),
            );
            // 4. 真实小文件 HTTP 下载（50 KB，非磁力，应保留）
            guard.tasks.insert(
                "dl-http".into(),
                make_task(
                    "dl-http",
                    "https://example.com/report.pdf",
                    50_000,
                    TaskStatus::Completed,
                ),
            );
        }

        // 在复活前，list() 应自动过滤掉两个 20 KB 元数据幽灵，只保留真实记录
        let before_ids: Vec<String> = mgr.list().into_iter().map(|t| t.id).collect();
        assert!(!before_ids.contains(&"dl-ghost".to_owned()));
        assert!(!before_ids.contains(&"dl-wanda".to_owned()));
        assert!(before_ids.contains(&"dl-real".to_owned()));
        assert!(before_ids.contains(&"dl-http".to_owned()));

        // 当 aria2 正在下载旺达幻视正文 + 另一个未入库的孤儿任务时：
        let live_entries = vec![
            json!({
                "gid": "live-wanda-gid",
                "status": "active",
                "totalLength": "6500000000",
                "completedLength": "4200000000",
                "downloadSpeed": "3145728",
                "infoHash": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "dir": root.join("downloads/tv").to_string_lossy(),
                "bittorrent": {"info": {"name": "WandaVision.S01.1080p"}},
                "files": [{"path": root.join("downloads/tv/WandaVision.S01.1080p/E01.mkv").to_string_lossy(), "length": "6500000000"}]
            }),
            json!({
                "gid": "orphan99887766",
                "status": "active",
                "totalLength": "3200000000",
                "completedLength": "800000000",
                "downloadSpeed": "1048576",
                "infoHash": "dddddddddddddddddddddddddddddddddddddddd",
                "dir": root.join("downloads/movies").to_string_lossy(),
                "bittorrent": {"info": {"name": "Dune.Part.Two.1080p"}},
                "files": [{"path": root.join("downloads/movies/Dune.Part.Two.1080p.mkv").to_string_lossy(), "length": "3200000000"}]
            }),
            // 元数据任务不应被收养
            json!({
                "gid": "meta-only-gid",
                "status": "active",
                "totalLength": "18000",
                "completedLength": "18000",
                "infoHash": "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
                "files": [{"path": "[METADATA]SomeMovie"}]
            }),
        ];

        let changed = mgr.reconcile_live_aria2_entries(&live_entries);
        assert_eq!(changed.len(), 2);

        let after = mgr.list();
        let wanda = after.iter().find(|t| t.id == "dl-wanda").unwrap();
        assert_eq!(wanda.status, TaskStatus::Downloading);
        assert_eq!(wanda.gid.as_deref(), Some("live-wanda-gid"));
        assert_eq!(wanda.total_size, 6_500_000_000);
        assert_eq!(wanda.downloaded, 4_200_000_000);
        assert_eq!(wanda.speed, 3_145_728);
        assert!(wanda.notify_on_finish);

        let adopted = after.iter().find(|t| t.id == "dl-a2-orphan99").unwrap();
        assert_eq!(adopted.status, TaskStatus::Downloading);
        assert_eq!(adopted.display_name, "Dune.Part.Two.1080p");

        // 历史幽灵仍被过滤，元数据任务未被收养
        assert!(!after.iter().any(|t| t.id == "dl-ghost"));
        assert!(
            !after
                .iter()
                .any(|t| t.gid.as_deref() == Some("meta-only-gid"))
        );

        let _ = std::fs::remove_dir_all(&root);
        Ok(())
    }

    #[tokio::test]
    async fn read_dir_entries_hides_aria2_and_torrent_files() -> Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "mr-li-dir-filter-{}",
            uuid::Uuid::new_v4().simple()
        ));
        tokio::fs::create_dir_all(dir.join("WandaVision")).await?;
        tokio::fs::write(dir.join("movie.mkv"), b"video").await?;
        tokio::fs::write(dir.join("movie.mkv.aria2"), b"ctrl").await?;
        tokio::fs::write(dir.join("abc123.torrent"), b"meta").await?;
        tokio::fs::write(dir.join(".hidden"), b"dot").await?;

        let entries = read_dir_entries(&dir).await;
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["WandaVision", "movie.mkv"]);

        let _ = tokio::fs::remove_dir_all(&dir).await;
        Ok(())
    }
}
