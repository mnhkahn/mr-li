//! 欢迎回家：跟随 HA 人员实体，到家时现查当日作业进展，由模型自由发挥生成欢迎语并播报。
use crate::config::Config;
use crate::{home_assistant, music, news, speech};
use anyhow::{Result, bail};
use chrono::{DateTime, FixedOffset, Timelike};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap},
    fs::{self, File},
    io::Write,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

// GPS 在小区边缘会抖动，离开不足 10 分钟不算真正出门。
const AWAY_THRESHOLD: Duration = Duration::from_secs(600);
// 同一人 30 分钟内只欢迎一次，避免往返取快递时反复播报。
const PERSON_COOLDOWN: Duration = Duration::from_secs(1800);
// 两部手机同时到家时只播一次。
const GLOBAL_COOLDOWN: Duration = Duration::from_secs(300);
// 夜间静默时段（北京时间 00:00–09:00）：不播报欢迎，避免夜间或早起手机休眠唤醒误触发。
const QUIET_END_HOUR: u32 = 9;
// 深夜休眠掉线时段（北京时间 00:00–07:30）：此时 home -> not_home 视为手机息屏省电掉 Wi-Fi，不算真正出门。
const SLEEP_DROPOUT_END_MINUTES: u32 = 7 * 60 + 30;

const WELCOME_HISTORY_LIMIT: usize = 10;
const WELCOME_MIN_CHARS: usize = 12;
const WELCOME_MAX_CHARS: usize = 110;
const WELCOME_SYNTH_TIMEOUT: Duration = Duration::from_secs(45);

const WELCOME_SYSTEM_PROMPT: &str = "你是家庭语音助手。主人刚回到家，请自由发挥生成一段自然、温暖、有生活气息的中文欢迎语。要求：1）长度控制在 40 到 85 个字之间，适合语音朗读；2）不要报日期、星期或天气；3）如果提供了今天的任务或作业进展，自然顺带提一下，没提供时就轻松关心休息；4）风格像熟悉靠谱的家人朋友，不要肉麻或套模板，不要和历史欢迎语重复；5）只输出欢迎语本身，纯中文口语，不要引号、emoji、标题或解释。";

const FALLBACK_WELCOMES: &[&str] = &[
    "欢迎回家！外面奔波辛苦了，先换双鞋喝口水，把包放下好好喘口气，家里一切都安稳着呢。",
    "回来啦，一路辛苦了！不管外面多忙，进了家门就先放松一下，歇会儿再忙别的吧。",
    "欢迎回家！屋里暖和着呢，快换上舒服的衣服，倒杯热水润润喉，今晚好好休息一下。",
    "总算到家啦，辛苦了一天！先把手机和工作放一边，舒舒服服歇一歇，有什么事随时叫我。",
    "欢迎回家！路上还顺利吧？先洗把脸放松放松，孩子今天的情况我都记着，想听随时问我。",
    "回来就好，辛苦啦！进门先歇口气，换双拖鞋走两步解解乏，家里这边一切都好。",
    "欢迎回家！忙完一整天该犒劳一下自己了，先喝点水歇一歇，晚上早点放松休息。",
    "到家啦，欢迎回来！外面的事明天再说，现在先卸下疲惫，安安心心享受家里的轻松时光吧。",
];

fn shanghai_hm() -> (u32, u32) {
    let tz = FixedOffset::east_opt(8 * 3600).expect("valid UTC+8 offset");
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let local = DateTime::from_timestamp(secs, 0)
        .expect("valid unix timestamp")
        .with_timezone(&tz);
    (local.hour(), local.minute())
}

fn is_quiet_hour(hour: u32) -> bool {
    hour < QUIET_END_HOUR
}

fn is_sleep_dropout_time(hour: u32, minute: u32) -> bool {
    hour * 60 + minute < SLEEP_DROPOUT_END_MINUTES
}

fn target_entity(cfg: &Config) -> Option<String> {
    let configured = music::local_setting("MR_LI_WELCOME_ENTITY", "");
    if !configured.trim().is_empty() {
        return Some(configured.trim().to_string());
    }
    cfg.profile.welcome_person_entity().map(str::to_owned)
}

fn welcome_system_prompt(cfg: &Config) -> &str {
    cfg.profile
        .welcome_prompt()
        .unwrap_or(WELCOME_SYSTEM_PROMPT)
}

fn history_path(cfg: &Config) -> PathBuf {
    cfg.data_dir.join("welcome-home").join("history.json")
}

fn write_json_atomic<T: serde::Serialize>(path: &Path, value: &T) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("json.tmp");
    let data = serde_json::to_vec_pretty(value)?;
    let mut file = File::create(&tmp)?;
    file.write_all(&data)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp, path)?;
    Ok(())
}

fn load_history(cfg: &Config) -> Vec<String> {
    fs::read(history_path(cfg))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Vec<String>>(&bytes).ok())
        .unwrap_or_default()
}

fn push_history(cfg: &Config, text: &str) {
    let mut history = load_history(cfg);
    history.retain(|item| item != text);
    history.push(text.to_string());
    if history.len() > WELCOME_HISTORY_LIMIT {
        let excess = history.len() - WELCOME_HISTORY_LIMIT;
        history.drain(0..excess);
    }
    if let Err(error) = write_json_atomic(&history_path(cfg), &history) {
        tracing::warn!(%error, "保存欢迎语历史记录失败");
    }
}

fn card_title(card: &Value) -> Option<String> {
    let raw = card
        .get("name")
        .or_else(|| card.get("title"))
        .and_then(Value::as_str)?;
    let cleaned: String = raw
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(20)
        .collect();
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned)
    }
}

fn card_status(card: &Value, fallback: Option<&str>) -> String {
    let raw = card
        .get("status")
        .or_else(|| card.get("list_name"))
        .or_else(|| card.get("listName"))
        .and_then(Value::as_str)
        .or_else(|| {
            card.get("list")
                .and_then(|l| l.get("name").and_then(Value::as_str).or_else(|| l.as_str()))
        })
        .or(fallback)
        .unwrap_or("其他")
        .trim();
    if raw.is_empty() {
        "其他".to_string()
    } else {
        raw.to_string()
    }
}

pub(crate) fn summarize_trello_homework(data: &Value) -> String {
    let mut items: Vec<(String, String)> = Vec::new();
    if let Some(arr) = data.as_array() {
        for card in arr {
            if let Some(title) = card_title(card) {
                items.push((card_status(card, None), title));
            }
        }
    } else {
        if let Some(arr) = data.get("cards").and_then(Value::as_array) {
            for card in arr {
                if let Some(title) = card_title(card) {
                    items.push((card_status(card, None), title));
                }
            }
        }
        if let Some(lists) = data.get("lists").and_then(Value::as_array) {
            for list in lists {
                let list_name = list.get("name").and_then(Value::as_str);
                if let Some(arr) = list.get("cards").and_then(Value::as_array) {
                    for card in arr {
                        if let Some(title) = card_title(card) {
                            items.push((card_status(card, list_name), title));
                        }
                    }
                }
            }
        }
    }

    if items.is_empty() {
        return "今天作业看板上暂时没有安排任务。".to_string();
    }

    let total = items.len();
    let mut grouped: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (status, title) in items {
        let entry = grouped.entry(status).or_default();
        if !entry.contains(&title) {
            entry.push(title);
        }
    }

    let preferred_order = ["已验收", "已完成", "已提交", "待检查", "进行中", "待执行"];
    let mut parts = Vec::new();
    for key in preferred_order {
        if let Some(titles) = grouped.remove(key) {
            let shown: Vec<&str> = titles.iter().take(3).map(String::as_str).collect();
            let suffix = if titles.len() > 3 { "等" } else { "" };
            parts.push(format!(
                "{key}{}项（{}{suffix}）",
                titles.len(),
                shown.join("、")
            ));
        }
    }
    for (key, titles) in grouped {
        let shown: Vec<&str> = titles.iter().take(3).map(String::as_str).collect();
        let suffix = if titles.len() > 3 { "等" } else { "" };
        parts.push(format!(
            "{key}{}项（{}{suffix}）",
            titles.len(),
            shown.join("、")
        ));
    }

    format!("孩子今天作业共{total}项：{}。", parts.join("；"))
}

async fn fetch_today_homework_summary() -> String {
    match news::run_cyeam(&["trello", "cards", "--today"], Duration::from_secs(10)).await {
        Ok(data) => summarize_trello_homework(&data),
        Err(error) => {
            tracing::warn!(%error, "查询今日 Trello 作业情况失败，欢迎语将自由发挥");
            String::new()
        }
    }
}

pub(crate) fn sanitize_welcome_text(raw: &str) -> Option<String> {
    let stripped = news::strip_think_blocks(raw);
    let collapsed = stripped
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let trimmed = collapsed.trim().trim_matches(|c: char| {
        matches!(c, '"' | '\'' | '“' | '”' | '「' | '」' | '《' | '》' | '`')
    });
    let trimmed = trimmed
        .strip_prefix("欢迎语：")
        .or_else(|| trimmed.strip_prefix("欢迎语:"))
        .unwrap_or(trimmed)
        .trim();
    let spoken = news::spoken_numbers(trimmed);
    let len = spoken.chars().count();
    if !(WELCOME_MIN_CHARS..=WELCOME_MAX_CHARS).contains(&len) {
        return None;
    }
    Some(spoken)
}

pub(crate) fn pick_fallback_welcome(history: &[String], seed: usize) -> String {
    let start = (seed + history.len()) % FALLBACK_WELCOMES.len();
    for offset in 0..FALLBACK_WELCOMES.len() {
        let candidate = FALLBACK_WELCOMES[(start + offset) % FALLBACK_WELCOMES.len()];
        if !history.iter().any(|h| h == candidate) {
            return candidate.to_string();
        }
    }
    FALLBACK_WELCOMES[start].to_string()
}

fn build_welcome_prompt(homework_summary: &str, history: &[String]) -> String {
    let mut prompt = String::from("主人刚刚推门回家，请你写一段自然温暖的欢迎语。");
    if !homework_summary.is_empty() {
        prompt.push_str(&format!("\n今日孩子作业情况：{homework_summary}"));
    }
    if !history.is_empty() {
        prompt.push_str("\n最近已经用过的欢迎语（请勿重复相似句式）：\n");
        for item in history.iter().rev().take(6) {
            prompt.push_str(&format!("- {item}\n"));
        }
    }
    prompt
}

async fn generate_welcome_text(
    cfg: &Config,
    homework_summary: &str,
    history: &[String],
) -> (String, &'static str) {
    let prompt = build_welcome_prompt(homework_summary, history);
    match news::call_llm(cfg, welcome_system_prompt(cfg), &prompt, 4096, "生成欢迎语").await {
        Ok(raw) => {
            if let Some(cleaned) = sanitize_welcome_text(&raw)
                && !history.iter().any(|h| h == &cleaned)
            {
                return (cleaned, "llm");
            }
            tracing::warn!(raw = %raw.trim(), "模型生成的欢迎语不符合长度或重复，改用内置候选");
        }
        Err(error) => {
            tracing::warn!(%error, "模型生成欢迎语失败，改用内置候选");
        }
    }
    let seed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as usize;
    (pick_fallback_welcome(history, seed), "fallback")
}

async fn speak_live_welcome(cfg: &Config) -> Result<()> {
    let homework_summary = fetch_today_homework_summary().await;
    let history = load_history(cfg);
    let (text, source) = generate_welcome_text(cfg, &homework_summary, &history).await;
    push_history(cfg, &text);

    match news::synthesize_speech(&text, Some(4), WELCOME_SYNTH_TIMEOUT).await {
        Ok(wav) => {
            let abs_wav = std::path::absolute(&wav)?;
            match speech::play_news_audio(cfg, &abs_wav, &text).await {
                Ok(_) => {
                    tracing::info!(source, "已播报实时生成的克隆音色欢迎语");
                    return Ok(());
                }
                Err(error) => {
                    tracing::warn!(%error, "播放克隆音色欢迎语失败，回退默认语音播报");
                }
            }
        }
        Err(error) => {
            tracing::warn!(%error, "克隆音色合成欢迎语失败，回退默认语音播报");
        }
    }

    speech::speak(cfg, &text, None).await?;
    tracing::info!(source, "已通过默认语音播报欢迎回家");
    Ok(())
}

pub async fn command(cfg: &Config, mode: &str) -> Result<()> {
    match mode {
        "welcome-preview" => {
            let homework_summary = fetch_today_homework_summary().await;
            let history = load_history(cfg);
            let (text, source) = generate_welcome_text(cfg, &homework_summary, &history).await;
            if !homework_summary.is_empty() {
                println!("[homework] {homework_summary}");
            }
            println!("[{source}] {text}");
            Ok(())
        }
        _ => bail!("未知的欢迎语命令：{mode}"),
    }
}

pub async fn maintain(cfg: Arc<Config>) {
    let Some(entity) = target_entity(&cfg) else {
        tracing::info!("未配置欢迎回家人员实体，欢迎回家功能不启用");
        return std::future::pending::<()>().await;
    };
    let Some(ha) = cfg.home_assistant.clone() else {
        tracing::info!("未配置 HA，欢迎回家功能不启用");
        return std::future::pending::<()>().await;
    };
    loop {
        match home_assistant::EventStream::open(&ha).await {
            Ok(mut stream) => {
                tracing::info!(entity = %entity, "欢迎回家订阅已建立");
                let mut watcher = Watcher::default();
                loop {
                    match stream.changed_entities().await {
                        Ok(changes) => watcher.apply(&cfg, &entity, changes).await,
                        Err(error) => {
                            tracing::warn!(%error, "欢迎回家订阅中断，5 秒后重连");
                            break;
                        }
                    }
                }
            }
            Err(error) => tracing::warn!(%error, "欢迎回家连接 HA 失败，5 秒后重试"),
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

#[derive(Default)]
struct Watcher {
    last: HashMap<String, String>,
    left_at: Option<Instant>,
    left_during_sleep: bool,
    announced_at: Option<Instant>,
    any_announced_at: Option<Instant>,
}

impl Watcher {
    async fn apply(&mut self, cfg: &Config, entity: &str, changes: Vec<(String, Option<String>)>) {
        let Some((_, Some(state))) = changes.iter().find(|(id, _)| id == entity) else {
            return;
        };
        // 订阅建立后的首个快照只作为基线：服务重启或重连时人在家也不播报。
        let Some(previous) = self.last.insert(entity.to_owned(), state.clone()) else {
            tracing::info!(entity, state = %state, "欢迎回家已记录初始状态");
            return;
        };
        if *state == previous {
            return;
        }
        tracing::info!(entity, from = %previous, to = %state, "检测到人员状态变化");
        let now = Instant::now();
        let (hour, minute) = shanghai_hm();
        if *state == "home" && previous != "home" {
            let sleep_dropout = std::mem::take(&mut self.left_during_sleep);
            if sleep_dropout || !self.should_announce(now, hour) {
                tracing::info!(
                    hour,
                    minute,
                    sleep_dropout,
                    "检测到回家，但处于静默时段、休眠唤醒或冷却期，跳过欢迎"
                );
                return;
            }
            self.announced_at = Some(now);
            self.any_announced_at = Some(now);
            if let Err(error) = speak_live_welcome(cfg).await {
                tracing::warn!(%error, "欢迎回家播报失败");
            }
        } else if *state != "home" && previous == "home" {
            if is_sleep_dropout_time(hour, minute) {
                self.left_during_sleep = true;
                self.left_at = None;
                tracing::info!(hour, minute, "深夜时段离线，视为手机休眠掉线，不计入出门");
            } else {
                self.left_during_sleep = false;
                self.left_at = Some(now);
            }
        }
    }

    fn should_announce(&self, now: Instant, hour: u32) -> bool {
        if is_quiet_hour(hour) {
            return false;
        }
        let away_ok = self
            .left_at
            .is_none_or(|at| now.duration_since(at) >= AWAY_THRESHOLD);
        let person_ok = self
            .announced_at
            .is_none_or(|at| now.duration_since(at) >= PERSON_COOLDOWN);
        let global_ok = self
            .any_announced_at
            .is_none_or(|at| now.duration_since(at) >= GLOBAL_COOLDOWN);
        away_ok && person_ok && global_ok
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn welcome_requires_real_absence_and_respects_cooldowns() {
        let mut watcher = Watcher::default();
        let now = Instant::now();
        // 从未出门记录（例如服务重启后）在允许时段内也可以欢迎。
        assert!(watcher.should_announce(now, 19));
        watcher.announced_at = Some(now);
        assert!(!watcher.should_announce(now, 19));
        watcher.announced_at = Some(now - (PERSON_COOLDOWN - Duration::from_secs(1)));
        assert!(!watcher.should_announce(now, 19));
        watcher.announced_at = Some(now - PERSON_COOLDOWN);
        // 出门时间太短不欢迎。
        watcher.left_at = Some(now - (AWAY_THRESHOLD - Duration::from_secs(1)));
        assert!(!watcher.should_announce(now, 19));
        watcher.left_at = Some(now - AWAY_THRESHOLD);
        assert!(watcher.should_announce(now, 19));
    }

    #[test]
    fn welcome_skips_quiet_hours_and_sleep_dropout() {
        let watcher = Watcher::default();
        let now = Instant::now();
        // 00:00–08:59 静默不播报，09:00–23:59 允许播报。
        assert!(!watcher.should_announce(now, 0));
        assert!(!watcher.should_announce(now, 7));
        assert!(!watcher.should_announce(now, 8));
        assert!(watcher.should_announce(now, 9));
        assert!(watcher.should_announce(now, 23));
        // 00:00–07:29 掉线视为休眠，07:30 起视为正常出门。
        assert!(is_sleep_dropout_time(1, 2));
        assert!(is_sleep_dropout_time(7, 29));
        assert!(!is_sleep_dropout_time(7, 30));
        assert!(!is_sleep_dropout_time(8, 30));
    }

    #[test]
    fn summarize_trello_homework_groups_statuses_cleanly() {
        let data = json!({
            "cards": [
                {"name": "口算练习", "listName": "已验收"},
                {"name": "英语朗读", "listName": "已验收"},
                {"name": "看拼音写字", "listName": "已提交"},
                {"name": "背单词", "listName": "待执行"}
            ]
        });
        let summary = summarize_trello_homework(&data);
        assert_eq!(
            summary,
            "孩子今天作业共4项：已验收2项（口算练习、英语朗读）；已提交1项（看拼音写字）；待执行1项（背单词）。"
        );
        assert_eq!(
            summarize_trello_homework(&json!({"cards": []})),
            "今天作业看板上暂时没有安排任务。"
        );
    }

    #[test]
    fn sanitize_and_fallback_welcome_avoid_repetition() {
        assert_eq!(
            sanitize_welcome_text(
                "<think>draft</think>\n「欢迎回家！今天3项作业已经验收2项了，先喝口水歇会儿。」"
            ),
            Some("欢迎回家！今天三项作业已经验收二项了，先喝口水歇会儿。".to_string())
        );
        assert_eq!(sanitize_welcome_text("太短了"), None);

        let first = pick_fallback_welcome(&[], 3);
        let second = pick_fallback_welcome(std::slice::from_ref(&first), 3);
        assert_ne!(first, second);
    }

    #[test]
    fn profile_overrides_welcome_entity_and_prompt() {
        let mut cfg = Config::fixture();
        assert_eq!(welcome_system_prompt(&cfg), WELCOME_SYSTEM_PROMPT);
        if music::local_setting("MR_LI_WELCOME_ENTITY", "")
            .trim()
            .is_empty()
        {
            assert_eq!(target_entity(&cfg), None);
        }

        cfg.profile.devices.welcome_person_entity = Some("person.alex".into());
        cfg.profile.prompts.welcome = Some("Custom welcome system prompt".into());
        assert_eq!(welcome_system_prompt(&cfg), "Custom welcome system prompt");
        if music::local_setting("MR_LI_WELCOME_ENTITY", "")
            .trim()
            .is_empty()
        {
            assert_eq!(target_entity(&cfg), Some("person.alex".to_string()));
        }
    }

    #[tokio::test]
    async fn maintain_stays_pending_when_unconfigured() {
        let mut cfg = Config::fixture();
        cfg.home_assistant = None;
        cfg.profile.devices.welcome_person_entity = None;
        let res = tokio::time::timeout(Duration::from_millis(50), maintain(Arc::new(cfg))).await;
        assert!(
            res.is_err(),
            "maintain() must stay pending instead of returning early and terminating tokio::select!"
        );
    }
}
