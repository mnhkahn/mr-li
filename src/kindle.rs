//! E-ink friendly Home Assistant landscape dashboard server for Kindle.
//!
//! Designed for maximum E-Ink screen longevity (no minute clock, strict field-level DOM diff,
//! zero CSS transitions/animations, low-frequency polling with overnight quiet hours) and
//! full compatibility with older Kindle WebKit/Mesquite browsers (table layout + ES5 JS).

use anyhow::Result;
use axum::{
    Json, Router,
    extract::State,
    http::header,
    response::{Html, IntoResponse},
    routing::{get, post},
};
use chrono::{Datelike, Timelike};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const WEATHER_URL: &str = "https://api.open-meteo.com/v1/forecast";
const DEFAULT_CITY: &str = "北京";
const DEFAULT_LAT: &str = "39.9042";
const DEFAULT_LON: &str = "116.4074";
const WEATHER_CACHE_TTL: Duration = Duration::from_secs(60 * 60);
const POLL_INTERVAL_SECS: u64 = 300; // 5 minutes, diff-only updates
const UI_VERSION: u32 = 6;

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

#[derive(Debug, Clone, Serialize)]
pub struct DashboardState {
    pub ui_version: u32,
    pub date_main: String,
    pub date_sub: String,
    pub day_period: String,
    pub quiet_hours: bool,
    pub poll_interval_secs: u64,
    pub ha_configured: bool,
    pub ha_status_text: String,
    pub weather: WeatherSnapshot,
    pub indoor_temp: String,
    pub indoor_humidity: String,
    pub indoor_pm25: String,
    pub indoor_note: String,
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

pub struct KindleState {
    ha_configured: bool,
    slots: Mutex<Vec<TileSlot>>,
    weather: tokio::sync::Mutex<Option<CachedWeather>>,
    city: String,
    lat: String,
    lon: String,
}

impl KindleState {
    pub fn new(ha_configured: bool) -> Self {
        let city = std::env::var("MR_LI_KINDLE_CITY")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_CITY.to_string());
        let lat = std::env::var("MR_LI_KINDLE_LAT")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_LAT.to_string());
        let lon = std::env::var("MR_LI_KINDLE_LON")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_LON.to_string());
        Self {
            ha_configured,
            slots: Mutex::new(default_placeholder_slots()),
            weather: tokio::sync::Mutex::new(None),
            city,
            lat,
            lon,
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
        let fetched = fetch_open_meteo(&self.city, &self.lat, &self.lon).await;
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

    async fn snapshot(&self, force_weather: bool) -> DashboardState {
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
        let hour = now.hour();
        let day_period = match hour {
            0..=5 => "凌晨",
            6..=11 => "上午",
            12..=13 => "中午",
            14..=17 => "下午",
            18..=22 => "晚上",
            _ => "深夜",
        };
        let quiet_hours = hour < 7;
        let date_main = format!("{}月{}日", now.month(), now.day());
        let date_sub = format!("{}年 · {}", now.year(), weekday);
        let weather = self.current_weather(force_weather).await;
        let slots = self
            .slots
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|_| default_placeholder_slots());

        DashboardState {
            ui_version: UI_VERSION,
            date_main,
            date_sub,
            day_period: day_period.into(),
            quiet_hours,
            poll_interval_secs: POLL_INTERVAL_SECS,
            ha_configured: self.ha_configured,
            ha_status_text: if self.ha_configured {
                "HA 已配置 · 占位演示中".into()
            } else {
                "占位预览模式".into()
            },
            weather,
            indoor_temp: "--°C".into(),
            indoor_humidity: "--%".into(),
            indoor_pm25: "--".into(),
            indoor_note: "待接入 HA 传感器".into(),
            slots,
        }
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
            "projector_on" => Ok("已执行：投影仪开机".into()),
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
            id: "projector_on".into(),
            title: "投影仪开机".into(),
            status_text: "".into(),
            active: false,
            momentary: true,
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
            id: "fan".into(),
            title: "电扇".into(),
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

async fn api_state(State(state): State<Arc<KindleState>>) -> Json<DashboardState> {
    Json(state.snapshot(false).await)
}

async fn api_refresh(State(state): State<Arc<KindleState>>) -> Json<DashboardState> {
    Json(state.snapshot(true).await)
}

async fn api_action(
    State(state): State<Arc<KindleState>>,
    Json(req): Json<ActionRequest>,
) -> Json<ActionResponse> {
    let (ok, message) = match state.apply_placeholder_action(req.id.trim()) {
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

async fn index_html() -> impl IntoResponse {
    (
        [(header::CACHE_CONTROL, "no-store, no-cache, must-revalidate")],
        Html(KINDLE_HTML),
    )
}

pub fn router(state: Arc<KindleState>) -> Router {
    Router::new()
        .route("/kindle", get(index_html))
        .route("/kindle/api/state", get(api_state))
        .route("/kindle/api/refresh", post(api_refresh))
        .route("/kindle/api/action", post(api_action))
        .with_state(state)
}

/// High-contrast, zero-animation, ES5-compatible landscape E-Ink dashboard.
const KINDLE_HTML: &str = r#"<!DOCTYPE html>
<html lang="zh-CN">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1.0, maximum-scale=1.0, user-scalable=no">
<title>家庭中控 · Kindle</title>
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
    width: 38%;
    vertical-align: top;
    border-right: 4px solid #000000;
    padding: 28px 26px 20px 28px;
  }
  td.right-pane {
    width: 62%;
    vertical-align: top;
    padding: 22px 26px 18px 26px;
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
    font-size: 24px;
    font-weight: 700;
  }
  .period-badge {
    display: inline-block;
    margin-top: 12px;
    padding: 4px 12px;
    border: 2px solid #000000;
    font-size: 18px;
    font-weight: 700;
  }
  .divider {
    border-top: 3px solid #000000;
    margin: 22px 0;
  }
  .weather-city {
    font-size: 20px;
    font-weight: 700;
    margin-bottom: 6px;
  }
  .weather-hero {
    line-height: 1.05;
  }
  .weather-temp {
    font-size: 62px;
    font-weight: 800;
    display: inline-block;
    margin-right: 12px;
  }
  .weather-cond {
    font-size: 30px;
    font-weight: 700;
    display: inline-block;
  }
  .weather-meta {
    margin-top: 10px;
    font-size: 20px;
    font-weight: 600;
    line-height: 1.5;
  }
  .indoor-title {
    font-size: 20px;
    font-weight: 700;
    margin-bottom: 8px;
  }
  .indoor-val {
    font-size: 26px;
    font-weight: 800;
    line-height: 1.45;
  }
  .indoor-pm25 {
    margin-top: 6px;
    font-size: 24px;
    font-weight: 800;
  }
  .indoor-note {
    margin-top: 6px;
    font-size: 16px;
    font-weight: 600;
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
  .grid-wrap {
    padding: 18px 0 14px 0;
    vertical-align: top;
  }
  table.tile-grid {
    width: 100%;
    height: 100%;
    border-collapse: separate;
    border-spacing: 16px;
    margin: -16px;
    width: calc(100% + 32px);
    table-layout: fixed;
  }
  td.tile-cell {
    width: 50%;
    height: 33%;
    vertical-align: middle;
  }
  .tile {
    width: 100%;
    height: 100%;
    min-height: 138px;
    border: 4px solid #000000;
    background: #ffffff;
    color: #000000;
    text-align: center;
    padding: 18px 14px;
    cursor: pointer;
    display: table;
  }
  .tile-inner {
    display: table-cell;
    vertical-align: middle;
  }
  .tile.is-active {
    background: #000000;
    color: #ffffff;
  }
  .tile.is-reserved {
    border-style: dashed;
    border-width: 3px;
    cursor: default;
  }
  .tile-icon {
    width: 88px;
    height: 88px;
    margin: 0 auto 10px auto;
    display: block;
  }
  .tile-title {
    font-size: 26px;
    font-weight: 800;
    line-height: 1.15;
  }
  .tile-state {
    margin-top: 6px;
    font-size: 18px;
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
      <div class="period-badge" id="day-period">护屏待机</div>

      <div class="divider"></div>

      <div class="weather-city" id="weather-city">天气</div>
      <div class="weather-hero">
        <span class="weather-temp" id="weather-temp">--°</span>
        <span class="weather-cond" id="weather-cond">加载中</span>
      </div>
      <div class="weather-meta">
        <div id="weather-range">高 --° / 低 --°</div>
        <div id="weather-detail">湿度 --% · 风速 --</div>
      </div>

      <div class="divider"></div>

      <div class="indoor-title">室内空气</div>
      <div class="indoor-val" id="indoor-val">--°C &nbsp;|&nbsp; --%</div>
      <div class="indoor-pm25" id="indoor-pm25">PM2.5 &nbsp;--</div>
      <div class="indoor-note" id="indoor-note">待接入 HA 传感器</div>
    </td>
    <td class="right-pane">
      <table class="right-shell">
        <tr>
          <td class="top-bar">
            <div class="top-title">家庭中控</div>
            <div class="top-status" id="ha-status">连接中...</div>
          </td>
        </tr>
        <tr>
          <td class="grid-wrap">
            <table class="tile-grid">
              <tr>
                <td class="tile-cell" id="slot-cell-0"></td>
                <td class="tile-cell" id="slot-cell-1"></td>
              </tr>
              <tr>
                <td class="tile-cell" id="slot-cell-2"></td>
                <td class="tile-cell" id="slot-cell-3"></td>
              </tr>
              <tr>
                <td class="tile-cell" id="slot-cell-4"></td>
                <td class="tile-cell" id="slot-cell-5"></td>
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
  var pollIntervalMs = 300000; // 5 minutes default
  var PAGE_UI_VERSION = 6;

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
        '</svg>';
    }
    if (id === 'fan') {
      /* Lucide fan (4-blade) */
      return base +
        '<path d="M10.827 16.379a6.082 6.082 0 0 1-8.618-7.002l5.412 1.45a6.082 6.082 0 0 1 7.002-8.618l-1.45 5.412a6.082 6.082 0 0 1 8.618 7.002l-5.412-1.45a6.082 6.082 0 0 1-7.002 8.618l1.45-5.412Z"/>' +
        '<circle cx="12" cy="12" r="1.5"/>' +
        '</svg>';
    }
    return base +
      '<circle cx="12" cy="12" r="9" stroke-dasharray="3 2.5"/>' +
      '<path d="M12 8v8"/>' +
      '<path d="M8 12h8"/>' +
      '</svg>';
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
    if (slot.active) cls += ' is-active';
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

  function applyState(next) {
    if (next.ui_version && next.ui_version !== PAGE_UI_VERSION) {
      window.location.reload(true);
      return;
    }
    var prev = lastState;
    setTextIfChanged('date-main', next.date_main);
    setTextIfChanged('date-sub', next.date_sub);
    setTextIfChanged(
      'day-period',
      next.quiet_hours ? (next.day_period + ' · 夜间零刷新') : next.day_period
    );
    setTextIfChanged('ha-status', next.ha_status_text);

    if (next.weather) {
      setTextIfChanged('weather-city', next.weather.city + '天气');
      setTextIfChanged('weather-temp', next.weather.temp_text);
      setTextIfChanged('weather-cond', next.weather.condition);
      setTextIfChanged('weather-range', next.weather.range_text);
      setTextIfChanged('weather-detail', next.weather.detail_text);
    }

    setTextIfChanged('indoor-val', next.indoor_temp + '  |  ' + next.indoor_humidity);
    setTextIfChanged('indoor-pm25', 'PM2.5  ' + (next.indoor_pm25 || '--'));
    setTextIfChanged('indoor-note', next.indoor_note);

    var slots = next.slots || [];
    var prevSlots = prev && prev.slots ? prev.slots : [];
    for (var i = 0; i < 6; i++) {
      if (slots[i]) {
        renderSlot(i, slots[i], prevSlots[i]);
      }
    }

    if (next.poll_interval_secs && next.poll_interval_secs >= 60) {
      pollIntervalMs = next.poll_interval_secs * 1000;
    }
    lastState = next;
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

  function scheduleNextPoll() {
    if (pollTimer) clearTimeout(pollTimer);
    pollTimer = setTimeout(function () {
      var h = new Date().getHours();
      if (h < 7) {
        // Overnight quiet hours: skip network & screen wake
        scheduleNextPoll();
        return;
      }
      xhrJson('GET', '/kindle/api/state', null, function (err, data) {
        if (!err && data) {
          applyState(data);
        }
        scheduleNextPoll();
      });
    }, pollIntervalMs);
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
    addClass(tile, 'is-active');
    if (st) st.textContent = '✓ 已触发';
    setTimeout(function () {
      var cur = byId('tile-' + index);
      var curSt = byId('tile-state-' + index);
      removeClass(cur, 'is-active');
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
        if ((' ' + tile.className + ' ').indexOf(' is-active ') === -1) {
          addClass(tile, 'is-active');
        } else {
          removeClass(tile, 'is-active');
        }
      }
      if (st) st.textContent = '切换中...';
    }
    xhrJson('POST', '/kindle/api/action', { id: id }, function (err, res) {
      if (err || !res) {
        setTextIfChanged('feedback', '请求失败，请检查网络');
        return;
      }
      if (res.state) {
        applyState(res.state);
      }
      if (res.message) {
        setTextIfChanged('feedback', res.message);
      }
    });
  };

  window.manualRefresh = function (el) {
    flashButton(el, 650);
    setTextIfChanged('feedback', '正在刷新...');
    xhrJson('POST', '/kindle/api/refresh', {}, function (err, data) {
      if (err || !data) {
        setTextIfChanged('feedback', '刷新失败，请检查服务');
        return;
      }
      applyState(data);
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

  ensureLandscape();
  window.onresize = ensureLandscape;

  // Initial load
  xhrJson('GET', '/kindle/api/state', null, function (err, data) {
    if (!err && data) {
      applyState(data);
    } else {
      setTextIfChanged('ha-status', '服务连接失败');
    }
    scheduleNextPoll();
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
        let state = Arc::new(KindleState::new(false));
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
                slots
                    .iter()
                    .find(|s| s.id == "projector_on")
                    .unwrap()
                    .momentary
            );
        }
        state.apply_placeholder_action("purifier").unwrap();
        state.apply_placeholder_action("fan").unwrap();
        {
            let slots = state.slots.lock().unwrap();
            assert!(slots.iter().find(|s| s.id == "purifier").unwrap().active);
            assert!(slots.iter().find(|s| s.id == "fan").unwrap().active);
        }
    }

    #[tokio::test]
    async fn index_route_serves_kindle_html() {
        let resp = index_html().await.into_response();
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let body = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(body.contains("家庭中控"));
        assert!(body.contains("tile-icon"));
        assert!(!body.contains("护屏策略：无分钟时钟"));
        assert!(body.contains("/kindle/api/state"));
    }
}
