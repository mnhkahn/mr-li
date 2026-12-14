//! 欢迎回家：跟随 HA 人员实体，到家时播报预生成的克隆音色欢迎语。
use crate::config::Config;
use crate::{home_assistant, music, speech};
use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

// GPS 在小区边缘会抖动，离开不足 10 分钟不算真正出门。
const AWAY_THRESHOLD: Duration = Duration::from_secs(600);
// 同一人 30 分钟内只欢迎一次，避免往返取快递时反复播报。
const PERSON_COOLDOWN: Duration = Duration::from_secs(1800);
// 两部手机同时到家时只播一次。
const GLOBAL_COOLDOWN: Duration = Duration::from_secs(300);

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
        if *state == "home" && previous != "home" {
            if !self.should_announce(now) {
                tracing::info!("检测到回家，但未满足播报条件，跳过欢迎");
                return;
            }
            self.announced_at = Some(now);
            self.any_announced_at = Some(now);
            match speech::speak(cfg, speech::WELCOME_HOME, None).await {
                Ok(_) => tracing::info!("已播报欢迎回家"),
                Err(error) => tracing::warn!(%error, "欢迎回家播报失败"),
            }
        } else if *state != "home" && previous == "home" {
            self.left_at = Some(now);
        }
    }

    fn should_announce(&self, now: Instant) -> bool {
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
        // 从未出门记录（例如服务重启后）也可以欢迎。
        assert!(watcher.should_announce(now));
        watcher.announced_at = Some(now);
        assert!(!watcher.should_announce(now));
        watcher.announced_at = Some(now - (PERSON_COOLDOWN - Duration::from_secs(1)));
        assert!(!watcher.should_announce(now));
        watcher.announced_at = Some(now - PERSON_COOLDOWN);
        // 出门时间太短不欢迎。
        watcher.left_at = Some(now - (AWAY_THRESHOLD - Duration::from_secs(1)));
        assert!(!watcher.should_announce(now));
        watcher.left_at = Some(now - AWAY_THRESHOLD);
        assert!(watcher.should_announce(now));
    }
}
