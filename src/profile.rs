//! Personal environment customization overlay (`profiles/`).
//!
//! Loading precedence:
//! 1. `MR_LI_PROFILE_DIR` environment variable
//! 2. `<root>/profiles/personal` (if directory exists)
//! 3. `<root>/profiles/local` (if directory exists)
//! 4. Fallback to backward-compatible `Profile::default()`

use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LocationProfile {
    pub city: Option<String>,
    pub latitude: Option<f64>,
    pub longitude: Option<f64>,
    pub timezone: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct ResolvedLocation {
    pub city: Option<String>,
    pub latitude: Option<f64>,
    pub longitude: Option<f64>,
    pub timezone: Option<String>,
}

/// Resolve common domestic and international city names to `(latitude, longitude, timezone)`.
pub fn resolve_city_coordinates(city: &str) -> Option<(f64, f64, &'static str)> {
    let trimmed = city.trim();
    if trimmed.is_empty() {
        return None;
    }
    let normalized = trimmed.trim_end_matches('市').trim().to_ascii_lowercase();
    match normalized.as_str() {
        "北京" | "beijing" => Some((39.9042, 116.4074, "Asia/Shanghai")),
        "上海" | "shanghai" => Some((31.2304, 121.4737, "Asia/Shanghai")),
        "广州" | "guangzhou" => Some((23.1291, 113.2644, "Asia/Shanghai")),
        "深圳" | "shenzhen" => Some((22.5431, 114.0579, "Asia/Shanghai")),
        "杭州" | "hangzhou" => Some((30.2741, 120.1551, "Asia/Shanghai")),
        "成都" | "chengdu" => Some((30.5728, 104.0668, "Asia/Shanghai")),
        "南京" | "nanjing" => Some((32.0603, 118.7969, "Asia/Shanghai")),
        "武汉" | "wuhan" => Some((30.5928, 114.3055, "Asia/Shanghai")),
        "西安" | "xian" | "xi'an" => Some((34.3416, 108.9398, "Asia/Shanghai")),
        "重庆" | "chongqing" => Some((29.5630, 106.5516, "Asia/Shanghai")),
        "天津" | "tianjin" => Some((39.3434, 117.3616, "Asia/Shanghai")),
        "苏州" | "suzhou" => Some((31.2989, 120.5853, "Asia/Shanghai")),
        "香港" | "hong kong" | "hongkong" => Some((22.3193, 114.1694, "Asia/Hong_Kong")),
        "台北" | "臺北" | "taipei" => Some((25.0330, 121.5654, "Asia/Taipei")),
        "新加坡" | "singapore" => Some((1.3521, 103.8198, "Asia/Singapore")),
        "东京" | "東京" | "tokyo" => Some((35.6762, 139.6503, "Asia/Tokyo")),
        "伦敦" | "london" => Some((51.5074, -0.1278, "Europe/London")),
        "纽约" | "new york" | "newyork" => Some((40.7128, -74.0060, "America/New_York")),
        "旧金山" | "san francisco" | "sanfrancisco" => {
            Some((37.7749, -122.4194, "America/Los_Angeles"))
        }
        _ => None,
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SpeechProfile {
    pub default_voice: Option<String>,
    pub audio_device: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct IntegrationsProfile {
    pub feishu_app_id: Option<String>,
    pub slogan_url: Option<String>,
    pub calendar_url: Option<String>,
    pub news_url: Option<String>,
    pub direct_domains: Vec<String>,
    pub external_cli: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PluginsProfile {
    pub enabled: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct KindleSlotSpec {
    pub id: String,
    pub title: String,
    pub entity_id: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DevicesProfile {
    pub welcome_person_entity: Option<String>,
    pub default_room: Option<String>,
    pub lamp_keywords: Vec<String>,
    pub projector_confirm_aliases: Vec<String>,
    pub kindle_slots: Vec<KindleSlotSpec>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ScheduleSpec {
    pub id: String,
    pub name: String,
    pub cron: String,
    pub enabled: bool,
    pub action_type: String,
    pub target: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PromptsProfile {
    pub system: Option<String>,
    pub welcome: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Profile {
    pub assistant_name: Option<String>,
    pub service_label_prefix: Option<String>,
    pub location: LocationProfile,
    pub speech: SpeechProfile,
    pub integrations: IntegrationsProfile,
    pub plugins: PluginsProfile,
    #[serde(skip)]
    pub devices: DevicesProfile,
    #[serde(skip)]
    pub schedules: Vec<ScheduleSpec>,
    #[serde(skip)]
    pub prompts: PromptsProfile,
    #[serde(skip)]
    pub source_dir: Option<PathBuf>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum SchedulesFile {
    List(Vec<ScheduleSpec>),
    Wrapped {
        #[serde(default)]
        schedules: Vec<ScheduleSpec>,
    },
}

fn non_empty(opt: &Option<String>) -> Option<&str> {
    opt.as_deref().map(str::trim).filter(|s| !s.is_empty())
}

fn read_prompt_file(path: &Path) -> Option<String> {
    let raw = fs::read_to_string(path).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

impl Profile {
    /// Resolve the active profile directory for `root`, if any exists.
    pub fn resolve_dir(root: &Path) -> Option<PathBuf> {
        let env_dir = std::env::var("MR_LI_PROFILE_DIR").ok();
        Self::resolve_dir_with_env(root, env_dir.as_deref())
    }

    fn resolve_dir_with_env(root: &Path, env_dir: Option<&str>) -> Option<PathBuf> {
        if let Some(raw) = env_dir.map(str::trim).filter(|s| !s.is_empty()) {
            let candidate = PathBuf::from(raw);
            let resolved = if candidate.is_absolute() {
                candidate
            } else {
                root.join(candidate)
            };
            if resolved.is_dir() {
                return Some(resolved);
            }
            tracing::warn!(
                path = %resolved.display(),
                "MR_LI_PROFILE_DIR 指定的目录不存在，回退默认配置"
            );
            return None;
        }
        for rel in ["profiles/personal", "profiles/local"] {
            let candidate = root.join(rel);
            if candidate.is_dir() {
                return Some(candidate);
            }
        }
        None
    }

    /// Load profile using the standard resolution order, falling back to `Profile::default()`.
    pub fn load(root: &Path) -> Self {
        match Self::resolve_dir(root) {
            Some(dir) => Self::load_from_dir(&dir),
            None => Self::default(),
        }
    }

    #[cfg(test)]
    fn load_with_env(root: &Path, env_dir: Option<&str>) -> Self {
        match Self::resolve_dir_with_env(root, env_dir) {
            Some(dir) => Self::load_from_dir(&dir),
            None => Self::default(),
        }
    }

    /// Load profile artifacts directly from `dir`. Missing files fall back smoothly to defaults.
    pub fn load_from_dir(dir: &Path) -> Self {
        let mut profile = match fs::read_to_string(dir.join("profile.json")) {
            Ok(raw) => match serde_json::from_str::<Profile>(&raw) {
                Ok(parsed) => parsed,
                Err(error) => {
                    tracing::warn!(
                        %error,
                        path = %dir.join("profile.json").display(),
                        "解析 profile.json 失败，使用默认配置"
                    );
                    Profile::default()
                }
            },
            Err(_) => Profile::default(),
        };

        if let Ok(raw) = fs::read_to_string(dir.join("devices.json")) {
            match serde_json::from_str::<DevicesProfile>(&raw) {
                Ok(devices) => profile.devices = devices,
                Err(error) => {
                    tracing::warn!(
                        %error,
                        path = %dir.join("devices.json").display(),
                        "解析 devices.json 失败，忽略设备覆盖"
                    );
                }
            }
        }

        if let Ok(raw) = fs::read_to_string(dir.join("schedules.json")) {
            match serde_json::from_str::<SchedulesFile>(&raw) {
                Ok(SchedulesFile::List(list)) => profile.schedules = list,
                Ok(SchedulesFile::Wrapped { schedules }) => profile.schedules = schedules,
                Err(error) => {
                    tracing::warn!(
                        %error,
                        path = %dir.join("schedules.json").display(),
                        "解析 schedules.json 失败，忽略定时任务配置"
                    );
                }
            }
        }

        let prompts_dir = dir.join("prompts");
        profile.prompts.system = read_prompt_file(&prompts_dir.join("system.md"));
        profile.prompts.welcome = read_prompt_file(&prompts_dir.join("welcome.md"));
        profile.source_dir = Some(dir.to_path_buf());
        profile
    }

    pub fn assistant_name(&self) -> Option<&str> {
        non_empty(&self.assistant_name)
    }

    pub fn service_label_prefix(&self) -> Option<&str> {
        non_empty(&self.service_label_prefix)
    }

    pub fn city(&self) -> Option<&str> {
        non_empty(&self.location.city)
    }

    pub fn latitude(&self) -> Option<f64> {
        self.location.latitude
    }

    pub fn longitude(&self) -> Option<f64> {
        self.location.longitude
    }

    pub fn timezone(&self) -> Option<&str> {
        non_empty(&self.location.timezone)
    }

    /// Resolve location preferring explicit latitude/longitude, then falling back to city lookup.
    pub fn resolved_location(&self) -> ResolvedLocation {
        let city = self.city().map(str::to_owned);
        let from_city = self.city().and_then(resolve_city_coordinates);
        let latitude = self.latitude().or_else(|| from_city.map(|(lat, _, _)| lat));
        let longitude = self
            .longitude()
            .or_else(|| from_city.map(|(_, lon, _)| lon));
        let timezone = self
            .timezone()
            .map(str::to_owned)
            .or_else(|| from_city.map(|(_, _, tz)| tz.to_string()));
        ResolvedLocation {
            city,
            latitude,
            longitude,
            timezone,
        }
    }

    pub fn default_voice(&self) -> Option<&str> {
        non_empty(&self.speech.default_voice)
    }

    pub fn audio_device(&self) -> Option<&str> {
        non_empty(&self.speech.audio_device)
    }

    pub fn feishu_app_id(&self) -> Option<&str> {
        non_empty(&self.integrations.feishu_app_id)
    }

    pub fn slogan_url(&self) -> Option<&str> {
        non_empty(&self.integrations.slogan_url)
    }

    pub fn calendar_url(&self) -> Option<&str> {
        non_empty(&self.integrations.calendar_url)
    }

    pub fn news_url(&self) -> Option<&str> {
        non_empty(&self.integrations.news_url)
    }

    pub fn welcome_person_entity(&self) -> Option<&str> {
        non_empty(&self.devices.welcome_person_entity)
    }

    pub fn system_prompt(&self) -> Option<&str> {
        non_empty(&self.prompts.system)
    }

    pub fn welcome_prompt(&self) -> Option<&str> {
        non_empty(&self.prompts.welcome)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("mr-li-profile-{tag}-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn loads_repo_example_profile_cleanly() {
        let example_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("profiles")
            .join("example");
        assert!(example_dir.is_dir(), "profiles/example must exist");

        let profile = Profile::load_from_dir(&example_dir);
        assert_eq!(profile.assistant_name(), Some("Home Assistant"));
        assert_eq!(profile.service_label_prefix(), Some("com.example.mr-li"));
        assert_eq!(profile.city(), Some("Beijing"));
        assert_eq!(profile.latitude(), Some(39.9042));
        assert_eq!(profile.longitude(), Some(116.4074));
        assert_eq!(profile.timezone(), Some("Asia/Shanghai"));
        assert_eq!(profile.default_voice(), Some("Ting-Ting"));
        assert_eq!(profile.audio_device(), Some("Built-in Output"));
        assert_eq!(profile.slogan_url(), None);
        assert_eq!(profile.calendar_url(), None);
        assert_eq!(profile.news_url(), None);
        assert_eq!(profile.welcome_person_entity(), Some("person.home_owner"));
        assert_eq!(profile.devices.default_room.as_deref(), Some("living_room"));
        assert!(!profile.devices.lamp_keywords.is_empty());
        assert!(!profile.devices.projector_confirm_aliases.is_empty());
        assert!(!profile.devices.kindle_slots.is_empty());
        assert_eq!(profile.schedules.len(), 3);
        assert_eq!(profile.schedules[0].action_type, "prompt");
        assert_eq!(profile.schedules[1].action_type, "command");
        assert_eq!(profile.schedules[2].action_type, "script");
        assert!(profile.system_prompt().is_some());
        assert!(profile.welcome_prompt().is_some());
        assert_eq!(profile.source_dir.as_deref(), Some(example_dir.as_path()));
    }

    #[test]
    fn loads_custom_overlay_from_temp_dir() {
        let root = temp_dir("custom");
        let personal = root.join("profiles").join("personal");
        fs::create_dir_all(personal.join("prompts")).unwrap();
        fs::write(
            personal.join("profile.json"),
            r#"{
                "assistant_name": "Studio Helper",
                "service_label_prefix": "com.test.studio",
                "location": {
                    "city": "Shanghai",
                    "latitude": 31.2304,
                    "longitude": 121.4737,
                    "timezone": "Asia/Shanghai"
                },
                "speech": {
                    "default_voice": "Mei-Jia",
                    "audio_device": "USB Audio"
                },
                "integrations": {
                    "slogan_url": "https://example.invalid/slogan",
                    "calendar_url": "https://example.invalid/calendar",
                    "news_url": "https://example.invalid/news",
                    "direct_domains": ["example.invalid"],
                    "external_cli": "mycli"
                },
                "plugins": {
                    "enabled": ["jellyfin", "voice"]
                }
            }"#,
        )
        .unwrap();
        fs::write(
            personal.join("devices.json"),
            r#"{
                "welcome_person_entity": "person.alex",
                "default_room": "study",
                "lamp_keywords": ["study lamp"]
            }"#,
        )
        .unwrap();
        fs::write(
            personal.join("schedules.json"),
            r#"[
                {
                    "id": "brief",
                    "name": "Daily Brief",
                    "cron": "0 8 * * *",
                    "enabled": true,
                    "action_type": "prompt",
                    "target": "Good morning"
                }
            ]"#,
        )
        .unwrap();
        fs::write(
            personal.join("prompts").join("system.md"),
            "Custom system prompt for Studio Helper.\n",
        )
        .unwrap();
        fs::write(
            personal.join("prompts").join("welcome.md"),
            "Custom welcome prompt.\n",
        )
        .unwrap();

        let loaded = Profile::load_with_env(&root, None);
        assert_eq!(loaded.assistant_name(), Some("Studio Helper"));
        assert_eq!(loaded.service_label_prefix(), Some("com.test.studio"));
        assert_eq!(loaded.city(), Some("Shanghai"));
        assert_eq!(loaded.latitude(), Some(31.2304));
        assert_eq!(loaded.longitude(), Some(121.4737));
        assert_eq!(loaded.default_voice(), Some("Mei-Jia"));
        assert_eq!(loaded.audio_device(), Some("USB Audio"));
        assert_eq!(loaded.slogan_url(), Some("https://example.invalid/slogan"));
        assert_eq!(
            loaded.calendar_url(),
            Some("https://example.invalid/calendar")
        );
        assert_eq!(loaded.news_url(), Some("https://example.invalid/news"));
        assert_eq!(loaded.plugins.enabled, vec!["jellyfin", "voice"]);
        assert_eq!(loaded.welcome_person_entity(), Some("person.alex"));
        assert_eq!(loaded.schedules.len(), 1);
        assert!(loaded.schedules[0].enabled);
        assert_eq!(
            loaded.system_prompt(),
            Some("Custom system prompt for Studio Helper.")
        );
        assert_eq!(loaded.welcome_prompt(), Some("Custom welcome prompt."));

        // Explicit env override takes precedence over profiles/personal
        let alt = temp_dir("env-override");
        fs::write(
            alt.join("profile.json"),
            r#"{"assistant_name": "Env Override"}"#,
        )
        .unwrap();
        let via_env = Profile::load_with_env(&root, Some(alt.to_str().unwrap()));
        assert_eq!(via_env.assistant_name(), Some("Env Override"));

        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&alt);
    }

    #[test]
    fn falls_back_to_default_when_no_profile_dir_exists() {
        let root = temp_dir("empty");
        let loaded = Profile::load_with_env(&root, None);
        assert_eq!(loaded, Profile::default());
        assert_eq!(loaded.source_dir, None);
        assert_eq!(loaded.assistant_name(), None);
        assert_eq!(loaded.service_label_prefix(), None);
        assert_eq!(loaded.system_prompt(), None);
        assert_eq!(loaded.welcome_prompt(), None);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn resolves_builtin_city_coordinates_and_handles_unknown() {
        assert_eq!(
            resolve_city_coordinates("北京"),
            Some((39.9042, 116.4074, "Asia/Shanghai"))
        );
        assert_eq!(
            resolve_city_coordinates("北京市"),
            Some((39.9042, 116.4074, "Asia/Shanghai"))
        );
        assert_eq!(
            resolve_city_coordinates("Shanghai"),
            Some((31.2304, 121.4737, "Asia/Shanghai"))
        );
        assert_eq!(
            resolve_city_coordinates("上海"),
            Some((31.2304, 121.4737, "Asia/Shanghai"))
        );
        assert_eq!(
            resolve_city_coordinates("Tokyo"),
            Some((35.6762, 139.6503, "Asia/Tokyo"))
        );
        assert_eq!(
            resolve_city_coordinates("New York"),
            Some((40.7128, -74.0060, "America/New_York"))
        );
        assert_eq!(
            resolve_city_coordinates("San Francisco"),
            Some((37.7749, -122.4194, "America/Los_Angeles"))
        );
        assert_eq!(resolve_city_coordinates("Atlantis"), None);
        assert_eq!(resolve_city_coordinates("   "), None);
    }

    #[test]
    fn resolved_location_prefers_explicit_coords_then_city() {
        let mut by_city = Profile::default();
        by_city.location.city = Some("Tokyo".into());
        let resolved = by_city.resolved_location();
        assert_eq!(resolved.city.as_deref(), Some("Tokyo"));
        assert_eq!(resolved.latitude, Some(35.6762));
        assert_eq!(resolved.longitude, Some(139.6503));
        assert_eq!(resolved.timezone.as_deref(), Some("Asia/Tokyo"));

        let mut explicit = Profile::default();
        explicit.location.city = Some("Tokyo".into());
        explicit.location.latitude = Some(10.0);
        explicit.location.longitude = Some(20.0);
        explicit.location.timezone = Some("UTC".into());
        let resolved_explicit = explicit.resolved_location();
        assert_eq!(resolved_explicit.latitude, Some(10.0));
        assert_eq!(resolved_explicit.longitude, Some(20.0));
        assert_eq!(resolved_explicit.timezone.as_deref(), Some("UTC"));
    }

    #[test]
    fn generic_defaults_contain_no_personal_identifiers() {
        let default_profile = Profile::default();
        assert_eq!(default_profile.assistant_name(), None);
        assert_eq!(default_profile.service_label_prefix(), None);
        assert_eq!(default_profile.slogan_url(), None);
        assert_eq!(default_profile.calendar_url(), None);
        assert_eq!(default_profile.news_url(), None);
        assert_eq!(default_profile.welcome_person_entity(), None);
        assert_eq!(
            default_profile.resolved_location(),
            ResolvedLocation::default()
        );
        assert_eq!(crate::service::DEFAULT_SERVICE_PREFIX, "com.mr-li");
    }
}
