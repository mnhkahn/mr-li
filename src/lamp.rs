use crate::{config::Config, home_assistant::Settings, inbox, music, news::beijing_now};
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, FixedOffset, NaiveDate, Timelike};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{path::Path, time::Duration};

const OFF: &str = "off";
const ON: &str = "on";
const MUSIC: &str = "音乐律动";
const READING: &str = "阅读";

struct Lamp<'a> {
    id: &'a str,
    current: &'a str,
    effects: &'a [Value],
}

fn canonical(effect: &str) -> &str {
    match effect {
        "阅读模式" | "阅读灯" | "阅读灯模式" | "Reading" | "reading" => READING,
        "音乐律动模式" | "Music" | "music" => MUSIC,
        other => other,
    }
}

impl<'a> Lamp<'a> {
    fn locate(states: &'a [Value], configured: &str) -> Result<Self> {
        let mut matches = states.iter().filter(|state| {
            let id = state["entity_id"].as_str().unwrap_or_default();
            if !id.starts_with("light.") {
                return false;
            }
            if !configured.is_empty() {
                return id == configured;
            }
            let attrs = &state["attributes"];
            let name = attrs["friendly_name"].as_str().unwrap_or_default();
            let modes = attrs["effect_list"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(canonical)
                .collect::<Vec<_>>();
            (name.contains("台灯") || id.contains("desk_lamp"))
                && modes.contains(&READING)
                && modes.contains(&MUSIC)
        });
        let state = matches
            .next()
            .context("HA 尚未发现台灯，请检查设备注册或 MR_LI_DESK_LAMP_ENTITY")?;
        ensure!(
            matches.next().is_none(),
            "HA 中有多个台灯，请指定 MR_LI_DESK_LAMP_ENTITY"
        );
        let attrs = &state["attributes"];
        let current = match state["state"].as_str() {
            Some("off") => OFF,
            Some("on") => attrs["effect"].as_str().map(canonical).unwrap_or(ON),
            _ => anyhow::bail!("HA 台灯当前不可用"),
        };
        Ok(Self {
            id: state["entity_id"].as_str().unwrap(),
            current,
            effects: attrs["effect_list"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default(),
        })
    }

    fn command(&self, target: &str) -> Result<Value> {
        let service = if target == OFF {
            "light.turn_off"
        } else {
            "light.turn_on"
        };
        let data = if matches!(target, OFF | ON) {
            json!({})
        } else {
            let effect = self
                .effects
                .iter()
                .filter_map(Value::as_str)
                .find(|name| canonical(name) == target)
                .context("HA 台灯未提供所需灯效")?;
            json!({"effect":effect})
        };
        Ok(json!({"entity_id":self.id,"command":service,"data":data}))
    }
}

// Save an outstanding change before calling HA. A restart or a lost
// service reply can then be reconciled against the actual mode on the next poll.
#[derive(Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct State {
    evening: Option<String>,
    pending: Option<String>,
    before_music: Option<String>,
    #[serde(default)]
    music_applied: bool,
}

impl State {
    fn update(&mut self, now: DateTime<FixedOffset>, quiet: bool, entering_quiet: bool) {
        let date = now.date_naive();
        if date >= NaiveDate::from_ymd_opt(2026, 11, 30).unwrap() && now.hour() >= 22 {
            let day = date.to_string();
            if self.evening.as_ref() != Some(&day) {
                self.evening = Some(day);
                if !quiet {
                    self.pending = Some(READING.into());
                }
            }
        }
        if quiet {
            self.before_music = None;
            self.music_applied = false;
            if entering_quiet || self.pending.is_some() {
                self.pending = Some(OFF.into());
            }
        }
    }

    fn target(&mut self, current: &str, quiet: bool, playing: Option<bool>) -> Option<String> {
        if quiet {
            return Some(OFF.into());
        }
        if playing == Some(true) {
            // An external light command during this track takes precedence.
            if self.music_applied && current != MUSIC {
                return self.pending.clone();
            }
            let previous = self
                .pending
                .take()
                .or_else(|| self.before_music.clone())
                .unwrap_or_else(|| current.to_owned());
            self.before_music = Some(previous);
            return Some(MUSIC.into());
        }
        if playing.is_none() && self.before_music.is_some() {
            return None;
        }
        if playing == Some(false) {
            if let Some(previous) = self.before_music.take()
                && current == MUSIC
            {
                self.pending.get_or_insert(previous);
            }
            self.music_applied = false;
        }
        self.pending.clone()
    }

    fn load(path: &Path) -> Result<Self> {
        match std::fs::read(path) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }

    fn save_if_changed(&self, path: &Path, saved: &mut Self) -> Result<()> {
        if self != saved {
            let temp = path.with_extension("tmp");
            std::fs::write(&temp, serde_json::to_vec(self)?)?;
            std::fs::rename(temp, path)?;
            *saved = self.clone();
        }
        Ok(())
    }
}

async fn run(cfg: &Config, ha: &Settings) -> Result<()> {
    let path = cfg.data_dir.join("desk-lamp.json");
    let mut state = State::load(&path)?;
    let mut saved = state.clone();
    let mut was_quiet = false;
    let mut last_error = None;
    loop {
        let playing = if inbox::focus(cfg).allows_speech() {
            music::is_playing(&cfg.music_media_dir, &cfg.data_dir)
                .await
                .ok()
        } else {
            None
        };
        let quiet = !inbox::focus(cfg).allows_speech();
        state.update(beijing_now(), quiet, quiet && !was_quiet);
        was_quiet = quiet;
        state.save_if_changed(&path, &mut saved)?;
        if quiet || playing == Some(true) || state.pending.is_some() || state.before_music.is_some()
        {
            let result: Result<()> = async {
                let states = ha.states().await?;
                let lamp = Lamp::locate(&states, &cfg.desk_lamp_entity)?;
                let current = lamp.current;
                let target = state.target(current, quiet, playing);
                state.save_if_changed(&path, &mut saved)?;
                if let Some(mode) = target {
                    if mode != current {
                        if mode != OFF && !inbox::focus(cfg).allows_speech() {
                            return Ok(());
                        }
                        ha.run("ha_control", lamp.command(&mode)?).await?;
                        tracing::info!(mode, "HA 已接受台灯控制");
                    }
                    if mode == MUSIC && playing == Some(true) && !quiet {
                        state.music_applied = true;
                    }
                    state.pending = None;
                    state.save_if_changed(&path, &mut saved)?;
                }
                Ok(())
            }
            .await;
            let error = result.err().map(|e| e.to_string());
            if error != last_error
                && let Some(message) = &error
            {
                tracing::warn!(%message, "ESP32 台灯联动失败，将重试");
            }
            last_error = error;
        }
        tokio::time::sleep(Duration::from_secs(4)).await;
    }
}

pub async fn status(cfg: &Config) -> Result<String> {
    let ha = cfg
        .home_assistant
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("未配置 Home Assistant"))?;
    let states = ha.states().await?;
    let lamp = Lamp::locate(&states, &cfg.desk_lamp_entity)?;
    if lamp.current == OFF {
        Ok("台灯当前是关闭状态。".to_string())
    } else if lamp.current == ON {
        Ok("台灯当前已打开。".to_string())
    } else {
        Ok(format!("台灯当前已打开，模式是{}。", lamp.current))
    }
}

pub async fn set_mode(cfg: &Config, target: &str) -> Result<String> {
    let ha = cfg
        .home_assistant
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("未配置 Home Assistant"))?;
    let states = ha.states().await?;
    let lamp = Lamp::locate(&states, &cfg.desk_lamp_entity)?;
    let normalized = canonical(target);
    let matched = lamp
        .effects
        .iter()
        .filter_map(Value::as_str)
        .find(|name| canonical(name) == normalized || name.contains(target))
        .ok_or_else(|| anyhow::anyhow!("台灯不支持「{target}」模式"))?;
    ha.run(
        "ha_control",
        json!({"entity_id": lamp.id, "command": "light.turn_on", "data": {"effect": matched}}),
    )
    .await?;
    Ok(format!("台灯已切换到{matched}模式。"))
}

pub async fn toggle(cfg: &Config, on: bool) -> Result<String> {
    let ha = cfg
        .home_assistant
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("未配置 Home Assistant"))?;
    let states = ha.states().await?;
    let lamp = Lamp::locate(&states, &cfg.desk_lamp_entity)?;
    let command = if on { "light.turn_on" } else { "light.turn_off" };
    ha.run(
        "ha_control",
        json!({"entity_id": lamp.id, "command": command}),
    )
    .await?;
    Ok(if on {
        "台灯已打开。".to_string()
    } else {
        "台灯已关闭。".to_string()
    })
}

pub async fn maintain(cfg: &Config) {
    let Some(ha) = &cfg.home_assistant else {
        return std::future::pending().await;
    };
    loop {
        if let Err(error) = run(cfg, ha).await {
            tracing::warn!(%error, "ESP32 台灯联动未就绪");
        }
        tokio::time::sleep(Duration::from_secs(30)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tick(
        state: &mut State,
        time: &str,
        quiet: bool,
        playing: bool,
        current: &str,
    ) -> Option<String> {
        let now = DateTime::parse_from_rfc3339(time).unwrap();
        state.update(now, quiet, quiet);
        let target = state.target(current, quiet, Some(playing));
        if target.as_deref() == Some(MUSIC) && playing && !quiet {
            state.music_applied = true;
        }
        state.pending = None;
        target
    }

    #[test]
    fn registered_lamp_uses_advertised_effects_and_respects_explicit_selection() -> Result<()> {
        let state = json!({"entity_id":"light.desk","state":"on","attributes":{
            "friendly_name":"台灯","effect":"reading","effect_list":["reading","music","暖色呼吸"]}});
        let states = [
            state.clone(),
            json!({"entity_id":"light.other", "state":"off"}),
        ];
        let lamp = Lamp::locate(&states, "")?;
        assert_eq!(lamp.current, READING);
        assert_eq!(
            lamp.command(MUSIC)?,
            json!({"entity_id":"light.desk","command":"light.turn_on","data":{"effect":"music"}})
        );
        assert_eq!(lamp.command(OFF)?["command"], "light.turn_off");
        assert!(lamp.command("未知").is_err());
        assert!(Lamp::locate(&[state.clone(), state], "").is_err());
        assert_eq!(Lamp::locate(&states, "light.other")?.id, "light.other");
        Ok(())
    }

    #[test]
    fn reading_starts_on_requested_evening_once_per_day() {
        let mut s = State::default();
        for time in ["2026-11-29T22:00:00+08:00", "2026-11-30T21:59:59+08:00"] {
            assert_eq!(tick(&mut s, time, false, false, OFF), None);
        }
        assert_eq!(
            tick(&mut s, "2026-11-30T22:00:00+08:00", false, false, OFF),
            Some(READING.into())
        );
        assert_eq!(
            tick(&mut s, "2026-11-30T22:05:00+08:00", false, false, OFF),
            None
        );
        assert_eq!(
            tick(&mut s, "2026-12-01T22:00:00+08:00", false, false, OFF),
            Some(READING.into())
        );
    }

    #[test]
    fn music_restores_previous_mode_and_picks_up_reading_schedule() {
        let mut s = State::default();
        let t = "2026-11-30T21:00:00+08:00";
        assert_eq!(tick(&mut s, t, false, true, "夜灯"), Some(MUSIC.into()));
        assert_eq!(tick(&mut s, t, false, false, MUSIC), Some("夜灯".into()));
        assert_eq!(tick(&mut s, t, false, true, "夜灯"), Some(MUSIC.into()));
        let night = "2026-11-30T22:00:00+08:00";
        assert_eq!(tick(&mut s, night, false, true, MUSIC), Some(MUSIC.into()));
        let mut resumed = serde_json::from_slice(&serde_json::to_vec(&s).unwrap()).unwrap();
        assert_eq!(
            tick(&mut resumed, night, false, false, MUSIC),
            Some(READING.into())
        );
        assert_eq!(tick(&mut s, night, true, true, MUSIC), Some(OFF.into()));
        assert_eq!(tick(&mut s, night, false, false, OFF), None);
    }

    #[test]
    fn manual_ha_command_during_music_survives_poll_and_pause() {
        let mut state = State::default();
        let t = "2026-11-30T20:00:00+08:00";
        assert_eq!(tick(&mut state, t, false, true, OFF), Some(MUSIC.into()));
        assert_eq!(tick(&mut state, t, false, true, READING), None);
        assert_eq!(tick(&mut state, t, false, false, READING), None);
        assert_eq!(
            tick(&mut state, t, false, true, READING),
            Some(MUSIC.into())
        );
        assert_eq!(tick(&mut state, t, false, false, OFF), None);
    }

    #[test]
    fn quiet_at_ten_skips_reading_even_if_music_is_playing() {
        let mut s = State::default();
        let night = "2026-11-30T22:00:00+08:00";
        assert_eq!(tick(&mut s, night, true, true, "夜灯"), Some(OFF.into()));
        assert_eq!(tick(&mut s, night, false, false, OFF), None);
    }
}
