//! E-ink friendly Home Assistant landscape dashboard server for Kindle.
//!
//! Designed for maximum E-Ink screen longevity (no minute clock, strict field-level DOM diff,
//! zero CSS transitions/animations, low-frequency polling with overnight quiet hours) and
//! full compatibility with older Kindle WebKit/Mesquite browsers (table layout + ES5 JS).

use crate::home_assistant;
use anyhow::Result;
use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::{StatusCode, header},
    response::{Html, IntoResponse},
    routing::{get, post},
};
use chrono::{Datelike, Timelike};
use md5::{Digest, Md5};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, UNIX_EPOCH},
};

const WEATHER_URL: &str = "https://api.open-meteo.com/v1/forecast";
const BING_HP_URL: &str = "https://cn.bing.com/HPImageArchive.aspx?format=js&idx=0&n=1&mkt=zh-CN";
const KINDLE_WALLPAPER_W: u32 = 1072;
const KINDLE_WALLPAPER_H: u32 = 1448;
const BING_CHECK_TTL: Duration = Duration::from_secs(6 * 60 * 60);
const WEATHER_CACHE_TTL: Duration = Duration::from_secs(60 * 60);
const SLOGAN_CACHE_TTL: Duration = Duration::from_secs(60 * 60);
const CALENDAR_CACHE_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const POLL_INTERVAL_SECS: u64 = 15 * 60; // 15 minutes short-poll, diff-only updates
const QUIET_END_HOUR: u32 = 8; // Overnight quiet hours: 00:00-08:00 Beijing time
const UI_VERSION: u32 = 21;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WeatherSnapshot {
    pub city: String,
    pub temp_text: String,
    pub condition: String,
    pub range_text: String,
    pub detail_text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TileSlot {
    pub id: String,
    pub title: String,
    pub status_text: String,
    pub active: bool,
    pub momentary: bool,
    pub placeholder: bool,
    pub clickable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entity_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct SensorRow {
    pub label: String,
    pub value: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DownloadRow {
    pub title: String,
    pub progress: String,
    pub size_text: String,
    pub percent: u8,
    pub speed: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct DashboardState {
    pub version: u64,
    pub ui_version: u32,
    pub date_main: String,
    pub date_sub: String,
    pub date_note: String,
    pub poll_interval_secs: u64,
    pub next_poll_secs: u64,
    pub ha_configured: bool,
    pub ha_status_text: String,
    pub weather: WeatherSnapshot,
    pub env_rows: Vec<SensorRow>,
    pub indoor_note: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub downloads: Vec<DownloadRow>,
    pub slogan: String,
    pub wallpaper_version: String,
    pub slots: Vec<TileSlot>,
}

#[derive(Deserialize)]
struct ActionRequest {
    id: String,
}

#[derive(Serialize)]
struct ActionResponse {
    ok: bool,
    message: String,
    state: DashboardState,
}

struct CachedWeather {
    fetched_at: Instant,
    snapshot: WeatherSnapshot,
}

struct CachedSlogan {
    fetched_at: Instant,
    text: String,
}

struct CachedCalendar {
    fetched_at: Instant,
    data: Value,
}

#[derive(Debug, Clone, Default)]
struct EntityOverrides {
    light: Option<String>,
    lamp_mode: Option<String>,
    curtain: Option<String>,
    camera: Option<String>,
    projector: Option<String>,
    tencent: Option<String>,
    purifier: Option<String>,
    fan: Option<String>,
    temp: Option<String>,
    humidity: Option<String>,
    pm25: Option<String>,
}

impl EntityOverrides {
    fn load() -> Self {
        let env_path = std::env::var("MR_LI_ENV").unwrap_or_else(|_| ".env".into());
        let values: HashMap<String, String> = if std::path::Path::new(&env_path).exists() {
            dotenvy::from_path_iter(&env_path)
                .ok()
                .map(|iter| iter.flatten().collect())
                .unwrap_or_default()
        } else {
            HashMap::new()
        };
        let get_opt = |key: &str| -> Option<String> {
            std::env::var(key)
                .ok()
                .or_else(|| values.get(key).cloned())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        };
        Self {
            light: get_opt("MR_LI_KINDLE_LIGHT_ENTITY")
                .or_else(|| get_opt("MR_LI_DESK_LAMP_ENTITY")),
            lamp_mode: get_opt("MR_LI_KINDLE_LAMP_MODE_ENTITY"),
            curtain: get_opt("MR_LI_KINDLE_CURTAIN_ENTITY"),
            camera: get_opt("MR_LI_KINDLE_CAMERA_ENTITY")
                .or_else(|| get_opt("MR_LI_CAMERA_SWITCH_ENTITY")),
            projector: get_opt("MR_LI_KINDLE_PROJECTOR_ENTITY"),
            tencent: get_opt("MR_LI_KINDLE_TENCENT_ENTITY"),
            purifier: get_opt("MR_LI_KINDLE_PURIFIER_ENTITY"),
            fan: get_opt("MR_LI_KINDLE_FAN_ENTITY"),
            temp: get_opt("MR_LI_KINDLE_TEMP_ENTITY"),
            humidity: get_opt("MR_LI_KINDLE_HUMIDITY_ENTITY"),
            pm25: get_opt("MR_LI_KINDLE_PM25_ENTITY"),
        }
    }
}

pub struct KindleState {
    ha: Option<home_assistant::Settings>,
    overrides: EntityOverrides,
    slots: Mutex<Vec<TileSlot>>,
    weather: tokio::sync::Mutex<Option<CachedWeather>>,
    slogan: tokio::sync::Mutex<Option<CachedSlogan>>,
    calendar: tokio::sync::Mutex<Option<CachedCalendar>>,
    wallpapers_dir: PathBuf,
    bing_cache: tokio::sync::Mutex<Option<(Instant, String)>>,
    city: String,
    lat: Option<String>,
    lon: Option<String>,
    slogan_url: Option<String>,
    calendar_url: Option<String>,
    custom_title: Option<String>,
    version: AtomicU64,
    change_notify: tokio::sync::Notify,
    content_cache: Mutex<Option<String>>,
}

impl KindleState {
    #[allow(dead_code)]
    pub fn new(ha: Option<home_assistant::Settings>) -> Self {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        Self::new_with_profile(ha, crate::profile::Profile::load(&cwd))
    }

    pub fn new_with_profile(
        ha: Option<home_assistant::Settings>,
        profile: crate::profile::Profile,
    ) -> Self {
        let resolved = profile.resolved_location();
        let city = std::env::var("MR_LI_KINDLE_CITY")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or(resolved.city)
            .unwrap_or_default();
        let lat = std::env::var("MR_LI_KINDLE_LAT")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| resolved.latitude.map(|v| v.to_string()));
        let lon = std::env::var("MR_LI_KINDLE_LON")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| resolved.longitude.map(|v| v.to_string()));
        let slogan_url = profile.slogan_url().map(str::to_owned);
        let calendar_url = profile.calendar_url().map(str::to_owned);
        let custom_title = profile.assistant_name().map(str::to_owned);
        let wallpapers_dir = std::env::var("MR_LI_KINDLE_WALLPAPERS_DIR")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(".data/kindle/wallpapers"));
        Self {
            ha,
            overrides: EntityOverrides::load(),
            slots: Mutex::new(default_placeholder_slots()),
            weather: tokio::sync::Mutex::new(None),
            slogan: tokio::sync::Mutex::new(None),
            calendar: tokio::sync::Mutex::new(None),
            wallpapers_dir,
            bing_cache: tokio::sync::Mutex::new(None),
            city,
            lat,
            lon,
            slogan_url,
            calendar_url,
            custom_title,
            version: AtomicU64::new(0),
            change_notify: tokio::sync::Notify::new(),
            content_cache: Mutex::new(None),
        }
    }

    async fn current_weather(&self, force: bool) -> WeatherSnapshot {
        {
            let guard = self.weather.lock().await;
            if !force
                && let Some(cached) = guard.as_ref()
                && cached.fetched_at.elapsed() < WEATHER_CACHE_TTL
            {
                return cached.snapshot.clone();
            }
        }
        let (Some(lat), Some(lon)) = (self.lat.as_deref(), self.lon.as_deref()) else {
            return WeatherSnapshot {
                city: if self.city.is_empty() {
                    "未配置城市".into()
                } else {
                    self.city.clone()
                },
                temp_text: "--°".into(),
                condition: "未配置位置".into(),
                range_text: "高 --° / 低 --°".into(),
                detail_text: "请在 profile.json 配置城市或经纬度".into(),
            };
        };
        let fetched = fetch_open_meteo(&self.city, lat, lon).await;
        let mut guard = self.weather.lock().await;
        match fetched {
            Ok(snap) => {
                *guard = Some(CachedWeather {
                    fetched_at: Instant::now(),
                    snapshot: snap.clone(),
                });
                snap
            }
            Err(err) => {
                tracing::warn!(error = %err, "Kindle 天气获取失败，回退缓存或占位");
                if let Some(cached) = guard.as_ref() {
                    cached.snapshot.clone()
                } else {
                    WeatherSnapshot {
                        city: self.city.clone(),
                        temp_text: "--°".into(),
                        condition: "暂未获取".into(),
                        range_text: "高 --° / 低 --°".into(),
                        detail_text: "点击右下角可重试".into(),
                    }
                }
            }
        }
    }

    pub async fn snapshot_for_tv(&self, force_weather: bool) -> DashboardState {
        let now = crate::news::beijing_now();
        let weekday = match now.weekday() {
            chrono::Weekday::Mon => "星期一",
            chrono::Weekday::Tue => "星期二",
            chrono::Weekday::Wed => "星期三",
            chrono::Weekday::Thu => "星期四",
            chrono::Weekday::Fri => "星期五",
            chrono::Weekday::Sat => "星期六",
            chrono::Weekday::Sun => "星期日",
        };
        let date_main = format!("{}月{}日", now.month(), now.day());
        let date_sub = format!("{}年 · {}", now.year(), weekday);
        let date_note = String::new();
        let weather = self.current_weather(force_weather).await;

        if let Some(ha) = &self.ha {
            match ha.states().await {
                Ok(states) => {
                    let resolved = resolve_ha_dashboard(&states, &self.overrides);
                    if let Ok(mut guard) = self.slots.lock() {
                        *guard = resolved.slots.clone();
                    }
                    return DashboardState {
                        version: self.version.load(Ordering::Relaxed),
                        ui_version: UI_VERSION,
                        date_main,
                        date_sub,
                        date_note,
                        poll_interval_secs: POLL_INTERVAL_SECS,
                        next_poll_secs: POLL_INTERVAL_SECS,
                        ha_configured: true,
                        ha_status_text: resolved.status_text,
                        weather,
                        env_rows: resolved.env_rows,
                        indoor_note: resolved.indoor_note,
                        downloads: Vec::new(),
                        slogan: String::new(),
                        wallpaper_version: String::new(),
                        slots: resolved.slots,
                    };
                }
                Err(err) => {
                    tracing::warn!(error = %err, "TV 首页拉取 Home Assistant 状态失败");
                    let slots = self
                        .slots
                        .lock()
                        .map(|g| g.clone())
                        .unwrap_or_else(|_| default_placeholder_slots());
                    return DashboardState {
                        version: self.version.load(Ordering::Relaxed),
                        ui_version: UI_VERSION,
                        date_main,
                        date_sub,
                        date_note,
                        poll_interval_secs: POLL_INTERVAL_SECS,
                        next_poll_secs: POLL_INTERVAL_SECS,
                        ha_configured: true,
                        ha_status_text: "HA 连接异常".into(),
                        weather,
                        env_rows: dash_env_rows(),
                        indoor_note: "等待 HA 恢复连接".into(),
                        downloads: Vec::new(),
                        slogan: String::new(),
                        wallpaper_version: String::new(),
                        slots,
                    };
                }
            }
        }

        let slots = self
            .slots
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|_| default_placeholder_slots());

        DashboardState {
            version: self.version.load(Ordering::Relaxed),
            ui_version: UI_VERSION,
            date_main,
            date_sub,
            date_note,
            poll_interval_secs: POLL_INTERVAL_SECS,
            next_poll_secs: POLL_INTERVAL_SECS,
            ha_configured: false,
            ha_status_text: "占位预览模式".into(),
            weather,
            env_rows: dash_env_rows(),
            indoor_note: "待接入 HA 传感器".into(),
            downloads: Vec::new(),
            slogan: String::new(),
            wallpaper_version: String::new(),
            slots,
        }
    }

    pub async fn execute_action_for_tv(&self, id: &str) -> Result<String> {
        self.execute_action(id).await
    }

    pub async fn execute_cinema_mode(&self) -> Result<String> {
        let Some(ha) = &self.ha else {
            let mut slots = self.slots.lock().unwrap();
            if let Some(s) = slots.iter_mut().find(|s| s.id == "light") {
                s.active = false;
                s.status_text = "已关闭".into();
            }
            return Ok("已开启观影模式（预览：关灯 + 关窗帘）".into());
        };
        let states = ha.states().await?;
        let resolved = resolve_ha_dashboard(&states, &self.overrides);
        let mut actions = Vec::new();

        if let Some(light) = resolved.slots.iter().find(|s| s.id == "light")
            && let Some(eid) = light.entity_id.as_deref()
        {
            let domain = entity_domain(eid);
            if !domain.is_empty() {
                ha.run(
                    "ha_control",
                    json!({"entity_id": eid, "command": format!("{domain}.turn_off")}),
                )
                .await?;
                actions.push("关灯");
            }
        }
        if let Some(curtain) = resolved.slots.iter().find(|s| s.id == "curtain_close")
            && let Some(eid) = curtain.entity_id.as_deref()
            && let Ok((svc, _)) = service_for_slot("curtain_close", eid, false)
        {
            ha.run("ha_control", json!({"entity_id": eid, "command": svc}))
                .await?;
            actions.push("关窗帘");
        }

        if actions.is_empty() {
            anyhow::bail!("未匹配到灯光或窗帘设备，无法执行观影模式");
        }
        Ok(format!("已开启观影模式（{}）", actions.join(" + ")))
    }

    async fn snapshot(&self, force_weather: bool) -> DashboardState {
        let mut snap = self.snapshot_inner(force_weather).await;
        self.publish(&snap);
        snap.version = self.version.load(Ordering::Relaxed);
        snap
    }

    fn publish(&self, s: &DashboardState) {
        let key = serde_json::json!({
            "ha": s.ha_status_text,
            "weather": s.weather,
            "env": s.env_rows,
            "note": s.indoor_note,
            "date_note": s.date_note,
            "slogan": s.slogan,
            "slots": s.slots,
        })
        .to_string();
        let Ok(mut guard) = self.content_cache.lock() else {
            return;
        };
        if guard.as_deref() != Some(key.as_str()) {
            *guard = Some(key);
            self.version.fetch_add(1, Ordering::Relaxed);
            self.change_notify.notify_waiters();
        }
    }

    async fn current_slogan(&self) -> String {
        let Some(url) = self.slogan_url.as_deref().filter(|s| !s.trim().is_empty()) else {
            return String::new();
        };
        {
            let guard = self.slogan.lock().await;
            if let Some(cached) = guard.as_ref()
                && cached.fetched_at.elapsed() < SLOGAN_CACHE_TTL
            {
                return cached.text.clone();
            }
        }
        let fetched: anyhow::Result<String> = async {
            let client = reqwest::Client::builder()
                .timeout(Duration::from_secs(8))
                .build()?;
            let resp: Value = client
                .get(url)
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            Ok(resp["slogan"].as_str().unwrap_or("").trim().to_string())
        }
        .await;
        let mut guard = self.slogan.lock().await;
        match fetched {
            Ok(text) if !text.is_empty() => {
                *guard = Some(CachedSlogan {
                    fetched_at: Instant::now(),
                    text: text.clone(),
                });
                text
            }
            _ => {
                tracing::warn!("Kindle slogan 获取失败，回退缓存或占位");
                guard.as_ref().map(|c| c.text.clone()).unwrap_or_default()
            }
        }
    }

    async fn current_date_note(&self, year: i32, key: &str) -> String {
        let Some(url) = self
            .calendar_url
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        else {
            return String::new();
        };
        {
            let guard = self.calendar.lock().await;
            if let Some(cached) = guard.as_ref()
                && cached.fetched_at.elapsed() < CALENDAR_CACHE_TTL
                && let Some(note) = date_note_from(&cached.data, key)
            {
                return note;
            }
        }
        let fetched: anyhow::Result<Value> = async {
            let client = reqwest::Client::builder()
                .timeout(Duration::from_secs(8))
                .build()?;
            let resp: Value = client
                .get(format!("{url}?year={year}"))
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            Ok(resp)
        }
        .await;
        let mut guard = self.calendar.lock().await;
        match fetched {
            Ok(data) if data.is_object() => {
                let note = date_note_from(&data, key).unwrap_or_default();
                *guard = Some(CachedCalendar {
                    fetched_at: Instant::now(),
                    data,
                });
                note
            }
            _ => {
                tracing::warn!("Kindle 日历获取失败，回退缓存或占位");
                guard
                    .as_ref()
                    .and_then(|c| date_note_from(&c.data, key))
                    .unwrap_or_default()
            }
        }
    }

    async fn snapshot_inner(&self, force_weather: bool) -> DashboardState {
        let now = crate::news::beijing_now();
        let weekday = match now.weekday() {
            chrono::Weekday::Mon => "星期一",
            chrono::Weekday::Tue => "星期二",
            chrono::Weekday::Wed => "星期三",
            chrono::Weekday::Thu => "星期四",
            chrono::Weekday::Fri => "星期五",
            chrono::Weekday::Sat => "星期六",
            chrono::Weekday::Sun => "星期日",
        };
        let date_main = format!("{}月{}日", now.month(), now.day());
        let date_sub = format!("{}年 · {}", now.year(), weekday);
        let date_key = format!("{:04}-{:02}-{:02}", now.year(), now.month(), now.day());
        let downloads = current_download_rows().await;
        // Keep the standard 15-minute cadence even while downloads are active so Kindle Wi-Fi/E-Ink stay low-power.
        let poll_interval_secs = POLL_INTERVAL_SECS;
        let next_poll_secs =
            next_poll_secs_for(now.hour(), now.minute(), now.second(), poll_interval_secs);
        let date_note = self.current_date_note(now.year(), &date_key).await;
        let weather = self.current_weather(force_weather).await;
        let slogan = self.current_slogan().await;
        self.ensure_bing_daily_wallpaper(force_weather).await;
        let (wallpaper_version, _) = self.list_wallpapers();

        if let Some(ha) = &self.ha {
            match ha.states().await {
                Ok(states) => {
                    let resolved = resolve_ha_dashboard(&states, &self.overrides);
                    if let Ok(mut guard) = self.slots.lock() {
                        *guard = resolved.slots.clone();
                    }
                    return DashboardState {
                        version: self.version.load(Ordering::Relaxed),
                        ui_version: UI_VERSION,
                        date_main,
                        date_sub,
                        date_note: date_note.clone(),
                        poll_interval_secs,
                        next_poll_secs,
                        ha_configured: true,
                        ha_status_text: resolved.status_text,
                        weather,
                        env_rows: resolved.env_rows,
                        indoor_note: resolved.indoor_note,
                        downloads,
                        slogan,
                        wallpaper_version,
                        slots: resolved.slots,
                    };
                }
                Err(err) => {
                    tracing::warn!(error = %err, "Kindle 拉取 Home Assistant 状态失败");
                    let slots = self
                        .slots
                        .lock()
                        .map(|g| g.clone())
                        .unwrap_or_else(|_| default_placeholder_slots());
                    return DashboardState {
                        version: self.version.load(Ordering::Relaxed),
                        ui_version: UI_VERSION,
                        date_main,
                        date_sub,
                        date_note,
                        poll_interval_secs,
                        next_poll_secs,
                        ha_configured: true,
                        ha_status_text: "HA 连接异常".into(),
                        weather,
                        env_rows: dash_env_rows(),
                        indoor_note: "等待 HA 恢复连接".into(),
                        downloads,
                        slogan,
                        wallpaper_version,
                        slots,
                    };
                }
            }
        }

        let slots = self
            .slots
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|_| default_placeholder_slots());

        DashboardState {
            version: self.version.load(Ordering::Relaxed),
            ui_version: UI_VERSION,
            date_main,
            date_sub,
            date_note,
            poll_interval_secs,
            next_poll_secs,
            ha_configured: false,
            ha_status_text: "占位预览模式".into(),
            weather,
            env_rows: dash_env_rows(),
            indoor_note: "待接入 HA 传感器".into(),
            downloads,
            slogan,
            wallpaper_version,
            slots,
        }
    }

    async fn ensure_bing_daily_wallpaper(&self, force: bool) {
        if std::env::var("MR_LI_KINDLE_BING_DAILY")
            .ok()
            .map(|v| {
                matches!(
                    v.trim().to_ascii_lowercase().as_str(),
                    "0" | "false" | "off"
                )
            })
            .unwrap_or(false)
        {
            return;
        }
        {
            let guard = self.bing_cache.lock().await;
            if !force
                && let Some((checked_at, _)) = guard.as_ref()
                && checked_at.elapsed() < BING_CHECK_TTL
            {
                return;
            }
        }

        let last_date = {
            let guard = self.bing_cache.lock().await;
            guard.as_ref().map(|(_, d)| d.clone())
        };
        let out_path = self.wallpapers_dir.join("00_bing_daily.png");
        let fetched = fetch_and_render_bing_wallpaper(last_date.as_deref(), &out_path).await;
        let mut guard = self.bing_cache.lock().await;
        match fetched {
            Ok(date_tag) => {
                *guard = Some((Instant::now(), date_tag));
            }
            Err(err) => {
                tracing::warn!(error = %err, "Kindle Bing 每日壁纸更新失败，继续沿用已有壁纸");
                // Back off re-check for BING_CHECK_TTL unless forced
                if guard.is_none() {
                    *guard = Some((Instant::now(), String::new()));
                } else if let Some((ts, _)) = guard.as_mut() {
                    *ts = Instant::now();
                }
            }
        }
    }

    fn list_wallpapers(&self) -> (String, Vec<(String, PathBuf)>) {
        let mut map: BTreeMap<String, PathBuf> = BTreeMap::new();
        // Built-in curated wallpapers first, then user/dynamic dir overrides or extends
        let dirs = [
            PathBuf::from("hardware/kindle/WebLaunch/screensavers"),
            self.wallpapers_dir.clone(),
        ];
        for dir in dirs {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_file() {
                    continue;
                }
                let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
                    continue;
                };
                if name.starts_with('.') || !name.to_ascii_lowercase().ends_with(".png") {
                    continue;
                }
                map.insert(name.to_string(), path);
            }
        }
        let mut hasher = Md5::new();
        let mut list = Vec::with_capacity(map.len());
        for (name, path) in map {
            let meta = std::fs::metadata(&path).ok();
            let len = meta.as_ref().map(|m| m.len()).unwrap_or(0);
            let mtime = meta
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            hasher.update(format!("{name}:{len}:{mtime}\n").as_bytes());
            list.push((name, path));
        }
        let digest = hasher.finalize();
        let version = format!("{digest:x}");
        (version, list)
    }

    async fn execute_action(&self, id: &str) -> Result<String> {
        let Some(ha) = &self.ha else {
            return self.apply_placeholder_action(id);
        };
        let states = ha.states().await?;
        let resolved = resolve_ha_dashboard(&states, &self.overrides);
        let Some(slot) = resolved.slots.iter().find(|s| s.id == id) else {
            anyhow::bail!("未知设备槽位：{id}");
        };
        let Some(entity_id) = slot.entity_id.as_deref() else {
            let env_hint = match id {
                "light" => "MR_LI_KINDLE_LIGHT_ENTITY",
                "lamp_mode" => "MR_LI_KINDLE_LAMP_MODE_ENTITY",
                "curtain_open" | "curtain_close" => "MR_LI_KINDLE_CURTAIN_ENTITY",
                "camera" => "MR_LI_CAMERA_SWITCH_ENTITY",
                "projector_on" => "MR_LI_KINDLE_PROJECTOR_ENTITY",
                "tencent_video" => "MR_LI_KINDLE_TENCENT_ENTITY",
                "purifier" => "MR_LI_KINDLE_PURIFIER_ENTITY",
                "fan" => "MR_LI_KINDLE_FAN_ENTITY",
                _ => "MR_LI_KINDLE_*_ENTITY",
            };
            anyhow::bail!("未匹配到{}，可在 .env 配置 {}", slot.title, env_hint);
        };

        if id == "tencent_video" {
            let st = find_exact(&states, entity_id);
            if !st.map(is_entity_on).unwrap_or(false) {
                ha.run(
                    "ha_control",
                    json!({"entity_id": entity_id, "command": "media_player.turn_on"}),
                )
                .await?;
                // Projector boot over Bluetooth takes a while; give it up to ~12s
                for _ in 0..12 {
                    tokio::time::sleep(Duration::from_millis(1000)).await;
                    if let Ok(next) = ha.states().await
                        && let Some(s) = find_exact(&next, entity_id)
                        && is_entity_on(s)
                    {
                        break;
                    }
                }
            }
            let source = pick_tencent_source(st);
            ha.run(
                "ha_control",
                json!({
                    "entity_id": entity_id,
                    "command": "media_player.select_source",
                    "data": {"source": source},
                }),
            )
            .await?;
            return Ok("已执行：打开腾讯视频".into());
        }

        let (service, verb) = service_for_slot(id, entity_id, slot.active)?;
        let expected_on = if slot.momentary {
            None
        } else {
            Some(!slot.active)
        };
        ha.run(
            "ha_control",
            json!({
                "entity_id": entity_id,
                "command": service,
            }),
        )
        .await?;

        // Wait briefly for HA state to catch up (MiHome/Wi-Fi devices often lag 0.5-2s)
        if let Some(want_on) = expected_on {
            for _ in 0..8 {
                tokio::time::sleep(Duration::from_millis(300)).await;
                if let Ok(next_states) = ha.states().await
                    && let Some(st) = find_exact(&next_states, entity_id)
                    && is_entity_on(st) == want_on
                {
                    break;
                }
            }
        }
        Ok(format!("{}{}", verb, slot.title))
    }

    fn apply_placeholder_action(&self, id: &str) -> Result<String> {
        let mut slots = self.slots.lock().unwrap();
        match id {
            "light" => {
                if let Some(s) = slots.iter_mut().find(|s| s.id == "light") {
                    s.active = !s.active;
                    s.status_text = if s.active {
                        "已开启".into()
                    } else {
                        "已关闭".into()
                    };
                    return Ok(format!("灯光：{}", s.status_text));
                }
                anyhow::bail!("未找到灯光槽位")
            }
            "curtain_open" => Ok("已执行：开窗帘".into()),
            "curtain_close" => Ok("已执行：关窗帘".into()),
            "camera" => {
                if let Some(s) = slots.iter_mut().find(|s| s.id == "camera") {
                    s.active = !s.active;
                    s.status_text = if s.active {
                        "已开启".into()
                    } else {
                        "已关闭".into()
                    };
                    return Ok(format!("摄像头：{}", s.status_text));
                }
                anyhow::bail!("未找到摄像头槽位")
            }
            "projector_on" => {
                if let Some(s) = slots.iter_mut().find(|s| s.id == "projector_on") {
                    s.active = !s.active;
                    s.status_text = if s.active {
                        "已开机".into()
                    } else {
                        "已关闭".into()
                    };
                    return Ok(format!("投影仪：{}", s.status_text));
                }
                anyhow::bail!("未找到投影仪槽位")
            }
            "lamp_mode" => Ok("已执行：切换台灯模式".into()),
            "tencent_video" => Ok("已执行：打开腾讯视频".into()),
            "purifier" => {
                if let Some(s) = slots.iter_mut().find(|s| s.id == "purifier") {
                    s.active = !s.active;
                    s.status_text = if s.active {
                        "运行中".into()
                    } else {
                        "已关闭".into()
                    };
                    return Ok(format!("空气净化器：{}", s.status_text));
                }
                anyhow::bail!("未找到空气净化器槽位")
            }
            "fan" => {
                if let Some(s) = slots.iter_mut().find(|s| s.id == "fan") {
                    s.active = !s.active;
                    s.status_text = if s.active {
                        "运行中".into()
                    } else {
                        "已关闭".into()
                    };
                    return Ok(format!("电扇：{}", s.status_text));
                }
                anyhow::bail!("未找到电扇槽位")
            }
            _ => Ok("未知设备槽位".into()),
        }
    }
}

struct ResolvedHa {
    status_text: String,
    env_rows: Vec<SensorRow>,
    indoor_note: String,
    slots: Vec<TileSlot>,
}

fn entity_domain(entity_id: &str) -> &str {
    entity_id.split_once('.').map(|(d, _)| d).unwrap_or("")
}

fn entity_friendly(st: &Value) -> &str {
    st["attributes"]["friendly_name"]
        .as_str()
        .unwrap_or_default()
        .trim()
}

fn is_offline(st: &Value) -> bool {
    matches!(
        st["state"].as_str().unwrap_or("unavailable"),
        "unavailable" | ""
    )
}

fn is_available(st: &Value) -> bool {
    !matches!(
        st["state"].as_str().unwrap_or("unavailable"),
        "unavailable" | "unknown" | ""
    )
}

fn is_entity_on(st: &Value) -> bool {
    matches!(
        st["state"].as_str().unwrap_or(""),
        "on" | "open" | "opening" | "playing" | "heat" | "cool" | "auto"
    )
}

fn find_exact<'a>(states: &'a [Value], id: &str) -> Option<&'a Value> {
    states.iter().find(|s| s["entity_id"].as_str() == Some(id))
}

fn find_sensor<'a>(
    states: &'a [Value],
    override_id: Option<&str>,
    device_class: &str,
    keywords: &[&str],
    unit_hints: &[&str],
    prefer: &[&str],
    exclude: &[&str],
) -> Option<&'a Value> {
    if let Some(id) = override_id {
        return find_exact(states, id);
    }
    let mut best: Option<(i32, &'a Value)> = None;
    for st in states {
        let Some(eid) = st["entity_id"].as_str() else {
            continue;
        };
        if !eid.starts_with("sensor.") || !is_available(st) {
            continue;
        }
        let raw_val = st["state"].as_str().unwrap_or("");
        if raw_val.parse::<f64>().is_err() {
            continue;
        }
        let hay = format!("{} {}", eid, entity_friendly(st)).to_lowercase();
        if hay.contains("cpu")
            || hay.contains("battery")
            || hay.contains("outdoor")
            || hay.contains("室外")
            || hay.contains("weather")
            || hay.contains("天气")
        {
            continue;
        }
        if exclude.iter().any(|k| hay.contains(k)) {
            continue;
        }
        let dc = st["attributes"]["device_class"]
            .as_str()
            .unwrap_or("")
            .to_lowercase();
        let unit = st["attributes"]["unit_of_measurement"]
            .as_str()
            .unwrap_or("");
        let mut score = 0;
        if dc == device_class {
            score += 50;
        }
        if keywords.iter().any(|k| hay.contains(k)) {
            score += 30;
        }
        if !unit_hints.is_empty() && unit_hints.iter().any(|u| unit.contains(u)) {
            score += 15;
        }
        if score >= 30 {
            if hay.contains("客厅") || hay.contains("living") {
                score += 12;
            }
            if prefer.iter().any(|k| hay.contains(k)) {
                score += 18;
            }
            if best.map(|(b, _)| score > b).unwrap_or(true) {
                best = Some((score, st));
            }
        }
    }
    best.map(|(_, st)| st)
}

fn sensor_row(st: Option<&Value>, label: &str, decimals: usize, suffix: &str) -> SensorRow {
    let value = st
        .filter(|v| !is_offline(v))
        .and_then(|v| v["state"].as_str().unwrap_or("").parse::<f64>().ok())
        .map(|v| {
            if decimals == 0 {
                format!("{}{suffix}", v.round() as i64)
            } else {
                format!("{v:.1}{suffix}")
            }
        })
        .unwrap_or_else(|| format!("--{suffix}"));
    SensorRow {
        label: label.into(),
        value,
    }
}

fn pm25_grade(v: f64) -> &'static str {
    match v {
        x if x <= 35.0 => "优",
        x if x <= 75.0 => "良",
        x if x <= 115.0 => "轻度",
        x if x <= 150.0 => "中度",
        _ => "重度",
    }
}

fn find_device<'a>(
    states: &'a [Value],
    override_id: Option<&str>,
    domains: &[&str],
    include_keywords: &[&str],
    exclude_keywords: &[&str],
    allow_domain_fallback: bool,
) -> Option<&'a Value> {
    if let Some(id) = override_id {
        return find_exact(states, id);
    }
    let mut best: Option<(i32, &'a Value)> = None;
    for st in states {
        let Some(eid) = st["entity_id"].as_str() else {
            continue;
        };
        let domain = entity_domain(eid);
        if !domains.contains(&domain) {
            continue;
        }
        let hay = format!("{} {}", eid, entity_friendly(st)).to_lowercase();
        if exclude_keywords.iter().any(|k| hay.contains(k)) {
            continue;
        }
        let mut score = 0;
        if include_keywords.iter().any(|k| hay.contains(k)) {
            score += 40;
        } else if allow_domain_fallback && domains.first() == Some(&domain) {
            score += 10;
        } else {
            continue;
        }
        if is_available(st) {
            score += 20;
        }
        if domains.first() == Some(&domain) {
            score += 15;
        }
        if hay.contains("客厅")
            || hay.contains("living")
            || hay.contains("主灯")
            || hay.contains("台灯")
            || hay.contains("开关")
            || hay.contains("_on_")
        {
            score += 8;
        }
        if entity_friendly(st) == "窗帘" || entity_friendly(st) == "台灯" {
            score += 12;
        }
        if best.map(|(b, _)| score > b).unwrap_or(true) {
            best = Some((score, st));
        }
    }
    best.map(|(_, st)| st)
}

fn dash_env_rows() -> Vec<SensorRow> {
    ["温度", "湿度", "净化器", "PM2.5"]
        .iter()
        .map(|l| SensorRow {
            label: (*l).into(),
            value: "--".into(),
        })
        .collect()
}

fn resolve_ha_dashboard(states: &[Value], ov: &EntityOverrides) -> ResolvedHa {
    let temp_st = find_sensor(
        states,
        ov.temp.as_deref(),
        "temperature",
        &["temperature", "temp", "温度"],
        &["°C", "℃"],
        &["温湿度", "thermo", "hygro"],
        &["净化器", "净化", "purifier"],
    );
    let purifier_temp_st = find_sensor(
        states,
        None,
        "temperature",
        &["temperature", "temp", "温度"],
        &["°C", "℃"],
        &["净化器", "净化", "purifier"],
        &["温湿度", "thermo", "hygro"],
    );
    let hum_st = find_sensor(
        states,
        ov.humidity.as_deref(),
        "humidity",
        &["humidity", "湿度"],
        &["%"],
        &["温湿度", "thermo", "hygro"],
        &[],
    );
    let pm25_st = find_sensor(
        states,
        ov.pm25.as_deref(),
        "pm25",
        &["pm25", "pm2_5", "pm2.5", "pm 2.5"],
        &["µg/m³", "ug/m3"],
        &[],
        &[],
    );

    let pm25_row = match pm25_st
        .filter(|v| !is_offline(v))
        .and_then(|v| v["state"].as_str().unwrap_or("").parse::<f64>().ok())
    {
        Some(v) => SensorRow {
            label: "PM2.5".into(),
            value: format!("{} {}", v.round() as i64, pm25_grade(v)),
        },
        None => SensorRow {
            label: "PM2.5".into(),
            value: "--".into(),
        },
    };
    let env_rows = vec![
        sensor_row(temp_st, "温度", 1, "°C"),
        sensor_row(hum_st, "湿度", 0, "%"),
        sensor_row(purifier_temp_st, "净化器", 0, "°C"),
        pm25_row,
    ];
    let sensor_count = [temp_st, hum_st, purifier_temp_st, pm25_st]
        .iter()
        .filter(|s| s.is_some())
        .count();
    let indoor_note = if sensor_count > 0 {
        format!("HA 实时传感 ({sensor_count}/4)")
    } else {
        "未发现室内传感器".into()
    };

    let lamp_mode_st = find_device(
        states,
        ov.lamp_mode.as_deref(),
        &["script", "scene"],
        &["循环模式", "cycle", "effect", "律动"],
        &[],
        false,
    );
    let camera_st = find_device(
        states,
        ov.camera.as_deref(),
        &["switch"],
        &["摄像头", "摄像机", "camera"],
        &["巡航", "指示灯", "indicator", "夜视", "侦测"],
        false,
    );
    let tencent_st = find_device(
        states,
        ov.tencent.as_deref(),
        &["media_player"],
        &["统一控制", "极米投影应用"],
        &["基础遥控", "音箱"],
        false,
    );
    let light_st = find_device(
        states,
        ov.light.as_deref(),
        &["light", "switch"],
        &["灯", "light", "lamp"],
        &["指示灯", "indicator", "backlight", "背光"],
        true,
    );
    let curtain_st = find_device(
        states,
        ov.curtain.as_deref(),
        &["cover", "switch", "button"],
        &["窗帘", "curtain", "blind", "shade"],
        &[],
        true,
    );
    let projector_st = tencent_st.or(find_device(
        states,
        ov.projector.as_deref(),
        &["media_player", "button", "remote", "switch", "script"],
        &[
            "统一控制",
            "极米投影应用",
            "投影开机",
            "投影",
            "极米",
            "xgimi",
            "projector",
        ],
        &["基础遥控", "状态"],
        false,
    ));
    let purifier_st = find_device(
        states,
        ov.purifier.as_deref(),
        &["fan", "switch", "humidifier"],
        &["净化", "purifier", "air_purifier"],
        &["提示音", "alarm", "锁", "lock", "指示灯", "indicator"],
        false,
    );
    let fan_st = find_device(
        states,
        ov.fan.as_deref(),
        &["fan", "switch"],
        &["循环扇", "电扇", "风扇", "fan"],
        &[
            "净化",
            "purifier",
            "排风",
            "exhaust",
            "提示音",
            "alarm",
            "锁",
            "lock",
            "延时",
            "delay",
        ],
        false,
    );

    let toggle_slot = |id: &str, title: &str, on_label: &str, st: Option<&Value>| -> TileSlot {
        let eid = st.and_then(|v| v["entity_id"].as_str()).map(str::to_string);
        let active = st.map(is_entity_on).unwrap_or(false);
        let status_text = match st {
            Some(v) if is_offline(v) => "离线".into(),
            Some(_) if active => on_label.into(),
            Some(_) => "已关闭".into(),
            None => "未绑定".into(),
        };
        TileSlot {
            id: id.into(),
            title: title.into(),
            status_text,
            active,
            momentary: false,
            placeholder: false,
            clickable: true,
            entity_id: eid,
        }
    };

    let momentary_slot = |id: &str, title: &str, st: Option<&Value>| -> TileSlot {
        let eid = st.and_then(|v| v["entity_id"].as_str()).map(str::to_string);
        let status_text = match st {
            Some(v) if is_offline(v) => "离线".into(),
            Some(_) => "".into(),
            None => "未绑定".into(),
        };
        TileSlot {
            id: id.into(),
            title: title.into(),
            status_text,
            active: false,
            momentary: true,
            placeholder: false,
            clickable: true,
            entity_id: eid,
        }
    };

    let mut slots = vec![
        toggle_slot("light", "灯光", "已开启", light_st),
        momentary_slot("lamp_mode", "台灯模式", lamp_mode_st),
        toggle_slot("purifier", "空气净化器", "运行中", purifier_st),
        toggle_slot("projector_on", "投影仪", "已开机", projector_st),
        momentary_slot("tencent_video", "腾讯视频", tencent_st),
        toggle_slot("fan", "电扇", "运行中", fan_st),
        momentary_slot("curtain_open", "开窗帘", curtain_st),
        momentary_slot("curtain_close", "关窗帘", curtain_st),
        toggle_slot("camera", "摄像头", "已开启", camera_st),
    ];

    // Show the lamp's current effect on the mode button
    if let Some(mode_slot) = slots.iter_mut().find(|s| s.id == "lamp_mode")
        && mode_slot.entity_id.is_some()
    {
        mode_slot.status_text = match light_st {
            Some(v) if is_offline(v) => "灯离线".into(),
            Some(v) if is_entity_on(v) => {
                let effect = v["attributes"]["effect"]
                    .as_str()
                    .map(str::trim)
                    .filter(|e| !e.is_empty());
                effect.map(str::to_string).unwrap_or_else(|| "常规".into())
            }
            Some(_) => "灯已关闭".into(),
            None => String::new(),
        };
    }

    let bound = slots.iter().filter(|s| s.entity_id.is_some()).count();
    ResolvedHa {
        status_text: format!("HA 在线 · 已绑定 {bound}/9"),
        env_rows,
        indoor_note,
        slots,
    }
}

fn date_note_from(data: &Value, key: &str) -> Option<String> {
    let rec = data.as_object()?.get(key)?;
    let mut parts: Vec<String> = Vec::new();
    if let Some(gz) = rec["gan_zhi_year"].as_str().filter(|s| !s.is_empty()) {
        parts.push(format!("{gz}年"));
    }
    if let Some(lunar) = rec["lunar"].as_str().filter(|s| !s.is_empty()) {
        parts.push(format!("农历{lunar}"));
    }
    if let Some(term) = rec["term"].as_str().filter(|s| !s.is_empty()) {
        parts.push(term.to_string());
    }
    if let Some(festivals) = rec["festivals"].as_array() {
        let names: Vec<&str> = festivals
            .iter()
            .filter_map(|f| f.as_str())
            .filter(|s| !s.is_empty())
            .collect();
        if !names.is_empty() {
            parts.push(names.join("、"));
        }
    }
    if rec["is_adjusted_workday"].as_bool() == Some(true) {
        parts.push("班".into());
    } else if rec["is_holiday"].as_bool() == Some(true) {
        parts.push("休".into());
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" · "))
    }
}

fn pick_tencent_source(st: Option<&Value>) -> String {
    let wanted = ["云视听极光", "腾讯视频"];
    if let Some(list) = st.and_then(|s| s["attributes"]["source_list"].as_array()) {
        for want in wanted {
            for item in list {
                if let Some(name) = item.as_str()
                    && name.contains(want)
                {
                    return name.to_string();
                }
            }
        }
    }
    "云视听极光".into()
}

fn service_for_slot(
    slot_id: &str,
    entity_id: &str,
    currently_on: bool,
) -> Result<(String, &'static str)> {
    let domain = entity_domain(entity_id);
    if domain.is_empty() {
        anyhow::bail!("无效的实体 ID：{entity_id}");
    }
    match slot_id {
        "curtain_open" => {
            let svc = match domain {
                "cover" => "cover.open_cover".to_string(),
                "button" => "button.press".to_string(),
                d => format!("{d}.turn_on"),
            };
            Ok((svc, "已执行："))
        }
        "curtain_close" => {
            let svc = match domain {
                "cover" => "cover.close_cover".to_string(),
                "button" => "button.press".to_string(),
                "script" | "scene" => format!("{domain}.turn_on"),
                d => format!("{d}.turn_off"),
            };
            Ok((svc, "已执行："))
        }
        "projector_on" if domain == "button" => Ok(("button.press".into(), "已执行：")),
        "projector_on" if currently_on => Ok((format!("{domain}.turn_off"), "已关闭：")),
        "projector_on" => Ok((format!("{domain}.turn_on"), "已开启：")),
        "lamp_mode" => {
            let svc = match domain {
                "script" | "scene" => format!("{domain}.turn_on"),
                "button" => "button.press".to_string(),
                d => format!("{d}.turn_on"),
            };
            Ok((svc, "已执行："))
        }
        _ => {
            if currently_on {
                Ok((format!("{domain}.turn_off"), "已关闭："))
            } else {
                Ok((format!("{domain}.turn_on"), "已开启："))
            }
        }
    }
}

fn default_placeholder_slots() -> Vec<TileSlot> {
    vec![
        TileSlot {
            id: "light".into(),
            title: "灯光".into(),
            status_text: "已关闭".into(),
            active: false,
            momentary: false,
            placeholder: true,
            clickable: true,
            entity_id: None,
        },
        TileSlot {
            id: "lamp_mode".into(),
            title: "台灯模式".into(),
            status_text: "".into(),
            active: false,
            momentary: true,
            placeholder: true,
            clickable: true,
            entity_id: None,
        },
        TileSlot {
            id: "purifier".into(),
            title: "空气净化器".into(),
            status_text: "已关闭".into(),
            active: false,
            momentary: false,
            placeholder: true,
            clickable: true,
            entity_id: None,
        },
        TileSlot {
            id: "projector_on".into(),
            title: "投影仪".into(),
            status_text: "已关闭".into(),
            active: false,
            momentary: false,
            placeholder: true,
            clickable: true,
            entity_id: None,
        },
        TileSlot {
            id: "tencent_video".into(),
            title: "腾讯视频".into(),
            status_text: "".into(),
            active: false,
            momentary: true,
            placeholder: true,
            clickable: true,
            entity_id: None,
        },
        TileSlot {
            id: "fan".into(),
            title: "电扇".into(),
            status_text: "已关闭".into(),
            active: false,
            momentary: false,
            placeholder: true,
            clickable: true,
            entity_id: None,
        },
        TileSlot {
            id: "curtain_open".into(),
            title: "开窗帘".into(),
            status_text: "".into(),
            active: false,
            momentary: true,
            placeholder: true,
            clickable: true,
            entity_id: None,
        },
        TileSlot {
            id: "curtain_close".into(),
            title: "关窗帘".into(),
            status_text: "".into(),
            active: false,
            momentary: true,
            placeholder: true,
            clickable: true,
            entity_id: None,
        },
        TileSlot {
            id: "camera".into(),
            title: "摄像头".into(),
            status_text: "已关闭".into(),
            active: false,
            momentary: false,
            placeholder: true,
            clickable: true,
            entity_id: None,
        },
    ]
}

fn weather_condition(code: i64) -> &'static str {
    match code {
        0 => "晴",
        1 => "晴间多云",
        2 => "多云",
        3 => "阴",
        45 | 48 => "雾",
        51 | 53 | 55 => "毛毛雨",
        56 | 57 => "冻毛毛雨",
        61 => "小雨",
        63 => "中雨",
        65 => "大雨",
        66 | 67 => "冻雨",
        71 => "小雪",
        73 => "中雪",
        75 => "大雪",
        77 => "雪粒",
        80 | 81 => "阵雨",
        82 => "强阵雨",
        85 | 86 => "阵雪",
        95 => "雷暴",
        96 | 97 | 99 => "雷暴冰雹",
        _ => "未知",
    }
}

async fn fetch_open_meteo(city: &str, lat: &str, lon: &str) -> Result<WeatherSnapshot> {
    let url = format!(
        "{WEATHER_URL}?latitude={lat}&longitude={lon}&timezone=Asia%2FShanghai\
         &current=temperature_2m,relative_humidity_2m,weather_code,wind_speed_10m\
         &daily=temperature_2m_min,temperature_2m_max\
         &wind_speed_unit=kmh&forecast_days=1"
    );
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()?;
    let body: Value = match client.get(&url).send().await {
        Ok(resp) => resp.error_for_status()?.json().await?,
        Err(_) => {
            let direct = reqwest::Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(12))
                .build()?;
            direct
                .get(&url)
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?
        }
    };
    let current = &body["current"];
    let daily = &body["daily"];
    let temp = current["temperature_2m"]
        .as_f64()
        .map(|v| format!("{}°", v.round() as i64))
        .unwrap_or_else(|| "--°".into());
    let code = current["weather_code"].as_i64().unwrap_or(-1);
    let condition = weather_condition(code).to_string();
    let low = daily["temperature_2m_min"][0]
        .as_f64()
        .map(|v| format!("{}°", v.round() as i64))
        .unwrap_or_else(|| "--°".into());
    let high = daily["temperature_2m_max"][0]
        .as_f64()
        .map(|v| format!("{}°", v.round() as i64))
        .unwrap_or_else(|| "--°".into());
    let humidity = current["relative_humidity_2m"]
        .as_f64()
        .map(|v| format!("湿度 {}%", v.round() as i64))
        .unwrap_or_else(|| "湿度 --%".into());
    let wind = current["wind_speed_10m"]
        .as_f64()
        .map(|v| format!("风速 {} km/h", v.round() as i64))
        .unwrap_or_else(|| "风速 --".into());

    Ok(WeatherSnapshot {
        city: city.to_string(),
        temp_text: temp,
        condition,
        range_text: format!("高 {high} / 低 {low}"),
        detail_text: format!("{humidity} · {wind}"),
    })
}

/// Computes seconds until the next Kindle poll in Beijing time.
/// Quiet hours are 00:00–08:00: if currently inside quiet hours, or if the next
/// regular poll would land inside quiet hours, sleep straight until 08:00:05.
fn next_poll_secs_for(hour: u32, minute: u32, second: u32, interval_secs: u64) -> u64 {
    const DAY_SECS: u64 = 24 * 60 * 60;
    const WAKE_MARGIN_SECS: u64 = 5;
    let quiet_end_secs = u64::from(QUIET_END_HOUR) * 3600 + WAKE_MARGIN_SECS;
    let now_secs = u64::from(hour) * 3600 + u64::from(minute) * 60 + u64::from(second);
    if hour < QUIET_END_HOUR {
        return quiet_end_secs.saturating_sub(now_secs).max(60);
    }
    if now_secs + interval_secs >= DAY_SECS {
        return (DAY_SECS - now_secs) + quiet_end_secs;
    }
    interval_secs
}

/// Builds one compact e-ink row for an in-flight download task,
/// unified with Lark/Web whole-task progress (`percent` + `downloaded / total_size` + `speed`).
fn download_row(
    title: &str,
    status: crate::download::TaskStatus,
    downloaded: u64,
    total_size: u64,
    speed: u64,
) -> DownloadRow {
    let trimmed = title.trim();
    let title: String = if trimmed.chars().count() > 36 {
        let mut s: String = trimmed.chars().take(35).collect();
        s.push('…');
        s
    } else {
        trimmed.to_owned()
    };
    let (progress, size_text, percent) = if total_size > 0 {
        let pct = (downloaded as f64 * 100.0 / total_size as f64).clamp(0.0, 100.0);
        (
            format!("{pct:.1}%"),
            format!(
                "{} / {}",
                crate::download::format_bytes(downloaded),
                crate::download::format_bytes(total_size)
            ),
            pct.round() as u8,
        )
    } else {
        (crate::download::format_bytes(downloaded), String::new(), 0)
    };
    let speed = if status == crate::download::TaskStatus::Downloading {
        format!("{}/s", crate::download::format_bytes(speed))
    } else {
        status.label().to_string()
    };
    DownloadRow {
        title,
        progress,
        size_text,
        percent,
        speed,
    }
}

/// Live snapshot of all non-terminal download tasks, synced with aria2 so Kindle
/// and Lark always display the exact same whole-task list and progress.
async fn current_download_rows() -> Vec<DownloadRow> {
    let Some(manager) = crate::download::try_global_manager() else {
        return Vec::new();
    };
    manager.sync_now().await;
    manager
        .list()
        .into_iter()
        .filter(|t| !t.status.is_terminal())
        .map(|t| {
            download_row(
                &t.display_title(),
                t.status,
                t.downloaded,
                t.total_size,
                t.speed,
            )
        })
        .collect()
}

async fn api_state(State(state): State<Arc<KindleState>>) -> Json<DashboardState> {
    Json(state.snapshot(false).await)
}

#[derive(Deserialize)]
struct WaitQuery {
    #[allow(dead_code)]
    v: Option<u64>,
}

/// Legacy long-poll endpoint kept for seamless auto-reload of older Kindle pages
/// (returns immediately with the latest `ui_version` so v14 clients reload to v15).
async fn api_wait(
    State(state): State<Arc<KindleState>>,
    Query(_q): Query<WaitQuery>,
) -> Json<DashboardState> {
    Json(state.snapshot(false).await)
}

/// Kept as a no-op now that Kindle uses low-frequency short polling instead of
/// holding a continuous long-poll connection.
pub fn spawn_state_watcher(_state: Arc<KindleState>) {}

async fn api_refresh(State(state): State<Arc<KindleState>>) -> Json<DashboardState> {
    Json(state.snapshot(true).await)
}

async fn api_action(
    State(state): State<Arc<KindleState>>,
    Json(req): Json<ActionRequest>,
) -> Json<ActionResponse> {
    let (ok, message) = match state.execute_action(req.id.trim()).await {
        Ok(msg) => (true, msg),
        Err(err) => (false, err.to_string()),
    };
    let snap = state.snapshot(false).await;
    Json(ActionResponse {
        ok,
        message,
        state: snap,
    })
}

async fn fetch_and_render_bing_wallpaper(
    last_date: Option<&str>,
    out_path: &std::path::Path,
) -> Result<String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(12))
        .build()?;
    let meta: Value = client
        .get(BING_HP_URL)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let item = meta["images"]
        .as_array()
        .and_then(|arr| arr.first())
        .ok_or_else(|| anyhow::anyhow!("Bing 返回空图片列表"))?;
    let date_tag = item["startdate"].as_str().unwrap_or("").trim().to_string();
    if !date_tag.is_empty() && last_date == Some(date_tag.as_str()) && out_path.exists() {
        return Ok(date_tag);
    }
    let rel_url = item["url"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("Bing 响应缺少图片 URL"))?;
    let full_url = if rel_url.starts_with("http://") || rel_url.starts_with("https://") {
        rel_url.to_string()
    } else {
        format!("https://cn.bing.com{rel_url}")
    };
    let bytes = client
        .get(&full_url)
        .send()
        .await?
        .error_for_status()?
        .bytes()
        .await?;
    let out_owned = out_path.to_path_buf();
    tokio::task::spawn_blocking(move || render_eink_wallpaper(&bytes, &out_owned)).await??;
    tracing::info!(date = %date_tag, path = %out_path.display(), "Kindle Bing 每日壁纸已更新");
    Ok(date_tag)
}

fn render_eink_wallpaper(raw: &[u8], out_path: &std::path::Path) -> Result<()> {
    let img = image::load_from_memory(raw)?;
    let resized = img.resize_to_fill(
        KINDLE_WALLPAPER_W,
        KINDLE_WALLPAPER_H,
        image::imageops::FilterType::Lanczos3,
    );
    let gray = resized.grayscale().adjust_contrast(12.0).to_luma8();
    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = out_path.with_extension("png.tmp");
    gray.save_with_format(&tmp, image::ImageFormat::Png)?;
    std::fs::rename(&tmp, out_path)?;
    Ok(())
}

async fn api_wallpapers_manifest(State(state): State<Arc<KindleState>>) -> impl IntoResponse {
    state.ensure_bing_daily_wallpaper(false).await;
    let (version, items) = state.list_wallpapers();
    let mut body = format!("VERSION {version}\n");
    for (name, _) in items {
        body.push_str(&name);
        body.push('\n');
    }
    (
        [
            (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        body,
    )
}

async fn api_wallpaper_file(
    State(state): State<Arc<KindleState>>,
    Path(name): Path<String>,
) -> impl IntoResponse {
    if name.contains('/') || name.contains('\\') || name.contains("..") || name.starts_with('.') {
        return (StatusCode::BAD_REQUEST, Vec::new()).into_response();
    }
    let (_, items) = state.list_wallpapers();
    let Some((_, path)) = items.into_iter().find(|(n, _)| n == &name) else {
        return (StatusCode::NOT_FOUND, Vec::new()).into_response();
    };
    match tokio::fs::read(&path).await {
        Ok(bytes) => (
            [
                (header::CONTENT_TYPE, "image/png"),
                (header::CACHE_CONTROL, "no-store"),
            ],
            bytes,
        )
            .into_response(),
        Err(_) => (StatusCode::NOT_FOUND, Vec::new()).into_response(),
    }
}

fn render_index_html(custom_title: Option<&str>) -> String {
    match custom_title.map(str::trim).filter(|s| !s.is_empty()) {
        Some(title) => {
            let escaped = title
                .replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;");
            KINDLE_HTML
                .replace("__PAGE_UI_VERSION__", &UI_VERSION.to_string())
                .replace(
                    "<title>Home Dashboard</title>",
                    &format!("<title>{escaped} · Kindle</title>"),
                )
                .replace(
                    "<div class=\"top-title\">Home Dashboard</div>",
                    &format!("<div class=\"top-title\">{escaped}</div>"),
                )
        }
        None => KINDLE_HTML.replace("__PAGE_UI_VERSION__", &UI_VERSION.to_string()),
    }
}

async fn index_html(State(state): State<Arc<KindleState>>) -> impl IntoResponse {
    (
        [(header::CACHE_CONTROL, "no-store, no-cache, must-revalidate")],
        Html(render_index_html(state.custom_title.as_deref())),
    )
}

pub fn router(state: Arc<KindleState>) -> Router {
    Router::new()
        .route("/kindle", get(index_html))
        .route("/kindle/api/state", get(api_state))
        .route("/kindle/api/wait", get(api_wait))
        .route("/kindle/api/refresh", post(api_refresh))
        .route("/kindle/api/action", post(api_action))
        .route("/kindle/api/wallpapers.txt", get(api_wallpapers_manifest))
        .route("/kindle/api/wallpapers/{name}", get(api_wallpaper_file))
        .with_state(state)
}

/// High-contrast, zero-animation, ES5-compatible landscape E-Ink dashboard.
const KINDLE_HTML: &str = r#"<!DOCTYPE html>
<html lang="zh-CN">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1.0, maximum-scale=1.0, user-scalable=no">
<title>Home Dashboard</title>
<style>
  * {
    box-sizing: border-box;
    margin: 0;
    padding: 0;
    -webkit-tap-highlight-color: rgba(0,0,0,0);
    transition: none !important;
    animation: none !important;
  }
  html, body {
    width: 100%;
    height: 100%;
    background: #ffffff;
    color: #000000;
    font-family: "PingFang SC", "Hiragino Sans GB", "Noto Sans CJK SC", "Microsoft YaHei", sans-serif;
    overflow: hidden;
  }
  #stage {
    width: 100%;
    height: 100%;
    position: relative;
  }
  table.layout {
    width: 100%;
    height: 100%;
    border-collapse: collapse;
    table-layout: fixed;
  }
  td.left-pane {
    width: 35%;
    vertical-align: top;
    border-right: 4px solid #000000;
    padding: 26px 24px 18px 26px;
  }
  td.right-pane {
    width: 65%;
    vertical-align: top;
    padding: 20px 24px 16px 24px;
  }

  /* Left Info Panel */
  .date-main {
    font-size: 56px;
    font-weight: 800;
    line-height: 1.1;
    letter-spacing: -1px;
  }
  .date-sub {
    margin-top: 10px;
    font-size: 26px;
    font-weight: 700;
  }
  .date-note {
    display: inline-block;
    margin-top: 12px;
    padding: 4px 12px;
    border: 2px solid #000000;
    font-size: 20px;
    font-weight: 700;
  }
  .divider {
    border-top: 3px solid #000000;
    margin: 12px 0;
  }
  .weather-city {
    font-size: 28px;
    font-weight: 700;
    margin-bottom: 6px;
  }
  .weather-hero {
    line-height: 1.05;
  }
  .weather-icon {
    width: 92px;
    height: 92px;
    vertical-align: middle;
    margin-right: 4px;
  }
  .weather-temp {
    font-size: 68px;
    font-weight: 800;
    display: inline-block;
    margin-right: 12px;
    vertical-align: middle;
  }
  .weather-cond {
    font-size: 38px;
    font-weight: 700;
    display: inline-block;
    vertical-align: middle;
  }
  .weather-meta {
    margin-top: 10px;
    font-size: 24px;
    font-weight: 600;
    line-height: 1.5;
  }
  .indoor-title {
    font-size: 26px;
    font-weight: 700;
    margin-bottom: 8px;
  }
  table.env-table {
    width: 100%;
    border-collapse: collapse;
    table-layout: fixed;
  }
  .env-table td {
    padding: 5px 0;
    vertical-align: bottom;
  }
  .env-k {
    width: 24%;
    font-size: 24px;
    font-weight: 600;
  }
  .env-v {
    width: 26%;
    font-size: 30px;
    font-weight: 800;
  }
  .indoor-note {
    margin-top: 6px;
    font-size: 18px;
    font-weight: 600;
  }
  .slogan-line {
    border-top: 2px solid #000000;
    margin-top: 12px;
    padding-top: 10px;
    font-size: 26px;
    font-weight: 700;
    line-height: 1.4;
  }
  .dl-block {
    border-top: 2px solid #000000;
    margin-top: 12px;
    padding-top: 8px;
  }
  .dl-title {
    font-size: 20px;
    font-weight: 800;
    margin-bottom: 6px;
  }
  .dl-track {
    position: relative;
    border: 2px solid #000000;
    background: #ffffff;
    margin-bottom: 6px;
    overflow: hidden;
  }
  .dl-layer {
    padding: 4px 8px;
    box-sizing: border-box;
    -webkit-box-sizing: border-box;
  }
  .dl-base {
    position: relative;
    color: #000000;
  }
  .dl-fill {
    position: absolute;
    top: 0;
    left: 0;
    bottom: 0;
    overflow: hidden;
    background: #000000;
  }
  .dl-inv {
    position: absolute;
    top: 0;
    left: 0;
    color: #ffffff;
  }
  table.dl-row-tbl {
    width: 100%;
    border-collapse: collapse;
    table-layout: fixed;
  }
  .dl-name {
    font-size: 17px;
    font-weight: 700;
    line-height: 1.35;
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
    text-align: left;
  }
  .dl-stat {
    width: 48%;
    font-size: 15px;
    font-weight: 800;
    line-height: 1.35;
    white-space: nowrap;
    text-align: right;
    padding-left: 6px;
  }

  /* Right Control Panel */
  table.right-shell {
    width: 100%;
    height: 100%;
    border-collapse: collapse;
  }
  .top-bar {
    height: 46px;
    border-bottom: 3px solid #000000;
    padding-bottom: 10px;
  }
  .top-title {
    font-size: 28px;
    font-weight: 800;
    float: left;
  }
  .top-status {
    font-size: 18px;
    font-weight: 700;
    float: right;
    padding-top: 6px;
  }
  .wifi-icon {
    width: 24px;
    height: 24px;
    vertical-align: middle;
    margin-right: 8px;
  }
  .batt-wrap {
    display: none;
    margin-left: 14px;
    padding-left: 14px;
    border-left: 2px solid #000000;
  }
  .batt-icon {
    width: 28px;
    height: 16px;
    vertical-align: middle;
    margin-right: 6px;
  }
  .grid-wrap {
    padding: 10px 0 8px 0;
    vertical-align: top;
  }
  table.tile-grid {
    width: 100%;
    height: 100%;
    border-collapse: separate;
    border-spacing: 12px;
    margin: -12px;
    width: calc(100% + 24px);
    table-layout: fixed;
  }
  td.tile-cell {
    width: 33%;
    height: 33%;
    vertical-align: middle;
  }
  .tile {
    width: 100%;
    height: 100%;
    min-height: 108px;
    border: 4px solid #000000;
    background: #ffffff;
    color: #000000;
    text-align: center;
    padding: 12px 8px;
    cursor: pointer;
    display: table;
  }
  .tile-inner {
    display: table-cell;
    vertical-align: middle;
  }
  /* Press feedback only (transient). Persistent on-state is shown by icon
     variants — never by large inverted areas, for E-Ink longevity. */
  .tile.is-pressed {
    background: #000000;
    color: #ffffff;
  }
  .tile.is-reserved {
    border-style: dashed;
    border-width: 3px;
    cursor: default;
  }
  .tile-icon {
    width: 124px;
    height: 124px;
    margin: 0 auto 6px auto;
    display: block;
  }
  .tile-title {
    font-size: 22px;
    font-weight: 800;
    line-height: 1.15;
  }
  .tile-state {
    margin-top: 3px;
    font-size: 15px;
    font-weight: 700;
  }

  /* Bottom Toolbar */
  .bottom-bar {
    height: 52px;
    border-top: 3px solid #000000;
    padding-top: 12px;
  }
  .feedback-text {
    float: left;
    font-size: 18px;
    font-weight: 700;
    padding-top: 6px;
  }
  .tool-btns {
    float: right;
  }
  .tool-btn {
    display: inline-block;
    margin-left: 10px;
    padding: 8px 15px;
    border: 3px solid #000000;
    background: #ffffff;
    color: #000000;
    font-size: 18px;
    font-weight: 800;
    cursor: pointer;
  }
  .tool-btn.is-pressed {
    background: #000000;
    color: #ffffff;
  }

  /* Manual anti-ghosting flash overlay */
  #flash-overlay {
    display: none;
    position: fixed;
    top: 0;
    left: 0;
    right: 0;
    bottom: 0;
    background: #000000;
    z-index: 9999;
  }
</style>
</head>
<body>
<div id="flash-overlay"></div>
<div id="stage">
<table class="layout">
  <tr>
    <td class="left-pane">
      <div class="date-main" id="date-main">--月--日</div>
      <div class="date-sub" id="date-sub">----年 · 星期-</div>
      <div class="date-note" id="date-note" style="display:none"></div>

      <div class="divider"></div>

      <div class="weather-city" id="weather-city">天气</div>
      <div class="weather-hero">
        <span id="weather-icon"></span><span class="weather-temp" id="weather-temp">--°</span>
        <span class="weather-cond" id="weather-cond">加载中</span>
      </div>
      <div class="weather-meta">
        <div id="weather-range">高 --° / 低 --°</div>
        <div id="weather-detail">湿度 --% · 风速 --</div>
      </div>

      <div class="divider"></div>

      <div class="indoor-title">室内环境</div>
      <table class="env-table" id="env-table"><tr><td class="env-k">温度</td><td class="env-v">--</td><td class="env-k">湿度</td><td class="env-v">--</td></tr></table>
      <div class="indoor-note" id="indoor-note">待接入 HA 传感器</div>
      <div class="slogan-line" id="slogan-line"></div>
      <div class="dl-block" id="dl-block" style="display:none">
        <div class="dl-title" id="dl-title">正在下载</div>
        <div id="dl-list"></div>
      </div>
    </td>
    <td class="right-pane">
      <table class="right-shell">
        <tr>
          <td class="top-bar">
            <div class="top-title">Home Dashboard</div>
            <div class="top-status">
              <svg class="wifi-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M5 12.55a11 11 0 0 1 14.08 0"/><path d="M1.42 9a16 16 0 0 1 21.16 0"/><path d="M8.53 16.11a6 6 0 0 1 6.95 0"/><circle cx="12" cy="19" r="1.3" fill="currentColor" stroke="none"/></svg>
              <span id="ha-status">连接中...</span>
              <span class="batt-wrap" id="kindle-batt">
                <svg class="batt-icon" viewBox="0 0 28 16" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><rect x="1" y="2" width="22" height="12" rx="2"/><path d="M25 6v4" stroke-width="2.4"/><rect id="batt-fill" x="4" y="5" width="0" height="6" fill="currentColor" stroke="none"/></svg>
                <span id="kindle-batt-text">--%</span>
              </span>
            </div>
          </td>
        </tr>
        <tr>
          <td class="grid-wrap">
            <table class="tile-grid">
              <tr>
                <td class="tile-cell" id="slot-cell-0"></td>
                <td class="tile-cell" id="slot-cell-1"></td>
                <td class="tile-cell" id="slot-cell-2"></td>
              </tr>
              <tr>
                <td class="tile-cell" id="slot-cell-3"></td>
                <td class="tile-cell" id="slot-cell-4"></td>
                <td class="tile-cell" id="slot-cell-5"></td>
              </tr>
              <tr>
                <td class="tile-cell" id="slot-cell-6"></td>
                <td class="tile-cell" id="slot-cell-7"></td>
                <td class="tile-cell" id="slot-cell-8"></td>
              </tr>
            </table>
          </td>
        </tr>
        <tr>
          <td class="bottom-bar">
            <div class="feedback-text" id="feedback">点击右侧卡片可模拟切换</div>
            <div class="tool-btns">
              <span class="tool-btn" id="btn-refresh" onclick="manualRefresh(this)">刷新</span>
              <span class="tool-btn" id="btn-reload" onclick="reloadPage(this)">重载</span>
              <span class="tool-btn" id="btn-clean" onclick="cleanGhosting(this)">清屏</span>
              <span class="tool-btn" id="btn-exit" onclick="exitDashboard(this)">退出</span>
            </div>
          </td>
        </tr>
      </table>
    </td>
  </tr>
</table>
</div>

<script>
(function () {
  var lastState = null;
  var pollTimer = null;
  var pollIntervalMs = 900000; // 15 min fallback
  var PAGE_UI_VERSION = __PAGE_UI_VERSION__;
  var lastSyncAt = 0;
  var lastWallpaperVer = '';

  function byId(id) {
    return document.getElementById(id);
  }

  function setTextIfChanged(id, val) {
    var el = byId(id);
    if (!el) return;
    var next = String(val);
    if (el.textContent !== next) {
      el.textContent = next;
    }
  }

  function escapeHtml(str) {
    return String(str)
      .replace(/&/g, '&amp;')
      .replace(/</g, '&lt;')
      .replace(/>/g, '&gt;')
      .replace(/"/g, '&quot;');
  }

  /* Lucide-inspired crisp 24x24 vector icons scaled large for E-Ink */
  function iconSvg(id, active) {
    var base = '<svg class="tile-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round">';
    var onBadge = '<circle cx="20" cy="4" r="2.6" fill="currentColor" stroke="none"/>';
    if (id === 'light') {
      if (active) {
        /* Lit bulb with rays */
        return base +
          '<path d="M15 14c.2-1 .7-1.7 1.5-2.5 1-.9 1.5-2.2 1.5-3.5A6 6 0 0 0 6 8c0 1 .2 2.2 1.5 3.5.7.7 1.3 1.5 1.5 2.5"/>' +
          '<path d="M9 18h6"/>' +
          '<path d="M10 22h4"/>' +
          '<path d="M12 1v1.5"/>' +
          '<path d="M4.2 4.2l1.1 1.1"/>' +
          '<path d="M19.8 4.2l-1.1 1.1"/>' +
          '<path d="M1.5 11H3"/>' +
          '<path d="M21 11h1.5"/>' +
          '</svg>';
      }
      /* Unlit bulb */
      return base +
        '<path d="M15 14c.2-1 .7-1.7 1.5-2.5 1-.9 1.5-2.2 1.5-3.5A6 6 0 0 0 6 8c0 1 .2 2.2 1.5 3.5.7.7 1.3 1.5 1.5 2.5"/>' +
        '<path d="M9 18h6"/>' +
        '<path d="M10 22h4"/>' +
        '</svg>';
    }
    if (id === 'curtain_open') {
      /* Open curtains: parted left & right with outward arrows */
      return base +
        '<path d="M2 4h20"/>' +
        '<path d="M4 4v16h4c0-5-1.5-10-1.5-16"/>' +
        '<path d="M20 4v16h-4c0-5 1.5-10 1.5-16"/>' +
        '<path d="M10.5 12H7.5"/>' +
        '<path d="M9 10l-1.5 2L9 14"/>' +
        '<path d="M13.5 12h3"/>' +
        '<path d="M15 10l1.5 2L15 14"/>' +
        '</svg>';
    }
    if (id === 'curtain_close') {
      /* Close curtains: drawn together with inward arrows */
      return base +
        '<path d="M2 4h20"/>' +
        '<path d="M4 4v16h7.5V4"/>' +
        '<path d="M20 4v16h-7.5V4"/>' +
        '<path d="M6.5 12h3"/>' +
        '<path d="M8 10l1.5 2L8 14"/>' +
        '<path d="M17.5 12h-3"/>' +
        '<path d="M16 10l-1.5 2L16 14"/>' +
        '</svg>';
    }
    if (id === 'camera') {
      /* Security camera with lens; crossed out when off */
      if (active) {
        return base +
          '<path d="M14.5 4h-5L7 7H4a2 2 0 0 0-2 2v9a2 2 0 0 0 2 2h16a2 2 0 0 0 2-2V9a2 2 0 0 0-2-2h-3l-2.5-3z"/>' +
          '<circle cx="12" cy="13" r="3.5"/>' +
          onBadge +
          '</svg>';
      }
      return base +
        '<path d="M14.5 4h-5L7 7H4a2 2 0 0 0-2 2v9a2 2 0 0 0 2 2h16a2 2 0 0 0 2-2V9a2 2 0 0 0-2-2h-3l-2.5-3z"/>' +
        '<circle cx="12" cy="13" r="3.5"/>' +
        '<path d="M3 3l18 18"/>' +
        '</svg>';
    }
    if (id === 'lamp_mode') {
      /* Desk lamp with light rays for mode cycling */
      return base +
        '<path d="M9 3l7 5-4.5 6L4.5 9z"/>' +
        '<path d="M11.5 14L9 20"/>' +
        '<path d="M6 20h7"/>' +
        '<path d="M19 5l2-2"/>' +
        '<path d="M21 10h2"/>' +
        '<path d="M17 10.5l1.5 1.5"/>' +
        '</svg>';
    }
    if (id === 'tencent_video') {
      /* TV screen with play triangle */
      return base +
        '<rect x="2" y="5" width="20" height="14" rx="2"/>' +
        '<path d="M10 9.5l5 2.5-5 2.5z"/>' +
        '</svg>';
    }
    if (id === 'projector_on') {
      /* Projector with light beam */
      return base +
        '<rect x="2" y="10" width="15" height="9" rx="2"/>' +
        '<circle cx="12.5" cy="14.5" r="2.2"/>' +
        '<path d="M5 13h3"/>' +
        '<path d="M5 16h2"/>' +
        '<path d="M17 12l5-3"/>' +
        '<path d="M17 14.5h5"/>' +
        '<path d="M17 17l5 3"/>' +
        '</svg>';
    }
    if (id === 'purifier') {
      /* Air purifier tower + clean airflow waves */
      return base +
        '<rect x="5" y="3" width="10" height="18" rx="2"/>' +
        '<path d="M8 7h4"/>' +
        '<path d="M8 10h4"/>' +
        '<circle cx="10" cy="15.5" r="2"/>' +
        '<path d="M17.5 7c1.2 0 2-.8 2-1.8S18.7 3.5 17.5 3.5"/>' +
        '<path d="M17.5 11.5h3.5"/>' +
        '<path d="M17.5 15.5c1.5 0 2.5.8 2.5 1.8"/>' +
        (active ? '<path d="M17.5 19c1.2 0 2 .8 2 1.8"/>' + onBadge : '') +
        '</svg>';
    }
    if (id === 'fan') {
      /* Lucide fan (4-blade) */
      return base +
        '<path d="M10.827 16.379a6.082 6.082 0 0 1-8.618-7.002l5.412 1.45a6.082 6.082 0 0 1 7.002-8.618l-1.45 5.412a6.082 6.082 0 0 1 8.618 7.002l-5.412-1.45a6.082 6.082 0 0 1-7.002 8.618l1.45-5.412Z"/>' +
        '<circle cx="12" cy="12" r="1.5"/>' +
        (active ? onBadge : '') +
        '</svg>';
    }
    return base +
      '<circle cx="12" cy="12" r="9" stroke-dasharray="3 2.5"/>' +
      '<path d="M12 8v8"/>' +
      '<path d="M8 12h8"/>' +
      '</svg>';
  }

  /* Weather condition icons: sun / sun-cloud / cloud / fog / rain / snow / thunder */
  function weatherSvg(cond) {
    var base = '<svg class="weather-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round">';
    var CLOUD = '<path d="M17.5 19H9a7 7 0 1 1 6.71-9h1.79a4.5 4.5 0 1 1 0 9Z"/>';
    var SUN = '<circle cx="12" cy="12" r="4.5"/>' +
      '<path d="M12 2v2"/>' +
      '<path d="M12 20v2"/>' +
      '<path d="M2 12h2"/>' +
      '<path d="M20 12h2"/>' +
      '<path d="M4.9 4.9l1.4 1.4"/>' +
      '<path d="M17.7 17.7l1.4 1.4"/>' +
      '<path d="M19.1 4.9l-1.4 1.4"/>' +
      '<path d="M6.3 17.7l-1.4 1.4"/>';
    var c = String(cond || '');
    if (c.indexOf('雷') !== -1) {
      return base + CLOUD + '<path d="m13 12-3 5h4l-3 5"/>' + '</svg>';
    }
    if (c.indexOf('雪') !== -1) {
      return base + CLOUD +
        '<path d="M8 21.5h.01"/>' +
        '<path d="M12 23h.01"/>' +
        '<path d="M16 21.5h.01"/>' +
        '</svg>';
    }
    if (c.indexOf('雨') !== -1) {
      return base + CLOUD +
        '<path d="M8 20.5 7 23"/>' +
        '<path d="M12 20.5 11 23"/>' +
        '<path d="M16 20.5 15 23"/>' +
        '</svg>';
    }
    if (c.indexOf('雾') !== -1) {
      return base + CLOUD +
        '<path d="M5 21.2h13"/>' +
        '<path d="M8 23h7"/>' +
        '</svg>';
    }
    if (c.indexOf('阴') !== -1) {
      return base + CLOUD + '</svg>';
    }
    if (c.indexOf('云') !== -1) {
      /* 晴间多云 / 多云: small sun peeking behind a cloud */
      return base +
        '<circle cx="7" cy="7" r="2.6"/>' +
        '<path d="M7 2.6v1.2"/>' +
        '<path d="M2.6 7h1.2"/>' +
        '<path d="M3.9 3.9l.9.9"/>' +
        '<g transform="translate(5 5) scale(0.75)">' + CLOUD + '</g>' +
        '</svg>';
    }
    return base + SUN + '</svg>';
  }

  var weatherIconCond = null;

  function renderWeatherIcon(cond) {
    var key = String(cond || '');
    if (key === weatherIconCond) return;
    weatherIconCond = key;
    var el = byId('weather-icon');
    if (el) el.innerHTML = weatherSvg(key);
  }

  function renderSlot(index, slot, prevSlot) {
    if (
      prevSlot &&
      prevSlot.id === slot.id &&
      prevSlot.title === slot.title &&
      prevSlot.status_text === slot.status_text &&
      prevSlot.active === slot.active &&
      prevSlot.momentary === slot.momentary &&
      prevSlot.clickable === slot.clickable
    ) {
      return; // Zero DOM mutation -> zero E-Ink refresh
    }
    var cell = byId('slot-cell-' + index);
    if (!cell) return;
    var cls = 'tile';
    if (!slot.clickable) cls += ' is-reserved';
    var clickAttr = slot.clickable
      ? ' onclick="triggerSlot(\'' + escapeHtml(slot.id) + '\', ' + (slot.momentary ? 'true' : 'false') + ', ' + index + ')"'
      : '';
    var stateHtml = '<div class="tile-state" id="tile-state-' + index + '">' +
      escapeHtml(slot.status_text || '') + '</div>';
    cell.innerHTML =
      '<div class="' + cls + '" id="tile-' + index + '"' + clickAttr + '>' +
        '<div class="tile-inner">' +
          iconSvg(slot.id, slot.active) +
          '<div class="tile-title">' + escapeHtml(slot.title) + '</div>' +
          stateHtml +
        '</div>' +
      '</div>';
  }

  var envKey = null;

  function renderEnv(rows) {
    var key = JSON.stringify(rows);
    if (key === envKey) return;
    envKey = key;
    var el = byId('env-table');
    if (!el) return;
    var html = '';
    for (var i = 0; i < rows.length; i += 2) {
      var a = rows[i];
      var b = rows[i + 1];
      html += '<tr>' +
        '<td class="env-k">' + escapeHtml(a.label) + '</td>' +
        '<td class="env-v">' + escapeHtml(a.value) + '</td>' +
        (b
          ? '<td class="env-k">' + escapeHtml(b.label) + '</td><td class="env-v">' + escapeHtml(b.value) + '</td>'
          : '<td></td><td></td>') +
        '</tr>';
    }
    el.innerHTML = html;
  }

  var dlKey = null;

  function syncDownloadLayerWidths() {
    var listEl = byId('dl-list');
    if (!listEl) return;
    var tracks = listEl.getElementsByTagName('div');
    for (var i = 0; i < tracks.length; i++) {
      var el = tracks[i];
      if (el.className !== 'dl-track') continue;
      var w = el.clientWidth;
      if (w <= 0) continue;
      var children = el.getElementsByTagName('div');
      for (var j = 0; j < children.length; j++) {
        var c = children[j];
        if (c.className === 'dl-layer dl-base' || c.className === 'dl-layer dl-inv') {
          c.style.width = w + 'px';
        }
      }
    }
  }

  function downloadDiffKey(list) {
    var parts = [];
    for (var i = 0; i < list.length; i++) {
      var r = list[i];
      var isSpeed = r.speed && r.speed.indexOf('/s') !== -1;
      var pctKey = r.size_text ? String(r.percent) : String(r.progress || '');
      parts.push((r.title || '') + '|' + pctKey + '|' + (isSpeed ? 'dl' : (r.speed || '')));
    }
    return parts.join('\n');
  }

  function renderDownloads(rows) {
    var block = byId('dl-block');
    var listEl = byId('dl-list');
    if (!block || !listEl) return;
    var list = rows || [];
    var key = downloadDiffKey(list);
    if (key === dlKey) return;
    dlKey = key;
    if (!list.length) {
      if (block.style.display !== 'none') {
        block.style.display = 'none';
      }
      if (listEl.innerHTML !== '') {
        listEl.innerHTML = '';
      }
      return;
    }
    if (block.style.display !== 'block') {
      block.style.display = 'block';
    }
    setTextIfChanged('dl-title', list.length > 1 ? ('正在下载 (' + list.length + ')') : '正在下载');
    var innerW = listEl.clientWidth > 4 ? (listEl.clientWidth - 4) : 0;
    var wAttr = innerW > 0 ? (' style="width:' + innerW + 'px"') : '';
    var html = '';
    for (var i = 0; i < list.length; i++) {
      var row = list[i];
      var statText = row.progress + ' · ' + row.speed;
      var pct = typeof row.percent === 'number' ? row.percent : 0;
      if (pct < 0) pct = 0;
      if (pct > 100) pct = 100;
      var rowTbl = '<table class="dl-row-tbl"><tr>' +
        '<td class="dl-name">' + escapeHtml(row.title) + '</td>' +
        '<td class="dl-stat">' + escapeHtml(statText) + '</td>' +
      '</tr></table>';
      html += '<div class="dl-track">' +
        '<div class="dl-layer dl-base"' + wAttr + '>' + rowTbl + '</div>' +
        '<div class="dl-fill" style="width:' + pct + '%">' +
          '<div class="dl-layer dl-inv"' + wAttr + '>' + rowTbl + '</div>' +
        '</div>' +
      '</div>';
    }
    if (listEl.innerHTML !== html) {
      listEl.innerHTML = html;
      syncDownloadLayerWidths();
    }
  }

  function applyState(next) {
    if (next.ui_version && next.ui_version !== PAGE_UI_VERSION) {
      window.location.reload(true);
      return;
    }
    var prev = lastState;
    setTextIfChanged('date-main', next.date_main);
    setTextIfChanged('date-sub', next.date_sub);
    var noteEl = byId('date-note');
    var noteText = next.date_note || '';
    setTextIfChanged('date-note', noteText);
    if (noteEl) {
      var disp = noteText ? 'inline-block' : 'none';
      if (noteEl.style.display !== disp) {
        noteEl.style.display = disp;
      }
    }
    setTextIfChanged('ha-status', next.ha_status_text);

    if (next.weather) {
      setTextIfChanged('weather-city', next.weather.city + '天气');
      setTextIfChanged('weather-temp', next.weather.temp_text);
      setTextIfChanged('weather-cond', next.weather.condition);
      setTextIfChanged('weather-range', next.weather.range_text);
      setTextIfChanged('weather-detail', next.weather.detail_text);
      renderWeatherIcon(next.weather.condition);
    }

    setTextIfChanged('indoor-note', next.indoor_note);
    setTextIfChanged('slogan-line', next.slogan || '');
    renderEnv(next.env_rows || []);
    renderDownloads(next.downloads || []);

    var slots = next.slots || [];
    var prevSlots = prev && prev.slots ? prev.slots : [];
    for (var i = 0; i < 9; i++) {
      if (slots[i]) {
        renderSlot(i, slots[i], prevSlots[i]);
      }
    }

    if (next.poll_interval_secs && next.poll_interval_secs >= 60) {
      pollIntervalMs = next.poll_interval_secs * 1000;
    }
    if (next.wallpaper_version && next.wallpaper_version !== lastWallpaperVer) {
      lastWallpaperVer = next.wallpaper_version;
      try {
        var img = new Image();
        img.src = 'http://127.0.0.1:18999/sync-ss?v=' + encodeURIComponent(next.wallpaper_version);
      } catch (e) {}
    }
    lastSyncAt = new Date().getTime();
    lastState = next;
  }

  function nextPollDelayMs(data) {
    if (data && typeof data.next_poll_secs === 'number' && data.next_poll_secs >= 60) {
      return data.next_poll_secs * 1000;
    }
    return pollIntervalMs;
  }

  function xhrJson(method, url, body, cb) {
    var req = new XMLHttpRequest();
    req.open(method, url, true);
    if (body !== null) {
      req.setRequestHeader('Content-Type', 'application/json');
    }
    req.onreadystatechange = function () {
      if (req.readyState !== 4) return;
      if (req.status >= 200 && req.status < 300) {
        try {
          cb(null, JSON.parse(req.responseText));
        } catch (e) {
          cb(e, null);
        }
      } else {
        cb(new Error('HTTP ' + req.status), null);
      }
    };
    req.send(body !== null ? JSON.stringify(body) : null);
  }

  var lastBattKey = null;

  window.__kindleBattery = function (pct, charging) {
    var n = parseInt(pct, 10);
    if (isNaN(n)) return;
    if (n < 0) n = 0;
    if (n > 100) n = 100;
    var isChg = !!charging && charging !== '0' && charging !== 'false';
    var key = n + ':' + (isChg ? '1' : '0');
    if (key === lastBattKey) return;
    lastBattKey = key;
    var wrap = byId('kindle-batt');
    if (wrap && wrap.style.display !== 'inline') {
      wrap.style.display = 'inline';
    }
    var fill = byId('batt-fill');
    if (fill) {
      var w = Math.round((n / 100) * 16);
      fill.setAttribute('width', String(w));
    }
    setTextIfChanged('kindle-batt-text', (isChg ? '⚡' : '') + n + '%');
  };

  function refreshKindleBattery() {
    if (navigator.getBattery) {
      try {
        navigator.getBattery().then(function (b) {
          window.__kindleBattery(Math.round(b.level * 100), b.charging);
        });
      } catch (e) {}
    }
    try {
      var old = byId('kindle-batt-script');
      if (old && old.parentNode) old.parentNode.removeChild(old);
      var s = document.createElement('script');
      s.id = 'kindle-batt-script';
      s.async = true;
      s.src = 'http://127.0.0.1:18999/batt.js?t=' + (new Date().getTime());
      s.onerror = function () {
        if (s.parentNode) s.parentNode.removeChild(s);
      };
      s.onload = function () {
        if (s.parentNode) s.parentNode.removeChild(s);
      };
      document.body.appendChild(s);
    } catch (e) {}
  }

  /* Low-frequency short-poll: no persistent TCP socket so Kindle Wi-Fi/CPU
     stay idle between updates, and server-computed next_poll_secs skips
     00:00–08:00 Beijing quiet hours completely (immune to Kindle UTC clock). */
  function schedulePoll(delayMs) {
    if (pollTimer) clearTimeout(pollTimer);
    var waitMs = (typeof delayMs === 'number' && delayMs >= 10000) ? delayMs : pollIntervalMs;
    pollTimer = setTimeout(function () {
      refreshKindleBattery();
      xhrJson('GET', '/kindle/api/state', null, function (err, data) {
        if (!err && data) {
          applyState(data);
          schedulePoll(nextPollDelayMs(data));
        } else {
          schedulePoll(120000);
        }
      });
    }, waitMs);
  }

  function addClass(el, cls) {
    if (!el) return;
    if ((' ' + el.className + ' ').indexOf(' ' + cls + ' ') === -1) {
      el.className = (el.className ? el.className + ' ' : '') + cls;
    }
  }

  function removeClass(el, cls) {
    if (!el) return;
    el.className = (' ' + el.className + ' ')
      .replace(' ' + cls + ' ', ' ')
      .replace(/^\s+|\s+$/g, '');
  }

  function flashButton(el, ms) {
    if (!el) return;
    addClass(el, 'is-pressed');
    setTimeout(function () {
      removeClass(el, 'is-pressed');
    }, ms || 600);
  }

  function pulseTile(index) {
    var tile = byId('tile-' + index);
    var st = byId('tile-state-' + index);
    if (!tile) return;
    addClass(tile, 'is-pressed');
    if (st) st.textContent = '✓ 已触发';
    setTimeout(function () {
      var cur = byId('tile-' + index);
      var curSt = byId('tile-state-' + index);
      removeClass(cur, 'is-pressed');
      if (curSt) curSt.textContent = '';
    }, 900);
  }

  window.triggerSlot = function (id, isMomentary, index) {
    if (isMomentary) {
      pulseTile(index);
    } else {
      var tile = byId('tile-' + index);
      var st = byId('tile-state-' + index);
      if (tile) {
        if ((' ' + tile.className + ' ').indexOf(' is-pressed ') === -1) {
          addClass(tile, 'is-pressed');
        } else {
          removeClass(tile, 'is-pressed');
        }
      }
      if (st) st.textContent = '切换中...';
      if (lastState && lastState.slots && lastState.slots[index]) {
        // Invalidate cached slot so the authoritative HA response always re-renders this tile
        lastState.slots[index] = null;
      }
    }
    xhrJson('POST', '/kindle/api/action', { id: id }, function (err, res) {
      if (err || !res) {
        setTextIfChanged('feedback', '请求失败，请检查网络');
        return;
      }
      if (res.state) {
        applyState(res.state);
        schedulePoll(nextPollDelayMs(res.state));
      }
      if (res.message) {
        setTextIfChanged('feedback', res.message);
      }
    });
  };

  window.manualRefresh = function (el) {
    flashButton(el, 650);
    refreshKindleBattery();
    setTextIfChanged('feedback', '正在刷新...');
    xhrJson('POST', '/kindle/api/refresh', {}, function (err, data) {
      if (err || !data) {
        setTextIfChanged('feedback', '刷新失败，请检查服务');
        return;
      }
      applyState(data);
      schedulePoll(nextPollDelayMs(data));
      setTextIfChanged('feedback', '已同步最新状态与天气');
    });
  };

  window.reloadPage = function (el) {
    flashButton(el, 650);
    setTextIfChanged('feedback', '正在重载页面...');
    setTimeout(function () {
      window.location.reload(true);
    }, 120);
  };

  window.exitDashboard = function (el) {
    flashButton(el, 650);
    setTextIfChanged('feedback', '正在退出回到书架...');
    try {
      var img = new Image();
      img.src = 'http://127.0.0.1:18999/exit?t=' + (new Date().getTime());
    } catch (e) {}
    try {
      if (window.kindle && window.kindle.appmgr && window.kindle.appmgr.back) {
        window.kindle.appmgr.back();
      }
    } catch (e) {}
  };

  window.cleanGhosting = function (el) {
    flashButton(el, 400);
    var overlay = byId('flash-overlay');
    if (!overlay) return;
    overlay.style.display = 'block';
    setTimeout(function () {
      overlay.style.display = 'none';
    }, 260);
  };

  function ensureLandscape() {
    var stage = byId('stage');
    if (!stage) return;
    var w = window.innerWidth || document.documentElement.clientWidth || 0;
    var h = window.innerHeight || document.documentElement.clientHeight || 0;
    if (h > w && w > 0) {
      stage.style.position = 'fixed';
      stage.style.top = '0px';
      stage.style.left = w + 'px';
      stage.style.width = h + 'px';
      stage.style.height = w + 'px';
      stage.style.webkitTransformOrigin = '0 0';
      stage.style.transformOrigin = '0 0';
      stage.style.webkitTransform = 'rotate(90deg)';
      stage.style.transform = 'rotate(90deg)';
    } else {
      stage.style.position = 'relative';
      stage.style.top = '0px';
      stage.style.left = '0px';
      stage.style.width = '100%';
      stage.style.height = '100%';
      stage.style.webkitTransform = 'none';
      stage.style.transform = 'none';
    }
  }

  function syncNow(retryDelayMs) {
    refreshKindleBattery();
    xhrJson('GET', '/kindle/api/state', null, function (err, data) {
      if (!err && data) {
        applyState(data);
        schedulePoll(nextPollDelayMs(data));
      } else {
        schedulePoll(retryDelayMs || 120000);
      }
    });
  }

  function onResumeWake() {
    var now = new Date().getTime();
    if (now - lastSyncAt < 30000) return;
    lastSyncAt = now;
    // Wait briefly for Kindle Wi-Fi to reconnect after Suspend-to-RAM wake
    setTimeout(function () {
      syncNow(15000);
    }, 2500);
  }

  if (window.addEventListener) {
    window.addEventListener('focus', onResumeWake, false);
    document.addEventListener('visibilitychange', function () {
      if (!document.hidden) onResumeWake();
    }, false);
  }

  ensureLandscape();
  window.onresize = ensureLandscape;

  // Initial load
  refreshKindleBattery();
  xhrJson('GET', '/kindle/api/state', null, function (err, data) {
    if (!err && data) {
      applyState(data);
      schedulePoll(nextPollDelayMs(data));
    } else {
      setTextIfChanged('ha-status', '服务连接失败');
      schedulePoll(120000);
    }
  });
})();
</script>
</body>
</html>
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn placeholder_actions_toggle_expected_slots() {
        let state = Arc::new(KindleState::new(None));
        let msg = state.apply_placeholder_action("light").unwrap();
        assert!(msg.contains("灯光"));
        {
            let slots = state.slots.lock().unwrap();
            let light = slots.iter().find(|s| s.id == "light").unwrap();
            assert!(!light.momentary);
            assert!(light.active);
            assert!(
                slots
                    .iter()
                    .find(|s| s.id == "curtain_open")
                    .unwrap()
                    .momentary
            );
            assert!(
                slots
                    .iter()
                    .find(|s| s.id == "curtain_close")
                    .unwrap()
                    .momentary
            );
            assert!(
                !slots
                    .iter()
                    .find(|s| s.id == "projector_on")
                    .unwrap()
                    .momentary
            );
            assert!(!slots.iter().find(|s| s.id == "camera").unwrap().momentary);
            // Bottom row: curtains adjacent on the left, camera at bottom-right
            assert_eq!(slots[6].id, "curtain_open");
            assert_eq!(slots[7].id, "curtain_close");
            assert_eq!(slots[8].id, "camera");
        }
        state.apply_placeholder_action("purifier").unwrap();
        state.apply_placeholder_action("fan").unwrap();
        {
            let slots = state.slots.lock().unwrap();
            assert!(slots.iter().find(|s| s.id == "purifier").unwrap().active);
            assert!(slots.iter().find(|s| s.id == "fan").unwrap().active);
        }
    }

    #[test]
    fn publish_bumps_version_only_on_content_change() {
        let state = KindleState::new(None);
        let snap = DashboardState {
            version: 0,
            ui_version: UI_VERSION,
            date_main: "12月13日".into(),
            date_sub: "2026年 · 星期六".into(),
            date_note: "丙午年 · 农历冬月初五 · 国家公祭日 · 休".into(),
            poll_interval_secs: POLL_INTERVAL_SECS,
            next_poll_secs: POLL_INTERVAL_SECS,
            ha_configured: true,
            ha_status_text: "HA 在线".into(),
            weather: WeatherSnapshot {
                city: "北京".into(),
                temp_text: "5°".into(),
                condition: "晴".into(),
                range_text: "高 8° / 低 -3°".into(),
                detail_text: "湿度 20% · 风速 12 km/h".into(),
            },
            env_rows: vec![SensorRow {
                label: "温度".into(),
                value: "28.1°C".into(),
            }],
            indoor_note: "HA 实时传感 (1/4)".into(),
            downloads: Vec::new(),
            slogan: "12月13日，今天是冬月初五。".into(),
            wallpaper_version: "test-ver".into(),
            slots: default_placeholder_slots(),
        };
        state.publish(&snap);
        let v1 = state.version.load(Ordering::Relaxed);
        assert!(v1 >= 1);
        // Date/time-only differences must NOT bump (excluded from content key)
        let mut date_changed = snap.clone();
        date_changed.date_main = "12月14日".into();
        state.publish(&date_changed);
        assert_eq!(state.version.load(Ordering::Relaxed), v1);
        // Rendered content change must bump
        let mut content_changed = snap.clone();
        content_changed.indoor_note = "HA 实时传感 (2/4)".into();
        state.publish(&content_changed);
        assert!(state.version.load(Ordering::Relaxed) > v1);
    }

    #[test]
    fn ha_auto_resolver_matches_sensors_and_devices() {
        let states = vec![
            json!({"entity_id":"sensor.living_temp","state":"23.4","attributes":{"device_class":"temperature","unit_of_measurement":"°C","friendly_name":"客厅温度"}}),
            json!({"entity_id":"sensor.living_hum","state":"48.2","attributes":{"device_class":"humidity","unit_of_measurement":"%","friendly_name":"客厅湿度"}}),
            json!({"entity_id":"sensor.zhimi_cn_53735372_m1_temperature_p_3_3","state":"14","attributes":{"device_class":"temperature","unit_of_measurement":"°C","friendly_name":"空气净化器 环境参数 温度值"}}),
            json!({"entity_id":"sensor.miaomiaoc_cn_blt_3_1cnjpbavgeg00_t2_temperature_p_2_1","state":"28.1","attributes":{"device_class":"temperature","unit_of_measurement":"°C","friendly_name":"温湿度计 温湿度传感器 温度"}}),
            json!({"entity_id":"sensor.miaomiaoc_cn_blt_3_1cnjpbavgeg00_t2_relative_humidity_p_2_2","state":"70","attributes":{"device_class":"humidity","unit_of_measurement":"%","friendly_name":"温湿度计 温湿度传感器 湿度"}}),
            json!({"entity_id":"sensor.air_pm25","state":"16","attributes":{"device_class":"pm25","unit_of_measurement":"µg/m³","friendly_name":"客厅 PM2.5"}}),
            json!({"entity_id":"sensor.zhimi_cn_53735372_m1_filter_life_level_p_4_1","state":"57","attributes":{"unit_of_measurement":"%","friendly_name":"空气净化器 滤芯 滤芯剩余寿命"}}),
            json!({"entity_id":"sensor.miaomiaoc_cn_blt_3_1cnjpbavgeg00_t2_battery_level_p_3_1","state":"100","attributes":{"device_class":"battery","unit_of_measurement":"%","friendly_name":"温湿度计 电池 电池电量"}}),
            json!({"entity_id":"sensor.xiao_mi_15_pro_max_battery_level","state":"87","attributes":{"device_class":"battery","unit_of_measurement":"%","friendly_name":"小米 15 Pro Max Battery level"}}),
            json!({"entity_id":"light.living_main","state":"on","attributes":{"friendly_name":"客厅主灯","effect":"流动彩虹","effect_list":["白灯","夜灯","流动彩虹"]}}),
            json!({"entity_id":"cover.living_curtain","state":"closed","attributes":{"friendly_name":"客厅窗帘"}}),
            json!({"entity_id":"media_player.xgimi_projector","state":"off","attributes":{"friendly_name":"客厅投影仪"}}),
            json!({"entity_id":"media_player.ji_mi_unified","state":"off","attributes":{"friendly_name":"极米投影应用 极米投影统一控制","source_list":["云视听极光","银河奇异果"]}}),
            json!({"entity_id":"media_player.xiaomi_speaker","state":"off","attributes":{"friendly_name":"小爱音箱Play 音箱"}}),
            json!({"entity_id":"script.cycle_desk_lamp_effect","state":"off","attributes":{"friendly_name":"台灯循环模式"}}),
            json!({"entity_id":"scene.tai_deng_yue_du_mo_shi","state":"2026-12-04T09:21:38.933228+00:00","attributes":{"friendly_name":"台灯 阅读模式"}}),
            json!({"entity_id":"script.mr_li_curtain_stop","state":"off","attributes":{"friendly_name":"窗帘停止"}}),
            json!({"entity_id":"switch.xiaomi_camera_on","state":"off","attributes":{"friendly_name":"摄像头 开关"}}),
            json!({"entity_id":"switch.xiaomi_camera_cruise","state":"on","attributes":{"friendly_name":"摄像头 巡航开关"}}),
            json!({"entity_id":"script.mr_li_curtain_learn_up","state":"off","attributes":{"friendly_name":"窗帘学习上升（三次短按）"}}),
            json!({"entity_id":"fan.xiaomi_purifier","state":"on","attributes":{"friendly_name":"空气净化器"}}),
            json!({"entity_id":"fan.standing_fan","state":"off","attributes":{"friendly_name":"客厅电扇"}}),
        ];
        let resolved = resolve_ha_dashboard(&states, &EntityOverrides::default());
        let row = |label: &str| {
            resolved
                .env_rows
                .iter()
                .find(|r| r.label == label)
                .map(|r| r.value.clone())
        };
        // 独立温湿度计应压过净化器内置温度和泛化"客厅温度"
        assert_eq!(row("温度").as_deref(), Some("28.1°C"));
        assert_eq!(row("湿度").as_deref(), Some("70%"));
        assert_eq!(row("净化器").as_deref(), Some("14°C"));
        assert_eq!(row("PM2.5").as_deref(), Some("16 优"));
        // 滤芯与电量行已按需求移除，传感器虽然存在也不应出现在面板里
        assert_eq!(row("滤芯").as_deref(), None);
        assert_eq!(resolved.indoor_note, "HA 实时传感 (4/4)");
        assert_eq!(
            resolved
                .slots
                .iter()
                .find(|s| s.id == "light")
                .unwrap()
                .entity_id
                .as_deref(),
            Some("light.living_main")
        );
        assert!(
            resolved
                .slots
                .iter()
                .find(|s| s.id == "light")
                .unwrap()
                .active
        );
        assert_eq!(
            resolved
                .slots
                .iter()
                .find(|s| s.id == "curtain_open")
                .unwrap()
                .entity_id
                .as_deref(),
            Some("cover.living_curtain")
        );
        assert_eq!(
            resolved
                .slots
                .iter()
                .find(|s| s.id == "projector_on")
                .unwrap()
                .entity_id
                .as_deref(),
            Some("media_player.ji_mi_unified")
        );
        assert_eq!(
            resolved
                .slots
                .iter()
                .find(|s| s.id == "lamp_mode")
                .unwrap()
                .entity_id
                .as_deref(),
            Some("script.cycle_desk_lamp_effect")
        );
        assert_eq!(
            resolved
                .slots
                .iter()
                .find(|s| s.id == "lamp_mode")
                .unwrap()
                .status_text,
            "流动彩虹"
        );
        assert_eq!(
            resolved
                .slots
                .iter()
                .find(|s| s.id == "tencent_video")
                .unwrap()
                .entity_id
                .as_deref(),
            Some("media_player.ji_mi_unified")
        );
        assert_eq!(
            resolved
                .slots
                .iter()
                .find(|s| s.id == "camera")
                .unwrap()
                .entity_id
                .as_deref(),
            Some("switch.xiaomi_camera_on")
        );
        assert_eq!(
            pick_tencent_source(
                resolved
                    .slots
                    .iter()
                    .find(|s| s.id == "tencent_video")
                    .and_then(|s| s.entity_id.as_deref())
                    .and_then(|eid| find_exact(&states, eid))
            ),
            "云视听极光"
        );
        assert_eq!(resolved.status_text, "HA 在线 · 已绑定 9/9");
        assert_eq!(
            resolved
                .slots
                .iter()
                .find(|s| s.id == "purifier")
                .unwrap()
                .entity_id
                .as_deref(),
            Some("fan.xiaomi_purifier")
        );
        assert_eq!(
            resolved
                .slots
                .iter()
                .find(|s| s.id == "fan")
                .unwrap()
                .entity_id
                .as_deref(),
            Some("fan.standing_fan")
        );
        assert_eq!(
            service_for_slot("curtain_open", "cover.living_curtain", false)
                .unwrap()
                .0,
            "cover.open_cover"
        );
        assert_eq!(
            service_for_slot("curtain_close", "cover.living_curtain", false)
                .unwrap()
                .0,
            "cover.close_cover"
        );
        assert_eq!(
            service_for_slot("projector_on", "media_player.ji_mi_unified", false)
                .unwrap()
                .0,
            "media_player.turn_on"
        );
        assert_eq!(
            service_for_slot("projector_on", "media_player.ji_mi_unified", true)
                .unwrap()
                .0,
            "media_player.turn_off"
        );
        assert_eq!(
            service_for_slot("light", "light.living_main", true)
                .unwrap()
                .0,
            "light.turn_off"
        );
        assert_eq!(
            service_for_slot("lamp_mode", "script.cycle_desk_lamp_effect", false)
                .unwrap()
                .0,
            "script.turn_on"
        );
        assert_eq!(
            service_for_slot("camera", "switch.xiaomi_camera_on", false)
                .unwrap()
                .0,
            "switch.turn_on"
        );
        assert_eq!(
            service_for_slot("camera", "switch.xiaomi_camera_on", true)
                .unwrap()
                .0,
            "switch.turn_off"
        );
    }

    #[tokio::test]
    async fn index_route_serves_kindle_html() {
        let state = Arc::new(KindleState::new_with_profile(
            None,
            crate::profile::Profile::default(),
        ));
        let resp = index_html(State(state)).await.into_response();
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let body = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(body.contains("Home Dashboard"));
        assert!(body.contains("wifi-icon"));
        assert!(body.contains("kindle-batt"));
        assert!(body.contains("__kindleBattery"));
        assert!(body.contains("date-note"));
        assert!(!body.contains("day-period"));
        assert!(body.contains("tile-icon"));
        assert!(body.contains("室内环境"));
        assert!(body.contains("env-table"));
        assert!(body.contains("slot-cell-8"));
        assert!(body.contains("weather-icon"));
        assert!(body.contains("is-pressed"));
        assert!(body.contains("slogan-line"));
        assert!(body.contains(&format!("var PAGE_UI_VERSION = {UI_VERSION};")));
        assert!(body.contains("dl-block"));
        assert!(body.contains("dl-track"));
        assert!(body.contains("dl-inv"));
        assert!(body.contains("正在下载"));
        assert!(body.contains("renderDownloads"));
        assert!(!body.contains(".tile.is-active"));
        assert!(!body.contains("/kindle/api/wait"));
        assert!(body.contains("next_poll_secs"));
        assert!(!body.contains("护屏策略：无分钟时钟"));
        assert!(body.contains("/kindle/api/state"));
    }

    #[test]
    fn profile_overrides_kindle_location_urls_and_title() {
        let mut profile = crate::profile::Profile::default();
        profile.assistant_name = Some("Studio Panel".into());
        profile.location.city = Some("Shanghai".into());
        profile.location.latitude = Some(31.2304);
        profile.location.longitude = Some(121.4737);
        profile.integrations.slogan_url = Some("https://example.invalid/slogan".into());
        profile.integrations.calendar_url = Some("https://example.invalid/calendar".into());

        let state = KindleState::new_with_profile(None, profile);
        assert_eq!(state.city, "Shanghai");
        assert_eq!(state.lat.as_deref(), Some("31.2304"));
        assert_eq!(state.lon.as_deref(), Some("121.4737"));
        assert_eq!(
            state.slogan_url.as_deref(),
            Some("https://example.invalid/slogan")
        );
        assert_eq!(
            state.calendar_url.as_deref(),
            Some("https://example.invalid/calendar")
        );
        let html = render_index_html(state.custom_title.as_deref());
        assert!(html.contains("<title>Studio Panel · Kindle</title>"));
        assert!(html.contains("<div class=\"top-title\">Studio Panel</div>"));

        let mut city_only = crate::profile::Profile::default();
        city_only.location.city = Some("Tokyo".into());
        let city_state = KindleState::new_with_profile(None, city_only);
        assert_eq!(city_state.city, "Tokyo");
        assert_eq!(city_state.lat.as_deref(), Some("35.6762"));
        assert_eq!(city_state.lon.as_deref(), Some("139.6503"));
        assert_eq!(city_state.slogan_url, None);
        assert_eq!(city_state.calendar_url, None);
    }

    #[test]
    fn next_poll_skips_overnight_quiet_hours() {
        // Daytime: normal 15-minute interval
        assert_eq!(
            next_poll_secs_for(8, 0, 0, POLL_INTERVAL_SECS),
            POLL_INTERVAL_SECS
        );
        assert_eq!(
            next_poll_secs_for(14, 30, 0, POLL_INTERVAL_SECS),
            POLL_INTERVAL_SECS
        );
        assert_eq!(
            next_poll_secs_for(23, 44, 59, POLL_INTERVAL_SECS),
            POLL_INTERVAL_SECS
        );
        // Late night where next poll would land in 00:00-08:00: sleep straight to 08:00:05
        assert_eq!(
            next_poll_secs_for(23, 50, 0, POLL_INTERVAL_SECS),
            600 + 8 * 3600 + 5
        );
        // Inside 00:00-08:00 quiet hours: sleep straight to 08:00:05
        assert_eq!(
            next_poll_secs_for(0, 0, 0, POLL_INTERVAL_SECS),
            8 * 3600 + 5
        );
        assert_eq!(
            next_poll_secs_for(3, 30, 0, POLL_INTERVAL_SECS),
            4 * 3600 + 30 * 60 + 5
        );
        assert_eq!(next_poll_secs_for(7, 59, 0, POLL_INTERVAL_SECS), 65);
    }

    #[tokio::test]
    async fn downloads_keep_standard_15min_poll_interval() {
        let state = Arc::new(KindleState::new(None));
        let Json(api) = api_state(State(state)).await;
        assert_eq!(api.poll_interval_secs, POLL_INTERVAL_SECS);
        assert_eq!(POLL_INTERVAL_SECS, 15 * 60);
    }

    #[test]
    fn download_row_formats_progress_speed_and_non_active_status() {
        let row = download_row(
            "  流浪地球2.4K.mkv  ",
            crate::download::TaskStatus::Downloading,
            512,
            1024,
            2 * 1024 * 1024,
        );
        assert_eq!(row.title, "流浪地球2.4K.mkv");
        assert_eq!(row.progress, "50.0%");
        assert_eq!(row.size_text, "512 B / 1.00 KB");
        assert_eq!(row.percent, 50);
        assert_eq!(
            row.speed,
            format!("{}/s", crate::download::format_bytes(2 * 1024 * 1024))
        );

        // Unknown total size falls back to downloaded bytes
        let row = download_row(
            "magnet-task",
            crate::download::TaskStatus::Downloading,
            5 * 1024 * 1024,
            0,
            0,
        );
        assert_eq!(row.progress, crate::download::format_bytes(5 * 1024 * 1024));
        assert_eq!(row.size_text, "");
        assert_eq!(row.percent, 0);
        assert!(row.speed.ends_with("/s"));

        // Paused / queued tasks show the status label instead of speed
        let row = download_row("demo", crate::download::TaskStatus::Paused, 10, 100, 999);
        assert_eq!(row.speed, "已暂停");
        assert_eq!(row.progress, "10.0%");
        assert_eq!(row.percent, 10);
        let row = download_row("demo", crate::download::TaskStatus::Queued, 0, 0, 0);
        assert_eq!(row.speed, "排队中");
        assert_eq!(row.progress, "0 B");

        // Long titles are truncated to a fixed char budget with ellipsis
        let long = "WandaVision.S01.1080p.BluRay.DDP.7.1.x265-edge2020-extra-suffix.mkv";
        let row = download_row(long, crate::download::TaskStatus::Downloading, 0, 0, 0);
        assert_eq!(row.title.chars().count(), 36);
        assert!(row.title.ends_with('…'));
    }

    #[tokio::test]
    async fn kindle_html_es5_and_api_state_contract() {
        let state = Arc::new(KindleState::new_with_profile(
            None,
            crate::profile::Profile::default(),
        ));
        let html_resp = index_html(State(state.clone())).await.into_response();
        let html_bytes = axum::body::to_bytes(html_resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let html = String::from_utf8(html_bytes.to_vec()).unwrap();
        let Json(api) = api_state(State(state)).await;

        assert!(!html.contains("__PAGE_UI_VERSION__"));
        assert_eq!(api.ui_version, UI_VERSION);
        assert!(
            html.contains(&format!("var PAGE_UI_VERSION = {};", api.ui_version)),
            "PAGE_UI_VERSION in HTML must match api_state().ui_version to avoid reload loops"
        );

        let script_start = html.find("<script>").expect("missing <script>") + "<script>".len();
        let script_end = html[script_start..]
            .find("</script>")
            .expect("missing </script>")
            + script_start;
        let js = &html[script_start..script_end];
        for (needle, label) in [
            ("let ", "ES6 let"),
            ("const ", "ES6 const"),
            ("=>", "ES6 arrow function"),
            ("`", "ES6 template literal"),
        ] {
            assert!(
                !js.contains(needle),
                "Kindle PW3 WebKit only supports ES5, found {label} ({needle:?})"
            );
        }
    }

    #[tokio::test]
    async fn kindle_frontend_runtime_renders_slots_and_inverted_downloads_without_reload_loop() {
        let node_ok = std::process::Command::new("node")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success());
        if !node_ok {
            return;
        }

        let state = Arc::new(KindleState::new_with_profile(
            None,
            crate::profile::Profile::default(),
        ));
        let html_resp = index_html(State(state.clone())).await.into_response();
        let html_bytes = axum::body::to_bytes(html_resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let html = String::from_utf8(html_bytes.to_vec()).unwrap();
        let script_start = html.find("<script>").unwrap() + "<script>".len();
        let script_end = html[script_start..].find("</script>").unwrap() + script_start;
        let page_js = &html[script_start..script_end];

        let Json(initial_state) = api_state(State(state)).await;
        let mut two_shows = initial_state.clone();
        two_shows.downloads = vec![
            download_row(
                "Moon Knight (2022) Season 1 S01 1080p",
                crate::download::TaskStatus::Downloading,
                500,
                1000,
                3 * 1024 * 1024,
            ),
            download_row(
                "WandaVision.S01.1080p.BluRay",
                crate::download::TaskStatus::Downloading,
                1000,
                1000,
                512 * 1024,
            ),
        ];
        let mut bumped_ver = initial_state.clone();
        bumped_ver.ui_version = UI_VERSION + 1;

        let harness = format!(
            r#"
const assert = require('assert');
const responses = [
  {initial_json},
  {two_shows_json},
  {bumped_json},
];
let respIdx = 0;
let reloadCalls = 0;

function makeEl(id, cls, clientWidth) {{
  return {{
    id: id || '',
    className: cls || '',
    textContent: id === 'ha-status' ? '连接中...' : '',
    _innerHTML: '',
    clientWidth: clientWidth || 0,
    style: {{ display: id === 'dl-block' ? 'none' : '' }},
    _children: [],
    setAttribute: function () {{}},
    get innerHTML() {{ return this._innerHTML; }},
    set innerHTML(v) {{
      this._innerHTML = String(v);
      this._children = [];
      if (this.id === 'dl-list') {{
        const tracks = this._innerHTML.split('<div class="dl-track">').slice(1);
        for (let i = 0; i < tracks.length; i++) {{
          const base = makeEl('', 'dl-layer dl-base', 0);
          const inv = makeEl('', 'dl-layer dl-inv', 0);
          const track = makeEl('', 'dl-track', 320);
          track._children = [base, inv];
          this._children.push(track, base, inv);
        }}
      }}
    }},
    getElementsByTagName: function () {{ return this._children; }},
    parentNode: {{ removeChild: function () {{}} }},
    appendChild: function () {{}},
  }};
}}

const elements = {{}};
const ids = [
  'stage', 'date-main', 'date-sub', 'date-note', 'ha-status',
  'weather-city', 'weather-temp', 'weather-cond', 'weather-range', 'weather-detail', 'weather-icon',
  'indoor-note', 'slogan-line', 'env-table',
  'dl-block', 'dl-title', 'dl-list',
  'kindle-batt-text', 'batt-fill', 'feedback', 'flash-overlay',
  'slot-cell-0', 'slot-cell-1', 'slot-cell-2',
  'slot-cell-3', 'slot-cell-4', 'slot-cell-5',
  'slot-cell-6', 'slot-cell-7', 'slot-cell-8',
];
for (const id of ids) {{
  elements[id] = makeEl(id, '', id === 'dl-list' ? 324 : 0);
}}

global.window = {{
  innerWidth: 1448,
  innerHeight: 1072,
  location: {{ reload: function () {{ reloadCalls += 1; }} }},
  addEventListener: function () {{}},
}};
global.document = {{
  hidden: false,
  documentElement: {{ clientWidth: 1448, clientHeight: 1072 }},
  head: {{ appendChild: function () {{}} }},
  getElementById: function (id) {{ return elements[id] || null; }},
  createElement: function (tag) {{ return makeEl(tag, '', 0); }},
  addEventListener: function () {{}},
}};
global.Image = function () {{ return {{ src: '' }}; }};
global.setTimeout = function () {{ return 1; }};
global.clearTimeout = function () {{}};
global.XMLHttpRequest = function () {{
  this.open = function () {{}};
  this.setRequestHeader = function () {{}};
  this.send = function () {{
    this.readyState = 4;
    this.status = 200;
    this.responseText = JSON.stringify(responses[respIdx++]);
    if (this.onreadystatechange) this.onreadystatechange();
  }};
}};

{page_js}

// 1. Initial boot must NOT reload and must move past "连接中..."
assert.strictEqual(reloadCalls, 0, 'initial load with matching ui_version must not reload');
assert.notStrictEqual(elements['ha-status'].textContent, '连接中...');
assert.ok(elements['slot-cell-6'].innerHTML.includes('开窗帘'), 'slot 6 should be 开窗帘');
assert.ok(elements['slot-cell-7'].innerHTML.includes('关窗帘'), 'slot 7 should be 关窗帘');
assert.ok(elements['slot-cell-8'].innerHTML.includes('摄像头'), 'slot 8 should be 摄像头');
assert.strictEqual(elements['dl-block'].style.display, 'none');

// 2. Refresh with 2 active shows renders both with 50% and 100% inverted layers
global.window.manualRefresh(null);
assert.strictEqual(reloadCalls, 0);
assert.strictEqual(elements['dl-block'].style.display, 'block');
assert.strictEqual(elements['dl-title'].textContent, '正在下载 (2)');
const dlHtml = elements['dl-list'].innerHTML;
assert.ok(dlHtml.includes('Moon Knight'), 'missing show 1');
assert.ok(dlHtml.includes('WandaVision'), 'missing show 2');
assert.ok(dlHtml.includes('width:50%'), 'missing 50% fill');
assert.ok(dlHtml.includes('width:100%'), 'missing 100% fill');
assert.ok(dlHtml.includes('dl-layer dl-inv'), 'missing inverted white-text layer');
const invLayers = elements['dl-list']._children.filter(c => c.className === 'dl-layer dl-inv');
assert.strictEqual(invLayers.length, 2);
assert.strictEqual(invLayers[0].style.width, '320px');
assert.strictEqual(invLayers[1].style.width, '320px');

// 3. Mismatched ui_version triggers reload once
global.window.manualRefresh(null);
assert.strictEqual(reloadCalls, 1, 'mismatched ui_version should trigger reload');
"#,
            initial_json = serde_json::to_string(&initial_state).unwrap(),
            two_shows_json = serde_json::to_string(&two_shows).unwrap(),
            bumped_json = serde_json::to_string(&bumped_ver).unwrap(),
        );

        let script_path = std::env::temp_dir().join(format!(
            "mr-li-kindle-js-test-{}.js",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::write(&script_path, harness).unwrap();
        let output = std::process::Command::new("node")
            .arg(&script_path)
            .output()
            .unwrap();
        let _ = std::fs::remove_file(&script_path);
        assert!(
            output.status.success(),
            "Kindle frontend JS runtime test failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
