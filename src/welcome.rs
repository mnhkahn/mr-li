//! 欢迎回家：跟随 HA 人员实体，到家时播报预生成的克隆音色欢迎语。
use crate::config::Config;
use crate::{home_assistant, music, speech};
use chrono::{DateTime, FixedOffset, Timelike};
use std::{
    collections::HashMap,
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

fn target_entity() -> String {
    music::local_setting("MR_LI_WELCOME_ENTITY", "person.jia_ting_guan_li_yuan")
}

pub async fn maintain(cfg: Arc<Config>) {
    let entity = target_entity();
    if entity.trim().is_empty() {
        return;
    }
    let Some(ha) = cfg.home_assistant.clone() else {
        tracing::info!("未配置 HA，欢迎回家功能不启用");
        return;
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
            match speech::speak(cfg, speech::WELCOME_HOME, None).await {
                Ok(_) => tracing::info!("已播报欢迎回家"),
                Err(error) => tracing::warn!(%error, "欢迎回家播报失败"),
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
}
