use crate::{config::Config, opencode::OpenCode, profile::Profile};
use anyhow::{Context, Result, ensure};
use std::{os::unix::process::CommandExt, process::Command, sync::Arc, time::Duration};

pub const DEFAULT_SERVICE_PREFIX: &str = "com.mr-li";

pub fn opencode(cfg: &Config) -> Result<()> {
    let v = Command::new(&cfg.opencode_bin)
        .arg("--version")
        .output()
        .context("找不到 OpenCode，请配置 OPENCODE_BIN")?;
    let version = String::from_utf8_lossy(&v.stdout);
    ensure!(
        v.status.success()
            && version
                .split_whitespace()
                .any(|part| part.trim_start_matches('v').starts_with("2.3.")),
        "需要 OpenCode V2.3.x；macOS 12 请使用现有兼容启动器，不要换成官方不兼容的内核"
    );
    let url = reqwest::Url::parse(&cfg.opencode_url)?;
    let mut cmd = Command::new(&cfg.opencode_bin);
    cmd.args([
        "serve",
        "--hostname",
        "127.0.0.1",
        "--port",
        &url.port().unwrap_or(80).to_string(),
    ])
    .current_dir(&cfg.workspace)
    .env("OPENCODE_SERVER_PASSWORD", &cfg.password)
    .env("OPENCODE_SERVER_USERNAME", &cfg.username)
    .env_remove("FEISHU_APP_SECRET")
    .env_remove("FEISHU_ALLOWED_OPEN_IDS")
    .env_remove("WECHAT_BOT_TOKEN")
    .env_remove("WECHAT_ALLOWED_USER_IDS");
    configure_network(&mut cmd, cfg.direct_network);
    Err(cmd.exec()).context("无法启动 OpenCode")
}
fn configure_network(cmd: &mut Command, direct: bool) {
    if direct {
        for key in [
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
            "http_proxy",
            "https_proxy",
            "all_proxy",
        ] {
            cmd.env_remove(key);
        }
        cmd.env("NO_PROXY", "*").env("no_proxy", "*");
    }
}

fn validate_domain(domain: &str) -> Result<()> {
    ensure!(
        matches!(domain, "system")
            || domain
                .strip_prefix("gui/")
                .or_else(|| domain.strip_prefix("user/"))
                .is_some_and(|uid| !uid.is_empty() && uid.bytes().all(|b| b.is_ascii_digit())),
        "无效 launchd domain"
    );
    Ok(())
}

fn resolve_service_prefix(cfg: Option<&Config>, env_prefix: Option<&str>) -> String {
    if let Some(prefix) = env_prefix.map(str::trim).filter(|s| !s.is_empty()) {
        return prefix.to_string();
    }
    if let Some(cfg) = cfg {
        let configured = cfg.service_label_prefix.trim();
        if !configured.is_empty() && configured != DEFAULT_SERVICE_PREFIX {
            return configured.to_string();
        }
        if let Some(prefix) = cfg.profile.service_label_prefix() {
            return prefix.to_string();
        }
    } else if let Ok(cwd) = std::env::current_dir()
        && let Some(prefix) = Profile::load(&cwd).service_label_prefix()
    {
        return prefix.to_string();
    }
    DEFAULT_SERVICE_PREFIX.to_string()
}

fn service_target(domain: &str, prefix: &str, name: &str) -> Result<String> {
    validate_domain(domain)?;
    Ok(format!("{domain}/{prefix}.{name}"))
}

fn restart(domain: &str, prefix: &str, name: &str) -> Result<()> {
    let target = service_target(domain, prefix, name)?;
    let status = Command::new("/bin/launchctl")
        .args(["kickstart", "-k", &target])
        .status()?;
    ensure!(status.success(), "无法重启 {name}");
    Ok(())
}
pub async fn watchdog(cfg: Arc<Config>, oc: &OpenCode, domain: &str) -> Result<()> {
    let env_prefix = std::env::var("MR_LI_SERVICE_PREFIX").ok();
    let prefix = resolve_service_prefix(Some(&cfg), env_prefix.as_deref());
    std::fs::create_dir_all(&cfg.data_dir)?;
    let failures = cfg.data_dir.join("health-failures");
    if oc.health().await.is_err() {
        let n = std::fs::read_to_string(&failures)
            .unwrap_or_default()
            .parse::<u32>()
            .unwrap_or(0)
            + 1;
        std::fs::write(&failures, n.to_string())?;
        if n >= 3 {
            tracing::warn!("OpenCode 连续三次健康检查失败，重启服务");
            restart(domain, &prefix, "opencode")?;
            std::fs::write(&failures, "0")?;
        }
    } else {
        std::fs::write(&failures, "0")?;
    }
    let age = std::fs::metadata(cfg.data_dir.join("heartbeat"))
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .unwrap_or(Duration::from_secs(0));
    if age > Duration::from_secs(180) {
        tracing::warn!("桥接心跳超过 180 秒未更新，重启服务");
        restart(domain, &prefix, "bridge")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn direct_mode_clears_inherited_proxies_without_global_changes() {
        let mut cmd = Command::new("opencode");
        configure_network(&mut cmd, true);
        let vars = cmd
            .get_envs()
            .map(|(key, value)| {
                (
                    key.to_string_lossy().into_owned(),
                    value.map(|v| v.to_string_lossy().into_owned()),
                )
            })
            .collect::<std::collections::HashMap<_, _>>();
        for key in [
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
            "http_proxy",
            "https_proxy",
            "all_proxy",
        ] {
            assert_eq!(vars.get(key), Some(&None));
        }
        assert_eq!(vars.get("NO_PROXY"), Some(&Some("*".into())));
        let mut untouched = Command::new("opencode");
        configure_network(&mut untouched, false);
        assert_eq!(untouched.get_envs().count(), 0);
    }

    #[test]
    fn validate_domain_accepts_system_gui_and_user_domains() {
        assert!(validate_domain("system").is_ok());
        assert!(validate_domain("gui/501").is_ok());
        assert!(validate_domain("user/501").is_ok());
        assert!(validate_domain("user/0").is_ok());
    }

    #[test]
    fn validate_domain_rejects_invalid_domains() {
        for bad in [
            "",
            "gui/",
            "user/",
            "gui/abc",
            "user/501/extra",
            "session/501",
            "system/501",
            "../system",
        ] {
            assert!(
                validate_domain(bad).is_err(),
                "expected invalid domain to fail: {bad:?}"
            );
        }
    }

    #[test]
    fn service_prefix_respects_env_and_profile_with_default_fallback() {
        let mut cfg = Config::fixture();
        assert_eq!(
            resolve_service_prefix(Some(&cfg), None),
            DEFAULT_SERVICE_PREFIX
        );
        cfg.profile.service_label_prefix = Some("com.example.home".into());
        assert_eq!(resolve_service_prefix(Some(&cfg), None), "com.example.home");
        assert_eq!(
            resolve_service_prefix(Some(&cfg), Some("com.override.svc")),
            "com.override.svc"
        );
        assert_eq!(
            service_target("gui/501", "com.example.home", "bridge").unwrap(),
            "gui/501/com.example.home.bridge"
        );
    }
}
