//! Lightweight TV / Projector home screen API for XGIMI launcher (`hardware/xgimi-launcher/`).
//!
//! Aggregates Home Assistant state (temperature/humidity/PM2.5 + controllable devices +
//! one-tap `cinema_mode`) with family-safe, already-ingested Jellyfin library items in a
//! single compact JSON payload so 2GB-RAM projectors stay instant and ad-free.
//!
//! Family-safety guarantee:
//! - Filters Jellyfin items by rating (`MR_LI_TV_MAX_RATING`, default `PG-13`, covering `TV-14`).
//! - Blocks R / NC-17 / TV-MA / 15+ / 16+ / 18+ / III / IIB / explicit Unrated / adult & horror
//!   genres & tags unconditionally.
//! - Items with empty/missing rating metadata (common for Chinese shows/movies) are allowed by
//!   default (`MR_LI_TV_ALLOW_UNRATED=true`) unless blocked by genre/tag; set to `false` for strict
//!   metadata-only allowlist mode.
//! - Never exposes in-flight downloads; only already-ingested playable library items.

use crate::{home_assistant, jellyfin, kindle};
use anyhow::{Context, Result, bail};
use axum::{
    Json, Router,
    extract::{Path, State},
    http::{StatusCode, header},
    response::IntoResponse,
    routing::{get, post},
};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const CINEMA_CACHE_TTL: Duration = Duration::from_secs(300);
const HA_CACHE_TTL: Duration = Duration::from_secs(15);
const WALLPAPER_CACHE_TTL: Duration = Duration::from_secs(6 * 60 * 60);
const BING_WALLPAPER_URL: &str = "https://www.cyeam.com/bing";
const MAX_CINEMA_ITEMS: usize = 6;
const JELLYFIN_OVERFETCH_LIMIT: usize = 48;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RatingTier {
    /// G / TV-Y / TV-G / U / 普遍级 / 全年龄
    General = 0,
    /// PG / TV-PG / 保护级 / IIA
    ParentalGuidance = 1,
    /// PG-13 / TV-14 / 12+ / 辅12 (strictly below R / TV-MA)
    Teen = 2,
}

impl RatingTier {
    pub fn from_env_str(raw: &str) -> Self {
        match raw.trim().to_ascii_uppercase().as_str() {
            "G" | "TV-G" | "TV-Y" | "ALL" | "0" => Self::General,
            "PG" | "TV-PG" | "1" => Self::ParentalGuidance,
            _ => Self::Teen,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::General => "G",
            Self::ParentalGuidance => "PG",
            Self::Teen => "PG-13",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RatingPolicy {
    pub max_tier: RatingTier,
    pub allow_unrated: bool,
}

impl RatingPolicy {
    pub fn load() -> Self {
        let env_path = std::env::var("MR_LI_ENV").unwrap_or_else(|_| ".env".into());
        let values: HashMap<String, String> = if std::path::Path::new(&env_path).exists() {
            dotenvy::from_path_iter(&env_path)
                .ok()
                .map(|iter| iter.flatten().collect())
                .unwrap_or_default()
        } else {
            HashMap::new()
        };
        let get_str = |key: &str| -> Option<String> {
            std::env::var(key)
                .ok()
                .or_else(|| values.get(key).cloned())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        };
        let max_tier = get_str("MR_LI_TV_MAX_RATING")
            .map(|s| RatingTier::from_env_str(&s))
            .unwrap_or(RatingTier::Teen);
        let allow_unrated = get_str("MR_LI_TV_ALLOW_UNRATED")
            .map(|v| matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
            .unwrap_or(true);
        Self {
            max_tier,
            allow_unrated,
        }
    }

    pub fn description(self) -> String {
        if self.allow_unrated {
            format!("分级保护：≤ {}（已屏蔽 R/18+）", self.max_tier.label())
        } else {
            format!(
                "分级保护：≤ {}（严格白名单，已屏蔽 R/18+ 及未分级）",
                self.max_tier.label()
            )
        }
    }
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct CinemaItem {
    pub id: String,
    pub title: String,
    pub subtitle: String,
    pub kind: String,
    pub rating: String,
    pub poster_url: String,
    pub progress_percent: u8,
    pub resume_ticks: u64,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct CinemaSection {
    pub configured: bool,
    pub online: bool,
    pub status_text: String,
    pub rating_policy: String,
    pub items: Vec<CinemaItem>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TvHomeState {
    pub date_main: String,
    pub date_sub: String,
    pub date_note: String,
    pub ha_configured: bool,
    pub ha_status_text: String,
    pub weather: kindle::WeatherSnapshot,
    pub env_rows: Vec<kindle::SensorRow>,
    pub slots: Vec<kindle::TileSlot>,
    pub cinema: CinemaSection,
}

#[derive(Deserialize)]
struct ActionRequest {
    id: String,
}

#[derive(Serialize)]
struct ActionResponse {
    ok: bool,
    message: String,
    state: TvHomeState,
}

#[derive(Deserialize)]
struct PlayRequest {
    item_id: String,
    #[serde(default)]
    resume_ticks: u64,
}

#[derive(Serialize)]
struct PlayResponse {
    ok: bool,
    message: String,
}

struct CachedCinema {
    fetched_at: Instant,
    section: CinemaSection,
}

struct CachedHa {
    fetched_at: Instant,
    state: kindle::DashboardState,
}

struct CachedWallpaper {
    fetched_at: Instant,
    content_type: String,
    bytes: Vec<u8>,
}

pub struct TvState {
    kindle: Arc<kindle::KindleState>,
    jellyfin: Option<jellyfin::Settings>,
    jellyfin_user_hint: Option<String>,
    policy: RatingPolicy,
    ha_cache: tokio::sync::Mutex<Option<CachedHa>>,
    cinema_cache: tokio::sync::Mutex<Option<CachedCinema>>,
    wallpaper_cache: tokio::sync::Mutex<Option<CachedWallpaper>>,
    approved_ids: Mutex<HashSet<String>>,
}

impl TvState {
    pub fn new(
        ha: Option<home_assistant::Settings>,
        profile: crate::profile::Profile,
        jf: Option<jellyfin::Settings>,
    ) -> Self {
        let kindle = Arc::new(kindle::KindleState::new_with_profile(ha, profile));
        let policy = RatingPolicy::load();
        let jellyfin_user_hint = std::env::var("MR_LI_TV_JELLYFIN_USER")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        Self {
            kindle,
            jellyfin: jf,
            jellyfin_user_hint,
            policy,
            ha_cache: tokio::sync::Mutex::new(None),
            cinema_cache: tokio::sync::Mutex::new(None),
            wallpaper_cache: tokio::sync::Mutex::new(None),
            approved_ids: Mutex::new(HashSet::new()),
        }
    }

    async fn current_ha(&self, force: bool) -> kindle::DashboardState {
        {
            let guard = self.ha_cache.lock().await;
            if !force
                && let Some(cached) = guard.as_ref()
                && cached.fetched_at.elapsed() < HA_CACHE_TTL
            {
                return cached.state.clone();
            }
        }
        let fresh = self.kindle.snapshot_for_tv(force).await;
        let mut guard = self.ha_cache.lock().await;
        *guard = Some(CachedHa {
            fetched_at: Instant::now(),
            state: fresh.clone(),
        });
        fresh
    }

    async fn current_cinema(&self, force: bool) -> CinemaSection {
        {
            let guard = self.cinema_cache.lock().await;
            if !force
                && let Some(cached) = guard.as_ref()
                && cached.fetched_at.elapsed() < CINEMA_CACHE_TTL
            {
                return cached.section.clone();
            }
        }
        let section = match &self.jellyfin {
            None => CinemaSection {
                configured: false,
                online: false,
                status_text: "未启用 Jellyfin".into(),
                rating_policy: self.policy.description(),
                items: Vec::new(),
            },
            Some(jf) if jf.api_key.is_empty() => CinemaSection {
                configured: false,
                online: false,
                status_text: "未配置 Jellyfin API Key".into(),
                rating_policy: self.policy.description(),
                items: Vec::new(),
            },
            Some(jf) => {
                match fetch_safe_cinema_items(jf, self.jellyfin_user_hint.as_deref(), self.policy)
                    .await
                {
                    Ok(items) => {
                        if let Ok(mut set) = self.approved_ids.lock() {
                            set.clear();
                            for it in &items {
                                set.insert(it.id.clone());
                            }
                        }
                        let status_text = if items.is_empty() {
                            "暂无已入库影片".into()
                        } else {
                            format!("共 {} 部", items.len())
                        };
                        CinemaSection {
                            configured: true,
                            online: true,
                            status_text,
                            rating_policy: self.policy.description(),
                            items,
                        }
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, "TV 首页拉取 Jellyfin 影片列表失败");
                        CinemaSection {
                            configured: true,
                            online: false,
                            status_text: "Jellyfin 离线".into(),
                            rating_policy: self.policy.description(),
                            items: Vec::new(),
                        }
                    }
                }
            }
        };
        let mut guard = self.cinema_cache.lock().await;
        *guard = Some(CachedCinema {
            fetched_at: Instant::now(),
            section: section.clone(),
        });
        section
    }

    async fn snapshot(&self, force_ha: bool, force_cinema: bool) -> TvHomeState {
        let (k, cinema) =
            tokio::join!(self.current_ha(force_ha), self.current_cinema(force_cinema),);
        let slots = build_tv_slots(k.slots, k.ha_configured);
        TvHomeState {
            date_main: k.date_main,
            date_sub: k.date_sub,
            date_note: String::new(),
            ha_configured: k.ha_configured,
            ha_status_text: k.ha_status_text,
            weather: k.weather,
            env_rows: k.env_rows,
            slots,
            cinema,
        }
    }

    fn is_approved_item(&self, item_id: &str) -> bool {
        self.approved_ids
            .lock()
            .map(|set| set.contains(item_id))
            .unwrap_or(false)
    }
}

/// Filter Kindle slots into a projector-friendly set:
/// - Drops `projector_on` / `tencent_video` (already on the projector).
/// - Prepends one-tap `cinema_mode` (lights off + curtains closed) when light or curtain is bound.
pub fn build_tv_slots(
    raw_slots: Vec<kindle::TileSlot>,
    ha_configured: bool,
) -> Vec<kindle::TileSlot> {
    let mut filtered: Vec<kindle::TileSlot> = raw_slots
        .into_iter()
        .filter(|s| !matches!(s.id.as_str(), "projector_on" | "tencent_video"))
        .filter(|s| !ha_configured || s.entity_id.is_some())
        .collect();

    let has_cinema_targets = !ha_configured
        || filtered
            .iter()
            .any(|s| matches!(s.id.as_str(), "light" | "curtain_close"));

    if has_cinema_targets {
        filtered.insert(
            0,
            kindle::TileSlot {
                id: "cinema_mode".into(),
                title: "观影模式".into(),
                status_text: "关灯拉帘".into(),
                active: false,
                momentary: true,
                placeholder: !ha_configured,
                clickable: true,
                entity_id: None,
            },
        );
    }
    filtered
}

/// Normalize a raw rating string (e.g., `"US-PG-13"`, `"HK-IIB"`, `"FSK 16"`, `" TV-MA "`)
/// by trimming whitespace, uppercasing, and stripping common country/board prefixes.
fn normalize_rating(raw: &str) -> String {
    let mut s = raw.trim().to_ascii_uppercase();
    for prefix in [
        "US-", "USA-", "MPAA-", "GB-", "UK-", "BBFC-", "HK-", "TW-", "CN-", "JP-", "KR-", "DE-",
        "FSK-", "FSK ", "AU-", "ACB-", "CA-", "FR-", "SG-", "NZ-", "CAT-", "CAT ", "CLASS ",
    ] {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest.trim().to_string();
        }
    }
    s = s.replace(' ', "-");
    while s.contains("--") {
        s = s.replace("--", "-");
    }
    s
}

/// Classify a normalized rating into a safe `RatingTier`, or `None` if blocked/unknown.
pub fn classify_safe_rating(raw: &str) -> Option<RatingTier> {
    let norm = normalize_rating(raw);
    if norm.is_empty() {
        return None;
    }

    // Explicit hard-block list for mature / adult / R-rated ratings across major boards.
    const BLOCKED: &[&str] = &[
        "R",
        "NC-17",
        "NC17",
        "TV-MA",
        "TVMA",
        "X",
        "XX",
        "XXX",
        "AO",
        "M",
        "MA",
        "MA15+",
        "MA-15+",
        "R15",
        "R-15",
        "R15+",
        "R-15+",
        "R18",
        "R-18",
        "R18+",
        "R-18+",
        "R21",
        "R-21",
        "M18",
        "NC16",
        "III",
        "IIB",
        "15",
        "15+",
        "15A",
        "16",
        "16+",
        "17",
        "17+",
        "18",
        "18+",
        "18A",
        "C18",
        "VM18",
        "T18",
        "PG15",
        "PG-15",
        "UNRATED",
        "NOT-RATED",
        "NR",
        "ADULT",
        "EROTIC",
        "RESTRICTED",
        "限制级",
        "辅15",
        "辅导15",
        "辅导十五",
        "三级",
    ];
    if BLOCKED.contains(&norm.as_str()) {
        return None;
    }

    // Tier 0: General / All ages
    const TIER_G: &[&str] = &[
        "G",
        "TV-Y",
        "TVY",
        "TV-Y7",
        "TVY7",
        "TV-Y7-FV",
        "TV-G",
        "TVG",
        "U",
        "UC",
        "AL",
        "ALL",
        "0",
        "0+",
        "6",
        "6+",
        "7",
        "7+",
        "I",
        "普遍级",
        "普",
        "全年龄",
        "APPROVED",
        "PASSED",
    ];
    if TIER_G.contains(&norm.as_str()) {
        return Some(RatingTier::General);
    }

    // Tier 1: Parental Guidance (PG)
    const TIER_PG: &[&str] = &[
        "PG",
        "TV-PG",
        "TVPG",
        "8",
        "8+",
        "9",
        "9+",
        "10",
        "10+",
        "IIA",
        "保护级",
        "护",
    ];
    if TIER_PG.contains(&norm.as_str()) {
        return Some(RatingTier::ParentalGuidance);
    }

    // Tier 2: Teen (PG-13 / TV-14 / 12+, strictly below R / TV-MA)
    const TIER_TEEN: &[&str] = &[
        "PG-13",
        "PG13",
        "PG-12",
        "PG12",
        "TV-14",
        "TV14",
        "12",
        "12A",
        "12+",
        "13",
        "13+",
        "14",
        "14+",
        "辅12",
        "辅导12",
        "辅导十二",
    ];
    if TIER_TEEN.contains(&norm.as_str()) {
        return Some(RatingTier::Teen);
    }

    // Fail-closed for any unknown rating string.
    None
}

fn has_blocked_keyword(item: &Value) -> bool {
    const BLOCKED_TAGS: &[&str] = &[
        "adult",
        "erotica",
        "erotic",
        "hentai",
        "porn",
        "nsfw",
        "horror",
        "slasher",
        "gore",
        "r18",
        "18+",
        "nc-17",
        "tv-ma",
        "r级",
        "限制级",
        "成人",
        "伦理",
        "情色",
        "三级",
        "恐怖",
        "血腥",
    ];
    for field in ["Genres", "Tags"] {
        if let Some(arr) = item[field].as_array() {
            for entry in arr {
                if let Some(s) = entry.as_str() {
                    let lower = s.trim().to_ascii_lowercase();
                    if BLOCKED_TAGS
                        .iter()
                        .any(|bad| lower == *bad || lower.contains(bad))
                    {
                        return true;
                    }
                }
            }
        }
    }
    false
}

/// Evaluates whether a Jellyfin item JSON object is family-safe under `policy`.
/// Returns `Some(display_rating)` when safe, or `None` when blocked.
pub fn check_family_safe(item: &Value, policy: RatingPolicy) -> Option<String> {
    if has_blocked_keyword(item) {
        return None;
    }
    let custom = item["CustomRating"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let official = item["OfficialRating"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let effective = custom.or(official);

    match effective {
        Some(raw) => {
            let tier = classify_safe_rating(raw)?;
            if tier <= policy.max_tier {
                Some(raw.to_string())
            } else {
                None
            }
        }
        None => {
            if policy.allow_unrated {
                Some(String::new())
            } else {
                None
            }
        }
    }
}

fn jellyfin_client(timeout_secs: u64) -> Result<Client> {
    Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(timeout_secs))
        .build()
        .context("创建 Jellyfin HTTP 客户端失败")
}

fn auth_header(api_key: &str) -> String {
    format!("MediaBrowser Token=\"{api_key}\"")
}

async fn resolve_jellyfin_user_id(
    client: &Client,
    jf: &jellyfin::Settings,
    user_hint: Option<&str>,
) -> Option<String> {
    let resp = client
        .get(format!("{}/Users", jf.url))
        .header("Authorization", auth_header(&jf.api_key))
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let users: Vec<Value> = resp.json().await.ok()?;
    if let Some(hint) = user_hint {
        let lower = hint.to_ascii_lowercase();
        if let Some(u) = users.iter().find(|u| {
            u["Name"]
                .as_str()
                .map(|n| n.to_ascii_lowercase() == lower)
                .unwrap_or(false)
                || u["Id"].as_str() == Some(hint)
        }) {
            return u["Id"].as_str().map(str::to_string);
        }
    }
    users
        .first()
        .and_then(|u| u["Id"].as_str())
        .map(str::to_string)
}

fn parse_cinema_item(item: &Value, policy: RatingPolicy) -> Option<CinemaItem> {
    let kind = item["Type"].as_str().unwrap_or("Video").to_string();
    // Only show top-level Movies, Series, and Videos (never individual Episodes, which
    // duplicate their parent Series and lack Series-level ratings/vertical posters).
    if kind == "Episode" {
        return None;
    }
    let rating = check_family_safe(item, policy)?;
    let id = item["Id"].as_str()?.trim().to_string();
    if id.is_empty() {
        return None;
    }
    let name = item["Name"].as_str().unwrap_or("未命名").trim().to_string();
    let year = item["ProductionYear"].as_u64();
    let subtitle = year.map(|y| y.to_string()).unwrap_or_default();

    let resume_ticks = item["UserData"]["PlaybackPositionTicks"]
        .as_u64()
        .unwrap_or(0);
    let runtime_ticks = item["RunTimeTicks"].as_u64().unwrap_or(0);
    let progress_percent = if resume_ticks > 0 && runtime_ticks > 0 {
        ((resume_ticks.saturating_mul(100)) / runtime_ticks).clamp(1, 99) as u8
    } else {
        item["UserData"]["PlayedPercentage"]
            .as_f64()
            .map(|p| p.round().clamp(0.0, 99.0) as u8)
            .unwrap_or(0)
    };

    Some(CinemaItem {
        poster_url: format!("/tv/api/poster/{id}"),
        id,
        title: name,
        subtitle,
        kind,
        rating,
        progress_percent,
        resume_ticks,
    })
}

async fn fetch_safe_cinema_items(
    jf: &jellyfin::Settings,
    user_hint: Option<&str>,
    policy: RatingPolicy,
) -> Result<Vec<CinemaItem>> {
    let client = jellyfin_client(6)?;
    let user_id = resolve_jellyfin_user_id(&client, jf, user_hint).await;
    let fields = "OfficialRating,CustomRating,Genres,Tags,ProductionYear,UserData,RunTimeTicks";

    let mut out: Vec<CinemaItem> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    // 1. Prefer resumable movies/videos (exclude individual Episodes so TV shows are
    // represented solely by their Series card without duplicates).
    if let Some(uid) = &user_id {
        let resume_url = format!(
            "{}/Users/{uid}/Items/Resume?Recursive=true&IncludeItemTypes=Movie,Video&Limit=12&Fields={fields}",
            jf.url
        );
        if let Ok(resp) = client
            .get(&resume_url)
            .header("Authorization", auth_header(&jf.api_key))
            .send()
            .await
            && resp.status().is_success()
            && let Ok(body) = resp.json::<Value>().await
            && let Some(items) = body["Items"].as_array()
        {
            for raw in items {
                if out.len() >= MAX_CINEMA_ITEMS {
                    break;
                }
                if let Some(parsed) = parse_cinema_item(raw, policy)
                    && seen.insert(parsed.id.clone())
                {
                    out.push(parsed);
                }
            }
        }
    }

    // 2. Fill remaining slots with most recently ingested library items.
    if out.len() < MAX_CINEMA_ITEMS {
        let list_url = if let Some(uid) = &user_id {
            format!(
                "{}/Users/{uid}/Items?Recursive=true&IncludeItemTypes=Movie,Series,Video&SortBy=DateCreated&SortOrder=Descending&Limit={JELLYFIN_OVERFETCH_LIMIT}&Fields={fields}",
                jf.url
            )
        } else {
            format!(
                "{}/Items?Recursive=true&IncludeItemTypes=Movie,Series,Video&SortBy=DateCreated&SortOrder=Descending&Limit={JELLYFIN_OVERFETCH_LIMIT}&Fields={fields}",
                jf.url
            )
        };
        let resp = client
            .get(&list_url)
            .header("Authorization", auth_header(&jf.api_key))
            .send()
            .await
            .context("连接 Jellyfin 查询媒体库失败")?;
        let status = resp.status();
        if !status.is_success() {
            bail!("Jellyfin 返回 HTTP {status}");
        }
        let body: Value = resp.json().await.context("解析 Jellyfin 媒体列表失败")?;
        if let Some(items) = body["Items"].as_array() {
            for raw in items {
                if out.len() >= MAX_CINEMA_ITEMS {
                    break;
                }
                if let Some(parsed) = parse_cinema_item(raw, policy)
                    && seen.insert(parsed.id.clone())
                {
                    out.push(parsed);
                }
            }
        }
    }

    Ok(out)
}

async fn play_on_jellyfin_tv(
    jf: &jellyfin::Settings,
    item_id: &str,
    resume_ticks: u64,
) -> Result<String> {
    let client = jellyfin_client(4)?;
    // Poll up to ~6 seconds for Jellyfin Android TV to launch and register its session.
    for attempt in 0..15 {
        if let Ok(resp) = client
            .get(format!("{}/Sessions", jf.url))
            .header("Authorization", auth_header(&jf.api_key))
            .send()
            .await
            && resp.status().is_success()
            && let Ok(sessions) = resp.json::<Vec<Value>>().await
        {
            let target = sessions
                .iter()
                .filter(|s| s["SupportsRemoteControl"].as_bool().unwrap_or(false))
                .max_by_key(|s| {
                    let client_name = s["Client"].as_str().unwrap_or("").to_ascii_lowercase();
                    let device_name = s["DeviceName"].as_str().unwrap_or("").to_ascii_lowercase();
                    let mut score = 0i32;
                    if client_name.contains("android tv") || client_name.contains("androidtv") {
                        score += 100;
                    }
                    if device_name.contains("xgimi")
                        || device_name.contains("z6x")
                        || device_name.contains("projector")
                    {
                        score += 50;
                    }
                    score
                });

            if let Some(sess) = target
                && let Some(sid) = sess["Id"].as_str()
            {
                let mut url = format!(
                    "{}/Sessions/{sid}/Playing?playCommand=PlayNow&itemIds={item_id}",
                    jf.url
                );
                if resume_ticks > 0 {
                    url.push_str(&format!("&startPositionTicks={resume_ticks}"));
                }
                let play_resp = client
                    .post(&url)
                    .header("Authorization", auth_header(&jf.api_key))
                    .send()
                    .await
                    .context("发送 Jellyfin PlayNow 失败")?;
                if play_resp.status().is_success() {
                    let dev = sess["DeviceName"].as_str().unwrap_or("Jellyfin TV");
                    return Ok(format!("已通知 {dev} 开始播放"));
                }
            }
        }
        if attempt < 14 {
            tokio::time::sleep(Duration::from_millis(400)).await;
        }
    }
    bail!("未检测到在线的 Jellyfin Android TV 会话，已打开 Jellyfin 主页")
}

async fn api_home(State(state): State<Arc<TvState>>) -> impl IntoResponse {
    let snap = state.snapshot(false, false).await;
    ([(header::CACHE_CONTROL, "no-store")], Json(snap))
}

async fn api_refresh(State(state): State<Arc<TvState>>) -> impl IntoResponse {
    let snap = state.snapshot(true, true).await;
    ([(header::CACHE_CONTROL, "no-store")], Json(snap))
}

async fn api_action(
    State(state): State<Arc<TvState>>,
    Json(req): Json<ActionRequest>,
) -> impl IntoResponse {
    let res = if req.id == "cinema_mode" {
        state.kindle.execute_cinema_mode().await
    } else {
        state.kindle.execute_action_for_tv(&req.id).await
    };
    // Force-refresh HA immediately after action, keep cached cinema list for speed.
    let snap = state.snapshot(true, false).await;
    match res {
        Ok(message) => (
            [(header::CACHE_CONTROL, "no-store")],
            Json(ActionResponse {
                ok: true,
                message,
                state: snap,
            }),
        ),
        Err(err) => (
            [(header::CACHE_CONTROL, "no-store")],
            Json(ActionResponse {
                ok: false,
                message: err.to_string(),
                state: snap,
            }),
        ),
    }
}

async fn api_play(
    State(state): State<Arc<TvState>>,
    Json(req): Json<PlayRequest>,
) -> impl IntoResponse {
    let item_id = req.item_id.trim();
    if item_id.is_empty()
        || !item_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(PlayResponse {
                ok: false,
                message: "无效的影片 ID".into(),
            }),
        );
    }
    if !state.is_approved_item(item_id) {
        return (
            StatusCode::FORBIDDEN,
            Json(PlayResponse {
                ok: false,
                message: "该影片未在分级白名单内，已拦截".into(),
            }),
        );
    }
    let Some(jf) = state.jellyfin.as_ref().filter(|j| !j.api_key.is_empty()) else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(PlayResponse {
                ok: false,
                message: "未配置 Jellyfin 服务".into(),
            }),
        );
    };
    match play_on_jellyfin_tv(jf, item_id, req.resume_ticks).await {
        Ok(message) => (StatusCode::OK, Json(PlayResponse { ok: true, message })),
        Err(err) => (
            StatusCode::OK,
            Json(PlayResponse {
                ok: false,
                message: err.to_string(),
            }),
        ),
    }
}

async fn api_poster(
    State(state): State<Arc<TvState>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if id.is_empty()
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return (StatusCode::BAD_REQUEST, Vec::new()).into_response();
    }
    if !state.is_approved_item(&id) {
        return (StatusCode::FORBIDDEN, Vec::new()).into_response();
    }
    let Some(jf) = state.jellyfin.as_ref() else {
        return (StatusCode::NOT_FOUND, Vec::new()).into_response();
    };
    let Ok(client) = jellyfin_client(6) else {
        return (StatusCode::INTERNAL_SERVER_ERROR, Vec::new()).into_response();
    };
    let url = format!(
        "{}/Items/{id}/Images/Primary?fillWidth=200&fillHeight=300&quality=72&format=Webp",
        jf.url
    );
    let mut req = client.get(&url);
    if !jf.api_key.is_empty() {
        req = req.header("Authorization", auth_header(&jf.api_key));
    }
    match req.send().await {
        Ok(resp) if resp.status().is_success() => {
            let ct = resp
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("image/webp")
                .to_string();
            match resp.bytes().await {
                Ok(bytes) => (
                    [
                        (header::CONTENT_TYPE, ct),
                        (header::CACHE_CONTROL, "public, max-age=86400".to_string()),
                    ],
                    bytes.to_vec(),
                )
                    .into_response(),
                Err(_) => (StatusCode::BAD_GATEWAY, Vec::new()).into_response(),
            }
        }
        _ => (StatusCode::NOT_FOUND, Vec::new()).into_response(),
    }
}

async fn api_wallpaper(State(state): State<Arc<TvState>>) -> impl IntoResponse {
    {
        let guard = state.wallpaper_cache.lock().await;
        if let Some(cached) = guard.as_ref()
            && cached.fetched_at.elapsed() < WALLPAPER_CACHE_TTL
        {
            return (
                [
                    (header::CONTENT_TYPE, cached.content_type.clone()),
                    (header::CACHE_CONTROL, "public, max-age=1800".to_string()),
                ],
                cached.bytes.clone(),
            )
                .into_response();
        }
    }
    let client = match Client::builder().timeout(Duration::from_secs(10)).build() {
        Ok(c) => c,
        Err(_) => return (StatusCode::INTERNAL_SERVER_ERROR, Vec::new()).into_response(),
    };
    match client.get(BING_WALLPAPER_URL).send().await {
        Ok(resp) if resp.status().is_success() => {
            let ct = resp
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("image/webp")
                .to_string();
            if let Ok(bytes) = resp.bytes().await
                && !bytes.is_empty()
            {
                let vec = bytes.to_vec();
                let mut guard = state.wallpaper_cache.lock().await;
                *guard = Some(CachedWallpaper {
                    fetched_at: Instant::now(),
                    content_type: ct.clone(),
                    bytes: vec.clone(),
                });
                return (
                    [
                        (header::CONTENT_TYPE, ct),
                        (header::CACHE_CONTROL, "public, max-age=1800".to_string()),
                    ],
                    vec,
                )
                    .into_response();
            }
            (StatusCode::BAD_GATEWAY, Vec::new()).into_response()
        }
        _ => (StatusCode::BAD_GATEWAY, Vec::new()).into_response(),
    }
}

pub fn router(state: Arc<TvState>) -> Router {
    Router::new()
        .route("/tv/api/home", get(api_home))
        .route("/tv/api/refresh", post(api_refresh))
        .route("/tv/api/action", post(api_action))
        .route("/tv/api/play", post(api_play))
        .route("/tv/api/poster/{id}", get(api_poster))
        .route("/tv/api/wallpaper", get(api_wallpaper))
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_r_and_mature_ratings_across_boards() {
        for bad in [
            "R",
            "r",
            "US-R",
            "NC-17",
            "TV-MA",
            "18+",
            "18",
            "16+",
            "15",
            "R-15",
            "R18+",
            "HK-III",
            "IIB",
            "FSK-18",
            "FSK 16",
            "BBFC-15",
            "BBFC-18",
            "M",
            "MA15+",
            "Unrated",
            "Not Rated",
            "NR",
            "限制级",
            "三级",
            "辅15",
            "UNKNOWN-RATING",
            "",
        ] {
            assert_eq!(
                classify_safe_rating(bad),
                None,
                "expected rating {bad:?} to be blocked"
            );
        }
    }

    #[test]
    fn classifies_family_safe_ratings_into_tiers() {
        assert_eq!(classify_safe_rating("G"), Some(RatingTier::General));
        assert_eq!(classify_safe_rating("TV-Y7"), Some(RatingTier::General));
        assert_eq!(classify_safe_rating("TV-G"), Some(RatingTier::General));
        assert_eq!(classify_safe_rating("普遍级"), Some(RatingTier::General));
        assert_eq!(
            classify_safe_rating("PG"),
            Some(RatingTier::ParentalGuidance)
        );
        assert_eq!(
            classify_safe_rating("TV-PG"),
            Some(RatingTier::ParentalGuidance)
        );
        assert_eq!(
            classify_safe_rating("保护级"),
            Some(RatingTier::ParentalGuidance)
        );
        assert_eq!(classify_safe_rating("PG-13"), Some(RatingTier::Teen));
        assert_eq!(classify_safe_rating("US-PG-13"), Some(RatingTier::Teen));
        assert_eq!(classify_safe_rating("TV-14"), Some(RatingTier::Teen));
        assert_eq!(classify_safe_rating("12A"), Some(RatingTier::Teen));
    }

    #[test]
    fn check_family_safe_enforces_max_tier_unrated_and_tags() {
        let strict_pg13 = RatingPolicy {
            max_tier: RatingTier::Teen,
            allow_unrated: false,
        };
        let strict_pg = RatingPolicy {
            max_tier: RatingTier::ParentalGuidance,
            allow_unrated: false,
        };

        let pg_movie = json!({"Name": "Totoro", "OfficialRating": "PG", "Genres": ["Animation"]});
        let pg13_movie = json!({"Name": "Dune", "OfficialRating": "PG-13", "Genres": ["Sci-Fi"]});
        let r_movie = json!({"Name": "Deadpool", "OfficialRating": "R", "Genres": ["Action"]});
        let unrated = json!({"Name": "Mystery", "Genres": ["Drama"]});
        let custom_override = json!({
            "Name": "Override",
            "OfficialRating": "PG",
            "CustomRating": "R"
        });
        let bad_tag = json!({
            "Name": "Tagged",
            "OfficialRating": "PG",
            "Tags": ["18+"]
        });
        let horror_pg = json!({
            "Name": "Scary",
            "OfficialRating": "PG",
            "Genres": ["Horror"]
        });

        assert_eq!(check_family_safe(&pg_movie, strict_pg13), Some("PG".into()));
        assert_eq!(
            check_family_safe(&pg13_movie, strict_pg13),
            Some("PG-13".into())
        );
        assert_eq!(check_family_safe(&pg13_movie, strict_pg), None);
        assert_eq!(check_family_safe(&r_movie, strict_pg13), None);
        assert_eq!(check_family_safe(&unrated, strict_pg13), None);
        assert_eq!(check_family_safe(&custom_override, strict_pg13), None);
        assert_eq!(check_family_safe(&bad_tag, strict_pg13), None);
        assert_eq!(check_family_safe(&horror_pg, strict_pg), None);

        let relaxed_unrated = RatingPolicy {
            max_tier: RatingTier::Teen,
            allow_unrated: true,
        };
        assert_eq!(
            check_family_safe(&unrated, relaxed_unrated),
            Some(String::new())
        );
        assert_eq!(check_family_safe(&r_movie, relaxed_unrated), None);
        let explicit_unrated = json!({"Name": "UnratedCut", "OfficialRating": "Unrated"});
        assert_eq!(check_family_safe(&explicit_unrated, relaxed_unrated), None);
        let tv14_show = json!({"Name": "Drama", "OfficialRating": "TV-14", "Genres": ["Drama"]});
        assert_eq!(
            check_family_safe(&tv14_show, relaxed_unrated),
            Some("TV-14".into())
        );
    }

    #[test]
    fn parse_cinema_item_skips_episodes_and_keeps_series_and_movies() {
        let policy = RatingPolicy {
            max_tier: RatingTier::Teen,
            allow_unrated: true,
        };
        let episode = json!({
            "Id": "ep-1",
            "Type": "Episode",
            "Name": "Filmed Before a Live Studio Audience",
            "SeriesName": "WandaVision",
            "ParentIndexNumber": 1,
            "IndexNumber": 1
        });
        let series = json!({
            "Id": "ser-1",
            "Type": "Series",
            "Name": "WandaVision",
            "ProductionYear": 2021,
            "OfficialRating": "TV-14"
        });
        let movie = json!({
            "Id": "mov-1",
            "Type": "Movie",
            "Name": "Black Widow",
            "ProductionYear": 2021,
            "OfficialRating": "PG-13"
        });

        assert_eq!(parse_cinema_item(&episode, policy), None);
        let parsed_series = parse_cinema_item(&series, policy).expect("series should pass");
        assert_eq!(parsed_series.title, "WandaVision");
        assert_eq!(parsed_series.subtitle, "2021");
        assert_eq!(parsed_series.kind, "Series");
        let parsed_movie = parse_cinema_item(&movie, policy).expect("movie should pass");
        assert_eq!(parsed_movie.title, "Black Widow");
        assert_eq!(parsed_movie.kind, "Movie");
    }

    #[test]
    fn tv_slots_prepend_cinema_mode_and_drop_projector_self_slots() {
        let slots = vec![
            kindle::TileSlot {
                id: "light".into(),
                title: "灯光".into(),
                status_text: "已开启".into(),
                active: true,
                momentary: false,
                placeholder: false,
                clickable: true,
                entity_id: Some("light.living".into()),
            },
            kindle::TileSlot {
                id: "projector_on".into(),
                title: "投影仪".into(),
                status_text: "已开机".into(),
                active: true,
                momentary: false,
                placeholder: false,
                clickable: true,
                entity_id: Some("media_player.xgimi".into()),
            },
            kindle::TileSlot {
                id: "tencent_video".into(),
                title: "腾讯视频".into(),
                status_text: "".into(),
                active: false,
                momentary: true,
                placeholder: false,
                clickable: true,
                entity_id: Some("media_player.xgimi".into()),
            },
            kindle::TileSlot {
                id: "curtain_close".into(),
                title: "关窗帘".into(),
                status_text: "".into(),
                active: false,
                momentary: true,
                placeholder: false,
                clickable: true,
                entity_id: Some("cover.living".into()),
            },
        ];

        let out = build_tv_slots(slots, true);
        let ids: Vec<&str> = out.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, vec!["cinema_mode", "light", "curtain_close"]);
    }
}
