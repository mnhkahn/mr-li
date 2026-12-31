//! Core + Plugin framework abstraction for Mr.Li.
//!
//! Provides a unified registry of built-in capabilities (plugins), HTTP router
//! composition, and a consolidated scheduler view combining enabled plugin jobs
//! with declarative `profile.schedules`.

use crate::config::Config;
use crate::home_assistant::Settings as HomeAssistant;
use axum::Router;
use serde::Serialize;
use std::sync::Arc;

/// High-level functional grouping for plugins.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PluginCategory {
    Core,
    Device,
    Channel,
    Media,
    Utility,
}

impl PluginCategory {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Core => "core",
            Self::Device => "device",
            Self::Channel => "channel",
            Self::Media => "media",
            Self::Utility => "utility",
        }
    }
}

/// Static metadata describing a built-in plugin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct PluginDescriptor {
    pub id: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    pub category: PluginCategory,
    pub commands: &'static [&'static str],
    pub http_mounts: &'static [&'static str],
}

/// Unified representation of a scheduled job exposed by a plugin or profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ScheduledJobSpec {
    pub id: String,
    pub name: String,
    pub schedule: String,
    pub source: String,
    pub description: String,
    pub enabled: bool,
}

/// Runtime status view of a registered plugin (serializable for CLI / Dashboard).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PluginStatus {
    pub id: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    pub category: PluginCategory,
    pub enabled: bool,
    pub commands: &'static [&'static str],
    pub http_mounts: &'static [&'static str],
}

/// Synchronous plugin contract for built-in Mr.Li capabilities.
pub trait Plugin: Send + Sync {
    fn descriptor(&self) -> PluginDescriptor;

    fn scheduled_jobs(&self, _cfg: &Config) -> Vec<ScheduledJobSpec> {
        Vec::new()
    }

    fn http_router(&self, _cfg: &Config, _ha: Option<Arc<HomeAssistant>>) -> Option<Router> {
        None
    }
}

struct HaPlugin;
impl Plugin for HaPlugin {
    fn descriptor(&self) -> PluginDescriptor {
        PluginDescriptor {
            id: "ha",
            name: "Home Assistant",
            description: "智能家居设备发现、控制与 MCP 接入",
            category: PluginCategory::Device,
            commands: &["/ha"],
            http_mounts: &[],
        }
    }
}

struct KindlePlugin;
impl Plugin for KindlePlugin {
    fn descriptor(&self) -> PluginDescriptor {
        PluginDescriptor {
            id: "kindle",
            name: "Kindle 墨水屏中控",
            description: "E-ink 家庭仪表盘、HA 控制面板与动态壁纸服务",
            category: PluginCategory::Device,
            commands: &[],
            http_mounts: &["/kindle", "/kindle/api/*"],
        }
    }

    fn http_router(&self, cfg: &Config, ha: Option<Arc<HomeAssistant>>) -> Option<Router> {
        let ha_settings = ha
            .map(|h| (*h).clone())
            .or_else(|| cfg.home_assistant.clone());
        let state = Arc::new(crate::kindle::KindleState::new_with_profile(
            ha_settings,
            cfg.profile.clone(),
        ));
        crate::kindle::spawn_state_watcher(state.clone());
        Some(crate::kindle::router(state))
    }
}

struct DownloadPlugin;
impl Plugin for DownloadPlugin {
    fn descriptor(&self) -> PluginDescriptor {
        PluginDescriptor {
            id: "download",
            name: "高并发下载",
            description: "基于 aria2 RPC 的后台下载、种子搜索与只读 WebDAV 共享",
            category: PluginCategory::Media,
            commands: &["/download", "/search", "/torrents"],
            http_mounts: &["/downloads", "/downloads/*"],
        }
    }

    fn http_router(&self, cfg: &Config, _ha: Option<Arc<HomeAssistant>>) -> Option<Router> {
        let download_dir = crate::download::resolve_download_dir(cfg, None)
            .unwrap_or_else(|_| cfg.download_dir.clone());
        Some(crate::download::router(download_dir))
    }
}

struct JellyfinPlugin;
impl Plugin for JellyfinPlugin {
    fn descriptor(&self) -> PluginDescriptor {
        PluginDescriptor {
            id: "jellyfin",
            name: "Jellyfin 家庭影院",
            description: "家庭影院状态查询、媒体库刷新、最近入库浏览与投影仪桌面聚合接口",
            category: PluginCategory::Media,
            commands: &["/cinema", "/jellyfin"],
            http_mounts: &["/tv/api/*"],
        }
    }

    fn http_router(&self, cfg: &Config, ha: Option<Arc<HomeAssistant>>) -> Option<Router> {
        let ha_settings = ha
            .map(|h| (*h).clone())
            .or_else(|| cfg.home_assistant.clone());
        let jf_settings = crate::jellyfin::Settings::load().ok().flatten();
        let state = Arc::new(crate::tv::TvState::new(
            ha_settings,
            cfg.profile.clone(),
            jf_settings,
            cfg.data_dir.clone(),
        ));
        crate::tv::spawn_auto_launch_watcher(state.clone());
        Some(crate::tv::router(state))
    }
}

struct CameraPlugin;
impl Plugin for CameraPlugin {
    fn descriptor(&self) -> PluginDescriptor {
        PluginDescriptor {
            id: "camera",
            name: "摄像头与坐姿监测",
            description: "学习摄像头拍照录像、自动构图、坐姿监测与开关提醒",
            category: PluginCategory::Device,
            commands: &["/photo", "/video", "/reframe", "/posture"],
            http_mounts: &[],
        }
    }

    fn scheduled_jobs(&self, cfg: &Config) -> Vec<ScheduledJobSpec> {
        vec![
            ScheduledJobSpec {
                id: "posture".into(),
                name: "坐姿监测".into(),
                schedule: "每 10 分钟图文汇总（平板作业计时期间每 60 秒检查）".into(),
                source: "plugin:camera".into(),
                description: "平板作业期间定时监测坐姿并发送图文汇总".into(),
                enabled: true,
            },
            ScheduledJobSpec {
                id: "camera-reminder".into(),
                name: "摄像头开关提醒".into(),
                schedule: "周一至周四 18:00–20:00 每 5 分钟".into(),
                source: "plugin:camera".into(),
                description: "工作日傍晚检测学习摄像头开关，未开启时语音提醒".into(),
                enabled: cfg.home_assistant.is_some(),
            },
        ]
    }
}

struct VoicePlugin;
impl Plugin for VoicePlugin {
    fn descriptor(&self) -> PluginDescriptor {
        PluginDescriptor {
            id: "voice",
            name: "本地语音与播报",
            description: "本地语音唤醒、TTS 播报与免打扰播报收件箱",
            category: PluginCategory::Device,
            commands: &["/voice", "/speak", "/inbox"],
            http_mounts: &[],
        }
    }
}

struct MusicPlugin;
impl Plugin for MusicPlugin {
    fn descriptor(&self) -> PluginDescriptor {
        PluginDescriptor {
            id: "music",
            name: "Apple Music 控制",
            description: "本地 Apple Music 搜歌、播放与歌单控制",
            category: PluginCategory::Media,
            commands: &["/music"],
            http_mounts: &[],
        }
    }
}

struct NewsPlugin;
impl Plugin for NewsPlugin {
    fn descriptor(&self) -> PluginDescriptor {
        PluginDescriptor {
            id: "news",
            name: "早间新闻播报",
            description: "每日定时抓取科技资讯并语音播报",
            category: PluginCategory::Utility,
            commands: &[],
            http_mounts: &[],
        }
    }

    fn scheduled_jobs(&self, cfg: &Config) -> Vec<ScheduledJobSpec> {
        vec![ScheduledJobSpec {
            id: "news".into(),
            name: "早间新闻播报".into(),
            schedule: "每天 07:10 准备，08:15 播放".into(),
            source: "plugin:news".into(),
            description: crate::news::status(cfg).to_string(),
            enabled: cfg.news_enabled,
        }]
    }
}

struct WelcomePlugin;
impl Plugin for WelcomePlugin {
    fn descriptor(&self) -> PluginDescriptor {
        PluginDescriptor {
            id: "welcome",
            name: "回家欢迎播报",
            description: "基于 HA 人员在离家事件的欢迎语播报",
            category: PluginCategory::Utility,
            commands: &[],
            http_mounts: &[],
        }
    }
}

struct TabletPlugin;
impl Plugin for TabletPlugin {
    fn descriptor(&self) -> PluginDescriptor {
        PluginDescriptor {
            id: "tablet",
            name: "学习平板网关",
            description: "平板配对、作业状态同步、首页通知与平板 MCP",
            category: PluginCategory::Device,
            commands: &["/tablet", "/channel", "/baby", "/notify"],
            http_mounts: &[],
        }
    }
}

struct WechatPlugin;
impl Plugin for WechatPlugin {
    fn descriptor(&self) -> PluginDescriptor {
        PluginDescriptor {
            id: "wechat",
            name: "微信消息通道",
            description: "微信个人号/机器人消息轮询与回复通道",
            category: PluginCategory::Channel,
            commands: &[],
            http_mounts: &[],
        }
    }
}

struct LampPlugin;
impl Plugin for LampPlugin {
    fn descriptor(&self) -> PluginDescriptor {
        PluginDescriptor {
            id: "lamp",
            name: "台灯联动控制",
            description: "学习台灯自动化联动与状态维护",
            category: PluginCategory::Device,
            commands: &[],
            http_mounts: &[],
        }
    }
}

struct ProxyPlugin;
impl Plugin for ProxyPlugin {
    fn descriptor(&self) -> PluginDescriptor {
        PluginDescriptor {
            id: "proxy",
            name: "网络代理管理",
            description: "Clash/Mihomo 代理节点查询、测速与切换",
            category: PluginCategory::Utility,
            commands: &["/proxy"],
            http_mounts: &[],
        }
    }
}

/// Registry holding all built-in plugins and their profile-driven enablement.
pub struct PluginRegistry {
    plugins: Vec<Box<dyn Plugin>>,
    enabled_filter: Vec<String>,
}

impl PluginRegistry {
    /// Build the registry from runtime `Config`.
    ///
    /// When `cfg.profile.plugins.enabled` is empty, all built-in plugins are enabled
    /// to preserve 100% backward compatibility.
    pub fn from_config(cfg: &Config) -> Self {
        let enabled_filter = cfg
            .profile
            .plugins
            .enabled
            .iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        let plugins: Vec<Box<dyn Plugin>> = vec![
            Box::new(HaPlugin),
            Box::new(KindlePlugin),
            Box::new(DownloadPlugin),
            Box::new(JellyfinPlugin),
            Box::new(CameraPlugin),
            Box::new(VoicePlugin),
            Box::new(MusicPlugin),
            Box::new(NewsPlugin),
            Box::new(WelcomePlugin),
            Box::new(TabletPlugin),
            Box::new(WechatPlugin),
            Box::new(LampPlugin),
            Box::new(ProxyPlugin),
        ];
        Self {
            plugins,
            enabled_filter,
        }
    }

    /// Return whether plugin `id` is enabled under the active profile.
    pub fn is_enabled(&self, id: &str) -> bool {
        if self.enabled_filter.is_empty() {
            return true;
        }
        self.enabled_filter
            .iter()
            .any(|item| item.eq_ignore_ascii_case(id))
    }

    /// Return status entries for all registered plugins.
    pub fn statuses(&self) -> Vec<PluginStatus> {
        self.plugins
            .iter()
            .map(|plugin| {
                let d = plugin.descriptor();
                PluginStatus {
                    id: d.id,
                    name: d.name,
                    description: d.description,
                    category: d.category,
                    enabled: self.is_enabled(d.id),
                    commands: d.commands,
                    http_mounts: d.http_mounts,
                }
            })
            .collect()
    }

    /// Return consolidated scheduled jobs from all enabled plugins plus `cfg.profile.schedules`.
    pub fn scheduled_jobs(&self, cfg: &Config) -> Vec<ScheduledJobSpec> {
        let mut jobs = Vec::new();
        for plugin in &self.plugins {
            let desc = plugin.descriptor();
            if self.is_enabled(desc.id) {
                jobs.extend(plugin.scheduled_jobs(cfg));
            }
        }
        for spec in &cfg.profile.schedules {
            let description = if spec.target.trim().is_empty() {
                spec.action_type.clone()
            } else if spec.action_type.trim().is_empty() {
                spec.target.clone()
            } else {
                format!("{}: {}", spec.action_type, spec.target)
            };
            jobs.push(ScheduledJobSpec {
                id: spec.id.clone(),
                name: spec.name.clone(),
                schedule: spec.cron.clone(),
                source: "profile".into(),
                description,
                enabled: spec.enabled,
            });
        }
        jobs
    }

    /// Merge HTTP routers exposed by all enabled plugins onto `base`.
    pub fn merge_http_routers(
        &self,
        mut base: Router,
        cfg: &Config,
        ha: Option<Arc<HomeAssistant>>,
    ) -> Router {
        for plugin in &self.plugins {
            let desc = plugin.descriptor();
            if self.is_enabled(desc.id)
                && let Some(router) = plugin.http_router(cfg, ha.clone())
            {
                base = base.merge(router);
            }
        }
        base
    }

    /// Render a human-readable summary for `/plugins` and `mr-li plugins`.
    pub fn render_summary(&self) -> String {
        let statuses = self.statuses();
        let enabled_count = statuses.iter().filter(|s| s.enabled).count();
        let mut lines = Vec::with_capacity(statuses.len() + 1);
        lines.push(format!(
            "已注册插件（{}/{} 已启用）：",
            enabled_count,
            statuses.len()
        ));
        for s in statuses {
            let state = if s.enabled { "已启用" } else { "已禁用" };
            let mut extras = Vec::new();
            if !s.commands.is_empty() {
                extras.push(format!("命令: {}", s.commands.join(", ")));
            }
            if !s.http_mounts.is_empty() {
                extras.push(format!("HTTP: {}", s.http_mounts.join(", ")));
            }
            let suffix = if extras.is_empty() {
                String::new()
            } else {
                format!(" | {}", extras.join(" | "))
            };
            lines.push(format!(
                "- [{}] {} ({}) [{}] — {}{}",
                state,
                s.id,
                s.name,
                s.category.as_str(),
                s.description,
                suffix
            ));
        }
        lines.join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::ScheduleSpec;

    #[test]
    fn default_config_enables_all_builtin_plugins() {
        let cfg = Config::fixture();
        let registry = PluginRegistry::from_config(&cfg);
        let statuses = registry.statuses();
        assert_eq!(statuses.len(), 13);
        assert!(statuses.iter().all(|s| s.enabled));
        for id in [
            "ha", "kindle", "download", "jellyfin", "camera", "voice", "music", "news", "welcome",
            "tablet", "wechat", "lamp", "proxy",
        ] {
            assert!(
                registry.is_enabled(id),
                "expected plugin {id} to be enabled"
            );
        }
    }

    #[test]
    fn minimal_core_profile_enables_only_listed_plugins() {
        let mut cfg = Config::fixture();
        cfg.profile.plugins.enabled = vec!["HA".into()];
        let registry = PluginRegistry::from_config(&cfg);
        assert!(registry.is_enabled("ha"));
        assert!(registry.is_enabled("HA"));
        for disabled in ["kindle", "download", "jellyfin", "camera", "news", "wechat"] {
            assert!(
                !registry.is_enabled(disabled),
                "expected plugin {disabled} to be disabled"
            );
        }
        let statuses = registry.statuses();
        assert_eq!(statuses.iter().filter(|s| s.enabled).count(), 1);
    }

    #[test]
    fn scheduled_jobs_aggregates_enabled_plugins_and_profile_schedules() {
        let mut cfg = Config::fixture();
        cfg.news_enabled = true;
        cfg.profile.schedules.push(ScheduleSpec {
            id: "morning-light".into(),
            name: "晨间开灯".into(),
            cron: "0 7 * * 1-5".into(),
            enabled: true,
            action_type: "ha_service".into(),
            target: "light.study".into(),
        });

        let full_registry = PluginRegistry::from_config(&cfg);
        let full_jobs = full_registry.scheduled_jobs(&cfg);
        assert!(
            full_jobs
                .iter()
                .any(|j| j.id == "posture" && j.source == "plugin:camera")
        );
        assert!(
            full_jobs
                .iter()
                .any(|j| j.id == "camera-reminder" && j.source == "plugin:camera")
        );
        assert!(
            full_jobs
                .iter()
                .any(|j| j.id == "news" && j.source == "plugin:news" && j.enabled)
        );
        assert!(
            full_jobs
                .iter()
                .any(|j| j.id == "morning-light" && j.source == "profile" && j.enabled)
        );

        // Disable news and camera; only profile schedule remains.
        cfg.profile.plugins.enabled = vec!["ha".into()];
        let limited_registry = PluginRegistry::from_config(&cfg);
        let limited_jobs = limited_registry.scheduled_jobs(&cfg);
        assert!(!limited_jobs.iter().any(|j| j.id == "posture"));
        assert!(!limited_jobs.iter().any(|j| j.id == "camera-reminder"));
        assert!(!limited_jobs.iter().any(|j| j.id == "news"));
        assert_eq!(limited_jobs.len(), 1);
        assert_eq!(limited_jobs[0].id, "morning-light");
        assert_eq!(limited_jobs[0].source, "profile");
    }

    #[test]
    fn render_summary_contains_expected_plugin_info() {
        let mut cfg = Config::fixture();
        cfg.profile.plugins.enabled = vec!["ha".into(), "kindle".into()];
        let registry = PluginRegistry::from_config(&cfg);
        let summary = registry.render_summary();
        assert!(summary.contains("已注册插件（2/13 已启用）"));
        assert!(summary.contains("[已启用] ha (Home Assistant)"));
        assert!(summary.contains("[已启用] kindle (Kindle 墨水屏中控)"));
        assert!(summary.contains("/kindle"));
        assert!(summary.contains("[已禁用] download (高并发下载)"));
    }
}
