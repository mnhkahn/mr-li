//! Local fast-path router: zero-latency rules + lightweight local llama-server intent classification.
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::time::{Duration, Instant};

const DEFAULT_ROUTER_TIMEOUT_MS: u64 = 1800;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalIntent {
    MusicNext,
    MusicPrev,
    MusicPause,
    MusicPlay,
    MusicRandom,
    MusicStatus,
    MusicArtist,
    MusicSong,
    MusicAlbum,
    MusicPlaylist,
    LampOn,
    LampOff,
    LampStatus,
    LampModeReading,
    LampModeMusic,
    HaOn,
    HaOff,
    HaStatus,
    SpeakStop,
    CameraPhoto,
    PostureCheck,
}

impl LocalIntent {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::MusicNext => "music_next",
            Self::MusicPrev => "music_prev",
            Self::MusicPause => "music_pause",
            Self::MusicPlay => "music_play",
            Self::MusicRandom => "music_random",
            Self::MusicStatus => "music_status",
            Self::MusicArtist => "music_artist",
            Self::MusicSong => "music_song",
            Self::MusicAlbum => "music_album",
            Self::MusicPlaylist => "music_playlist",
            Self::LampOn => "lamp_on",
            Self::LampOff => "lamp_off",
            Self::LampStatus => "lamp_status",
            Self::LampModeReading => "lamp_mode_reading",
            Self::LampModeMusic => "lamp_mode_music",
            Self::HaOn => "ha_on",
            Self::HaOff => "ha_off",
            Self::HaStatus => "ha_status",
            Self::SpeakStop => "speak_stop",
            Self::CameraPhoto => "camera_photo",
            Self::PostureCheck => "posture_check",
        }
    }

    pub fn from_label(s: &str) -> Option<Self> {
        match s.trim() {
            "music_next" => Some(Self::MusicNext),
            "music_prev" => Some(Self::MusicPrev),
            "music_pause" => Some(Self::MusicPause),
            "music_play" => Some(Self::MusicPlay),
            "music_random" => Some(Self::MusicRandom),
            "music_status" => Some(Self::MusicStatus),
            "music_artist" => Some(Self::MusicArtist),
            "music_song" => Some(Self::MusicSong),
            "music_album" => Some(Self::MusicAlbum),
            "music_playlist" => Some(Self::MusicPlaylist),
            "lamp_on" => Some(Self::LampOn),
            "lamp_off" => Some(Self::LampOff),
            "lamp_status" => Some(Self::LampStatus),
            "lamp_mode_reading" => Some(Self::LampModeReading),
            "lamp_mode_music" => Some(Self::LampModeMusic),
            "ha_on" => Some(Self::HaOn),
            "ha_off" => Some(Self::HaOff),
            "ha_status" => Some(Self::HaStatus),
            "speak_stop" => Some(Self::SpeakStop),
            "camera_photo" => Some(Self::CameraPhoto),
            "posture_check" => Some(Self::PostureCheck),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub enum RouteDecision {
    Local {
        source: &'static str, // "rule" or "local_llm"
        intent: LocalIntent,
        param: Option<String>,
        raw_output: String,
        latency_ms: u64,
    },
    Cloud {
        reason: String,
        raw_output: Option<String>,
        latency_ms: u64,
    },
}

fn router_url() -> Option<String> {
    let val = std::env::var("MR_LI_LOCAL_ROUTER_URL").ok()?;
    let trimmed = val.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("off")
        || trimmed.eq_ignore_ascii_case("none")
    {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn router_timeout() -> Duration {
    let ms = std::env::var("MR_LI_LOCAL_ROUTER_TIMEOUT_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(DEFAULT_ROUTER_TIMEOUT_MS);
    Duration::from_millis(ms.clamp(300, 10_000))
}

/// Layer 1: Zero-latency exact/short-phrase rule matching (< 1ms).
pub fn match_rule(text: &str) -> Option<(LocalIntent, Option<String>)> {
    let t = text.trim().trim_matches(|c: char| {
        matches!(c, '。' | '！' | '!' | '，' | ',' | '？' | '?' | ' ' | '\n')
    });
    if t.is_empty() || t.chars().count() > 18 {
        return None;
    }
    let exact = match t {
        "下一首" | "下一首歌" | "切歌" | "换一首" | "换一首歌" => {
            Some(LocalIntent::MusicNext)
        }
        "上一首" | "上一首歌" => Some(LocalIntent::MusicPrev),
        "暂停音乐" | "停止音乐" | "别放歌了" | "暂停播放" => {
            Some(LocalIntent::MusicPause)
        }
        "继续播放" | "播放音乐" | "放音乐" => Some(LocalIntent::MusicPlay),
        "随便放首歌" | "随便放一首" | "放首歌" | "来首歌" => {
            Some(LocalIntent::MusicRandom)
        }
        "现在放的什么歌" | "音乐状态" => Some(LocalIntent::MusicStatus),
        "开灯" | "开台灯" | "打开台灯" | "把台灯打开" => Some(LocalIntent::LampOn),
        "关灯" | "关台灯" | "关闭台灯" | "把台灯关了" | "把台灯关掉" => {
            Some(LocalIntent::LampOff)
        }
        "台灯状态" | "查台灯" | "查台灯状态" | "看看台灯" | "台灯开着吗" | "台灯开了吗" => {
            Some(LocalIntent::LampStatus)
        }
        "阅读模式"
        | "台灯阅读模式"
        | "切阅读模式"
        | "切换阅读模式"
        | "开阅读灯"
        | "开台灯阅读模式" => Some(LocalIntent::LampModeReading),
        "音乐模式"
        | "音乐律动"
        | "音乐律动模式"
        | "台灯音乐模式"
        | "切音乐模式"
        | "切换音乐模式"
        | "开台灯音乐模式" => Some(LocalIntent::LampModeMusic),
        "闭嘴" | "别说了" | "别说话了" | "停止播报" | "停一下" | "别念了" => {
            Some(LocalIntent::SpeakStop)
        }
        "拍照" | "拍张照" | "拍一张" | "拍张照片" => Some(LocalIntent::CameraPhoto),
        "查坐姿" | "查一下坐姿" | "看看坐姿" | "检测坐姿" => {
            Some(LocalIntent::PostureCheck)
        }
        _ => None,
    };
    if let Some(intent) = exact {
        return Some((intent, None));
    }
    // Lightweight music request patterns: "放周杰伦的歌", "播放叶惠美专辑", "放一首东风破", "播放睡前歌单"
    for prefix in ["播放一首", "放一首", "点一首", "来一首"] {
        if let Some(song) = t.strip_prefix(prefix).map(str::trim)
            && !song.is_empty()
        {
            return Some((LocalIntent::MusicSong, Some(song.to_string())));
        }
    }
    for prefix in ["播放", "放"] {
        if let Some(rest) = t.strip_prefix(prefix).map(str::trim) {
            for suffix in ["的歌曲", "的歌"] {
                if let Some(artist) = rest.strip_suffix(suffix).map(str::trim)
                    && !artist.is_empty()
                {
                    return Some((LocalIntent::MusicArtist, Some(artist.to_string())));
                }
            }
            if let Some(album) = rest.strip_suffix("专辑").map(str::trim)
                && !album.is_empty()
            {
                return Some((LocalIntent::MusicAlbum, Some(album.to_string())));
            }
            if let Some(pl) = rest.strip_suffix("歌单").map(str::trim)
                && !pl.is_empty()
            {
                return Some((LocalIntent::MusicPlaylist, Some(pl.to_string())));
            }
        }
    }
    if let Some(ha) = match_ha_rule(t) {
        return Some(ha);
    }
    None
}

fn valid_ha_device(name: &str) -> Option<String> {
    let name = name.trim();
    let count = name.chars().count();
    if count == 0 || count > 10 || name.chars().any(char::is_whitespace) {
        return None;
    }
    const REJECT: &[&str] = &[
        "怎么",
        "什么",
        "为什么",
        "为何",
        "帮我",
        "一下",
        "电脑",
        "网页",
        "软件",
        "应用",
        "文件",
        "作业",
        "数学",
        "语文",
        "英语",
    ];
    if REJECT.iter().any(|w| name.contains(w)) {
        return None;
    }
    Some(name.to_string())
}

fn match_ha_rule(t: &str) -> Option<(LocalIntent, Option<String>)> {
    if let Some(rest) = t.strip_prefix("把") {
        for (suffix, intent) in [
            ("打开", LocalIntent::HaOn),
            ("开启", LocalIntent::HaOn),
            ("拉开", LocalIntent::HaOn),
            ("关闭", LocalIntent::HaOff),
            ("关掉", LocalIntent::HaOff),
            ("关了", LocalIntent::HaOff),
            ("拉上", LocalIntent::HaOff),
        ] {
            if let Some(device) = rest.strip_suffix(suffix).and_then(valid_ha_device) {
                return Some((intent, Some(device)));
            }
        }
    }
    for (prefix, intent) in [
        ("打开", LocalIntent::HaOn),
        ("开启", LocalIntent::HaOn),
        ("开一下", LocalIntent::HaOn),
        ("拉开", LocalIntent::HaOn),
        ("关闭", LocalIntent::HaOff),
        ("关掉", LocalIntent::HaOff),
        ("关一下", LocalIntent::HaOff),
        ("拉上", LocalIntent::HaOff),
    ] {
        if let Some(device) = t.strip_prefix(prefix).and_then(valid_ha_device) {
            return Some((intent, Some(device)));
        }
    }
    if let Some(device) = t
        .strip_prefix("查")
        .and_then(|rest| rest.strip_suffix("状态"))
        .and_then(valid_ha_device)
    {
        return Some((LocalIntent::HaStatus, Some(device)));
    }
    for suffix in ["状态", "开着吗", "开了吗"] {
        if let Some(device) = t.strip_suffix(suffix).and_then(valid_ha_device) {
            return Some((LocalIntent::HaStatus, Some(device)));
        }
    }
    None
}

/// Guard before calling the 0.5B local model to prevent misclassifying complex questions.
fn should_force_cloud(text: &str) -> Option<&'static str> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Some("empty");
    }
    if trimmed.chars().count() > 18 {
        return Some("too_long");
    }
    const CLOUD_HINTS: &[&str] = &[
        "怎么",
        "为什么",
        "为何",
        "帮我讲",
        "解释",
        "什么意思",
        "怎么办",
        "作业",
        "数学",
        "语文",
        "英语",
        "翻译",
        "总结",
        "写一",
        "?",
        "？",
    ];
    for hint in CLOUD_HINTS {
        if trimmed.contains(hint) {
            return Some("question_or_complex");
        }
    }
    None
}

const SYSTEM_PROMPT: &str = r#"将用户输入分类为以下之一，输出JSON（需要参数时填param，否则为空字符串）：
- camera_photo: 拍照
- music_next: 下一首歌/切歌
- music_prev: 上一首歌
- music_pause: 暂停音乐
- music_play: 继续播放音乐
- music_random: 随便放首歌
- music_status: 查询当前播放的歌
- music_artist: 按歌手放歌，param填歌手名
- music_song: 点播指定歌曲，param填歌名
- music_album: 播放指定专辑，param填专辑名
- music_playlist: 播放指定歌单，param填歌单名
- lamp_on: 开台灯
- lamp_off: 关台灯
- lamp_status: 查询台灯开关或当前模式
- lamp_mode_reading: 切换台灯为阅读模式
- lamp_mode_music: 切换台灯为音乐律动模式
- ha_on: 打开/拉开某个智能家居设备，param填设备名（如投影仪、窗帘、夜灯）
- ha_off: 关闭/拉上某个智能家居设备，param填设备名
- ha_status: 查询某个智能家居设备状态，param填设备名
- speak_stop: 停止播报/闭嘴/别说话
- posture_check: 查坐姿/看看坐姿
- cloud: 聊天、提问、做题、多步操作、其他复杂任务

示例:
用户: 放周杰伦的歌 -> {"intent":"music_artist","param":"周杰伦"}
用户: 放一首东风破 -> {"intent":"music_song","param":"东风破"}
用户: 播放叶惠美专辑 -> {"intent":"music_album","param":"叶惠美"}
用户: 把客厅窗帘拉上 -> {"intent":"ha_off","param":"客厅窗帘"}
用户: 打开投影仪 -> {"intent":"ha_on","param":"投影仪"}
用户: 今天天气怎么样 -> {"intent":"cloud","param":""}"#;

/// Route a natural-language user message through rules -> local llama-server -> cloud fallback.
pub async fn route(text: &str) -> RouteDecision {
    let t0 = Instant::now();
    if let Some((intent, param)) = match_rule(text) {
        let raw_output = format!(
            r#"{{"intent":"{}","param":"{}"}}"#,
            intent.as_str(),
            param.as_deref().unwrap_or("")
        );
        return RouteDecision::Local {
            source: "rule",
            intent,
            param,
            raw_output,
            latency_ms: t0.elapsed().as_millis() as u64,
        };
    }

    if let Some(reason) = should_force_cloud(text) {
        return RouteDecision::Cloud {
            reason: format!("guard:{reason}"),
            raw_output: None,
            latency_ms: t0.elapsed().as_millis() as u64,
        };
    }

    let Some(url) = router_url() else {
        return RouteDecision::Cloud {
            reason: "local_router_disabled".into(),
            raw_output: None,
            latency_ms: t0.elapsed().as_millis() as u64,
        };
    };

    let schema = json!({
        "type": "json_schema",
        "json_schema": {
            "name": "intent",
            "strict": true,
            "schema": {
                "type": "object",
                "properties": {
                    "intent": {
                        "type": "string",
                        "enum": [
                            "camera_photo",
                            "music_next",
                            "music_prev",
                            "music_pause",
                            "music_play",
                            "music_random",
                            "music_status",
                            "music_artist",
                            "music_song",
                            "music_album",
                            "music_playlist",
                            "lamp_on",
                            "lamp_off",
                            "lamp_status",
                            "lamp_mode_reading",
                            "lamp_mode_music",
                            "ha_on",
                            "ha_off",
                            "ha_status",
                            "speak_stop",
                            "posture_check",
                            "cloud"
                        ]
                    },
                    "param": {
                        "type": "string"
                    }
                },
                "required": ["intent", "param"],
                "additionalProperties": false
            }
        }
    });

    let body = json!({
        "model": "qwen2.5-0.5b",
        "temperature": 0,
        "max_tokens": 48,
        "response_format": schema,
        "messages": [
            {"role": "system", "content": SYSTEM_PROMPT},
            {"role": "user", "content": text.trim()}
        ]
    });

    let client = match reqwest::Client::builder().timeout(router_timeout()).build() {
        Ok(c) => c,
        Err(e) => {
            return RouteDecision::Cloud {
                reason: format!("http_client_err:{e}"),
                raw_output: None,
                latency_ms: t0.elapsed().as_millis() as u64,
            };
        }
    };

    let resp = match client.post(&url).json(&body).send().await {
        Ok(r) => r,
        Err(e) => {
            return RouteDecision::Cloud {
                reason: format!("local_llm_unreachable:{e}"),
                raw_output: None,
                latency_ms: t0.elapsed().as_millis() as u64,
            };
        }
    };

    let json_val: serde_json::Value = match resp.json().await {
        Ok(v) => v,
        Err(e) => {
            return RouteDecision::Cloud {
                reason: format!("local_llm_bad_json:{e}"),
                raw_output: None,
                latency_ms: t0.elapsed().as_millis() as u64,
            };
        }
    };

    let raw = json_val["choices"][0]["message"]["content"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_string();
    let latency_ms = t0.elapsed().as_millis() as u64;

    if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&raw)
        && let Some(label) = parsed["intent"].as_str()
    {
        if label == "cloud" {
            return RouteDecision::Cloud {
                reason: "local_llm_cloud".into(),
                raw_output: Some(raw),
                latency_ms,
            };
        }
        if let Some(intent) = LocalIntent::from_label(label) {
            let param = parsed["param"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            return RouteDecision::Local {
                source: "local_llm",
                intent,
                param,
                raw_output: raw,
                latency_ms,
            };
        }
    }

    RouteDecision::Cloud {
        reason: "local_llm_unrecognized".into(),
        raw_output: Some(raw),
        latency_ms,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ha_rules_match_projector_and_keep_lamp_priority() {
        assert_eq!(
            match_rule("打开投影仪"),
            Some((LocalIntent::HaOn, Some("投影仪".into())))
        );
        assert_eq!(
            match_rule("关闭投影仪"),
            Some((LocalIntent::HaOff, Some("投影仪".into())))
        );
        assert_eq!(
            match_rule("把客厅窗帘拉上"),
            Some((LocalIntent::HaOff, Some("客厅窗帘".into())))
        );
        assert_eq!(
            match_rule("投影仪状态"),
            Some((LocalIntent::HaStatus, Some("投影仪".into())))
        );
        assert_eq!(match_rule("打开台灯"), Some((LocalIntent::LampOn, None)));
        assert_eq!(
            match_rule("台灯状态"),
            Some((LocalIntent::LampStatus, None))
        );
        assert_eq!(match_rule("打开电脑帮我写作业"), None);
    }
}
