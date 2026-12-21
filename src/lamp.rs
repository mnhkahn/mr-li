use crate::{config::Config, home_assistant::Settings, music};
use anyhow::{Context, Result, ensure};
use chrono::DateTime;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    path::Path,
    sync::{
        Mutex as StdMutex, OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::sync::{Mutex, Notify};

const OFF: &str = "off";
const ON: &str = "on";
const MUSIC: &str = "音乐律动";
const READING: &str = "阅读";
const IDLE_POLL_TICKS: u8 = 3;
const REBOOT_TIMESTAMP_WINDOW_SECS: i64 = 15;

struct Lamp<'a> {
    id: &'a str,
    current: &'a str,
    effects: &'a [Value],
    last_changed: Option<&'a str>,
    reboot_marker: Option<&'a str>,
}

enum LampLookup<'a> {
    Available(Lamp<'a>),
    Unavailable,
}

fn canonical(effect: &str) -> &str {
    match effect {
        "阅读模式" | "阅读灯" | "阅读灯模式" | "Reading" | "reading" => READING,
        "音乐律动模式" | "Music" | "music" => MUSIC,
        other => other,
    }
}

fn find_reboot_marker<'a>(states: &'a [Value], lamp_id: &str) -> Option<&'a str> {
    let suffix = lamp_id.strip_prefix("light.").unwrap_or_default();
    states
        .iter()
        .find(|state| {
            let id = state["entity_id"].as_str().unwrap_or_default();
            if !id.starts_with("sensor.") {
                return false;
            }
            if !suffix.is_empty() && id == format!("sensor.{suffix}_ip_di_zhi") {
                return true;
            }
            let name = state["attributes"]["friendly_name"]
                .as_str()
                .unwrap_or_default();
            (name.contains("台灯") || id.contains("desk_lamp") || id.contains("tai_deng"))
                && (name.contains("IP") || id.ends_with("_ip") || id.ends_with("_ip_di_zhi"))
        })
        .and_then(|state| state["last_changed"].as_str())
}

fn timestamps_close(a: Option<&str>, b: Option<&str>) -> bool {
    let (Some(a), Some(b)) = (a, b) else {
        return false;
    };
    let (Ok(ta), Ok(tb)) = (
        DateTime::parse_from_rfc3339(a),
        DateTime::parse_from_rfc3339(b),
    ) else {
        return false;
    };
    (ta - tb).num_seconds().abs() <= REBOOT_TIMESTAMP_WINDOW_SECS
}

impl<'a> Lamp<'a> {
    fn lookup(states: &'a [Value], configured: &str) -> Result<LampLookup<'a>> {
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
        let id = state["entity_id"].as_str().unwrap();
        let attrs = &state["attributes"];
        let current = match state["state"].as_str() {
            Some("off") => OFF,
            Some("on") => attrs["effect"].as_str().map(canonical).unwrap_or(ON),
            Some("unavailable" | "unknown") => return Ok(LampLookup::Unavailable),
            _ => anyhow::bail!("HA 台灯当前不可用"),
        };
        Ok(LampLookup::Available(Self {
            id,
            current,
            effects: attrs["effect_list"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default(),
            last_changed: state["last_changed"].as_str(),
            reboot_marker: find_reboot_marker(states, id),
        }))
    }

    fn locate(states: &'a [Value], configured: &str) -> Result<Self> {
        match Self::lookup(states, configured)? {
            LampLookup::Available(lamp) => Ok(lamp),
            LampLookup::Unavailable => anyhow::bail!("HA 台灯当前不可用"),
        }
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

#[derive(Default, Clone)]
struct ManualUpdate {
    epoch: u64,
    mode: Option<String>,
}

static VOICE_ACTIVE_COUNT: AtomicUsize = AtomicUsize::new(0);
static VOICE_NOTIFY: OnceLock<Notify> = OnceLock::new();
static CONTROL_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
static MANUAL_STATE: OnceLock<StdMutex<ManualUpdate>> = OnceLock::new();

fn voice_notify() -> &'static Notify {
    VOICE_NOTIFY.get_or_init(Notify::new)
}

fn control_lock() -> &'static Mutex<()> {
    CONTROL_LOCK.get_or_init(|| Mutex::new(()))
}

fn manual_state() -> &'static StdMutex<ManualUpdate> {
    MANUAL_STATE.get_or_init(|| StdMutex::new(ManualUpdate::default()))
}

fn is_voice_active() -> bool {
    VOICE_ACTIVE_COUNT.load(Ordering::SeqCst) > 0
}

fn snapshot_manual() -> ManualUpdate {
    manual_state()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

fn record_manual(mode: Option<String>) {
    let mut guard = manual_state().lock().unwrap_or_else(|e| e.into_inner());
    guard.epoch = guard.epoch.wrapping_add(1);
    guard.mode = mode;
    voice_notify().notify_one();
}

/// Notify the lamp controller when another in-process HA tool directly controls a light.
pub fn notify_external_command(entity_id: &str, command: &str) {
    if !entity_id.starts_with("light.") {
        return;
    }
    let mode = match command {
        "light.turn_off" => Some(OFF.to_owned()),
        "light.turn_on" => Some(ON.to_owned()),
        _ => None,
    };
    record_manual(mode);
}

/// RAII guard marking that ESP32 is in wake (blue LED) or recording (green LED) state.
/// While at least one guard is alive, the desk lamp switches to 音乐律动 (mode 5) and
/// restores the previous mode once all guards are dropped.
pub struct VoiceGuard;

pub fn enter_voice() -> VoiceGuard {
    if VOICE_ACTIVE_COUNT.fetch_add(1, Ordering::SeqCst) == 0 {
        voice_notify().notify_one();
    }
    VoiceGuard
}

impl Drop for VoiceGuard {
    fn drop(&mut self) {
        if VOICE_ACTIVE_COUNT.fetch_sub(1, Ordering::SeqCst) == 1 {
            voice_notify().notify_one();
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Decision {
    mode: String,
    /// Send the command even if HA currently reports `current == mode`.
    /// Required when leaving a short voice overlay before ESP32's 1s MQTT
    /// state report catches up in Home Assistant.
    force: bool,
    /// True when restoring the lamp after an unexpected ESP32 reboot.
    reboot_recovery: bool,
}

// Layered state machine (priority: voice > music > base).
// Persisted to disk so restarts and lost replies reconcile cleanly on the next poll.
#[derive(Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct State {
    /// Desired resting mode of the lamp ("off", "on", "阅读", "白灯", ...).
    /// Overlays (voice wake, music playback) temporarily override the lamp
    /// and restore back to `base` when they finish.
    #[serde(default)]
    base: Option<String>,
    /// True when `base` needs to be applied/retried against HA
    /// (e.g. after a failed restore).
    #[serde(default)]
    pending_base: bool,
    /// Music playback overlay is active.
    #[serde(default)]
    music_active: bool,
    /// MUSIC command has been sent for the current music session.
    #[serde(default)]
    music_applied: bool,
    /// User manually changed the lamp during the current music session;
    /// yield the music overlay until playback stops.
    #[serde(default)]
    music_overridden: bool,
    /// Voice wake overlay is active.
    #[serde(default)]
    voice_active: bool,
    /// MUSIC command was sent for the current voice session and must be
    /// actively restored when voice ends.
    #[serde(default)]
    voice_applied: bool,
    /// Last observed `last_changed` of the sibling IP sensor (updates on ESP32 MQTT reconnect).
    #[serde(default)]
    last_reboot_marker: Option<String>,
    /// True if HA reported the lamp unavailable/unknown on a previous poll.
    #[serde(default)]
    saw_unavailable: bool,
}

impl State {
    fn needs_fast_poll(&self) -> bool {
        self.pending_base
            || self.music_active
            || self.voice_active
            || self.voice_applied
            || self.saw_unavailable
    }

    fn apply_manual(&mut self, mode: Option<&str>) {
        if let Some(mode) = mode {
            self.base = Some(mode.to_owned());
        }
        self.pending_base = false;
        self.saw_unavailable = false;
        // A manual command supersedes any pending voice restore.
        self.voice_applied = false;
        if self.music_active {
            self.music_overridden = true;
        }
    }

    fn note_unavailable(&mut self) {
        self.saw_unavailable = true;
    }

    fn reconcile(
        &mut self,
        current: &str,
        lamp_last_changed: Option<&str>,
        reboot_marker: Option<&str>,
        playing: Option<bool>,
        voice_now: bool,
    ) -> Option<Decision> {
        let marker_changed = matches!(
            (self.last_reboot_marker.as_deref(), reboot_marker),
            (Some(prev), Some(curr)) if prev != curr
        );
        if let Some(marker) = reboot_marker {
            self.last_reboot_marker = Some(marker.to_owned());
        }
        let reboot_near_lamp_change =
            marker_changed && timestamps_close(reboot_marker, lamp_last_changed);
        let is_reboot_to_off = current == OFF
            && (self.saw_unavailable || reboot_near_lamp_change)
            && self.base.as_deref().is_some_and(|m| m != OFF);
        self.saw_unavailable = false;

        // Layer 2 (highest): Voice wake overlay (temporarily switches to 音乐律动).
        if voice_now {
            if !self.voice_active {
                if !self.music_active {
                    if !self.pending_base && !is_reboot_to_off {
                        self.base = Some(current.to_owned());
                    }
                } else if self.music_applied && !self.music_overridden && current != MUSIC {
                    self.music_overridden = true;
                    self.base = Some(current.to_owned());
                } else if self.music_overridden && !self.pending_base && !is_reboot_to_off {
                    self.base = Some(current.to_owned());
                }
                self.voice_active = true;
            }
            return Some(Decision {
                mode: MUSIC.into(),
                force: false,
                reboot_recovery: false,
            });
        }

        // Track whether we are exiting an overlay on this tick.
        let mut exiting_voice = false;
        let mut force_restore = false;
        if self.voice_active {
            exiting_voice = true;
            force_restore = self.voice_applied;
            self.voice_active = false;
            self.voice_applied = false;
        }

        // Layer 1: Music playback overlay.
        let mut exiting_music = false;
        match playing {
            Some(true) => {
                if !self.music_active {
                    if !exiting_voice && !self.pending_base && !is_reboot_to_off {
                        self.base = Some(current.to_owned());
                    }
                    self.music_active = true;
                    self.music_applied = false;
                    self.music_overridden = false;
                } else if !exiting_voice {
                    if self.music_applied && !self.music_overridden && current != MUSIC {
                        self.music_overridden = true;
                        self.base = Some(current.to_owned());
                    } else if self.music_overridden && !self.pending_base && !is_reboot_to_off {
                        self.base = Some(current.to_owned());
                    }
                }
            }
            Some(false) => {
                if self.music_active {
                    let was_overridden = self.music_overridden;
                    let was_applied = self.music_applied;
                    self.music_active = false;
                    self.music_applied = false;
                    self.music_overridden = false;
                    if was_overridden || (!exiting_voice && was_applied && current != MUSIC) {
                        if !exiting_voice && !self.pending_base && !is_reboot_to_off {
                            self.base = Some(current.to_owned());
                        }
                    } else {
                        exiting_music = true;
                    }
                }
            }
            None => {
                if self.music_active && !exiting_voice {
                    // Music status temporarily unreadable; do not disturb the lamp.
                    return None;
                }
            }
        }

        // If music overlay is active and not overridden, target MUSIC.
        if self.music_active && !self.music_overridden {
            return Some(Decision {
                mode: MUSIC.into(),
                force: false,
                reboot_recovery: false,
            });
        }

        // Layer 0: Base resting state.
        if is_reboot_to_off {
            let mode = self.base.clone()?;
            return Some(Decision {
                mode,
                force: false,
                reboot_recovery: true,
            });
        }

        if exiting_voice || exiting_music || self.pending_base {
            let mode = self.base.clone()?;
            // Only force-send when exiting voice to a non-MUSIC mode (to beat 1s MQTT lag).
            let force = force_restore && mode != MUSIC;
            return Some(Decision {
                mode,
                force,
                reboot_recovery: false,
            });
        }

        // Pure resting state: adopt any external/manual change from HA.
        self.base = Some(current.to_owned());
        None
    }

    fn commit_decision(
        &mut self,
        decision: &Decision,
        sent_command: bool,
        playing: Option<bool>,
        voice_now: bool,
    ) {
        if voice_now && decision.mode == MUSIC && sent_command {
            self.voice_applied = true;
        }
        if !voice_now
            && playing == Some(true)
            && self.music_active
            && !self.music_overridden
            && decision.mode == MUSIC
        {
            self.music_applied = true;
        }
        if !voice_now && (!self.music_active || self.music_overridden) {
            self.pending_base = false;
        }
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
    let mut last_error = None;
    let mut seen_manual_epoch = snapshot_manual().epoch;
    let mut idle_ticks: u8 = IDLE_POLL_TICKS;
    loop {
        let voice_active = is_voice_active();
        let playing = if !voice_active {
            music::is_playing(&cfg.music_media_dir, &cfg.data_dir)
                .await
                .ok()
        } else {
            None
        };

        let manual_changed = snapshot_manual().epoch != seen_manual_epoch;
        let should_poll = voice_active
            || playing == Some(true)
            || manual_changed
            || state.needs_fast_poll()
            || idle_ticks >= IDLE_POLL_TICKS;

        if should_poll {
            idle_ticks = 0;
            let result: Result<()> = async {
                let _lock = control_lock().lock().await;
                let manual = snapshot_manual();
                if manual.epoch != seen_manual_epoch {
                    seen_manual_epoch = manual.epoch;
                    if !voice_active {
                        state.apply_manual(manual.mode.as_deref());
                    }
                }
                let states = ha.states().await?;
                let lamp = match Lamp::lookup(&states, &cfg.desk_lamp_entity)? {
                    LampLookup::Available(lamp) => lamp,
                    LampLookup::Unavailable => {
                        state.note_unavailable();
                        state.save_if_changed(&path, &mut saved)?;
                        anyhow::bail!("HA 台灯当前不可用");
                    }
                };
                let current = lamp.current;
                let decision = state.reconcile(
                    current,
                    lamp.last_changed,
                    lamp.reboot_marker,
                    playing,
                    voice_active,
                );
                state.save_if_changed(&path, &mut saved)?;
                if let Some(decision) = decision {
                    let needs_send = decision.force || decision.mode != current;
                    if needs_send {
                        if let Err(err) = ha.run("ha_control", lamp.command(&decision.mode)?).await
                        {
                            // Retry restoring base on the next poll if HA failed.
                            if !voice_active && (!state.music_active || state.music_overridden) {
                                state.pending_base = true;
                                let _ = state.save_if_changed(&path, &mut saved);
                            }
                            return Err(err);
                        }
                        if decision.reboot_recovery {
                            tracing::warn!(
                                mode = %decision.mode,
                                "检测到 ESP32 台灯异常重启，已自动恢复重启前灯效"
                            );
                        } else {
                            tracing::info!(
                                mode = %decision.mode,
                                voice_active,
                                force = decision.force,
                                "HA 已接受台灯控制"
                            );
                        }
                    }
                    state.commit_decision(&decision, needs_send, playing, voice_active);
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
        } else {
            idle_ticks = idle_ticks.saturating_add(1);
        }

        let notified = voice_notify().notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if is_voice_active() != voice_active || snapshot_manual().epoch != seen_manual_epoch {
            continue;
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(4)) => {}
            _ = notified => {}
        }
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
    let _lock = control_lock().lock().await;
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
    record_manual(Some(canonical(matched).to_owned()));
    Ok(format!("台灯已切换到{matched}模式。"))
}

pub async fn toggle(cfg: &Config, on: bool) -> Result<String> {
    let ha = cfg
        .home_assistant
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("未配置 Home Assistant"))?;
    let _lock = control_lock().lock().await;
    let states = ha.states().await?;
    let lamp = Lamp::locate(&states, &cfg.desk_lamp_entity)?;
    let command = if on {
        "light.turn_on"
    } else {
        "light.turn_off"
    };
    let result = ha
        .run(
            "ha_control",
            json!({"entity_id": lamp.id, "command": command}),
        )
        .await?;
    let mode = if !on {
        OFF.to_owned()
    } else {
        result["observed_state"]["attributes"]["effect"]
            .as_str()
            .map(|e| canonical(e).to_owned())
            .unwrap_or_else(|| ON.to_owned())
    };
    record_manual(Some(mode));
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

    fn tick_full(
        state: &mut State,
        playing: Option<bool>,
        voice_active: bool,
        current: &str,
        lamp_last_changed: Option<&str>,
        reboot_marker: Option<&str>,
    ) -> Option<Decision> {
        let decision = state.reconcile(
            current,
            lamp_last_changed,
            reboot_marker,
            playing,
            voice_active,
        );
        if let Some(ref d) = decision {
            let sent = d.force || d.mode != current;
            state.commit_decision(d, sent, playing, voice_active);
        }
        decision
    }

    fn tick_voice(
        state: &mut State,
        playing: bool,
        voice_active: bool,
        current: &str,
    ) -> Option<String> {
        tick_full(state, Some(playing), voice_active, current, None, None).map(|d| d.mode)
    }

    fn tick(state: &mut State, playing: bool, current: &str) -> Option<String> {
        tick_voice(state, playing, false, current)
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
    fn music_restores_previous_mode_and_persists_state() {
        let mut s = State::default();
        assert_eq!(tick(&mut s, true, "夜灯"), Some(MUSIC.into()));
        assert_eq!(tick(&mut s, false, MUSIC), Some("夜灯".into()));
        assert_eq!(tick(&mut s, true, "夜灯"), Some(MUSIC.into()));
        let mut resumed: State = serde_json::from_slice(&serde_json::to_vec(&s).unwrap()).unwrap();
        assert_eq!(tick(&mut resumed, false, MUSIC), Some("夜灯".into()));
    }

    #[test]
    fn manual_ha_command_during_music_survives_poll_and_pause() {
        let mut state = State::default();
        assert_eq!(tick(&mut state, true, OFF), Some(MUSIC.into()));
        assert_eq!(tick(&mut state, true, READING), None);
        assert_eq!(tick(&mut state, false, READING), None);
        assert_eq!(tick(&mut state, true, READING), Some(MUSIC.into()));
        assert_eq!(tick(&mut state, false, OFF), None);
    }

    #[test]
    fn voice_wake_switches_to_music_mode_and_restores_previous_state() {
        let mut s = State::default();
        // Off -> wake -> mode 5 (音乐律动) -> end -> off
        assert_eq!(tick_voice(&mut s, false, true, OFF), Some(MUSIC.into()));
        assert_eq!(tick_voice(&mut s, false, true, MUSIC), Some(MUSIC.into()));
        assert_eq!(tick_voice(&mut s, false, false, MUSIC), Some(OFF.into()));
        assert_eq!(tick_voice(&mut s, false, false, OFF), None);

        // Night light -> wake -> end -> night light
        assert_eq!(tick_voice(&mut s, false, true, "夜灯"), Some(MUSIC.into()));
        assert_eq!(tick_voice(&mut s, false, false, MUSIC), Some("夜灯".into()));
    }

    #[test]
    fn short_voice_wake_still_force_restores_even_with_stale_ha_state() {
        let mut s = State::default();
        // Lamp was OFF; voice wakes and commands MUSIC.
        let d1 = tick_full(&mut s, Some(false), true, OFF, None, None).unwrap();
        assert_eq!(d1.mode, MUSIC);
        // Voice ends within <1s before ESP32 MQTT state arrives, so HA still reports OFF.
        let d2 = tick_full(&mut s, Some(false), false, OFF, None, None).unwrap();
        assert_eq!(d2.mode, OFF);
        assert!(d2.force, "must force-send OFF to cancel in-flight MUSIC");

        // Same test when lamp was READING before wake.
        let d3 = tick_full(&mut s, Some(false), true, READING, None, None).unwrap();
        assert_eq!(d3.mode, MUSIC);
        let d4 = tick_full(&mut s, Some(false), false, READING, None, None).unwrap();
        assert_eq!(d4.mode, READING);
        assert!(
            d4.force,
            "must force-send READING to cancel in-flight MUSIC"
        );
    }

    #[test]
    fn voice_wake_interoperates_with_music_and_manual_override() {
        let mut s = State::default();
        // Music playing (base = "夜灯") -> wake -> end -> stays MUSIC -> music stops -> "夜灯"
        assert_eq!(tick(&mut s, true, "夜灯"), Some(MUSIC.into()));
        assert_eq!(tick_voice(&mut s, true, true, MUSIC), Some(MUSIC.into()));
        assert_eq!(tick_voice(&mut s, true, false, MUSIC), Some(MUSIC.into()));
        assert_eq!(tick(&mut s, false, MUSIC), Some("夜灯".into()));

        // Music playing + manual override to READING -> wake -> MUSIC -> end -> restores READING
        assert_eq!(tick(&mut s, true, OFF), Some(MUSIC.into()));
        assert_eq!(tick(&mut s, true, READING), None);
        assert_eq!(tick_voice(&mut s, true, true, READING), Some(MUSIC.into()));
        assert_eq!(
            tick_voice(&mut s, true, false, MUSIC),
            Some(READING.into())
        );
        assert_eq!(tick(&mut s, true, READING), None);
    }

    #[test]
    fn esp32_reboot_restores_previous_on_mode_but_manual_off_stays_off() {
        let mut s = State::default();
        let boot1 = "2026-12-06T19:23:48+08:00";
        let lamp_on_ts = "2026-12-06T21:13:45+08:00";
        // Normal resting state: lamp is ON (READING).
        assert_eq!(
            tick_full(
                &mut s,
                Some(false),
                false,
                READING,
                Some(lamp_on_ts),
                Some(boot1)
            ),
            None
        );

        // Case 1: ESP32 panics & reboots; 1s unavailable was missed, but IP sensor timestamp jumped
        // within 1s of light.tai_deng turning off.
        let boot2 = "2026-12-06T23:25:55.566+08:00";
        let lamp_reboot_off = "2026-12-06T23:25:55.583+08:00";
        let d = tick_full(
            &mut s,
            Some(false),
            false,
            OFF,
            Some(lamp_reboot_off),
            Some(boot2),
        )
        .unwrap();
        assert_eq!(d.mode, READING);
        assert!(d.reboot_recovery);

        // Case 2: Lamp goes unavailable and comes back OFF.
        s.note_unavailable();
        let d2 = tick_full(
            &mut s,
            Some(false),
            false,
            OFF,
            Some("2026-12-06T23:30:00+08:00"),
            Some(boot2),
        )
        .unwrap();
        assert_eq!(d2.mode, READING);
        assert!(d2.reboot_recovery);

        // Case 3: Normal manual turn-off (no unavailable, reboot marker unchanged) -> stays OFF.
        assert_eq!(
            tick_full(
                &mut s,
                Some(false),
                false,
                OFF,
                Some("2026-12-06T23:34:58+08:00"),
                Some(boot2),
            ),
            None
        );
        // Subsequent reboot while lamp was already OFF -> stays OFF!
        let boot3 = "2026-12-06T23:40:00+08:00";
        assert_eq!(
            tick_full(
                &mut s,
                Some(false),
                false,
                OFF,
                Some("2026-12-06T23:40:01+08:00"),
                Some(boot3),
            ),
            None
        );
    }

    #[test]
    fn manual_command_after_voice_supersedes_voice_restore() {
        let mut s = State::default();
        // Lamp was OFF -> voice wakes -> switches to MUSIC.
        assert_eq!(tick_voice(&mut s, false, true, OFF), Some(MUSIC.into()));
        // User said "打开台灯" and fast rule executed before lamp::run processed voice end.
        s.apply_manual(Some(READING));
        // Voice ends -> should NOT turn lamp back OFF!
        let d = tick_full(&mut s, Some(false), false, READING, None, None);
        assert_eq!(d.as_ref().map(|x| x.mode.as_str()), Some(READING));
        assert!(!d.unwrap().force);
    }

    #[test]
    fn voice_guard_refcounts_active_state() {
        let g1 = enter_voice();
        assert!(is_voice_active());
        let g2 = enter_voice();
        assert!(is_voice_active());
        drop(g1);
        assert!(is_voice_active());
        drop(g2);
    }

    #[test]
    fn legacy_desk_lamp_json_deserializes_cleanly() {
        let legacy = br#"{"evening":"2026-12-06","pending":null,"before_music":null,"music_applied":false,"before_voice":null}"#;
        let state: State = serde_json::from_slice(legacy).unwrap();
        assert_eq!(state.base, None);
        assert!(!state.voice_active);
    }
}
