//! Workday (Mon–Thu, excluding Fri & holidays; including adjusted workdays)
//! 18:00–20:00 camera power reminder.
//!
//! Every 5 minutes during Beijing time 18:00–20:00 on eligible workdays
//! (respecting China's holiday / adjusted-workday calendar via `cyeam date holiday`),
//! checks the Home Assistant camera power switch and plays a voice reminder
//! if the camera is off or unavailable.

use crate::{config::Config, home_assistant::Settings, news, speech};
use chrono::{DateTime, Datelike, FixedOffset, NaiveDate, Timelike, Weekday};
use serde_json::Value;
use std::time::Duration;

const START_HOUR: u32 = 18;
const END_HOUR: u32 = 20;
const INTERVAL_MINUTES: u32 = 5;
const REMINDER_TEXT: &str = "提醒一下，学习摄像头还没有打开，请打开摄像头。";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CameraPower {
    On,
    Off,
    Unknown,
}

fn is_mon_to_thu(date: NaiveDate) -> bool {
    matches!(
        date.weekday(),
        Weekday::Mon | Weekday::Tue | Weekday::Wed | Weekday::Thu
    )
}

fn parse_workday(date: NaiveDate, holiday_data: Option<&Value>) -> bool {
    if date.weekday() == Weekday::Fri {
        return false;
    }
    if let Some(data) = holiday_data
        && data.get("date").and_then(Value::as_str) == Some(&date.to_string())
    {
        if data.get("is_adjusted_workday").and_then(Value::as_bool) == Some(true) {
            return true;
        }
        if data.get("is_holiday").and_then(Value::as_bool) == Some(true) {
            return false;
        }
    }
    is_mon_to_thu(date)
}

async fn is_workday(date: NaiveDate) -> bool {
    if date.weekday() == Weekday::Fri {
        return false;
    }
    let day = date.to_string();
    match news::run_cyeam(
        &["date", "holiday", &day, "--json"],
        Duration::from_secs(15),
    )
    .await
    {
        Ok(data) => parse_workday(date, Some(&data)),
        Err(error) => {
            tracing::warn!(%error, date = %day, "查询节假日失败，按周一至周四判断工作日");
            is_mon_to_thu(date)
        }
    }
}

fn check_slot(now: DateTime<FixedOffset>) -> Option<(NaiveDate, u32)> {
    let hour = now.hour();
    if !(START_HOUR..END_HOUR).contains(&hour) {
        return None;
    }
    let slot = hour * (60 / INTERVAL_MINUTES) + now.minute() / INTERVAL_MINUTES;
    Some((now.date_naive(), slot))
}

fn next_sleep_secs(now: DateTime<FixedOffset>) -> u64 {
    if !(START_HOUR..END_HOUR).contains(&now.hour()) {
        return 60;
    }
    let rem_min = INTERVAL_MINUTES - (now.minute() % INTERVAL_MINUTES);
    let secs = u64::from(rem_min) * 60 - u64::from(now.second());
    secs.clamp(5, 60)
}

fn find_camera_switch<'a>(
    states: &'a [Value],
    configured: &str,
    camera_did: &str,
) -> Option<&'a Value> {
    if !configured.is_empty() {
        return states
            .iter()
            .find(|s| s["entity_id"].as_str() == Some(configured));
    }

    let is_power_switch = |state: &&Value| -> bool {
        let id = state["entity_id"].as_str().unwrap_or_default();
        if !id.starts_with("switch.") {
            return false;
        }
        let name = state["attributes"]["friendly_name"]
            .as_str()
            .unwrap_or_default();
        if id.ends_with("_on_p_2_1") {
            return name.contains("摄像");
        }
        (name.contains("摄像机") || name.contains("摄像头"))
            && name.contains("开关")
            && !name.contains("巡航")
    };

    if !camera_did.is_empty()
        && let Some(matched) = states.iter().find(|s| {
            is_power_switch(s)
                && s["entity_id"]
                    .as_str()
                    .is_some_and(|id| id.contains(camera_did))
        })
    {
        return Some(matched);
    }

    states.iter().find(is_power_switch)
}

fn camera_power(state: &Value) -> CameraPower {
    match state["state"].as_str() {
        Some("on") => CameraPower::On,
        Some("off" | "unavailable") => CameraPower::Off,
        _ => CameraPower::Unknown,
    }
}

async fn check_once(cfg: &Config, ha: &Settings) {
    let states = match ha.states().await {
        Ok(states) => states,
        Err(error) => {
            tracing::warn!(%error, "摄像头开关定时检测：读取 HA 状态失败");
            return;
        }
    };
    let Some(entity) = find_camera_switch(&states, &cfg.camera_switch_entity, &cfg.camera_did)
    else {
        tracing::warn!("摄像头开关定时检测：未在 HA 中找到摄像头开关实体");
        return;
    };
    let entity_id = entity["entity_id"].as_str().unwrap_or_default();
    let raw_state = entity["state"].as_str().unwrap_or_default();
    match camera_power(entity) {
        CameraPower::On => {
            tracing::debug!(entity_id, "摄像头已开启");
        }
        CameraPower::Off => {
            tracing::info!(
                entity_id,
                state = raw_state,
                "工作日学习时段摄像头未开启，播放语音提醒"
            );
            if let Err(error) = speech::speak_progress(cfg, REMINDER_TEXT).await {
                tracing::warn!(%error, "摄像头开启提醒语音播报失败");
            }
        }
        CameraPower::Unknown => {
            tracing::debug!(
                entity_id,
                state = raw_state,
                "摄像头开关状态未知，跳过本次提醒"
            );
        }
    }
}

pub async fn maintain(cfg: &Config) {
    let Some(ha) = &cfg.home_assistant else {
        return std::future::pending().await;
    };
    let mut cached_workday: Option<(NaiveDate, bool)> = None;
    let mut last_slot: Option<(NaiveDate, u32)> = None;
    loop {
        let now = news::beijing_now();
        if let Some(slot) = check_slot(now)
            && last_slot != Some(slot)
        {
            last_slot = Some(slot);
            let date = slot.0;
            let workday = match cached_workday {
                Some((cached_date, value)) if cached_date == date => value,
                _ => {
                    let value = is_workday(date).await;
                    cached_workday = Some((date, value));
                    value
                }
            };
            if workday {
                check_once(cfg, ha).await;
            }
        }
        let sleep_secs = next_sleep_secs(news::beijing_now());
        tokio::time::sleep(Duration::from_secs(sleep_secs)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn slot_window_matches_18_to_20_every_5_minutes() {
        let parse = |s: &str| DateTime::parse_from_rfc3339(s).unwrap();
        assert_eq!(check_slot(parse("2026-12-21T17:59:59+08:00")), None);
        assert_eq!(
            check_slot(parse("2026-12-21T18:00:00+08:00")),
            Some((NaiveDate::from_ymd_opt(2026, 12, 21).unwrap(), 18 * 12))
        );
        assert_eq!(
            check_slot(parse("2026-12-21T18:04:59+08:00")),
            Some((NaiveDate::from_ymd_opt(2026, 12, 21).unwrap(), 18 * 12))
        );
        assert_eq!(
            check_slot(parse("2026-12-21T18:05:00+08:00")),
            Some((NaiveDate::from_ymd_opt(2026, 12, 21).unwrap(), 18 * 12 + 1))
        );
        assert_eq!(
            check_slot(parse("2026-12-21T19:55:00+08:00")),
            Some((NaiveDate::from_ymd_opt(2026, 12, 21).unwrap(), 19 * 12 + 11))
        );
        assert_eq!(check_slot(parse("2026-12-21T20:00:00+08:00")), None);
    }

    #[test]
    fn workday_respects_holidays_and_adjusted_workdays() {
        // 2026-12-21 is Monday
        let mon = NaiveDate::from_ymd_opt(2026, 12, 21).unwrap();
        // 2026-12-25 is Friday
        let fri = NaiveDate::from_ymd_opt(2026, 12, 25).unwrap();
        // 2026-12-20 is Sunday
        let sun = NaiveDate::from_ymd_opt(2026, 12, 20).unwrap();

        // Fallback without calendar data
        assert!(parse_workday(mon, None));
        assert!(!parse_workday(fri, None));
        assert!(!parse_workday(sun, None));

        // Friday is always skipped even when not a holiday
        let normal_fri =
            json!({"date": "2026-12-25", "is_holiday": false, "is_adjusted_workday": false});
        assert!(!parse_workday(fri, Some(&normal_fri)));

        // Weekday that is a national holiday -> NOT workday
        let holiday =
            json!({"date": "2026-12-21", "is_holiday": true, "is_adjusted_workday": false});
        assert!(!parse_workday(mon, Some(&holiday)));

        // Weekend that is an adjusted workday (调休补班) -> workday
        let adjusted =
            json!({"date": "2026-12-20", "is_holiday": false, "is_adjusted_workday": true});
        assert!(parse_workday(sun, Some(&adjusted)));

        // Regular weekday with calendar data
        let normal =
            json!({"date": "2026-12-21", "is_holiday": false, "is_adjusted_workday": false});
        assert!(parse_workday(mon, Some(&normal)));
    }

    #[test]
    fn finds_xiaomi_camera_power_switch_and_ignores_other_switches() {
        let states = vec![
            json!({"entity_id": "switch.zhimi_cn_53735372_m1_on_p_2_1", "state": "off", "attributes": {"friendly_name": "空气净化器 开关"}}),
            json!({"entity_id": "switch.chuangmi_cn_61439945_m1_on_p_2_1", "state": "unavailable", "attributes": {"friendly_name": "彩灯  开关 开关"}}),
            json!({"entity_id": "switch.chuangmi_cn_1075574260_039c01_cruise_switch_p_11_1", "state": "off", "attributes": {"friendly_name": "小米智能摄像机2 云台版 巡航功能开关"}}),
            json!({"entity_id": "switch.chuangmi_cn_1075574260_039c01_motion_detection_p_5_1", "state": "off", "attributes": {"friendly_name": "小米智能摄像机2 云台版 移动侦测"}}),
            json!({"entity_id": "switch.chuangmi_cn_1075574260_039c01_on_p_2_1", "state": "off", "attributes": {"friendly_name": "小米智能摄像机2 云台版  摄像机控制 开关"}}),
        ];

        let found = find_camera_switch(&states, "", "").unwrap();
        assert_eq!(
            found["entity_id"].as_str(),
            Some("switch.chuangmi_cn_1075574260_039c01_on_p_2_1")
        );
        assert_eq!(camera_power(found), CameraPower::Off);

        // Explicit entity override
        let explicit =
            find_camera_switch(&states, "switch.zhimi_cn_53735372_m1_on_p_2_1", "").unwrap();
        assert_eq!(
            explicit["entity_id"].as_str(),
            Some("switch.zhimi_cn_53735372_m1_on_p_2_1")
        );

        assert_eq!(camera_power(&json!({"state": "on"})), CameraPower::On);
        assert_eq!(camera_power(&json!({"state": "off"})), CameraPower::Off);
        assert_eq!(
            camera_power(&json!({"state": "unavailable"})),
            CameraPower::Off
        );
        assert_eq!(
            camera_power(&json!({"state": "unknown"})),
            CameraPower::Unknown
        );
    }
}
