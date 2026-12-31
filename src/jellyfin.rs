//! Optional Jellyfin home-cinema integration: status, recent media, library refresh, and LAN entry URL.

use anyhow::{Context, Result, bail};
use reqwest::Client;
use serde_json::Value;
use std::{collections::HashMap, env, sync::OnceLock, time::Duration};

pub const DEFAULT_URL: &str = "http://127.0.0.1:8096";
pub const DEFAULT_PORT: u16 = 8096;

pub const HELP: &str = "/cinema [status|refresh|recent [数量]|subs [--force] [子目录]|tidy] 家庭影院（Jellyfin）\n\
  /cinema status         查看 Jellyfin 服务状态、局域网入口、媒体库清单与媒体数量\n\
  /cinema refresh        立即触发 Jellyfin 扫描并刷新媒体库\n\
  /cinema recent [数量]  查看最近入库的电影/剧集（默认 10 条，最多 20 条）\n\
  /cinema subs [--force] [子目录]  用迅雷接口补齐并修复缺失/乱码/错版中文字幕（如 /cinema subs 或 /cinema subs --force movies）\n\
  /cinema tidy           按 Jellyfin 标准自动整理 movies/ 与 tv/ 下的不规范目录和文件名";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    pub url: String,
    pub public_url: String,
    pub api_key: String,
}

static GLOBAL_SETTINGS: OnceLock<Option<Settings>> = OnceLock::new();

pub fn init(settings: Option<Settings>) {
    let _ = GLOBAL_SETTINGS.set(settings);
}

pub fn global_settings() -> Option<&'static Settings> {
    GLOBAL_SETTINGS.get().and_then(|s| s.as_ref())
}

pub fn global_public_url() -> Option<String> {
    global_settings().and_then(public_url)
}

impl Settings {
    pub fn from_settings(get: impl Fn(&str, &str) -> String) -> Result<Option<Self>> {
        let enabled = match get("MR_LI_JELLYFIN_ENABLED", "false").trim() {
            "true" => true,
            "false" | "" => false,
            _ => bail!("MR_LI_JELLYFIN_ENABLED 必须是 true 或 false"),
        };
        let raw_url = get("MR_LI_JELLYFIN_URL", "");
        let raw_public = get("MR_LI_JELLYFIN_PUBLIC_URL", "");
        let raw_key = get("MR_LI_JELLYFIN_API_KEY", "");
        let url_trimmed = raw_url.trim().trim_end_matches('/');
        let public_trimmed = raw_public.trim().trim_end_matches('/');
        let key_trimmed = raw_key.trim();

        if !enabled && url_trimmed.is_empty() && key_trimmed.is_empty() && public_trimmed.is_empty()
        {
            return Ok(None);
        }

        let url = if url_trimmed.is_empty() {
            DEFAULT_URL.to_owned()
        } else {
            if !url_trimmed.starts_with("http://") && !url_trimmed.starts_with("https://") {
                bail!("MR_LI_JELLYFIN_URL 必须以 http:// 或 https:// 开头");
            }
            url_trimmed.to_owned()
        };

        Ok(Some(Self {
            url,
            public_url: public_trimmed.to_owned(),
            api_key: key_trimmed.to_owned(),
        }))
    }

    pub fn load() -> Result<Option<Self>> {
        let env_path = env::var("MR_LI_ENV").unwrap_or_else(|_| ".env".into());
        let values = if std::path::Path::new(&env_path).exists() {
            dotenvy::from_path_iter(&env_path)
                .context("无法读取环境配置")?
                .collect::<std::result::Result<HashMap<_, _>, _>>()
                .map_err(|_| anyhow::anyhow!("环境配置语法错误，请检查 .env"))?
        } else {
            HashMap::new()
        };
        let get = |k: &str, d: &str| {
            env::var(k)
                .ok()
                .or_else(|| values.get(k).cloned())
                .unwrap_or_else(|| d.into())
        };
        Self::from_settings(get)
    }
}

fn port_from_url(url: &str) -> u16 {
    reqwest::Url::parse(url)
        .ok()
        .and_then(|u| u.port_or_known_default())
        .unwrap_or(DEFAULT_PORT)
}

pub fn public_url(settings: &Settings) -> Option<String> {
    if !settings.public_url.is_empty() {
        return Some(settings.public_url.clone());
    }
    if let Some(ip) = crate::download::lan_ip() {
        let port = port_from_url(&settings.url);
        return Some(format!("http://{ip}:{port}"));
    }
    Some(settings.url.clone())
}

fn http_client(timeout_secs: u64) -> Result<Client> {
    Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(timeout_secs))
        .build()
        .context("创建 Jellyfin HTTP 客户端失败")
}

fn auth_header_value(api_key: &str) -> String {
    format!("MediaBrowser Token=\"{api_key}\"")
}

pub async fn refresh_library(settings: &Settings) -> Result<()> {
    if settings.api_key.is_empty() {
        bail!("未配置 MR_LI_JELLYFIN_API_KEY，请在 Jellyfin 控制台 → API 密钥中生成后写入 .env");
    }
    let client = http_client(8)?;
    let resp = client
        .post(format!("{}/Library/Refresh", settings.url))
        .header("Authorization", auth_header_value(&settings.api_key))
        .send()
        .await
        .context("连接 Jellyfin 失败，请确认服务已启动")?;
    let status = resp.status();
    if !status.is_success() {
        bail!("Jellyfin 刷新媒体库返回 HTTP {status}");
    }
    Ok(())
}

/// Best-effort library refresh invoked after a download task finishes.
pub async fn notify_library_refresh() -> Option<String> {
    let settings = global_settings()?;
    if settings.api_key.is_empty() {
        return None;
    }
    match refresh_library(settings).await {
        Ok(()) => Some("影院媒体库：已自动触发 Jellyfin 刷新".to_owned()),
        Err(e) => {
            tracing::warn!(error = %e, "下载完成后触发 Jellyfin 刷新失败");
            None
        }
    }
}

async fn status_view(settings: &Settings) -> Result<String> {
    let client = http_client(5)?;
    let entry_url = public_url(settings).unwrap_or_else(|| settings.url.clone());

    let public_resp = client
        .get(format!("{}/System/Info/Public", settings.url))
        .send()
        .await;

    let mut lines = vec![format!("影院入口：{entry_url}")];
    match public_resp {
        Ok(resp) if resp.status().is_success() => {
            let info: Value = resp
                .json()
                .await
                .context("解析 Jellyfin /System/Info/Public 失败")?;
            let server_name = info["ServerName"].as_str().unwrap_or("Jellyfin");
            let version = info["Version"].as_str().unwrap_or("未知");
            lines.insert(0, format!("服务状态：在线（{server_name} v{version}）"));
        }
        Ok(resp) => {
            lines.insert(0, format!("服务状态：异常（HTTP {}）", resp.status()));
            return Ok(lines.join("\n"));
        }
        Err(_) => {
            lines.insert(0, "服务状态：离线（无法连接 Jellyfin）".to_owned());
            lines.push("排查建议：在部署机执行 scripts/jellyfin.sh status 或 start".to_owned());
            return Ok(lines.join("\n"));
        }
    }

    if !settings.api_key.is_empty() {
        if let Ok(resp) = client
            .get(format!("{}/Items/Counts", settings.url))
            .header("Authorization", auth_header_value(&settings.api_key))
            .send()
            .await
            && resp.status().is_success()
            && let Ok(counts) = resp.json::<Value>().await
        {
            let movies = counts["MovieCount"].as_u64().unwrap_or(0);
            let series = counts["SeriesCount"].as_u64().unwrap_or(0);
            let episodes = counts["EpisodeCount"].as_u64().unwrap_or(0);
            lines.push(format!(
                "媒体统计：电影 {movies} 部 · 剧集 {series} 部（{episodes} 集）"
            ));
        }
        if let Ok(resp) = client
            .get(format!("{}/Library/VirtualFolders", settings.url))
            .header("Authorization", auth_header_value(&settings.api_key))
            .send()
            .await
            && resp.status().is_success()
            && let Ok(folders) = resp.json::<Vec<Value>>().await
            && !folders.is_empty()
        {
            let libs: Vec<String> = folders
                .iter()
                .filter_map(|f| {
                    let name = f["Name"].as_str()?;
                    let kind = f["CollectionType"].as_str().unwrap_or("mixed");
                    let locs: Vec<&str> = f["Locations"]
                        .as_array()
                        .map(|a| a.iter().filter_map(Value::as_str).collect())
                        .unwrap_or_default();
                    if locs.is_empty() {
                        Some(format!("{name}({kind})"))
                    } else {
                        Some(format!("{name}[{kind}]: {}", locs.join(", ")))
                    }
                })
                .collect();
            if !libs.is_empty() {
                lines.push(format!("媒体库：\n  - {}", libs.join("\n  - ")));
            }
        }
        lines.push("自动刷新：已启用（下载完成后自动补字幕、规范命名并扫描入库）".to_owned());
    } else {
        lines.push("自动刷新：未配置 MR_LI_JELLYFIN_API_KEY（仅展示入口与在线状态）".to_owned());
    }
    lines.push("投影/Kodi 接入：安装 Jellyfin 客户端填上述入口，或开启 Jellyfin DLNA 插件后在 Kodi → UPnP 设备自动发现".to_owned());
    Ok(lines.join("\n"))
}

async fn recent_view(settings: &Settings, limit: usize) -> Result<String> {
    if settings.api_key.is_empty() {
        bail!("未配置 MR_LI_JELLYFIN_API_KEY，无法查询最近入库");
    }
    let limit = limit.clamp(1, 20);
    let client = http_client(8)?;
    let resp = client
        .get(format!(
            "{}/Items?Recursive=true&IncludeItemTypes=Movie,Episode,Video&SortBy=DateCreated&SortOrder=Descending&Limit={limit}&Fields=DateCreated,ProductionYear,SeriesName",
            settings.url
        ))
        .header("Authorization", auth_header_value(&settings.api_key))
        .send()
        .await
        .context("连接 Jellyfin 查询最近入库失败")?;
    let status = resp.status();
    if !status.is_success() {
        bail!("Jellyfin 查询最近入库返回 HTTP {status}");
    }
    let body: Value = resp.json().await.context("解析 Jellyfin 最近入库失败")?;
    let items = body["Items"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    if items.is_empty() {
        return Ok(
            "最近入库为空，确认已在 Jellyfin 中添加下载目录作为媒体库，或执行 /cinema refresh。"
                .to_owned(),
        );
    }

    let mut lines = vec![format!("最近入库（共 {} 项）：", items.len())];
    for (idx, item) in items.iter().enumerate() {
        let kind = item["Type"].as_str().unwrap_or("Video");
        let name = item["Name"].as_str().unwrap_or("未命名");
        let year = item["ProductionYear"]
            .as_u64()
            .map(|y| format!(" ({y})"))
            .unwrap_or_default();
        let label = match kind {
            "Episode" => {
                let series = item["SeriesName"].as_str().unwrap_or("");
                let season = item["ParentIndexNumber"].as_u64();
                let ep = item["IndexNumber"].as_u64();
                let code = match (season, ep) {
                    (Some(s), Some(e)) => format!(" S{s:02}E{e:02}"),
                    (None, Some(e)) => format!(" E{e:02}"),
                    _ => String::new(),
                };
                if series.is_empty() {
                    format!("[剧集] {name}{code}")
                } else {
                    format!("[剧集] {series}{code} · {name}")
                }
            }
            "Movie" => format!("[电影] {name}{year}"),
            _ => format!("[视频] {name}{year}"),
        };
        lines.push(format!("{}. {label}", idx + 1));
    }
    if let Some(url) = public_url(settings) {
        lines.push(format!("影院入口：{url}"));
    }
    Ok(lines.join("\n"))
}

#[cfg(test)]
pub async fn command(settings: Option<&Settings>, args: &str) -> Result<String> {
    command_with_download_dir(settings, None, args).await
}

pub async fn command_with_download_dir(
    settings: Option<&Settings>,
    download_dir: Option<&std::path::Path>,
    args: &str,
) -> Result<String> {
    let trimmed = args.trim();
    let mut parts = trimmed.split_whitespace();
    let sub = parts.next().unwrap_or("status");
    if matches!(sub, "help" | "-h" | "--help") {
        return Ok(HELP.to_owned());
    }
    if matches!(sub, "subs" | "sub" | "subtitle" | "subtitles") {
        let rest = trimmed[sub.len()..].trim();
        let (force, target_sub) = crate::download::parse_subs_args(rest);
        let fallback_dir = std::env::var("MR_LI_DOWNLOAD_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|_| std::path::PathBuf::from("downloads"));
        let root = download_dir.unwrap_or(fallback_dir.as_path());
        return crate::download::backfill_subtitles_for_dir(root, target_sub.as_deref(), force)
            .await;
    }
    if matches!(sub, "tidy" | "rename" | "format") {
        let fallback_dir = std::env::var("MR_LI_DOWNLOAD_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|_| std::path::PathBuf::from("downloads"));
        let root = download_dir.unwrap_or(fallback_dir.as_path());
        return crate::download::tidy_media_for_dir(root).await;
    }
    let Some(settings) = settings else {
        return Ok(
            "未启用家庭影院（Jellyfin）。\n在部署机执行 scripts/jellyfin.sh install，并在 .env 中设置 MR_LI_JELLYFIN_ENABLED=true（可选 MR_LI_JELLYFIN_API_KEY）后重启服务即可。"
                .to_owned(),
        );
    };
    match sub {
        "status" | "info" => status_view(settings).await,
        "refresh" | "scan" => {
            refresh_library(settings).await?;
            Ok(
                "已触发 Jellyfin 扫描并刷新媒体库，稍等片刻即可在投影/Kodi 中看到最新影片。"
                    .to_owned(),
            )
        }
        "recent" | "list" => {
            let limit = parts
                .next()
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(10);
            recent_view(settings, limit).await
        }
        other => bail!("不支持的 /cinema 子命令：{other}\n{HELP}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Json, Router,
        http::{HeaderMap, StatusCode},
        routing::{get, post},
    };
    use serde_json::json;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    #[test]
    fn settings_disabled_by_default() -> Result<()> {
        let s = Settings::from_settings(|_, d| d.into())?;
        assert!(s.is_none());
        Ok(())
    }

    #[test]
    fn settings_enabled_uses_default_url() -> Result<()> {
        let s = Settings::from_settings(|k, d| match k {
            "MR_LI_JELLYFIN_ENABLED" => "true".into(),
            _ => d.into(),
        })?
        .expect("enabled");
        assert_eq!(s.url, DEFAULT_URL);
        assert!(s.api_key.is_empty());
        Ok(())
    }

    #[test]
    fn public_url_prefers_explicit_override() {
        let s = Settings {
            url: "http://127.0.0.1:8096".into(),
            public_url: "http://192.168.1.10:8096".into(),
            api_key: String::new(),
        };
        assert_eq!(public_url(&s).as_deref(), Some("http://192.168.1.10:8096"));
    }

    #[tokio::test]
    async fn cinema_commands_work_against_mock_jellyfin() -> Result<()> {
        let refresh_hits = Arc::new(AtomicUsize::new(0));
        let hits = refresh_hits.clone();
        let app = Router::new()
            .route(
                "/System/Info/Public",
                get(|| async {
                    Json(json!({
                        "ServerName": "HomeMini",
                        "Version": "10.10.7"
                    }))
                }),
            )
            .route(
                "/Items/Counts",
                get(|headers: HeaderMap| async move {
                    if headers.get("Authorization").and_then(|v| v.to_str().ok())
                        != Some("MediaBrowser Token=\"secret-token\"")
                    {
                        return (StatusCode::UNAUTHORIZED, Json(json!({})));
                    }
                    (
                        StatusCode::OK,
                        Json(json!({
                            "MovieCount": 12,
                            "SeriesCount": 3,
                            "EpisodeCount": 42
                        })),
                    )
                }),
            )
            .route(
                "/Library/Refresh",
                post(move |headers: HeaderMap| {
                    let hits = hits.clone();
                    async move {
                        if headers.get("Authorization").and_then(|v| v.to_str().ok())
                            != Some("MediaBrowser Token=\"secret-token\"")
                        {
                            return StatusCode::UNAUTHORIZED;
                        }
                        hits.fetch_add(1, Ordering::SeqCst);
                        StatusCode::NO_CONTENT
                    }
                }),
            )
            .route(
                "/Items",
                get(|headers: HeaderMap| async move {
                    if headers.get("Authorization").and_then(|v| v.to_str().ok())
                        != Some("MediaBrowser Token=\"secret-token\"")
                    {
                        return (StatusCode::UNAUTHORIZED, Json(json!({})));
                    }
                    (
                        StatusCode::OK,
                        Json(json!({
                            "Items": [
                                { "Type": "Movie", "Name": "Interstellar", "ProductionYear": 2014 },
                                { "Type": "Episode", "Name": "Pilot", "SeriesName": "Bluey", "ParentIndexNumber": 1, "IndexNumber": 1 }
                            ]
                        })),
                    )
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let settings = Settings {
            url: format!("http://{addr}"),
            public_url: "http://192.168.1.10:8096".into(),
            api_key: "secret-token".into(),
        };

        let status = command(Some(&settings), "status").await?;
        assert!(status.contains("HomeMini v10.10.7"));
        assert!(status.contains("电影 12 部"));
        assert!(status.contains("http://192.168.1.10:8096"));

        let refreshed = command(Some(&settings), "refresh").await?;
        assert!(refreshed.contains("已触发 Jellyfin 扫描并刷新媒体库"));
        assert_eq!(refresh_hits.load(Ordering::SeqCst), 1);

        let recent = command(Some(&settings), "recent 5").await?;
        assert!(recent.contains("[电影] Interstellar (2014)"));
        assert!(recent.contains("[剧集] Bluey S01E01 · Pilot"));

        let unconfigured = command(None, "status").await?;
        assert!(unconfigured.contains("未启用家庭影院"));

        server.abort();
        Ok(())
    }
}
