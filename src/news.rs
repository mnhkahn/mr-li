use crate::config::Config;
use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, Datelike, FixedOffset, NaiveDate, NaiveDateTime, TimeZone, Timelike, Utc};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, SystemTime},
};
use tokio::io::AsyncWriteExt;

const DEFAULT_MUSIC: &str = "morning-mood.wav";
const WIND_GUST_THRESHOLD: f64 = 40.0;
const COMMUTE_WIND_GUST_THRESHOLD: f64 = 35.0;
const COMMUTE_COLD_LOW_C: i64 = 0;
const COMMUTE_COLD_HIGH_C: i64 = 5;
const COMMUTE_HOT_HIGH_C: i64 = 35;
const GEEK_URL: &str = "https://www.cyeam.com/geek";
const GEEK_FETCH_TIMEOUT: Duration = Duration::from_secs(30);
const PREPARE_FETCH_DEADLINE_HOUR: u32 = 7;
const PREPARE_FETCH_DEADLINE_MINUTE: u32 = 57;
const PLAYBACK_HOUR: u32 = 8;
const PLAYBACK_MINUTE: u32 = 15;
const PLAYBACK_LABEL: &str = "08:15";
const COMMUTE_REMIND_HOUR: u32 = 9;
const COMMUTE_REMIND_MINUTE: u32 = 15;
const COMMUTE_TARGET_LEAVE_HOUR: u32 = 9;
const COMMUTE_TARGET_LEAVE_MINUTE: u32 = 30;
const WALK_TO_STATION_MINS: i64 = 10;
const BUS_LINE_NAME: &str = "26";
const BUS_DEST_STATION: &str = "二里庄";
const BUS_BOARD_STATION: &str = "三义庙";
const BUS_LINE_ID_FALLBACK: &str = "000000058403200";
const BJBUS_LINE_SEARCH_URL: &str = "https://www.bjbus.com/api/api_etaline_list.php";
const BJBUS_PROXY_URL: &str = "https://www.bjbus.com/home/api_rtbus_proxy.php";
const BJBUS_REFERER: &str = "https://www.bjbus.com/home/fun_rtbus.php?uSec=00000160&uSub=00000162";
const STANDARD_SYNTH_BUDGET_SECS: i64 = 270;
const WEATHER_URL: &str = "https://api.open-meteo.com/v1/forecast";
const TODO_MAX_LEAD_DAYS: i64 = 7;
const TODO_LEAD_BASE_DAYS: i64 = 90;
const MAIL_MAX_SUBJECTS: usize = 2;
const MAIL_LIST_LIMIT: &str = "50";
const MAIL_SELECT_MAX_CANDIDATES: usize = 15;
const MAIL_SUBJECT_MAX_CHARS: usize = 24;
const MAIL_SUMMARY_MAX_CHARS: usize = 40;
const MAIL_BODY_PROMPT_CHARS: usize = 600;
const MAIL_SELECT_SYSTEM_PROMPT: &str = "你是早间邮件筛选助手。从下面昨天的未读邮件列表中，挑出最多2封真正有价值的邮件（如工作沟通、账单还款、行程航班、重要通知、安全提醒、个人来信等），过滤掉广告促销、群发营销、普通订阅推送和无意义通知。只输出选中的邮件编号，用英文逗号分隔（如 2,5）；如果没有值得播报的邮件，只输出 NONE。不要解释。";
const MAIL_SUMMARIZE_SYSTEM_PROMPT: &str = "你是早间语音播报助手。根据下面这封邮件的发件人、主题和正文，用一句自然简短的中文概括核心内容（如为外文请直接翻译并用中文概括），适合语音朗读，不超过35个字。只输出概括后的中文句子，不要引号、序号、前缀或解释。";
const OPENROUTER_CHAT_URL: &str = "https://openrouter.ai/api/v1/chat/completions";
const MAIL_TRANSLATE_TIMEOUT: Duration = Duration::from_secs(18);
const TODO_MAX_ITEMS: usize = 3;
const MAX_SCRIPT_CHARS: usize = 500;
const CHINESE_DIGITS: [char; 10] = ['零', '一', '二', '三', '四', '五', '六', '七', '八', '九'];

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewsItem {
    pub title: String,
    #[serde(default)]
    pub link: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewsSection {
    #[serde(default)]
    pub news: Vec<NewsItem>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewsData {
    pub date: String,
    #[serde(default)]
    pub ai_news: NewsSection,
    #[serde(default)]
    pub news: NewsSection,
}

pub(crate) fn beijing_offset() -> FixedOffset {
    FixedOffset::east_opt(8 * 3600).unwrap()
}

pub(crate) fn beijing_now() -> DateTime<FixedOffset> {
    DateTime::<Utc>::from(SystemTime::now()).with_timezone(&beijing_offset())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Job {
    Prepare,
    Play,
    CommuteRemind,
}

fn scheduled_job(now: DateTime<FixedOffset>) -> Option<(NaiveDate, Job)> {
    let job = match (now.hour(), now.minute(), now.second()) {
        (7, 10..=59, _) => Job::Prepare,
        (PLAYBACK_HOUR, PLAYBACK_MINUTE, 0..=4) => Job::Play,
        (COMMUTE_REMIND_HOUR, COMMUTE_REMIND_MINUTE, 0..=4) => Job::CommuteRemind,
        _ => return None,
    };
    Some((now.date_naive(), job))
}

pub fn status(cfg: &Config) -> &'static str {
    if !cfg.news_enabled {
        return "未启用";
    }
    let today = beijing_now().date_naive();
    let path = cfg
        .data_dir
        .join("news-broadcast")
        .join(format!("{today}.json"));
    match fs::read(path) {
        Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
            Ok(record) => match record["status"].as_str() {
                Some("preparing") => "今日正在准备日期、天气和新闻音频",
                Some("ready") => "今日音频已就绪，等待 08:15 播放",
                Some("sending") => "今日已开始播报",
                Some("done") => "今日已播报",
                Some("queued") => {
                    match record["inbox_id"]
                        .as_i64()
                        .map(|id| crate::inbox::contains(cfg, id))
                    {
                        Some(Ok(false)) => "今日已从收件箱播报",
                        Some(Ok(true)) => "今日已存入播报收件箱",
                        _ => "今日收件箱状态无法读取",
                    }
                }
                Some("uncertain") => "今日播报结果未确认",
                Some("failed") => "今日执行失败",
                _ => "今日状态无法读取",
            },
            Err(_) => "今日状态无法读取",
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => "今日暂无执行记录",
        Err(_) => "今日状态无法读取",
    }
}

pub async fn maintain(cfg: &Config) {
    if !cfg.news_enabled {
        std::future::pending::<()>().await;
    }
    let mut last_started = None;
    let mut jobs = tokio::task::JoinSet::new();
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tick.tick().await;
        while let Some(result) = jobs.try_join_next() {
            if let Err(error) = result {
                tracing::warn!(%error, "早间新闻任务异常退出");
            }
        }
        let Some((day, job)) =
            scheduled_job(beijing_now()).filter(|job| Some(*job) != last_started)
        else {
            continue;
        };
        last_started = Some((day, job));
        let cfg = cfg.clone();
        jobs.spawn(async move {
            tracing::info!(%day, ?job, "启动早间新闻任务");
            let result = match job {
                Job::Prepare => run_prepare(&cfg, day, false).await.map(|_| ()),
                Job::Play => run_play(&cfg, day).await,
                Job::CommuteRemind => run_commute_remind(&cfg, day, false).await.map(|_| ()),
            };
            if let Err(error) = result {
                tracing::warn!(%error, ?job, "早间新闻任务执行失败");
            }
        });
    }
}

pub async fn command(cfg: &Config, mode: &str) -> Result<()> {
    let today = beijing_now().date_naive();
    match mode {
        "news-preview" => {
            let text = run_prepare(cfg, today, true).await?;
            println!("{text}");
            Ok(())
        }
        "news-prepare" => {
            run_prepare(cfg, today, false).await?;
            println!("{today}: news audio ready");
            Ok(())
        }
        "news-play" => run_play(cfg, today).await,
        "commute-preview" => {
            let text = run_commute_remind(cfg, today, true).await?;
            println!("{text}");
            Ok(())
        }
        "commute-remind" => run_commute_remind(cfg, today, false).await.map(|_| ()),
        _ => bail!("未知的早间新闻命令：{mode}"),
    }
}

fn save_json(path: &Path, value: &Value) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let temp = path.with_extension("tmp");
    let data = serde_json::to_vec_pretty(value)?;
    let mut file = File::create(&temp)?;
    file.write_all(&data)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&temp, path)?;
    Ok(())
}

fn lock_state(state_dir: &Path, preview: bool) -> Result<File> {
    fs::create_dir_all(state_dir)?;
    let lock_path = state_dir.join(if preview {
        "preview.lock"
    } else {
        "broadcast.lock"
    });
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&lock_path)?;
    file.try_lock_exclusive()
        .context("早间播报任务正在运行中")?;
    Ok(file)
}

fn decode_html_entities(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        if let Some(semi) = after.find(';') {
            let entity = &after[..semi];
            let decoded = match entity {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" | "#39" => Some('\''),
                "nbsp" => Some(' '),
                s if s.starts_with("#x") || s.starts_with("#X") => u32::from_str_radix(&s[2..], 16)
                    .ok()
                    .and_then(char::from_u32),
                s if s.starts_with('#') => s[1..].parse::<u32>().ok().and_then(char::from_u32),
                _ => None,
            };
            if let Some(ch) = decoded {
                out.push(ch);
                rest = &after[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = after;
    }
    out.push_str(rest);
    out
}

fn parse_query_params(query: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            map.insert(k.to_string(), v.to_string());
        }
    }
    map
}

fn extract_attr(tag: &str, name: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let needle = format!("{name}=");
    let mut search_from = 0;
    while let Some(rel) = lower[search_from..].find(&needle) {
        let idx = search_from + rel;
        let prev_ok = idx == 0
            || tag.as_bytes()[idx - 1].is_ascii_whitespace()
            || tag.as_bytes()[idx - 1] == b'<';
        if !prev_ok {
            search_from = idx + needle.len();
            continue;
        }
        let val_start = idx + needle.len();
        let bytes = tag.as_bytes();
        if val_start >= bytes.len() {
            return None;
        }
        let quote = bytes[val_start];
        if quote == b'"' || quote == b'\'' {
            let rest = &tag[val_start + 1..];
            if let Some(end) = rest.find(quote as char) {
                return Some(decode_html_entities(&rest[..end]));
            }
            return None;
        } else {
            let rest = &tag[val_start..];
            let end = rest
                .find(|c: char| c.is_ascii_whitespace() || c == '>')
                .unwrap_or(rest.len());
            return Some(decode_html_entities(&rest[..end]));
        }
    }
    None
}

fn strip_tags(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_tag = false;
    for ch in input.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    decode_html_entities(&out)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

pub(crate) fn decode_news(page: &str, date: &str) -> Result<NewsData> {
    let mut ai_items = Vec::new();
    let mut tech_items = Vec::new();
    let mut wrong_date = false;
    let mut pos = 0;
    let lower = page.to_ascii_lowercase();

    while let Some(rel_start) = lower[pos..].find("<a") {
        let start = pos + rel_start;
        let after_a = start + 2;
        if after_a < lower.len() {
            let next = lower.as_bytes()[after_a];
            if !next.is_ascii_whitespace() && next != b'>' {
                pos = after_a;
                continue;
            }
        }
        let Some(rel_gt) = page[start..].find('>') else {
            break;
        };
        let open_end = start + rel_gt + 1;
        let Some(rel_close) = lower[open_end..].find("</a>") else {
            break;
        };
        let close_start = open_end + rel_close;
        let open_tag = &page[start..open_end];
        let inner = &page[open_end..close_start];
        pos = close_start + 4;

        let Some(href) = extract_attr(open_tag, "href") else {
            continue;
        };
        let Some(query_str) = href.strip_prefix("/geek/click?") else {
            continue;
        };
        let query = parse_query_params(query_str);
        let section = match query.get("c").map(String::as_str) {
            Some("ai") => "ai",
            Some("tech") => "tech",
            _ => continue,
        };
        if query.get("d").map(String::as_str) != Some(date) {
            wrong_date = true;
            continue;
        }
        let title = strip_tags(inner);
        if title.is_empty() {
            continue;
        }
        let item = NewsItem {
            title,
            link: format!("https://www.cyeam.com{href}"),
        };
        if section == "ai" {
            ai_items.push(item);
        } else {
            tech_items.push(item);
        }
    }

    if ai_items.is_empty() && tech_items.is_empty() {
        if wrong_date {
            bail!("Geek 头条日期与播报日期不一致");
        }
        bail!("当天 Geek 头条尚未发布");
    }

    Ok(NewsData {
        date: date.to_string(),
        ai_news: NewsSection { news: ai_items },
        news: NewsSection { news: tech_items },
    })
}

async fn fetch_news(date: &str, timeout: Duration) -> Result<NewsData> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(timeout)
        .build()?;
    let url = format!("{GEEK_URL}?d={date}");
    let page = client
        .get(&url)
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    decode_news(&page, date)
}

async fn fetch_with_backoff(date: &str, deadline: DateTime<FixedOffset>) -> Result<NewsData> {
    let mut delay_secs: u64 = 20;
    let final_probe = deadline - chrono::Duration::seconds(15);
    let mut partial: Option<NewsData> = None;
    let mut last_error = anyhow!("已到取稿截止时间，未能取得当天 Geek 头条");

    loop {
        let started = beijing_now();
        let remaining_ms = (deadline - started).num_milliseconds();
        if remaining_ms <= 0 {
            break;
        }
        let timeout = GEEK_FETCH_TIMEOUT.min(Duration::from_millis(remaining_ms as u64));
        match fetch_news(date, timeout).await {
            Err(error) => {
                last_error = error;
            }
            Ok(data) => {
                if beijing_now() > deadline {
                    break;
                }
                match &mut partial {
                    None => partial = Some(data),
                    Some(existing) => {
                        if !data.ai_news.news.is_empty() {
                            existing.ai_news = data.ai_news;
                        }
                        if !data.news.news.is_empty() {
                            existing.news = data.news;
                        }
                    }
                }
                if let Some(ref p) = partial
                    && !p.ai_news.news.is_empty()
                    && !p.news.news.is_empty()
                {
                    return Ok(p.clone());
                }
            }
        }
        let now = beijing_now();
        if started >= final_probe || now >= deadline {
            break;
        }
        let until_probe = (final_probe - now).num_milliseconds().max(0) as u64;
        let sleep_ms = (delay_secs * 1000).min(until_probe);
        tokio::time::sleep(Duration::from_millis(sleep_ms)).await;
        delay_secs = (delay_secs * 2).min(60);
    }

    if let Some(data) = partial {
        return Ok(data);
    }
    Err(last_error)
}

fn weather_condition(code: i64) -> Option<&'static str> {
    Some(match code {
        0 => "晴",
        1 => "以晴为主",
        2 => "多云",
        3 => "阴",
        45 | 48 => "有雾",
        51 | 53 | 55 => "有毛毛雨",
        56 | 57 => "有冻毛毛雨",
        61 => "小雨",
        63 => "中雨",
        65 => "大雨",
        66 | 67 => "有冻雨",
        71 => "小雪",
        73 => "中雪",
        75 => "大雪",
        77 => "有雪粒",
        80 | 81 => "有阵雨",
        82 => "有强阵雨",
        85 => "有阵雪",
        86 => "有强阵雪",
        95 => "有雷暴",
        96 | 99 => "有雷暴和冰雹",
        97 => "有强雷暴",
        _ => return None,
    })
}

fn music_for_weather(code: i64, snowfall: f64, gust: f64) -> &'static str {
    if snowfall > 0.0 || matches!(code, 71 | 73 | 75 | 77 | 85 | 86) {
        return "morning-snow.wav";
    }
    if matches!(
        code,
        51 | 53 | 55 | 56 | 57 | 61 | 63 | 65 | 66 | 67 | 80 | 81 | 82 | 95 | 96 | 97 | 99
    ) {
        return "morning-rain.wav";
    }
    if gust >= WIND_GUST_THRESHOLD {
        return "morning-wind.wav";
    }
    DEFAULT_MUSIC
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CommuteMode {
    Bike,
    Bus,
}

impl CommuteMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Bike => "bike",
            Self::Bus => "bus",
        }
    }

    fn from_str(s: &str) -> Option<Self> {
        match s {
            "bike" => Some(Self::Bike),
            "bus" => Some(Self::Bus),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CommuteAdvice {
    pub mode: CommuteMode,
    pub reason: String,
    pub morning_text: String,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct WeatherReport {
    pub text: String,
    pub music: &'static str,
    pub code: i64,
    pub low_c: i64,
    pub high_c: i64,
    pub gust_kmh: f64,
    pub snowfall_cm: f64,
}

pub(crate) fn recommend_commute(weather: &WeatherReport) -> CommuteAdvice {
    let bus_reason =
        if weather.snowfall_cm > 0.0 || matches!(weather.code, 71 | 73 | 75 | 77 | 85 | 86) {
            Some("今天有降雪")
        } else if matches!(weather.code, 95 | 96 | 97 | 99) {
            Some("今天有雷暴")
        } else if matches!(
            weather.code,
            51 | 53 | 55 | 56 | 57 | 61 | 63 | 65 | 66 | 67 | 80 | 81 | 82
        ) {
            Some("今天有降雨")
        } else if matches!(weather.code, 45 | 48) {
            Some("今天有雾，能见度较低")
        } else if weather.gust_kmh >= COMMUTE_WIND_GUST_THRESHOLD {
            Some("今天阵风较大")
        } else if weather.low_c <= COMMUTE_COLD_LOW_C || weather.high_c <= COMMUTE_COLD_HIGH_C {
            Some("今天气温较低")
        } else if weather.high_c >= COMMUTE_HOT_HIGH_C {
            Some("今天气温较高")
        } else {
            None
        };

    if let Some(reason) = bus_reason {
        CommuteAdvice {
            mode: CommuteMode::Bus,
            reason: reason.to_string(),
            morning_text: format!(
                "{reason}，推荐坐{BUS_LINE_NAME}路公交车，{COMMUTE_REMIND_HOUR}点{COMMUTE_REMIND_MINUTE}分我会查询实时到站并提醒你出门。"
            ),
        }
    } else {
        CommuteAdvice {
            mode: CommuteMode::Bike,
            reason: "天气适宜".to_string(),
            morning_text: format!(
                "今天天气适宜，推荐骑自行车，{COMMUTE_TARGET_LEAVE_HOUR}点{COMMUTE_TARGET_LEAVE_MINUTE}分前后出门。"
            ),
        }
    }
}

pub(crate) async fn fetch_weather(date: &str) -> Result<WeatherReport> {
    let url = format!(
        "{WEATHER_URL}?latitude=39.9042&longitude=116.4074&timezone=Asia%2FShanghai\
         &daily=weather_code,temperature_2m_min,temperature_2m_max,snowfall_sum,wind_gusts_10m_max\
         &wind_speed_unit=kmh&forecast_days=1"
    );
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(12))
        .build()?;
    let body: Value = match client.get(&url).send().await {
        Ok(resp) => resp.error_for_status()?.json().await?,
        Err(_) => {
            let direct = reqwest::Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(15))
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
    let daily = body.get("daily").context("天气响应缺少 daily 字段")?;
    let times = daily["time"].as_array().context("天气响应缺少 time")?;
    let index = times
        .iter()
        .position(|v| v.as_str() == Some(date))
        .context("天气响应缺少当天日期")?;
    let code = daily["weather_code"][index]
        .as_i64()
        .context("天气响应缺少 weather_code")?;
    let conditions = weather_condition(code).context("未知天气代码")?;
    let low = daily["temperature_2m_min"][index]
        .as_f64()
        .context("缺少最低温度")?
        .round() as i64;
    let high = daily["temperature_2m_max"][index]
        .as_f64()
        .context("缺少最高温度")?
        .round() as i64;
    let gust = daily
        .get("wind_gusts_10m_max")
        .and_then(|v| v.get(index))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let snowfall = daily
        .get("snowfall_sum")
        .and_then(|v| v.get(index))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let mut text = format!("北京今天{conditions}，最低{low}度，最高{high}度。");
    if gust >= WIND_GUST_THRESHOLD {
        text.push_str(&format!("最大阵风预计每小时{}公里。", gust.round() as i64));
    }
    Ok(WeatherReport {
        text,
        music: music_for_weather(code, snowfall, gust),
        code,
        low_c: low,
        high_c: high,
        gust_kmh: gust,
        snowfall_cm: snowfall,
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BusTrip {
    pub eta_secs: i64,
    pub station_left: i64,
    pub distance_m: i64,
}

fn value_as_i64(value: Option<&Value>) -> Option<i64> {
    let v = value?;
    if let Some(i) = v.as_i64() {
        return Some(i);
    }
    if let Some(f) = v.as_f64() {
        return Some(f.round() as i64);
    }
    v.as_str()?
        .trim()
        .parse::<f64>()
        .ok()
        .map(|f| f.round() as i64)
}

pub(crate) fn parse_bus_trips(body: &Value) -> Vec<BusTrip> {
    let Some(trips) = body
        .get("data")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|item| item.get("datas"))
        .and_then(|datas| datas.get("trip"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    let mut parsed: Vec<BusTrip> = trips
        .iter()
        .filter_map(|trip| {
            let eta_secs = value_as_i64(trip.get("eta"))?;
            if eta_secs <= 0 {
                return None;
            }
            Some(BusTrip {
                eta_secs,
                station_left: value_as_i64(trip.get("stationLeft")).unwrap_or(0).max(0),
                distance_m: value_as_i64(trip.get("distance")).unwrap_or(0).max(0),
            })
        })
        .collect();
    parsed.sort_by_key(|t| (t.eta_secs, t.distance_m));
    parsed
}

fn format_clock_time(dt: DateTime<FixedOffset>) -> String {
    let hour = dt.hour();
    let minute = dt.minute();
    if minute == 0 {
        format!("{hour}点整")
    } else if minute < 10 {
        format!("{hour}点零{minute}分")
    } else {
        format!("{hour}点{minute}分")
    }
}

pub(crate) fn format_bus_reminder(now: DateTime<FixedOffset>, trips: &[BusTrip]) -> String {
    let target_leave = now
        .date_naive()
        .and_hms_opt(COMMUTE_TARGET_LEAVE_HOUR, COMMUTE_TARGET_LEAVE_MINUTE, 0)
        .unwrap()
        .and_local_timezone(beijing_offset())
        .single()
        .unwrap();
    let walk_secs = WALK_TO_STATION_MINS * 60;

    let catchable: Vec<(&BusTrip, DateTime<FixedOffset>, DateTime<FixedOffset>)> = trips
        .iter()
        .filter(|t| t.eta_secs >= walk_secs)
        .map(|t| {
            let arrival = now + chrono::Duration::seconds(t.eta_secs);
            let leave = arrival - chrono::Duration::minutes(WALK_TO_STATION_MINS);
            (t, arrival, leave)
        })
        .collect();

    if let Some((best, arrival, leave)) = catchable
        .iter()
        .min_by_key(|(_, _, leave)| (*leave - target_leave).num_seconds().abs())
    {
        let station_desc = if best.station_left == 0 {
            "即将进站".to_string()
        } else {
            format!("距离还有{}站", best.station_left)
        };
        let leave_desc = if (*leave - now).num_seconds() <= 90 {
            "建议现在就准备出门".to_string()
        } else {
            format!("建议{}出门", format_clock_time(*leave))
        };
        return format!(
            "出行提醒。{BUS_LINE_NAME}路开往{BUS_DEST_STATION}方向，预计{}到达{BUS_BOARD_STATION}站，{station_desc}。步行到站约{WALK_TO_STATION_MINS}分钟，{leave_desc}。",
            format_clock_time(*arrival),
        );
    }

    if let Some(nearest) = trips.first() {
        let eta_mins = ((nearest.eta_secs as f64) / 60.0).round().max(1.0) as i64;
        return format!(
            "出行提醒。{BUS_LINE_NAME}路开往{BUS_DEST_STATION}方向，最近一班预计{eta_mins}分钟后到达{BUS_BOARD_STATION}站，步行{WALK_TO_STATION_MINS}分钟来不及赶上，下一班暂未显示，建议9点25分前后出门前再看一眼实时公交。"
        );
    }

    format!(
        "出行提醒。今天建议坐{BUS_LINE_NAME}路公交车，暂时未查到{BUS_LINE_NAME}路开往{BUS_DEST_STATION}方向到{BUS_BOARD_STATION}站的实时到站时间，步行到站约{WALK_TO_STATION_MINS}分钟，建议出门前查看实时公交。"
    )
}

async fn fetch_bus_26_arrivals() -> Result<Vec<BusTrip>> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(12))
        .build()?;

    let line_id = async {
        let resp: Value = client
            .get(BJBUS_LINE_SEARCH_URL)
            .query(&[
                ("hidden_MapTool", "busex2.BusInfo"),
                ("city", "%u5317%u4EAC"),
                ("pageindex", "1"),
                ("pagesize", "30"),
                ("fromuser", "bjbus"),
                ("datasource", "bjbus"),
                ("clientid", "9db0f8fcb62eb46c"),
                ("webapp", "mobilewebapp"),
                ("what", BUS_LINE_NAME),
            ])
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let features = resp
            .pointer("/response/resultset/data/feature")
            .and_then(Value::as_array)
            .context("bjbus 线路列表缺少 feature")?;
        features
            .iter()
            .find(|item| {
                item.get("lineName").and_then(Value::as_str) == Some(BUS_LINE_NAME)
                    && item
                        .get("lastStationName")
                        .and_then(Value::as_str)
                        .is_some_and(|s| s.contains(BUS_DEST_STATION))
            })
            .and_then(|item| item.get("lineId").and_then(Value::as_str))
            .map(String::from)
            .context("未找到 26 路开往二里庄方向的线路 ID")
    }
    .await
    .unwrap_or_else(|_| BUS_LINE_ID_FALLBACK.to_string());

    let stations_resp: Value = client
        .post(BJBUS_PROXY_URL)
        .header("Referer", BJBUS_REFERER)
        .header("X-Requested-With", "XMLHttpRequest")
        .header("User-Agent", "Mozilla/5.0")
        .form(&[("action", "etastation"), ("lineId", line_id.as_str())])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await
        .context("解析 bjbus 站点列表失败")?;

    let station_id = stations_resp
        .get("data")
        .and_then(Value::as_array)
        .and_then(|stops| {
            stops.iter().find(|stop| {
                stop.get("stopName")
                    .and_then(Value::as_str)
                    .is_some_and(|name| {
                        name == BUS_BOARD_STATION || name.contains(BUS_BOARD_STATION)
                    })
            })
        })
        .and_then(|stop| stop.get("stationId").and_then(Value::as_str))
        .context("26 路站点列表中未找到三义庙站")?
        .to_string();

    let condition = format!("{line_id}-{station_id}");
    let eta_resp: Value = client
        .post(BJBUS_PROXY_URL)
        .header("Referer", BJBUS_REFERER)
        .header("X-Requested-With", "XMLHttpRequest")
        .header("User-Agent", "Mozilla/5.0")
        .form(&[("action", "etartime"), ("conditionstr", condition.as_str())])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await
        .context("解析 bjbus 实时到站失败")?;

    Ok(parse_bus_trips(&eta_resp))
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn cyeam_cli() -> PathBuf {
    let preferred = home_dir().join(".local/bin/cyeam");
    if preferred.is_file() {
        return preferred;
    }
    let usr_local = PathBuf::from("/usr/local/bin/cyeam");
    if usr_local.is_file() {
        return usr_local;
    }
    PathBuf::from("cyeam")
}

pub(crate) async fn run_cyeam(args: &[&str], timeout: Duration) -> Result<Value> {
    let mut cmd = tokio::process::Command::new(cyeam_cli());
    cmd.arg("--no-analytics")
        .args(args)
        .env("CYEAM_CLI_NO_UPDATE_NOTIFIER", "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let output = tokio::time::timeout(timeout, cmd.output())
        .await
        .context("cyeam 命令超时")??;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let result: Value = serde_json::from_str(&stdout).with_context(|| {
        let stderr = String::from_utf8_lossy(&output.stderr);
        format!("cyeam 输出非 JSON (exit={}): {stderr}", output.status)
    })?;
    if !result.get("ok").and_then(Value::as_bool).unwrap_or(false) {
        let msg = result
            .get("error")
            .and_then(|e| {
                e.get("message")
                    .and_then(Value::as_str)
                    .or_else(|| e.as_str())
            })
            .unwrap_or("cyeam 命令返回失败");
        bail!("{msg}");
    }
    Ok(result.get("data").cloned().unwrap_or(Value::Null))
}

async fn fetch_calendar(date: &str) -> Result<String> {
    let data = run_cyeam(
        &["date", "holiday", date, "--json"],
        Duration::from_secs(15),
    )
    .await?;
    if data.get("date").and_then(Value::as_str) != Some(date) {
        bail!("日历日期不一致");
    }
    let mut parts = Vec::new();
    if let Some(lunar) = data.get("lunar").and_then(Value::as_str)
        && !lunar.is_empty()
    {
        parts.push(format!("农历{lunar}"));
    }
    let mut seen = HashSet::new();
    if let Some(term) = data.get("term").and_then(Value::as_str)
        && !term.is_empty()
        && seen.insert(term.to_string())
    {
        parts.push(term.to_string());
    }
    if let Some(festivals) = data.get("festivals").and_then(Value::as_array) {
        for f in festivals.iter().filter_map(Value::as_str) {
            if !f.is_empty() && seen.insert(f.to_string()) {
                parts.push(f.to_string());
            }
        }
    }
    Ok(if parts.is_empty() {
        String::new()
    } else {
        format!("{}。", parts.join("，"))
    })
}

fn strip_mail_prefixes(input: &str) -> &str {
    let mut s = input.trim();
    loop {
        let lower = s.to_ascii_lowercase();
        let stripped = [
            "re:",
            "fwd:",
            "fw:",
            "回复:",
            "答复:",
            "转发:",
            "回复：",
            "答复：",
            "转发：",
        ]
        .iter()
        .find_map(|prefix| {
            if lower.starts_with(prefix) {
                Some(s[prefix.len()..].trim_start())
            } else if s.starts_with(prefix) {
                Some(s[prefix.len()..].trim_start())
            } else {
                None
            }
        });
        match stripped {
            Some(next) if next.len() < s.len() => s = next,
            _ => return s,
        }
    }
}

fn clean_spoken(text: &str, limit: usize, strip_mail_prefix: bool) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let base = if strip_mail_prefix {
        strip_mail_prefixes(&collapsed)
    } else {
        collapsed.as_str()
    };
    let mut out: String = base.chars().take(limit).collect();
    if base.chars().count() > limit {
        out = out
            .trim_end_matches([' ', ',', '，', '、', ';', '；', ':', '：', '-', '—'])
            .to_string();
    }
    out
}

pub(crate) fn extract_mail_messages(data: &Value) -> Vec<&Value> {
    let mut out = Vec::new();
    if let Some(arr) = data.as_array() {
        out.extend(arr.iter().filter(|v| v.is_object()));
        return out;
    }
    if let Some(arr) = data.get("messages").and_then(Value::as_array) {
        out.extend(arr.iter().filter(|v| v.is_object()));
    }
    for container in ["results", "accounts"] {
        if let Some(items) = data.get(container).and_then(Value::as_array) {
            for item in items {
                if let Some(arr) = item.get("messages").and_then(Value::as_array) {
                    out.extend(arr.iter().filter(|v| v.is_object()));
                }
            }
        }
    }
    out
}

fn normalize_mail_subject(raw: &str) -> String {
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    strip_mail_prefixes(&collapsed).trim().to_string()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MailEntry {
    pub account: Option<String>,
    pub uid: Option<String>,
    pub from: String,
    pub subject: String,
    pub snippet: String,
}

fn value_as_id_string(value: Option<&Value>) -> Option<String> {
    let v = value?;
    if let Some(s) = v.as_str() {
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    if let Some(i) = v.as_i64() {
        return Some(i.to_string());
    }
    if let Some(u) = v.as_u64() {
        return Some(u.to_string());
    }
    None
}

fn extract_mail_from(msg: &Value) -> String {
    if let Some(s) = msg.get("from").and_then(Value::as_str) {
        return clean_spoken(s, 40, false);
    }
    if let Some(obj) = msg.get("from").and_then(Value::as_object) {
        let name = obj.get("name").and_then(Value::as_str).unwrap_or("").trim();
        let addr = obj
            .get("address")
            .or_else(|| obj.get("email"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if !name.is_empty() {
            return clean_spoken(name, 40, false);
        }
        if !addr.is_empty() {
            return clean_spoken(addr, 40, false);
        }
    }
    String::new()
}

pub(crate) fn extract_mail_body(data: &Value) -> String {
    let target = data.get("message").unwrap_or(data);
    for key in ["text", "plain", "body", "content", "snippet", "preview"] {
        if let Some(raw) = target.get(key).and_then(Value::as_str) {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                let text = if trimmed.contains('<') && trimmed.contains('>') {
                    strip_tags(trimmed)
                } else {
                    trimmed.split_whitespace().collect::<Vec<_>>().join(" ")
                };
                if !text.is_empty() {
                    return text.chars().take(MAIL_BODY_PROMPT_CHARS).collect();
                }
            }
        }
    }
    if let Some(html) = target.get("html").and_then(Value::as_str) {
        let text = strip_tags(html);
        if !text.is_empty() {
            return text.chars().take(MAIL_BODY_PROMPT_CHARS).collect();
        }
    }
    String::new()
}

pub(crate) fn parse_mail_beijing_date(msg: &Value) -> Option<NaiveDate> {
    for key in [
        "date",
        "receivedDateTime",
        "received_at",
        "receivedAt",
        "sent_at",
        "sentAt",
        "timestamp",
        "time",
    ] {
        let Some(val) = msg.get(key) else {
            continue;
        };
        if let Some(ts) = val.as_i64() {
            let secs = if ts.abs() > 100_000_000_000 {
                ts / 1000
            } else {
                ts
            };
            if let Some(dt) = DateTime::<Utc>::from_timestamp(secs, 0) {
                return Some(dt.with_timezone(&beijing_offset()).date_naive());
            }
        }
        if let Some(raw) = val.as_str() {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
                return Some(dt.with_timezone(&beijing_offset()).date_naive());
            }
            if let Ok(dt) = DateTime::parse_from_rfc2822(trimmed) {
                return Some(dt.with_timezone(&beijing_offset()).date_naive());
            }
            if let Some(day) = parse_iso_date(Some(val)) {
                return Some(day);
            }
        } else if let Some(day) = parse_iso_date(Some(val)) {
            return Some(day);
        }
    }
    None
}

pub(crate) fn extract_unread_mail_entries_for_day(
    data: &Value,
    target_day: NaiveDate,
) -> (usize, Vec<MailEntry>) {
    let mut pairs: Vec<(Option<String>, &Value)> = Vec::new();
    if let Some(arr) = data.as_array() {
        pairs.extend(arr.iter().filter(|v| v.is_object()).map(|v| (None, v)));
    } else {
        let root_account = data
            .get("account")
            .or_else(|| data.get("name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from);
        if let Some(arr) = data.get("messages").and_then(Value::as_array) {
            pairs.extend(
                arr.iter()
                    .filter(|v| v.is_object())
                    .map(|v| (root_account.clone(), v)),
            );
        }
        for container in ["results", "accounts"] {
            if let Some(items) = data.get(container).and_then(Value::as_array) {
                for item in items {
                    let acc = item
                        .get("account")
                        .or_else(|| item.get("name"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(String::from);
                    if let Some(arr) = item.get("messages").and_then(Value::as_array) {
                        pairs.extend(
                            arr.iter()
                                .filter(|v| v.is_object())
                                .map(|v| (acc.clone(), v)),
                        );
                    }
                }
            }
        }
    }

    let unread: Vec<(Option<String>, &Value)> = pairs
        .into_iter()
        .filter(|(_, m)| {
            m.get("unread").and_then(Value::as_bool) == Some(true)
                && parse_mail_beijing_date(m) == Some(target_day)
        })
        .collect();
    let count = unread.len();
    if count == 0 {
        return (0, Vec::new());
    }

    let mut entries: Vec<MailEntry> = Vec::new();
    let mut seen_subjects = HashSet::new();
    for (parent_acc, msg) in unread {
        let subject = msg
            .get("subject")
            .and_then(Value::as_str)
            .map(normalize_mail_subject)
            .unwrap_or_default();
        let uid = value_as_id_string(msg.get("uid").or_else(|| msg.get("id")));
        let dedup_key = if !subject.is_empty() {
            subject.clone()
        } else if let Some(ref id) = uid {
            format!("id:{id}")
        } else {
            continue;
        };
        if !seen_subjects.insert(dedup_key) {
            continue;
        }
        let account = msg
            .get("account")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .or(parent_acc);
        entries.push(MailEntry {
            account,
            uid,
            from: extract_mail_from(msg),
            subject,
            snippet: extract_mail_body(msg),
        });
        if entries.len() >= MAIL_SELECT_MAX_CANDIDATES {
            break;
        }
    }
    (count, entries)
}

pub(crate) fn strip_think_blocks(raw: &str) -> String {
    let mut s = raw.trim().to_string();
    while let (Some(start), Some(end)) = (s.find("<think>"), s.find("</think>")) {
        if end > start {
            s.replace_range(start..end + "</think>".len(), "");
        } else {
            break;
        }
    }
    s
}

pub(crate) fn parse_selected_mail_indices(raw: &str, max_count: usize) -> Option<Vec<usize>> {
    let cleaned = strip_think_blocks(raw);
    let upper = cleaned.trim().to_ascii_uppercase();
    if upper.is_empty() {
        return None;
    }
    if upper == "NONE" || upper == "无" || upper.starts_with("NONE") || upper == "没有" {
        return Some(Vec::new());
    }
    let mut indices = Vec::new();
    let mut num = String::new();
    for ch in cleaned.chars().chain(std::iter::once(' ')) {
        if ch.is_ascii_digit() {
            num.push(ch);
        } else if !num.is_empty() {
            if let Ok(one_based) = num.parse::<usize>()
                && one_based >= 1
                && one_based <= max_count
            {
                let idx = one_based - 1;
                if !indices.contains(&idx) {
                    indices.push(idx);
                    if indices.len() >= MAIL_MAX_SUBJECTS {
                        break;
                    }
                }
            }
            num.clear();
        }
    }
    if indices.is_empty() {
        None
    } else {
        Some(indices)
    }
}

pub(crate) fn sanitize_mail_summary(raw: &str) -> Option<String> {
    let mut s = raw.trim().to_string();
    while let (Some(start), Some(end)) = (s.find("<think>"), s.find("</think>")) {
        if end > start {
            s.replace_range(start..end + "</think>".len(), "");
        } else {
            break;
        }
    }
    let line = s
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?
        .trim_matches(|c: char| {
            matches!(c, '"' | '\'' | '“' | '”' | '「' | '」' | '《' | '》' | '`')
        });
    let line = line
        .strip_prefix("总结：")
        .or_else(|| line.strip_prefix("总结:"))
        .or_else(|| line.strip_prefix("摘要："))
        .or_else(|| line.strip_prefix("摘要:"))
        .or_else(|| line.strip_prefix("概括："))
        .or_else(|| line.strip_prefix("概括:"))
        .or_else(|| line.strip_prefix("翻译："))
        .or_else(|| line.strip_prefix("翻译:"))
        .or_else(|| line.strip_prefix("中文："))
        .or_else(|| line.strip_prefix("中文:"))
        .unwrap_or(line)
        .trim()
        .trim_end_matches(['。', '.', '!', '！']);
    let cleaned = clean_spoken(line, MAIL_SUMMARY_MAX_CHARS, true);
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned)
    }
}

async fn call_chat_completion_raw(
    url: &str,
    bearer_token: Option<&str>,
    model: &str,
    system_prompt: &str,
    user_prompt: &str,
    max_tokens: u32,
    no_proxy: bool,
) -> Result<String> {
    let mut builder = reqwest::Client::builder().timeout(MAIL_TRANSLATE_TIMEOUT);
    if no_proxy {
        builder = builder.no_proxy();
    }
    let client = builder.build()?;
    let mut req = client.post(url).json(&json!({
        "model": model,
        "temperature": 0,
        "max_tokens": max_tokens,
        "messages": [
            {"role": "system", "content": system_prompt},
            {"role": "user", "content": user_prompt}
        ]
    }));
    if let Some(token) = bearer_token {
        req = req.bearer_auth(token);
    }
    let body: Value = req.send().await?.error_for_status()?.json().await?;
    let content = body
        .pointer("/choices/0/message/content")
        .and_then(Value::as_str)
        .context("模型响应缺少 content")?;
    Ok(content.to_string())
}

async fn call_opencode_raw(cfg: &Config, system_prompt: &str, user_prompt: &str) -> Result<String> {
    let oc = crate::opencode::OpenCode::new(std::sync::Arc::new(cfg.clone()))?;
    let sid = tokio::time::timeout(MAIL_TRANSLATE_TIMEOUT, oc.create(None))
        .await
        .context("OpenCode 创建会话超时")??;
    let prompt = format!("{system_prompt}\n\n{user_prompt}");
    let reply = tokio::time::timeout(
        Duration::from_secs(25),
        oc.prompt_with_files(&sid, &prompt, None, &[]),
    )
    .await;
    let _ = oc.delete(&format!("/api/session/{sid}")).await;
    reply.context("OpenCode 请求超时")?
}

pub(crate) async fn call_llm(
    cfg: &Config,
    system_prompt: &str,
    user_prompt: &str,
    max_tokens: u32,
    task_label: &str,
) -> Result<String> {
    let mut last_error = anyhow!("{task_label}无可用模型");

    let api_key = cfg.openrouter_api_key.trim();
    if !api_key.is_empty() {
        match call_chat_completion_raw(
            OPENROUTER_CHAT_URL,
            Some(api_key),
            crate::agent::openrouter::MODEL,
            system_prompt,
            user_prompt,
            max_tokens,
            false,
        )
        .await
        {
            Ok(content) if !content.trim().is_empty() => return Ok(content),
            Ok(_) => last_error = anyhow!("OpenRouter {task_label}返回为空"),
            Err(error) => {
                tracing::warn!(%error, "OpenRouter {task_label}失败，尝试备用模型");
                last_error = error;
            }
        }
    }

    if let Ok(local_url) = std::env::var("MR_LI_LOCAL_ROUTER_URL") {
        let local_url = local_url.trim();
        if !local_url.is_empty() {
            match call_chat_completion_raw(
                local_url,
                None,
                "qwen2.5-0.5b",
                system_prompt,
                user_prompt,
                max_tokens,
                true,
            )
            .await
            {
                Ok(content) if !content.trim().is_empty() => return Ok(content),
                Ok(_) => last_error = anyhow!("本地模型 {task_label}返回为空"),
                Err(error) => {
                    tracing::warn!(%error, "本地模型 {task_label}失败，尝试 OpenCode");
                    last_error = error;
                }
            }
        }
    }

    match call_opencode_raw(cfg, system_prompt, user_prompt).await {
        Ok(content) if !content.trim().is_empty() => Ok(content),
        Ok(_) => Err(last_error),
        Err(error) => {
            tracing::warn!(%error, "OpenCode {task_label}失败");
            Err(error)
        }
    }
}

async fn select_valuable_mail_entries<'a>(
    cfg: &Config,
    entries: &'a [MailEntry],
) -> Vec<&'a MailEntry> {
    if entries.is_empty() {
        return Vec::new();
    }
    let list_text: String = entries
        .iter()
        .enumerate()
        .map(|(i, e)| {
            let mut line = format!("{}. 发件人：{} | 主题：{}", i + 1, e.from, e.subject);
            if !e.snippet.is_empty() {
                let preview: String = e.snippet.chars().take(60).collect();
                line.push_str(&format!(" | 预览：{preview}"));
            }
            line
        })
        .collect::<Vec<_>>()
        .join("\n");

    match call_llm(cfg, MAIL_SELECT_SYSTEM_PROMPT, &list_text, 48, "筛选邮件").await {
        Ok(raw) => match parse_selected_mail_indices(&raw, entries.len()) {
            Some(indices) => indices.into_iter().map(|idx| &entries[idx]).collect(),
            None => {
                tracing::warn!(raw = %raw.trim(), "邮件筛选结果无法解析，回退取前两封");
                entries.iter().take(MAIL_MAX_SUBJECTS).collect()
            }
        },
        Err(error) => {
            tracing::warn!(%error, "筛选昨天未读邮件失败，回退取前两封");
            entries.iter().take(MAIL_MAX_SUBJECTS).collect()
        }
    }
}

async fn fetch_mail_body(entry: &MailEntry, is_local: bool) -> String {
    let Some(uid) = entry.uid.as_deref() else {
        return entry.snippet.clone();
    };
    let result = if is_local {
        run_cyeam(&["mail", "local", "read", uid], Duration::from_secs(15)).await
    } else if let Some(account) = entry.account.as_deref() {
        run_cyeam(&["mail", "read", account, uid], Duration::from_secs(15)).await
    } else {
        return entry.snippet.clone();
    };
    match result {
        Ok(data) => {
            let body = extract_mail_body(&data);
            if body.is_empty() {
                entry.snippet.clone()
            } else {
                body
            }
        }
        Err(error) => {
            tracing::warn!(%error, subject = %entry.subject, "读取邮件正文失败，改用主题/摘要");
            entry.snippet.clone()
        }
    }
}

fn build_mail_summary_prompt(entry: &MailEntry, body: &str) -> String {
    let mut parts = Vec::new();
    if !entry.from.is_empty() {
        parts.push(format!("发件人：{}", entry.from));
    }
    if !entry.subject.is_empty() {
        parts.push(format!("主题：{}", entry.subject));
    }
    if !body.is_empty() {
        parts.push(format!("正文：{body}"));
    }
    parts.join("\n")
}

async fn summarize_mail_entry(cfg: &Config, entry: &MailEntry, body: &str) -> String {
    let user_prompt = build_mail_summary_prompt(entry, body);
    let fallback = clean_spoken(&entry.subject, MAIL_SUBJECT_MAX_CHARS, true);
    if user_prompt.is_empty() {
        return fallback;
    }

    match call_llm(
        cfg,
        MAIL_SUMMARIZE_SYSTEM_PROMPT,
        &user_prompt,
        96,
        "总结邮件",
    )
    .await
    .ok()
    .and_then(|raw| sanitize_mail_summary(&raw))
    {
        Some(summary) => summary,
        None => fallback,
    }
}

pub(crate) fn format_mail_summaries(count: usize, summaries: &[String]) -> String {
    if count == 0 || summaries.is_empty() {
        return String::new();
    }
    if count <= summaries.len() {
        return format!("昨天有{count}封未读邮件：{}。", summaries.join("；"));
    }
    format!(
        "昨天有{count}封未读邮件，重点{}封：{}。",
        summaries.len(),
        summaries.join("；")
    )
}

fn format_unread_mail_from_parts(count: usize, subjects: &[String]) -> String {
    if count == 0 {
        return String::new();
    }
    if subjects.is_empty() {
        return format!("你有{count}封未读邮件。");
    }
    if count == 1 {
        return format!("你有1封未读邮件，主题是：{}。", subjects[0]);
    }
    if count <= subjects.len() {
        return format!("你有{count}封未读邮件，主题是：{}。", subjects.join("；"));
    }
    format!(
        "你有{count}封未读邮件，最新{}封是：{}。",
        subjects.len(),
        subjects.join("；")
    )
}

pub(crate) fn format_unread_mail(messages: &[&Value]) -> String {
    let unread: Vec<&Value> = messages
        .iter()
        .copied()
        .filter(|m| m.get("unread").and_then(Value::as_bool) == Some(true))
        .collect();
    let count = unread.len();
    if count == 0 {
        return String::new();
    }
    let mut subjects = Vec::new();
    for msg in &unread {
        if let Some(raw) = msg.get("subject").and_then(Value::as_str) {
            let subject = clean_spoken(raw, MAIL_SUBJECT_MAX_CHARS, true);
            if !subject.is_empty() && !subjects.contains(&subject) {
                subjects.push(subject);
                if subjects.len() >= MAIL_MAX_SUBJECTS {
                    break;
                }
            }
        }
    }
    format_unread_mail_from_parts(count, &subjects)
}

async fn fetch_unread_mail(cfg: &Config, today: NaiveDate) -> Result<String> {
    let yesterday = today - chrono::Duration::days(1);
    let all_cmd = ["mail", "list", "--all", "--limit", MAIL_LIST_LIMIT];
    let local_cmd = ["mail", "local", "list", "--limit", MAIL_LIST_LIMIT];
    let mut last_error = anyhow!("无法读取未读邮件");
    for (cmd, is_local) in [(&all_cmd[..], false), (&local_cmd[..], true)] {
        match run_cyeam(cmd, Duration::from_secs(20)).await {
            Ok(data) => {
                let (count, entries) = extract_unread_mail_entries_for_day(&data, yesterday);
                if count == 0 {
                    return Ok(String::new());
                }
                let selected = select_valuable_mail_entries(cfg, &entries).await;
                if selected.is_empty() {
                    return Ok(String::new());
                }
                let mut summaries = Vec::with_capacity(selected.len());
                for entry in selected {
                    let body = fetch_mail_body(entry, is_local).await;
                    let summary = summarize_mail_entry(cfg, entry, &body).await;
                    if !summary.is_empty() && !summaries.contains(&summary) {
                        summaries.push(summary);
                    }
                }
                return Ok(format_mail_summaries(count, &summaries));
            }
            Err(error) => last_error = error,
        }
    }
    Err(last_error)
}

fn parse_iso_date(value: Option<&Value>) -> Option<NaiveDate> {
    let value = value?;
    let (raw, tz_name) = if let Some(obj) = value.as_object() {
        (
            obj.get("dateTime").and_then(Value::as_str)?,
            obj.get("timeZone").and_then(Value::as_str).unwrap_or(""),
        )
    } else {
        (value.as_str()?, "")
    };
    let raw = raw.trim();
    if raw.len() < 10 {
        return None;
    }
    let date = NaiveDate::parse_from_str(&raw[..10], "%Y-%m-%d").ok()?;
    if raw.len() == 10 {
        return Some(date);
    }
    // Parse RFC3339 or UTC Graph datetime to Beijing date.
    if let Ok(dt) = DateTime::parse_from_rfc3339(raw) {
        return Some(dt.with_timezone(&beijing_offset()).date_naive());
    }
    let is_utc = tz_name.eq_ignore_ascii_case("UTC")
        || tz_name.eq_ignore_ascii_case("GMT")
        || tz_name.eq_ignore_ascii_case("Etc/UTC");
    if is_utc {
        let base = raw.split('.').next().unwrap_or(raw).trim_end_matches('Z');
        if let Ok(naive) = NaiveDateTime::parse_from_str(base, "%Y-%m-%dT%H:%M:%S")
            .or_else(|_| NaiveDateTime::parse_from_str(base, "%Y-%m-%d %H:%M:%S"))
        {
            return Some(
                Utc.from_utc_datetime(&naive)
                    .with_timezone(&beijing_offset())
                    .date_naive(),
            );
        }
    }
    Some(date)
}

fn todo_period_days(task: &Value, due_day: NaiveDate) -> i64 {
    if let Some(pattern) = task
        .get("recurrence")
        .and_then(|r| r.get("pattern"))
        .and_then(Value::as_object)
    {
        let kind = pattern
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        let interval = pattern
            .get("interval")
            .and_then(Value::as_i64)
            .unwrap_or(1)
            .max(1);
        match kind.as_str() {
            "daily" => return interval,
            "weekly" => {
                let days = pattern
                    .get("daysOfWeek")
                    .and_then(Value::as_array)
                    .map(Vec::len)
                    .unwrap_or(0);
                if days > 1 {
                    return (((7 * interval) as f64) / (days as f64)).round().max(1.0) as i64;
                }
                return 7 * interval;
            }
            "absolutemonthly" | "relativemonthly" | "monthly" => return 30 * interval,
            "absoluteyearly" | "relativeyearly" | "yearly" => return 365 * interval,
            _ => {}
        }
    }
    if let Some(created_day) = parse_iso_date(task.get("createdDateTime"))
        && due_day > created_day
    {
        return (due_day - created_day).num_days();
    }
    1
}

pub(crate) fn todo_lead_days(period_days: i64) -> i64 {
    if period_days <= 1 {
        return 0;
    }
    let scaled =
        ((period_days * TODO_MAX_LEAD_DAYS) as f64 / TODO_LEAD_BASE_DAYS as f64).round() as i64;
    scaled.min(TODO_MAX_LEAD_DAYS)
}

pub(crate) fn format_todos(tasks: &[Value], today: NaiveDate) -> String {
    let mut due_items: Vec<(i64, String)> = Vec::new();
    for task in tasks {
        if !task.is_object() {
            continue;
        }
        if task
            .get("status")
            .and_then(Value::as_str)
            .is_some_and(|s| s.eq_ignore_ascii_case("completed"))
        {
            continue;
        }
        let Some(target_day) = parse_iso_date(task.get("dueDateTime"))
            .or_else(|| parse_iso_date(task.get("reminderDateTime")))
        else {
            continue;
        };
        let delta = (target_day - today).num_days();
        let lead = todo_lead_days(todo_period_days(task, target_day));
        if delta > 0 && delta != lead {
            continue;
        }
        let title = task
            .get("title")
            .and_then(Value::as_str)
            .map(|t| clean_spoken(t, 24, false))
            .unwrap_or_default();
        if title.is_empty() {
            continue;
        }
        due_items.push((delta, title));
    }
    if due_items.is_empty() {
        return String::new();
    }
    due_items.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let count = due_items.len();
    if count == 1 && due_items[0].0 == 0 {
        return format!("今天有1项待办：{}。", due_items[0].1);
    }
    let shown: Vec<String> = due_items
        .iter()
        .take(TODO_MAX_ITEMS)
        .map(|(delta, title)| {
            if *delta < 0 {
                format!("{title}，已逾期")
            } else if *delta == 0 {
                format!("{title}，今天到期")
            } else {
                format!("{title}，{delta}天后到期")
            }
        })
        .collect();
    let prefix = if count > 1 {
        format!("待办提醒，共{count}项：")
    } else {
        "待办提醒：".to_string()
    };
    let suffix = if count > shown.len() { "等。" } else { "。" };
    format!("{prefix}{}{suffix}", shown.join("；"))
}

async fn fetch_todos(today: NaiveDate) -> Result<String> {
    let mut tasks = Vec::new();
    let mut seen_ids = HashSet::new();
    let list_ids: Vec<String> = match run_cyeam(&["todo", "lists"], Duration::from_secs(15)).await {
        Ok(data) => data
            .get("lists")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter(|item| {
                        item.get("wellknownListName").and_then(Value::as_str)
                            != Some("flaggedEmails")
                    })
                    .filter_map(|item| item.get("id").and_then(Value::as_str).map(String::from))
                    .collect()
            })
            .unwrap_or_default(),
        Err(_) => Vec::new(),
    };

    if list_ids.is_empty() {
        let data = run_cyeam(&["todo", "list"], Duration::from_secs(15)).await?;
        if let Some(arr) = data.get("tasks").and_then(Value::as_array) {
            tasks.extend(arr.iter().cloned());
        }
    } else {
        for list_id in &list_ids {
            let data = run_cyeam(
                &["todo", "list", "--list", list_id],
                Duration::from_secs(15),
            )
            .await?;
            if let Some(arr) = data.get("tasks").and_then(Value::as_array) {
                for task in arr {
                    if let Some(id) = task.get("id").and_then(Value::as_str)
                        && !seen_ids.insert(id.to_string())
                    {
                        continue;
                    }
                    tasks.push(task.clone());
                }
            }
        }
    }

    Ok(format_todos(&tasks, today))
}

fn chinese_integer(value: u128, leading: bool) -> String {
    if value < 10 {
        return CHINESE_DIGITS[value as usize].to_string();
    }
    for (scale, unit) in [
        (1_000_000_000_000u128, "万亿"),
        (100_000_000, "亿"),
        (10_000, "万"),
        (1_000, "千"),
        (100, "百"),
        (10, "十"),
    ] {
        if value >= scale {
            let head = value / scale;
            let tail = value % scale;
            let mut words = if leading && value < 20 {
                unit.to_string()
            } else {
                format!("{}{unit}", chinese_integer(head, true))
            };
            if tail > 0 {
                if tail < scale / 10 {
                    words.push('零');
                }
                words.push_str(&chinese_integer(tail, false));
            }
            return words;
        }
    }
    String::new()
}

fn digits_to_chinese(s: &str) -> String {
    s.chars()
        .map(|c| {
            c.to_digit(10)
                .map(|d| CHINESE_DIGITS[d as usize])
                .unwrap_or(c)
        })
        .collect()
}

fn normalize_halfwidth(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '０'..='９' => char::from_u32((c as u32) - ('０' as u32) + ('0' as u32)).unwrap_or(c),
            '％' => '%',
            '．' => '.',
            '＋' => '+',
            '－' | '−' => '-',
            _ => c,
        })
        .collect()
}

pub(crate) fn spoken_numbers(text: &str) -> String {
    let norm = normalize_halfwidth(text);
    let chars: Vec<char> = norm.chars().collect();
    let n = chars.len();
    let mut out = String::with_capacity(norm.len());
    let mut i = 0;

    while i < n {
        let mut sign = None;
        let num_start;
        if (chars[i] == '+' || chars[i] == '-')
            && (i == 0 || !chars[i - 1].is_ascii_alphanumeric())
            && i + 1 < n
            && chars[i + 1].is_ascii_digit()
        {
            sign = Some(chars[i]);
            num_start = i + 1;
        } else if chars[i].is_ascii_digit() {
            num_start = i;
        } else {
            out.push(chars[i]);
            i += 1;
            continue;
        }

        // Parse integer part (either comma-grouped or plain digits).
        let mut j = num_start;
        while j < n && chars[j].is_ascii_digit() {
            j += 1;
        }
        // Check comma-grouped continuation: ,ddd
        while j + 3 < n
            && chars[j] == ','
            && chars[j + 1].is_ascii_digit()
            && chars[j + 2].is_ascii_digit()
            && chars[j + 3].is_ascii_digit()
            && (j - num_start <= 3 || chars[num_start..j].contains(&','))
        {
            j += 4;
        }
        let integer: String = chars[num_start..j].iter().filter(|&&c| c != ',').collect();

        // Parse optional fractional parts (.digits)+
        let mut fractions = Vec::new();
        while j + 1 < n && chars[j] == '.' && chars[j + 1].is_ascii_digit() {
            let f_start = j + 1;
            let mut f_end = f_start;
            while f_end < n && chars[f_end].is_ascii_digit() {
                f_end += 1;
            }
            fractions.push(chars[f_start..f_end].iter().collect::<String>());
            j = f_end;
        }

        // Parse optional percent suffix
        let mut k = j;
        while k < n && (chars[k] == ' ' || chars[k] == '\t') {
            k += 1;
        }
        let percent = if k < n && chars[k] == '%' {
            j = k + 1;
            true
        } else {
            false
        };

        let is_year = integer.len() == 4 && fractions.is_empty() && j < n && chars[j] == '年';
        let mut words =
            if is_year || integer.len() > 16 || (integer.len() > 1 && integer.starts_with('0')) {
                digits_to_chinese(&integer)
            } else {
                integer
                    .parse::<u128>()
                    .map(|v| chinese_integer(v, true))
                    .unwrap_or_else(|_| digits_to_chinese(&integer))
            };
        for part in fractions {
            words.push('点');
            words.push_str(&digits_to_chinese(&part));
        }
        if let Some(s) = sign {
            out.push(if s == '-' { '负' } else { '正' });
        }
        if percent {
            out.push_str("百分之");
        }
        out.push_str(&words);
        i = j;
    }

    out
}

pub(crate) fn make_script(
    data: Option<&NewsData>,
    day: NaiveDate,
    calendar_text: &str,
    weather_text: &str,
    commute_text: &str,
    mail_text: &str,
    todo_text: &str,
) -> String {
    let weekdays = ['一', '二', '三', '四', '五', '六', '日'];
    let weekday = weekdays[day.weekday().num_days_from_monday() as usize];
    let intro = spoken_numbers(&format!(
        "早上好，该起床啦。今天是{}年{}月{}日，星期{}。{}{}",
        day.format("%Y"),
        day.format("%-m"),
        day.format("%-d"),
        weekday,
        calendar_text,
        weather_text
    ));
    let mut prefix = vec![intro.clone()];
    let mut prefix_len = intro.chars().count();
    for extra in [commute_text, mail_text, todo_text] {
        let spoken = spoken_numbers(extra).trim().to_string();
        let spoken_len = spoken.chars().count();
        if !spoken.is_empty() && prefix_len + spoken_len + 1 <= MAX_SCRIPT_CHARS {
            prefix.push(spoken);
            prefix_len += spoken_len + 1;
        }
    }

    let closing = "以上是今天的早间头条。";
    let header = "接下来是早间 Geek 头条。";
    let ai: &[NewsItem] = data.map(|d| d.ai_news.news.as_slice()).unwrap_or(&[]);
    let tech: &[NewsItem] = data.map(|d| d.news.news.as_slice()).unwrap_or(&[]);
    let ai_limit = 3usize.max(5usize.saturating_sub(tech.len()));
    let tech_limit = 2usize.max(5usize.saturating_sub(ai.len()));
    let choices = [
        ("AI 前沿", &ai[..ai.len().min(ai_limit)]),
        ("技术雷达", &tech[..tech.len().min(tech_limit)]),
    ];

    let mut news_lines = Vec::new();
    let mut length = prefix_len + 1 + header.chars().count() + 1 + closing.chars().count();
    for (label, items) in choices {
        let mut headline = format!("{label}。");
        for item in items {
            let title = spoken_numbers(&item.title);
            let punct = if title.ends_with(['。', '！', '？', '!', '?']) {
                ""
            } else {
                "。"
            };
            let line = format!("{headline}{title}{punct}");
            let line_len = line.chars().count();
            if length + line_len + 1 <= MAX_SCRIPT_CHARS {
                news_lines.push(line);
                length += line_len + 1;
                headline.clear();
            }
        }
    }

    if news_lines.is_empty() {
        return prefix.join("\n");
    }
    let mut all = prefix;
    all.push(header.to_string());
    all.extend(news_lines);
    all.push(closing.to_string());
    all.join("\n")
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct WavFormat {
    audio_format: u16,
    channels: u16,
    sample_rate: u32,
    bits_per_sample: u16,
}

fn read_wav(path: &Path) -> Result<(WavFormat, Vec<u8>)> {
    let bytes = fs::read(path).with_context(|| format!("读取 WAV 失败: {}", path.display()))?;
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        bail!("不是合法的 WAV 文件: {}", path.display());
    }
    let mut pos = 12;
    let mut fmt = None;
    let mut data = None;
    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let size = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().unwrap()) as usize;
        let chunk_start = pos + 8;
        let chunk_end = chunk_start.saturating_add(size);
        if chunk_end > bytes.len() {
            bail!("WAV 块长度越界: {}", path.display());
        }
        if id == b"fmt " && size >= 16 {
            fmt = Some(WavFormat {
                audio_format: u16::from_le_bytes([bytes[chunk_start], bytes[chunk_start + 1]]),
                channels: u16::from_le_bytes([bytes[chunk_start + 2], bytes[chunk_start + 3]]),
                sample_rate: u32::from_le_bytes(
                    bytes[chunk_start + 4..chunk_start + 8].try_into().unwrap(),
                ),
                bits_per_sample: u16::from_le_bytes([
                    bytes[chunk_start + 14],
                    bytes[chunk_start + 15],
                ]),
            });
        } else if id == b"data" {
            data = Some(bytes[chunk_start..chunk_end].to_vec());
        }
        pos = chunk_end + (size % 2);
    }
    let fmt = fmt.context("WAV 缺少 fmt 块")?;
    let data = data.context("WAV 缺少 data 块")?;
    if data.is_empty() {
        bail!("WAV 音频内容为空: {}", path.display());
    }
    Ok((fmt, data))
}

fn write_wav(path: &Path, fmt: WavFormat, pcm: &[u8]) -> Result<()> {
    let block_align = fmt.channels * (fmt.bits_per_sample / 8);
    let byte_rate = fmt.sample_rate * u32::from(block_align);
    let data_len: u32 = pcm.len().try_into().context("WAV 文件超过 4GB 限制")?;
    let riff_len = 36u32.checked_add(data_len).context("WAV 长度溢出")?;
    let temp = path.with_extension("wav.tmp");
    let mut file = File::create(&temp)?;
    file.write_all(b"RIFF")?;
    file.write_all(&riff_len.to_le_bytes())?;
    file.write_all(b"WAVE")?;
    file.write_all(b"fmt ")?;
    file.write_all(&16u32.to_le_bytes())?;
    file.write_all(&fmt.audio_format.to_le_bytes())?;
    file.write_all(&fmt.channels.to_le_bytes())?;
    file.write_all(&fmt.sample_rate.to_le_bytes())?;
    file.write_all(&byte_rate.to_le_bytes())?;
    file.write_all(&block_align.to_le_bytes())?;
    file.write_all(&fmt.bits_per_sample.to_le_bytes())?;
    file.write_all(b"data")?;
    file.write_all(&data_len.to_le_bytes())?;
    file.write_all(pcm)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&temp, path)?;
    Ok(())
}

fn write_audio(speech: &Path, output: &Path, music_name: &'static str) -> Result<&'static str> {
    let (voice_fmt, voice_pcm) = read_wav(speech)?;
    let load_music = |name: &str| -> Result<Vec<u8>> {
        let path = Path::new("resource").join(name);
        let (music_fmt, music_pcm) = read_wav(&path)?;
        if music_fmt != voice_fmt {
            bail!("起床音乐与克隆语音须为格式一致的非空 WAV");
        }
        Ok(music_pcm)
    };
    let (chosen, mut combined) = match load_music(music_name) {
        Ok(pcm) => (music_name, pcm),
        Err(error) if music_name != DEFAULT_MUSIC => {
            tracing::warn!(%error, music_name, "起床音乐不可用，使用默认起床音乐");
            (DEFAULT_MUSIC, load_music(DEFAULT_MUSIC)?)
        }
        Err(error) => return Err(error),
    };
    combined.extend_from_slice(&voice_pcm);
    write_wav(output, voice_fmt, &combined)?;
    Ok(chosen)
}

pub(crate) async fn synthesize_speech(
    text: &str,
    max_steps: Option<u32>,
    timeout: Duration,
) -> Result<PathBuf> {
    let mut cmd = tokio::process::Command::new("scripts/local-voice.sh");
    cmd.arg("--cache-only");
    if let Some(steps) = max_steps {
        cmd.args(["--max-steps", &steps.to_string()]);
    }
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = cmd.spawn().context("无法启动 scripts/local-voice.sh")?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(text.as_bytes()).await?;
        drop(stdin);
    }
    let output = tokio::time::timeout(timeout, child.wait_with_output())
        .await
        .context("语音合成超时")??;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("语音合成失败 ({}): {}", output.status, stderr.trim());
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let path = stdout
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .context("语音合成未返回音频路径")?
        .trim();
    Ok(PathBuf::from(path))
}

async fn run_prepare(cfg: &Config, day: NaiveDate, preview: bool) -> Result<String> {
    let state = cfg.data_dir.join("news-broadcast");
    let _lock = lock_state(&state, preview)?;
    let date = day.format("%Y-%m-%d").to_string();
    let record_path = state.join(format!("{date}.json"));
    if !preview && record_path.exists() {
        let prev: Value = serde_json::from_slice(&fs::read(&record_path)?)?;
        if matches!(
            prev.get("status").and_then(Value::as_str),
            Some("ready" | "sending" | "done" | "queued" | "uncertain" | "failed")
        ) {
            return Ok(prev
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string());
        }
    }

    let mut record = json!({"date": date, "status": "preparing"});
    if !preview {
        save_json(&record_path, &record)?;
    }

    let result: Result<String> = async {
        let now = beijing_now();
        let deadline = now
            .date_naive()
            .and_hms_opt(PLAYBACK_HOUR, PLAYBACK_MINUTE, 0)
            .unwrap()
            .and_local_timezone(beijing_offset())
            .single()
            .unwrap();
        let fetch_deadline = now
            .date_naive()
            .and_hms_opt(
                PREPARE_FETCH_DEADLINE_HOUR,
                PREPARE_FETCH_DEADLINE_MINUTE,
                0,
            )
            .unwrap()
            .and_local_timezone(beijing_offset())
            .single()
            .unwrap();

        let calendar_text = match fetch_calendar(&date).await {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!(%e, %date, "calendar 查询失败");
                String::new()
            }
        };
        let (weather_text, music_name, commute_advice) = match fetch_weather(&date).await {
            Ok(w) => {
                let advice = recommend_commute(&w);
                (w.text, w.music, Some(advice))
            }
            Err(e) => {
                tracing::warn!(%e, %date, "weather 查询失败");
                (String::new(), DEFAULT_MUSIC, None)
            }
        };
        let commute_text = commute_advice
            .as_ref()
            .map(|a| a.morning_text.as_str())
            .unwrap_or("");
        let mail_text = match fetch_unread_mail(cfg, day).await {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!(%e, %date, "unread_mail 查询失败");
                String::new()
            }
        };
        let todo_text = match fetch_todos(day).await {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!(%e, %date, "todos 查询失败");
                String::new()
            }
        };
        let data = if preview {
            fetch_news(&date, GEEK_FETCH_TIMEOUT).await.ok()
        } else {
            fetch_with_backoff(&date, fetch_deadline).await.ok()
        };

        let suffix = if preview { "-preview" } else { "" };
        let snapshot = data
            .as_ref()
            .map(|d| serde_json::to_value(d).unwrap_or_else(|_| json!({})))
            .unwrap_or_else(
                || json!({"date": date, "ai_news": {"news": []}, "news": {"news": []}}),
            );
        save_json(&state.join(format!("{date}{suffix}-news.json")), &snapshot)?;

        let text = make_script(
            data.as_ref(),
            day,
            &calendar_text,
            &weather_text,
            commute_text,
            &mail_text,
            &todo_text,
        );
        let budget_secs = if preview {
            540
        } else {
            (deadline - beijing_now()).num_seconds()
        };
        if budget_secs <= 0 {
            bail!("已到 {PLAYBACK_LABEL}，未能提前完成备播");
        }
        let max_steps = if !preview && budget_secs < STANDARD_SYNTH_BUDGET_SECS {
            record["tts_max_steps"] = json!(4);
            Some(4)
        } else {
            None
        };

        let speech =
            synthesize_speech(&text, max_steps, Duration::from_secs(budget_secs as u64)).await?;
        let audio_dir = if preview {
            state.join("audio/previews")
        } else {
            state.join("audio")
        };
        fs::create_dir_all(&audio_dir)?;
        let out_wav = audio_dir.join(format!("{date}{suffix}.wav"));
        let used_music = write_audio(&speech, &out_wav, music_name)?;

        let finished = beijing_now();
        if !preview && finished >= deadline {
            bail!("已到 {PLAYBACK_LABEL}，未能提前完成备播");
        }
        record["status"] = json!("ready");
        record["text"] = json!(text);
        record["intro_music"] = json!(used_music);
        if let Some(advice) = &commute_advice {
            record["commute_mode"] = json!(advice.mode.as_str());
            record["commute_reason"] = json!(advice.reason);
        }
        record["prepared_at"] = json!(finished.to_rfc3339());
        save_json(&state.join(format!("{date}{suffix}.json")), &record)?;
        Ok(text)
    }
    .await;

    match result {
        Ok(text) => Ok(text),
        Err(error) => {
            record["status"] = json!("failed");
            record["error"] = json!(error.to_string());
            let err_path = if preview {
                state.join(format!("{date}-preview-error.json"))
            } else {
                record_path
            };
            let _ = save_json(&err_path, &record);
            Err(error)
        }
    }
}

async fn run_play(cfg: &Config, day: NaiveDate) -> Result<()> {
    let state = cfg.data_dir.join("news-broadcast");
    let _lock = lock_state(&state, false)?;
    let date = day.format("%Y-%m-%d").to_string();
    let path = state.join(format!("{date}.json"));
    // speech::play_news_audio only accepts an absolute path, and data_dir may be relative.
    let audio = std::path::absolute(state.join("audio").join(format!("{date}.wav")))?;
    let mut record: Value = if path.exists() {
        serde_json::from_slice(&fs::read(&path)?)?
    } else {
        json!({"date": date})
    };
    if matches!(
        record.get("status").and_then(Value::as_str),
        Some("sending" | "done" | "queued" | "uncertain")
    ) {
        return Ok(());
    }
    let legacy_audio = state.join(format!("{date}.wav"));
    if record.get("status").and_then(Value::as_str) == Some("ready")
        && !audio.exists()
        && legacy_audio.is_file()
    {
        if let Some(parent) = audio.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::rename(&legacy_audio, &audio)?;
    }
    if record.get("status").and_then(Value::as_str) != Some("ready") || !audio.is_file() {
        if record.get("status").and_then(Value::as_str) != Some("failed") {
            record["status"] = json!("failed");
            record["error"] = json!(format!("{PLAYBACK_LABEL} 未找到当天准备好的音频"));
            save_json(&path, &record)?;
        }
        bail!("{PLAYBACK_LABEL} 未找到当天准备好的音频");
    }

    let text = record
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    record["status"] = json!("sending");
    record["started_at"] = json!(beijing_now().to_rfc3339());
    save_json(&path, &record)?;

    match crate::speech::play_news_audio(cfg, &audio, &text).await {
        Ok(crate::speech::Delivery::Queued(id)) => {
            record["status"] = json!("queued");
            record["inbox_id"] = json!(id);
            save_json(&path, &record)?;
            Ok(())
        }
        Ok(crate::speech::Delivery::Played) => {
            record["status"] = json!("done");
            record["finished_at"] = json!(beijing_now().to_rfc3339());
            save_json(&path, &record)?;
            Ok(())
        }
        Err(error) => {
            record["status"] = json!("uncertain");
            record["error"] = json!(error.to_string());
            save_json(&path, &record)?;
            Err(error)
        }
    }
}

fn read_saved_commute_mode(state: &Path, date: &str) -> Option<CommuteMode> {
    let bytes = fs::read(state.join(format!("{date}.json"))).ok()?;
    let record: Value = serde_json::from_slice(&bytes).ok()?;
    record
        .get("commute_mode")
        .and_then(Value::as_str)
        .and_then(CommuteMode::from_str)
}

async fn run_commute_remind(cfg: &Config, day: NaiveDate, preview: bool) -> Result<String> {
    let state = cfg.data_dir.join("news-broadcast");
    let _lock = lock_state(&state, preview)?;
    let date = day.format("%Y-%m-%d").to_string();
    let commute_path = state.join(format!("{date}-commute.json"));

    if !preview && commute_path.exists() {
        let prev: Value = serde_json::from_slice(&fs::read(&commute_path)?)?;
        if matches!(
            prev.get("status").and_then(Value::as_str),
            Some("sending" | "done" | "queued" | "skipped" | "uncertain")
        ) {
            return Ok(prev
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string());
        }
    }

    if !preview {
        let mode = match read_saved_commute_mode(&state, &date) {
            Some(mode) => Some(mode),
            None => match fetch_weather(&date).await {
                Ok(weather) => Some(recommend_commute(&weather).mode),
                Err(error) => {
                    tracing::warn!(%error, %date, "09:15 出行提醒查询天气失败，跳过播报");
                    None
                }
            },
        };
        if mode != Some(CommuteMode::Bus) {
            let record = json!({
                "date": date,
                "status": "skipped",
                "commute_mode": mode.map(CommuteMode::as_str),
                "checked_at": beijing_now().to_rfc3339(),
            });
            save_json(&commute_path, &record)?;
            return Ok(String::new());
        }
    }

    let trips = match fetch_bus_26_arrivals().await {
        Ok(trips) => trips,
        Err(error) => {
            tracing::warn!(%error, %date, "查询 26 路实时到站失败，使用兜底提示");
            Vec::new()
        }
    };
    let text = spoken_numbers(&format_bus_reminder(beijing_now(), &trips));
    if preview {
        return Ok(text);
    }

    let mut record = json!({
        "date": date,
        "status": "sending",
        "commute_mode": CommuteMode::Bus.as_str(),
        "text": text,
        "started_at": beijing_now().to_rfc3339(),
    });
    save_json(&commute_path, &record)?;

    match crate::speech::speak_news(cfg, &text).await {
        Ok(crate::speech::Delivery::Queued(id)) => {
            record["status"] = json!("queued");
            record["inbox_id"] = json!(id);
            save_json(&commute_path, &record)?;
            Ok(text)
        }
        Ok(crate::speech::Delivery::Played) => {
            record["status"] = json!("done");
            record["finished_at"] = json!(beijing_now().to_rfc3339());
            save_json(&commute_path, &record)?;
            Ok(text)
        }
        Err(error) => {
            record["status"] = json!("uncertain");
            record["error"] = json!(error.to_string());
            save_json(&commute_path, &record)?;
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_news(date: &str, ai: &str, tech: &str) -> NewsData {
        NewsData {
            date: date.to_string(),
            ai_news: NewsSection {
                news: if ai.is_empty() {
                    vec![]
                } else {
                    vec![NewsItem {
                        title: ai.to_string(),
                        link: String::new(),
                    }]
                },
            },
            news: NewsSection {
                news: if tech.is_empty() {
                    vec![]
                } else {
                    vec![NewsItem {
                        title: tech.to_string(),
                        link: String::new(),
                    }]
                },
            },
        }
    }

    #[test]
    fn prepares_before_playback_and_does_not_play_late() {
        for (time, expected) in [
            ("07:09:59", None),
            ("07:10:00", Some(Job::Prepare)),
            ("07:59:59", Some(Job::Prepare)),
            ("08:00:00", None),
            ("08:14:59", None),
            ("08:15:00", Some(Job::Play)),
            ("08:15:04", Some(Job::Play)),
            ("08:15:05", None),
            ("09:14:59", None),
            ("09:15:00", Some(Job::CommuteRemind)),
            ("09:15:04", Some(Job::CommuteRemind)),
            ("09:15:05", None),
        ] {
            let timestamp =
                DateTime::parse_from_rfc3339(&format!("2026-11-23T{time}+08:00")).unwrap();
            assert_eq!(scheduled_job(timestamp).map(|(_, job)| job), expected);
        }
    }

    #[tokio::test]
    async fn playback_is_delivered_from_a_relative_data_dir() -> Result<()> {
        // The service runs with MR_LI_DATA_DIR=.data, so keep this dir relative.
        let dir = Path::new("target").join(format!("mr-li-news-play-{}", uuid::Uuid::new_v4()));
        let state = dir.join("news-broadcast");
        let date = "2026-12-07";
        fs::create_dir_all(state.join("audio"))?;
        fs::write(state.join("audio").join(format!("{date}.wav")), b"RIFF")?;
        save_json(
            &state.join(format!("{date}.json")),
            &json!({"date": date, "status": "ready", "text": "早上好"}),
        )?;
        let focus = dir.join("focus.json");
        fs::write(
            &focus,
            json!({"data":[{"storeAssertionRecords":[{"assertionDetails":{
                "assertionDetailsModeIdentifier": "com.apple.sleep.sleep-mode"
            }}]}]})
            .to_string(),
        )?;
        let mut cfg = Config::fixture();
        cfg.data_dir = dir.clone();
        cfg.focus_assertions = Some(focus);

        run_play(&cfg, NaiveDate::from_ymd_opt(2026, 12, 7).unwrap()).await?;

        let record: Value = serde_json::from_slice(&fs::read(state.join(format!("{date}.json")))?)?;
        assert_eq!(record["status"], "queued");
        assert!(crate::inbox::contains(
            &cfg,
            record["inbox_id"].as_i64().unwrap()
        )?);
        fs::remove_dir_all(&dir)?;
        Ok(())
    }
    #[test]
    fn decodes_news_ignoring_stale_dates() {
        let page = r#"<a href="/geek/click?d=2026-11-23&amp;c=ai&amp;i=0">昨日稿</a><a href="/geek/click?d=2026-11-24&amp;c=tech&amp;i=0">技术今日稿</a>"#;
        let data = decode_news(page, "2026-11-24").unwrap();
        let day = NaiveDate::from_ymd_opt(2026, 11, 24).unwrap();
        let text = make_script(Some(&data), day, "", "", "", "", "");
        assert!(text.contains("技术雷达。技术今日稿。"));
        assert!(!text.contains("昨日稿"));
        assert!(!text.contains("AI 前沿"));
    }

    #[test]
    fn todo_lead_days_formula_and_7_day_cap() {
        for (period, expected) in [
            (1, 0),
            (3, 0),
            (7, 1),
            (14, 1),
            (30, 2),
            (60, 5),
            (84, 7),
            (90, 7),
            (180, 7),
            (365, 7),
        ] {
            assert_eq!(todo_lead_days(period), expected, "period={period}");
        }
    }

    #[test]
    fn format_todos_triggers_only_on_lead_day_due_day_and_overdue() {
        let daily = json!({
            "id": "1", "title": "每日打卡", "status": "notStarted",
            "dueDateTime": {"dateTime": "2026-12-07T00:00:00.0000000", "timeZone": "UTC"},
            "recurrence": {"pattern": {"type": "daily", "interval": 1}}
        });
        let quarterly = json!({
            "id": "2", "title": "换净水器滤芯", "status": "notStarted",
            "dueDateTime": {"dateTime": "2026-12-13T00:00:00.0000000", "timeZone": "UTC"},
            "recurrence": {"pattern": {"type": "absoluteMonthly", "interval": 3}}
        });
        let one_off_long = json!({
            "id": "3", "title": "买药", "status": "notStarted",
            "createdDateTime": "2026-12-04T10:48:47.0704734Z",
            "dueDateTime": {"dateTime": "2027-02-26T00:00:00.0000000", "timeZone": "UTC"}
        });
        let completed = json!({
            "id": "4", "title": "已完成项", "status": "completed",
            "dueDateTime": {"dateTime": "2026-12-06T00:00:00.0000000", "timeZone": "UTC"}
        });
        let overdue = json!({
            "id": "5", "title": "交水费", "status": "notStarted",
            "dueDateTime": {"dateTime": "2026-12-05T00:00:00.0000000", "timeZone": "UTC"}
        });
        let all = vec![
            daily.clone(),
            quarterly,
            one_off_long.clone(),
            completed,
            overdue,
        ];
        let text = format_todos(&all, NaiveDate::from_ymd_opt(2026, 12, 6).unwrap());
        assert!(text.contains("待办提醒，共2项"));
        assert!(text.contains("交水费，已逾期"));
        assert!(text.contains("换净水器滤芯，7天后到期"));
        assert!(!text.contains("每日打卡"));
        assert!(!text.contains("买药"));
        assert!(!text.contains("已完成项"));

        assert_eq!(
            format_todos(&[daily], NaiveDate::from_ymd_opt(2026, 12, 7).unwrap()),
            "今天有1项待办：每日打卡。"
        );
        // 84-day one-off: only on 7 days before (2027-02-19) and due day (2027-02-26).
        assert_eq!(
            format_todos(
                &[one_off_long.clone()],
                NaiveDate::from_ymd_opt(2027, 2, 18).unwrap()
            ),
            ""
        );
        assert_eq!(
            format_todos(
                &[one_off_long.clone()],
                NaiveDate::from_ymd_opt(2027, 2, 19).unwrap()
            ),
            "待办提醒：买药，7天后到期。"
        );
        assert_eq!(
            format_todos(
                &[one_off_long.clone()],
                NaiveDate::from_ymd_opt(2027, 2, 20).unwrap()
            ),
            ""
        );
        assert_eq!(
            format_todos(
                &[one_off_long.clone()],
                NaiveDate::from_ymd_opt(2027, 2, 25).unwrap()
            ),
            ""
        );
        assert_eq!(
            format_todos(
                &[one_off_long],
                NaiveDate::from_ymd_opt(2027, 2, 26).unwrap()
            ),
            "今天有1项待办：买药。"
        );

        let weekly = json!({
            "id": "6", "title": "周例会", "status": "notStarted",
            "dueDateTime": {"dateTime": "2026-12-10T00:00:00.0000000", "timeZone": "UTC"},
            "recurrence": {"pattern": {"type": "weekly", "interval": 1}}
        });
        assert_eq!(
            format_todos(
                &[weekly.clone()],
                NaiveDate::from_ymd_opt(2026, 12, 8).unwrap()
            ),
            ""
        );
        assert_eq!(
            format_todos(
                &[weekly.clone()],
                NaiveDate::from_ymd_opt(2026, 12, 9).unwrap()
            ),
            "待办提醒：周例会，1天后到期。"
        );
        assert_eq!(
            format_todos(&[weekly], NaiveDate::from_ymd_opt(2026, 12, 10).unwrap()),
            "今天有1项待办：周例会。"
        );
    }

    #[test]
    fn format_unread_mail_extracts_and_summarizes() {
        let none = json!({"messages": [{"subject": "已读", "unread": false}]});
        assert_eq!(format_unread_mail(&extract_mail_messages(&none)), "");

        let single = json!({"messages": [{"subject": "Re: 周报确认", "unread": true}]});
        assert_eq!(
            format_unread_mail(&extract_mail_messages(&single)),
            "你有1封未读邮件，主题是：周报确认。"
        );

        let multi = json!({
            "accounts": [
                {"messages": [{"subject": "Fwd: 航班变更提醒", "unread": true}, {"subject": "已读", "unread": false}]},
                {"messages": [{"subject": "账单通知", "unread": true}, {"subject": "第三封邮件", "unread": true}]}
            ]
        });
        assert_eq!(
            format_unread_mail(&extract_mail_messages(&multi)),
            "你有3封未读邮件，最新2封是：航班变更提醒；账单通知。"
        );
    }

    #[test]
    fn mail_entry_extraction_body_and_summary_sanitization() {
        let yesterday = NaiveDate::from_ymd_opt(2026, 12, 15).unwrap();
        let multi = json!({
            "accounts": [
                {
                    "account": "gmail",
                    "messages": [
                        {"uid": 101, "date": "2026-12-15T06:00:00Z", "from": "GitHub <noreply@github.com>", "subject": "Re: Your invoice is ready", "unread": true},
                        {"uid": 102, "date": "2026-12-15T08:00:00Z", "from": "News", "subject": "已读", "unread": false},
                        {"uid": 103, "date": "2026-12-14T10:00:00+08:00", "from": "Old", "subject": "前天的邮件", "unread": true},
                        {"uid": 104, "date": "2026-12-16T01:00:00+08:00", "from": "Today", "subject": "今天凌晨的邮件", "unread": true}
                    ]
                },
                {
                    "account": "icloud",
                    "messages": [
                        {"id": "abc", "date": "Tue, 15 Dec 2026 18:30:00 +0800", "from": {"name": "招商银行"}, "subject": "账单通知", "unread": true, "body": "<p>本期账单 <b>3200元</b>，请按时还款。</p>"}
                    ]
                }
            ]
        });
        let (count, entries) = extract_unread_mail_entries_for_day(&multi, yesterday);
        assert_eq!(count, 2);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].account.as_deref(), Some("gmail"));
        assert_eq!(entries[0].uid.as_deref(), Some("101"));
        assert_eq!(entries[0].subject, "Your invoice is ready");
        assert_eq!(entries[1].account.as_deref(), Some("icloud"));
        assert_eq!(entries[1].uid.as_deref(), Some("abc"));
        assert_eq!(entries[1].from, "招商银行");
        assert_eq!(entries[1].snippet, "本期账单 3200元，请按时还款。");

        assert_eq!(
            parse_selected_mail_indices("<think>pick 2</think>\n2, 5", 6),
            Some(vec![1, 4])
        );
        assert_eq!(parse_selected_mail_indices("NONE", 6), Some(vec![]));
        assert_eq!(parse_selected_mail_indices("无", 6), Some(vec![]));
        assert_eq!(parse_selected_mail_indices("99", 3), None);

        assert_eq!(
            sanitize_mail_summary("<think>reasoning</think>\n「GitHub 账单已出，请查收。」"),
            Some("GitHub 账单已出，请查收".to_string())
        );
        assert_eq!(
            sanitize_mail_summary("总结：招商银行提醒本期账单3200元"),
            Some("招商银行提醒本期账单3200元".to_string())
        );
        assert_eq!(sanitize_mail_summary("   "), None);
        assert_eq!(
            format_mail_summaries(5, &["GitHub 账单已出".into(), "招行账单3200元".into()]),
            "昨天有5封未读邮件，重点2封：GitHub 账单已出；招行账单3200元。"
        );
        assert_eq!(format_mail_summaries(5, &[]), "");
    }

    #[test]
    fn make_script_includes_mail_todo_and_spoken_numbers() {
        let day = NaiveDate::from_ymd_opt(2026, 12, 6).unwrap();
        let data = sample_news("2026-12-06", "AI 头条", "技术头条");
        let text = make_script(
            Some(&data),
            day,
            "农历十月廿八。",
            "北京今天有阵雪，最低-1度，最高4度。",
            "今天有降雪，推荐坐26路公交车，9点15分我会查询实时到站并提醒你出门。",
            "你有2封未读邮件，主题是：账单通知；周报确认。",
            "今天有1项待办：买药。",
        );
        assert!(text.contains("今天是二零二六年十二月六日，星期日。"));
        assert!(text.contains("最低负一度，最高四度。"));
        assert!(text.contains("推荐坐二十六路公交车，九点十五分"));
        assert!(text.contains("你有二封未读邮件，主题是：账单通知；周报确认。"));
        assert!(text.contains("今天有一项待办：买药。"));
        assert!(text.contains("AI 前沿。AI 头条。"));
        assert!(text.chars().count() <= MAX_SCRIPT_CHARS);

        let no_news = make_script(
            None,
            day,
            "",
            "",
            "",
            "你有1封未读邮件，主题是：账单通知。",
            "今天有1项待办：买药。",
        );
        assert!(no_news.contains("你有一封未读邮件"));
        assert!(no_news.contains("今天有一项待办：买药。"));
        assert!(!no_news.contains("Geek 头条"));
    }

    #[test]
    fn spoken_numbers_handles_years_decimals_and_percents() {
        assert_eq!(spoken_numbers("2026年12月6日"), "二零二六年十二月六日");
        assert_eq!(
            spoken_numbers("-1.5度，增长12.5%"),
            "负一点五度，增长百分之十二点五"
        );
    }

    #[test]
    fn recommend_commute_picks_bike_or_bus_by_weather() {
        let mild = WeatherReport {
            text: String::new(),
            music: DEFAULT_MUSIC,
            code: 0,
            low_c: 12,
            high_c: 22,
            gust_kmh: 15.0,
            snowfall_cm: 0.0,
        };
        let bike = recommend_commute(&mild);
        assert_eq!(bike.mode, CommuteMode::Bike);
        assert!(bike.morning_text.contains("骑自行车"));

        for (case, report) in [
            (
                "rain",
                WeatherReport {
                    code: 61,
                    ..mild.clone()
                },
            ),
            (
                "snow",
                WeatherReport {
                    code: 71,
                    snowfall_cm: 1.0,
                    ..mild.clone()
                },
            ),
            (
                "fog",
                WeatherReport {
                    code: 45,
                    ..mild.clone()
                },
            ),
            (
                "wind",
                WeatherReport {
                    gust_kmh: 36.0,
                    ..mild.clone()
                },
            ),
            (
                "cold",
                WeatherReport {
                    low_c: 0,
                    high_c: 8,
                    ..mild.clone()
                },
            ),
            (
                "hot",
                WeatherReport {
                    high_c: 36,
                    ..mild.clone()
                },
            ),
        ] {
            let advice = recommend_commute(&report);
            assert_eq!(advice.mode, CommuteMode::Bus, "case={case}");
            assert!(advice.morning_text.contains("26路公交车"), "case={case}");
            assert!(advice.morning_text.contains("9点15分"), "case={case}");
        }
    }

    #[test]
    fn parse_and_format_bus_26_reminder_picks_departure_closest_to_0930() {
        let raw = json!({
            "data": [{
                "datas": {
                    "trip": [
                        {"eta": 360, "stationLeft": 2, "distance": 900},
                        {"eta": 1080, "stationLeft": 5, "distance": 2600},
                        {"eta": 1680, "stationLeft": 8, "distance": 4200}
                    ]
                }
            }]
        });
        let trips = parse_bus_trips(&raw);
        assert_eq!(trips.len(), 3);

        // At 09:15:
        // - 360s (6m) -> 09:21, uncatchable (< 10m walk)
        // - 1080s (18m) -> 09:33, leave 09:23 (7m from 09:30)
        // - 1680s (28m) -> 09:43, leave 09:33 (3m from 09:30) -> best!
        let now = DateTime::parse_from_rfc3339("2026-12-16T09:15:00+08:00").unwrap();
        let text = format_bus_reminder(now, &trips);
        assert!(text.contains("预计9点43分到达三义庙站"));
        assert!(text.contains("距离还有8站"));
        assert!(text.contains("建议9点33分出门"));

        // Only uncatchable bus
        let tight = format_bus_reminder(now, &trips[..1]);
        assert!(tight.contains("最近一班预计6分钟后到达三义庙站"));
        assert!(tight.contains("来不及赶上"));

        // Empty fallback
        let empty = format_bus_reminder(now, &[]);
        assert!(empty.contains("暂时未查到26路开往二里庄方向到三义庙站的实时到站时间"));
    }

    #[tokio::test]
    async fn commute_remind_skips_when_today_recommends_bike() -> Result<()> {
        let dir = Path::new("target").join(format!("mr-li-commute-skip-{}", uuid::Uuid::new_v4()));
        let state = dir.join("news-broadcast");
        let date = "2026-12-16";
        save_json(
            &state.join(format!("{date}.json")),
            &json!({"date": date, "status": "done", "commute_mode": "bike"}),
        )?;
        let mut cfg = Config::fixture();
        cfg.data_dir = dir.clone();

        let text =
            run_commute_remind(&cfg, NaiveDate::from_ymd_opt(2026, 12, 16).unwrap(), false).await?;
        assert!(text.is_empty());
        let commute: Value =
            serde_json::from_slice(&fs::read(state.join(format!("{date}-commute.json")))?)?;
        assert_eq!(commute["status"], "skipped");
        assert_eq!(commute["commute_mode"], "bike");
        fs::remove_dir_all(&dir)?;
        Ok(())
    }
}
