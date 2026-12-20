use crate::{config::Config, models, speech};
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Datelike, FixedOffset, NaiveDate, Timelike, Utc};
use rusqlite::{Connection, params};
use serde::Deserialize;
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

const APPLE_EPOCH_OFFSET_SECS: i64 = 978_307_200;
const DND_TRIGGER_SCHEDULE: &str = "DNDModeConfigurationScheduleTrigger";
const DND_ENABLED: u8 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Focus {
    Open,
    Sleep,
    DoNotDisturb,
    Unavailable,
}

impl Focus {
    pub fn allows_speech(self) -> bool {
        self == Self::Open
    }

    fn label(self) -> &'static str {
        match self {
            Self::Open => "允许播报",
            Self::Sleep => "Mac 睡眠专注模式，播报暂存",
            Self::DoNotDisturb => "Mac 勿扰专注模式，播报暂存",
            Self::Unavailable => "无法读取 Mac 专注模式，播报暂存",
        }
    }
}

#[derive(Deserialize)]
struct Assertions {
    #[serde(default)]
    data: Vec<AssertionStore>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AssertionStore {
    #[serde(default)]
    store_assertion_records: Vec<Assertion>,
    #[serde(default)]
    store_invalidation_records: Vec<InvalidationRecord>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Assertion {
    assertion_details: AssertionDetails,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AssertionDetails {
    assertion_details_mode_identifier: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct InvalidationRecord {
    #[serde(default)]
    invalidation_assertion: Option<InvalidationAssertion>,
    #[serde(default)]
    invalidation_date_timestamp: Option<f64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct InvalidationAssertion {
    #[serde(default)]
    assertion_details: Option<AssertionDetails>,
}

#[derive(Deserialize)]
struct ModeConfigurations {
    #[serde(default)]
    data: Vec<ModeConfigurationStore>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ModeConfigurationStore {
    #[serde(default)]
    mode_configurations: HashMap<String, ModeConfiguration>,
}

#[derive(Deserialize)]
struct ModeConfiguration {
    #[serde(default)]
    triggers: Option<ModeTriggers>,
}

#[derive(Deserialize)]
struct ModeTriggers {
    #[serde(default)]
    triggers: Vec<ModeTrigger>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ModeTrigger {
    #[serde(default)]
    class: String,
    #[serde(default)]
    enabled_setting: u8,
    #[serde(default)]
    time_period_start_time_hour: Option<u32>,
    #[serde(default)]
    time_period_start_time_minute: Option<u32>,
    #[serde(default)]
    time_period_end_time_hour: Option<u32>,
    #[serde(default)]
    time_period_end_time_minute: Option<u32>,
    #[serde(default)]
    time_period_weekdays: Option<u8>,
}

fn focus_for_mode(mode: &str) -> Focus {
    match mode {
        "com.apple.sleep.sleep-mode" => Focus::Sleep,
        "com.apple.donotdisturb.mode.default" => Focus::DoNotDisturb,
        _ => Focus::Open,
    }
}

fn merge_focus(a: Focus, b: Focus) -> Focus {
    match (a, b) {
        (Focus::Sleep, _) | (_, Focus::Sleep) => Focus::Sleep,
        (Focus::DoNotDisturb, _) | (_, Focus::DoNotDisturb) => Focus::DoNotDisturb,
        (Focus::Unavailable, _) | (_, Focus::Unavailable) => Focus::Unavailable,
        (Focus::Open, Focus::Open) => Focus::Open,
    }
}

fn decode_assertions(bytes: &[u8]) -> Result<(Focus, Vec<(String, i64)>)> {
    let state: Assertions = serde_json::from_slice(bytes)?;
    let mut focus = Focus::Open;
    let mut invalidations = Vec::new();
    for store in state.data {
        for record in store.store_assertion_records {
            focus = merge_focus(
                focus,
                focus_for_mode(
                    record
                        .assertion_details
                        .assertion_details_mode_identifier
                        .as_str(),
                ),
            );
        }
        for inv in store.store_invalidation_records {
            if let (Some(ts), Some(details)) = (
                inv.invalidation_date_timestamp,
                inv.invalidation_assertion.and_then(|a| a.assertion_details),
            ) && ts.is_finite()
            {
                let unix = ts.trunc() as i64 + APPLE_EPOCH_OFFSET_SECS;
                invalidations.push((details.assertion_details_mode_identifier, unix));
            }
        }
    }
    Ok((focus, invalidations))
}

fn weekday_enabled(mask: u8, date: NaiveDate) -> bool {
    let bit = 1u8 << date.weekday().num_days_from_monday();
    mask & bit != 0
}

fn local_at(
    date: NaiveDate,
    hour: u32,
    minute: u32,
    offset: FixedOffset,
) -> Option<DateTime<FixedOffset>> {
    date.and_hms_opt(hour, minute, 0)?
        .and_local_timezone(offset)
        .single()
}

fn active_schedule_window(
    trigger: &ModeTrigger,
    now: DateTime<FixedOffset>,
) -> Option<(DateTime<FixedOffset>, DateTime<FixedOffset>)> {
    if trigger.class != DND_TRIGGER_SCHEDULE || trigger.enabled_setting != DND_ENABLED {
        return None;
    }
    let sh = trigger.time_period_start_time_hour?;
    let sm = trigger.time_period_start_time_minute?;
    let eh = trigger.time_period_end_time_hour?;
    let em = trigger.time_period_end_time_minute?;
    if sh >= 24 || sm >= 60 || eh >= 24 || em >= 60 {
        return None;
    }
    let weekdays = trigger.time_period_weekdays.unwrap_or(0x7f);
    let start_mins = sh * 60 + sm;
    let end_mins = eh * 60 + em;
    let now_mins = now.hour() * 60 + now.minute();
    let today = now.date_naive();
    let offset = *now.offset();

    if start_mins < end_mins {
        if weekday_enabled(weekdays, today) && now_mins >= start_mins && now_mins < end_mins {
            return Some((
                local_at(today, sh, sm, offset)?,
                local_at(today, eh, em, offset)?,
            ));
        }
    } else if start_mins > end_mins {
        if weekday_enabled(weekdays, today) && now_mins >= start_mins {
            let tomorrow = today.succ_opt()?;
            return Some((
                local_at(today, sh, sm, offset)?,
                local_at(tomorrow, eh, em, offset)?,
            ));
        }
        let yesterday = today.pred_opt()?;
        if weekday_enabled(weekdays, yesterday) && now_mins < end_mins {
            return Some((
                local_at(yesterday, sh, sm, offset)?,
                local_at(today, eh, em, offset)?,
            ));
        }
    } else if weekday_enabled(weekdays, today) {
        let tomorrow = today.succ_opt()?;
        return Some((
            local_at(today, sh, sm, offset)?,
            local_at(tomorrow, sh, sm, offset)?,
        ));
    }
    None
}

fn decode_scheduled_focus(
    bytes: &[u8],
    now: DateTime<FixedOffset>,
    invalidations: &[(String, i64)],
) -> Result<Focus> {
    let configs: ModeConfigurations = serde_json::from_slice(bytes)?;
    let mut focus = Focus::Open;
    for store in configs.data {
        for (mode_id, config) in store.mode_configurations {
            let mode_focus = focus_for_mode(&mode_id);
            if mode_focus == Focus::Open {
                continue;
            }
            let Some(triggers) = config.triggers else {
                continue;
            };
            for trigger in &triggers.triggers {
                let Some((start, end)) = active_schedule_window(trigger, now) else {
                    continue;
                };
                let dismissed = invalidations.iter().any(|(inv_mode, inv_ts)| {
                    inv_mode == &mode_id
                        && *inv_ts >= start.timestamp()
                        && *inv_ts < end.timestamp()
                });
                if !dismissed {
                    focus = merge_focus(focus, mode_focus);
                }
            }
        }
    }
    Ok(focus)
}

fn local_now() -> DateTime<FixedOffset> {
    let now_utc = DateTime::<Utc>::from(SystemTime::now());
    let secs = now_utc.timestamp() as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let offset = unsafe {
        if !libc::localtime_r(&secs, &mut tm).is_null() {
            FixedOffset::east_opt(tm.tm_gmtoff as i32)
        } else {
            None
        }
    };
    now_utc.with_timezone(&offset.unwrap_or_else(|| FixedOffset::east_opt(8 * 3600).unwrap()))
}

fn focus_at(assertions_path: &Path, now: DateTime<FixedOffset>) -> Focus {
    let (assertion_focus, invalidations) = match std::fs::read(assertions_path) {
        Ok(bytes) => match decode_assertions(&bytes) {
            Ok(parsed) => parsed,
            Err(_) => return Focus::Unavailable,
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (Focus::Open, Vec::new()),
        Err(_) => return Focus::Unavailable,
    };
    if assertion_focus == Focus::Sleep {
        return Focus::Sleep;
    }
    let configs_path = assertions_path.with_file_name("ModeConfigurations.json");
    let scheduled_focus = match std::fs::read(&configs_path) {
        Ok(bytes) => {
            decode_scheduled_focus(&bytes, now, &invalidations).unwrap_or(Focus::Unavailable)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Focus::Open,
        Err(_) => Focus::Unavailable,
    };
    merge_focus(assertion_focus, scheduled_focus)
}

pub fn focus(cfg: &Config) -> Focus {
    let Some(path) = &cfg.focus_assertions else {
        return Focus::Open;
    };
    focus_at(path, local_now())
}

fn path(cfg: &Config) -> PathBuf {
    cfg.data_dir.join("broadcast-inbox.sqlite3")
}

fn connect(cfg: &Config) -> Result<Connection> {
    std::fs::create_dir_all(&cfg.data_dir)?;
    let db = Connection::open(path(cfg))?;
    db.busy_timeout(Duration::from_secs(2))?;
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS broadcasts (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            scope TEXT NOT NULL,
            text TEXT NOT NULL,
            queued_at INTEGER NOT NULL DEFAULT (unixepoch())
        );",
    )?;
    Ok(db)
}

pub fn enqueue(cfg: &Config, scope: Option<&str>, text: &str) -> Result<i64> {
    let db = connect(cfg)?;
    db.execute(
        "INSERT INTO broadcasts (scope,text) VALUES (?1,?2)",
        params![scope.unwrap_or_default(), text],
    )?;
    Ok(db.last_insert_rowid())
}

pub fn contains(cfg: &Config, id: i64) -> Result<bool> {
    ensure!(path(cfg).is_file(), "播报收件箱不存在");
    Ok(connect(cfg)?.query_row(
        "SELECT EXISTS(SELECT 1 FROM broadcasts WHERE id=?1)",
        [id],
        |row| row.get(0),
    )?)
}

pub fn command(cfg: &Config, key: &str, args: &str) -> Result<String> {
    let page = if matches!(args, "" | "list") {
        1
    } else {
        args.parse::<u32>().context("用法：/inbox [页码]")?
    };
    ensure!(page > 0, "页码从 1 开始");
    let scope = models::scope(key)?;
    let [_, _, _, thread]: [String; 4] = serde_json::from_str(key)?;
    let mut output = format!("播报收件箱 · {}", focus(cfg).label());
    if !path(cfg).exists() {
        output.push_str("\n暂无待播报内容。");
        return Ok(output);
    }
    let db = connect(cfg)?;
    let total: u32 = db.query_row(
        "SELECT count(*) FROM broadcasts WHERE scope=?1 OR (?2 AND scope='')",
        params![scope, thread.is_empty()],
        |row| row.get(0),
    )?;
    if total == 0 {
        output.push_str("\n暂无待播报内容。");
        return Ok(output);
    }
    let pages = total.div_ceil(10);
    ensure!(page <= pages, "收件箱共 {pages} 页");
    output.push_str(&format!("\n{total} 条待播报 · 第 {page}/{pages} 页"));
    let mut stmt = db.prepare(
        "SELECT strftime('%m-%d %H:%M',queued_at,'unixepoch','+8 hours'),text
         FROM broadcasts WHERE scope=?1 OR (?2 AND scope='')
         ORDER BY id LIMIT 10 OFFSET ?3",
    )?;
    for row in stmt.query_map(
        params![scope, thread.is_empty(), u64::from(page - 1) * 10],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
    )? {
        let (time, text) = row?;
        output.push_str(&format!("\n- {time} {text}"));
    }
    Ok(output)
}

fn next_batch(cfg: &Config) -> Result<Option<(i64, String)>> {
    let db = connect(cfg)?;
    let mut stmt = db.prepare("SELECT id,text FROM broadcasts ORDER BY id LIMIT 500")?;
    let mut rows = stmt.query([])?;
    let mut last = None;
    let mut text = String::new();
    let mut len = 0;
    while let Some(row) = rows.next()? {
        let content: String = row.get(1)?;
        let count = content.chars().count();
        if len != 0 {
            if len + 1 + count > 500 {
                break;
            }
            text.push('\n');
            len += 1;
        }
        text.push_str(&content);
        len += count;
        last = Some(row.get(0)?);
    }
    Ok(last.map(|id| (id, text)))
}

fn acknowledge(cfg: &Config, last: i64) -> Result<()> {
    connect(cfg)?.execute("DELETE FROM broadcasts WHERE id<=?1", [last])?;
    Ok(())
}

pub async fn maintain(cfg: &Config) {
    let mut last_focus = None;
    loop {
        let state = focus(cfg);
        if last_focus != Some(state) {
            tracing::info!(state = state.label(), "Mac 专注模式与播报收件箱状态");
            last_focus = Some(state);
        }
        let delay = if state.allows_speech() && path(cfg).is_file() {
            match flush(cfg).await {
                Ok(()) => 5,
                Err(error) => {
                    tracing::warn!(%error, "收件箱播报失败，保留待播报内容");
                    60
                }
            }
        } else {
            5
        };
        tokio::time::sleep(Duration::from_secs(delay)).await;
    }
}

async fn flush(cfg: &Config) -> Result<()> {
    if next_batch(cfg)?.is_none() {
        return Ok(());
    }
    let Ok(lock) =
        tokio::time::timeout(Duration::from_secs(2), speech::audio_lock(cfg, true)).await
    else {
        return Ok(());
    };
    let _lock = lock?;
    if let Some((last, text)) = next_batch(cfg)?
        && matches!(
            speech::play_if_allowed(cfg, &text, Duration::from_secs(360)).await?,
            Some(true)
        )
    {
        acknowledge(cfg, last)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::{fs, os::unix::fs::PermissionsExt};

    fn write_focus(path: &std::path::Path, mode: &str) -> Result<()> {
        fs::write(
            path,
            json!({"data":[{"storeAssertionRecords":[{"assertionDetails":{
                "assertionDetailsModeIdentifier": mode
            }}]}]})
            .to_string(),
        )?;
        Ok(())
    }

    #[tokio::test]
    async fn quiet_mode_queues_broadcasts_and_leaving_it_plays_them_together() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("mr-li-inbox-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&dir)?;
        let focus_file = dir.join("Assertions.json");
        let player = dir.join("speaker");
        let log = dir.join("audio");
        fs::write(&player, format!("#!/bin/sh\ncat >> '{}'\n", log.display()))?;
        fs::set_permissions(&player, fs::Permissions::from_mode(0o700))?;
        let mut cfg = Config::fixture();
        cfg.data_dir = dir.clone();
        cfg.focus_assertions = Some(focus_file.clone());
        cfg.speech_program = player.to_string_lossy().into();
        let private = json!(["/work", "owner", "private", ""]).to_string();
        let group = json!(["/work", "owner", "group", "thread"]).to_string();
        let scope = models::scope(&private)?;

        write_focus(&focus_file, "com.apple.sleep.sleep-mode")?;
        let speech::Delivery::Queued(first) =
            speech::speak(&cfg, "私人通知。", Some(&scope)).await?
        else {
            panic!("Sleep should queue the notification")
        };
        assert!(speech::ask_aloud(&cfg, "能听见吗？").await.is_err());
        speech::speak_wake(&cfg).await?;
        write_focus(&focus_file, "com.apple.donotdisturb.mode.default")?;
        let speech::Delivery::Queued(second) = speech::speak_news(&cfg, "系统新闻。").await?
        else {
            panic!("Do Not Disturb should queue the news")
        };
        assert!(!log.exists());
        assert!(contains(&cfg, first)? && contains(&cfg, second)?);
        let personal = command(&cfg, &private, "")?;
        assert!(personal.contains("私人通知。") && personal.contains("系统新闻。"));
        let group_view = command(&cfg, &group, "")?;
        assert!(!group_view.contains("私人通知。") && !group_view.contains("系统新闻。"));
        flush(&cfg).await?;
        assert!(!log.exists());

        write_focus(&focus_file, "com.apple.focus.work")?;
        let speaker = std::mem::replace(&mut cfg.speech_program, "/usr/bin/false".into());
        assert!(flush(&cfg).await.is_err());
        assert!(contains(&cfg, first)? && contains(&cfg, second)?);
        cfg.speech_program = speaker;
        flush(&cfg).await?;
        flush(&cfg).await?;
        assert_eq!(fs::read_to_string(log)?, "私人通知。\n系统新闻。");
        assert!(!contains(&cfg, first)? && !contains(&cfg, second)?);
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[tokio::test]
    async fn entering_sleep_stops_playback_and_queues_the_message() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("mr-li-inbox-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&dir)?;
        let focus_file = dir.join("Assertions.json");
        let player = dir.join("speaker");
        let started = dir.join("started");
        write_focus(&focus_file, "com.apple.focus.work")?;
        fs::write(
            &player,
            format!(
                "#!/bin/sh\ncat >/dev/null\ntouch '{}'\nexec /bin/sleep 30\n",
                started.display()
            ),
        )?;
        fs::set_permissions(&player, fs::Permissions::from_mode(0o700))?;
        let mut cfg = Config::fixture();
        cfg.data_dir = dir.clone();
        cfg.focus_assertions = Some(focus_file.clone());
        cfg.speech_program = player.to_string_lossy().into();
        let running = tokio::spawn({
            let cfg = cfg.clone();
            async move { speech::speak(&cfg, "测试消息", None).await }
        });
        tokio::time::timeout(Duration::from_secs(3), async {
            while !started.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        write_focus(&focus_file, "com.apple.sleep.sleep-mode")?;
        let speech::Delivery::Queued(id) =
            tokio::time::timeout(Duration::from_secs(3), running).await???
        else {
            panic!("Entering Sleep should stop and queue the message")
        };
        assert!(contains(&cfg, id)?);
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn scheduled_dnd_is_detected_from_mode_configurations() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("mr-li-dnd-sched-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&dir)?;
        let assertions = dir.join("Assertions.json");
        let configs = dir.join("ModeConfigurations.json");
        fs::write(&assertions, json!({"data":[{}]}).to_string())?;
        fs::write(
            &configs,
            json!({
                "data": [{
                    "modeConfigurations": {
                        "com.apple.donotdisturb.mode.default": {
                            "triggers": {
                                "triggers": [{
                                    "class": "DNDModeConfigurationScheduleTrigger",
                                    "enabledSetting": 2,
                                    "timePeriodStartTimeHour": 0,
                                    "timePeriodStartTimeMinute": 0,
                                    "timePeriodEndTimeHour": 8,
                                    "timePeriodEndTimeMinute": 0,
                                    "timePeriodWeekdays": 127
                                }]
                            }
                        }
                    }
                }]
            })
            .to_string(),
        )?;

        let at = |s: &str| DateTime::parse_from_rfc3339(s).unwrap();
        assert_eq!(
            focus_at(&assertions, at("2026-12-20T00:00:00+08:00")),
            Focus::DoNotDisturb
        );
        assert_eq!(
            focus_at(&assertions, at("2026-12-19T00:36:47+08:00")),
            Focus::DoNotDisturb
        );
        assert_eq!(
            focus_at(&assertions, at("2026-12-20T07:59:59+08:00")),
            Focus::DoNotDisturb
        );
        assert_eq!(
            focus_at(&assertions, at("2026-12-20T08:00:00+08:00")),
            Focus::Open
        );
        assert_eq!(
            focus_at(&assertions, at("2026-12-20T22:00:00+08:00")),
            Focus::Open
        );

        // Sleep assertion still takes precedence over scheduled DND.
        write_focus(&assertions, "com.apple.sleep.sleep-mode")?;
        assert_eq!(
            focus_at(&assertions, at("2026-12-20T01:00:00+08:00")),
            Focus::Sleep
        );

        // Manual invalidation during today's window suppresses today only, not tomorrow.
        let dismissed_at = at("2026-12-20T00:30:00+08:00").timestamp() - APPLE_EPOCH_OFFSET_SECS;
        fs::write(
            &assertions,
            json!({
                "data": [{
                    "storeInvalidationRecords": [{
                        "invalidationAssertion": {
                            "assertionDetails": {
                                "assertionDetailsModeIdentifier": "com.apple.donotdisturb.mode.default"
                            }
                        },
                        "invalidationDateTimestamp": dismissed_at as f64
                    }]
                }]
            })
            .to_string(),
        )?;
        assert_eq!(
            focus_at(&assertions, at("2026-12-20T01:00:00+08:00")),
            Focus::Open
        );
        assert_eq!(
            focus_at(&assertions, at("2026-12-21T01:00:00+08:00")),
            Focus::DoNotDisturb
        );

        fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn overnight_and_disabled_schedules_respect_weekdays_and_enabled_flag() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("mr-li-dnd-night-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&dir)?;
        let assertions = dir.join("Assertions.json");
        let configs = dir.join("ModeConfigurations.json");
        // Monday-only overnight 23:00-07:00 (2026-12-21 is Monday), plus a disabled daytime schedule.
        fs::write(
            &configs,
            json!({
                "data": [{
                    "modeConfigurations": {
                        "com.apple.donotdisturb.mode.default": {
                            "triggers": {
                                "triggers": [
                                    {
                                        "class": "DNDModeConfigurationScheduleTrigger",
                                        "enabledSetting": 2,
                                        "timePeriodStartTimeHour": 23,
                                        "timePeriodStartTimeMinute": 0,
                                        "timePeriodEndTimeHour": 7,
                                        "timePeriodEndTimeMinute": 0,
                                        "timePeriodWeekdays": 1
                                    },
                                    {
                                        "class": "DNDModeConfigurationScheduleTrigger",
                                        "enabledSetting": 1,
                                        "timePeriodStartTimeHour": 12,
                                        "timePeriodStartTimeMinute": 0,
                                        "timePeriodEndTimeHour": 14,
                                        "timePeriodEndTimeMinute": 0,
                                        "timePeriodWeekdays": 127
                                    }
                                ]
                            }
                        }
                    }
                }]
            })
            .to_string(),
        )?;

        let at = |s: &str| DateTime::parse_from_rfc3339(s).unwrap();
        // Sunday 23:30: not active
        assert_eq!(
            focus_at(&assertions, at("2026-12-20T23:30:00+08:00")),
            Focus::Open
        );
        // Monday 13:00: disabled trigger does not activate
        assert_eq!(
            focus_at(&assertions, at("2026-12-21T13:00:00+08:00")),
            Focus::Open
        );
        // Monday 23:30: active
        assert_eq!(
            focus_at(&assertions, at("2026-12-21T23:30:00+08:00")),
            Focus::DoNotDisturb
        );
        // Tuesday 06:30: active (overnight tail of Monday)
        assert_eq!(
            focus_at(&assertions, at("2026-12-22T06:30:00+08:00")),
            Focus::DoNotDisturb
        );
        // Tuesday 07:00 & 23:30: not active
        assert_eq!(
            focus_at(&assertions, at("2026-12-22T07:00:00+08:00")),
            Focus::Open
        );
        assert_eq!(
            focus_at(&assertions, at("2026-12-22T23:30:00+08:00")),
            Focus::Open
        );

        fs::remove_dir_all(dir)?;
        Ok(())
    }
}
