//! Bridge between `mr-li` and `cli-hub-core`: builds `CliHub`, registers OpenCode/OpenRouter
//! custom backends, and handles `/hub` & `mr-li hub` management commands.

use crate::{agent::openrouter::OpenRouterBackend, config::Config};
use anyhow::{Context, Result, bail};
use cli_hub_core::{
    CliHub,
    agent::{
        AgentBackend, BoxFuture, InteractionHandler, ModelInfo, ProgressObserver, PromptRequest,
        SessionCreated, SessionOptions, decode_session_id,
    },
    config::{AgentConfig, AgentProtocol, HubConfig},
};
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::Path, sync::Arc};

const STRIPPED_ENV_KEYS: &[&str] = &[
    "XIAOLI_HA_TOKEN",
    "FEISHU_APP_SECRET",
    "WECHAT_BOT_TOKEN",
    "OPENCODE_SERVER_PASSWORD",
    "OPENROUTER_API_KEY",
    "CLINE_API_KEY",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "ANTHROPIC_API_KEY",
    "OPENAI_API_KEY",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "GOOGLE_GENAI_USE_VERTEXAI",
    "AGY_ADC_AUTH",
];

/// Build a `CliHub` configured for `mr-li`, loading optional `MR_LI_HUB_CONFIG` (or default
/// `~/.config/cli-hub/hub.toml` when present) and overlaying `mr-li`'s own Agents & custom backends.
pub fn build(
    cfg: Arc<Config>,
    openrouter: Arc<OpenRouterBackend>,
    cline_mcp_path: Option<String>,
) -> Result<CliHub> {
    let mut hub_cfg = load_base_config(&cfg)?;

    hub_cfg.hub.state_dir = cfg.data_dir.join("cli-hub").to_string_lossy().into_owned();
    hub_cfg.hub.default_workspace = Some(cfg.workspace.to_string_lossy().into_owned());

    let remove_env: Vec<String> = STRIPPED_ENV_KEYS.iter().map(|s| (*s).to_string()).collect();

    // Overlay mr-li managed Agents so `.env` settings (bin paths, URLs, timeouts) stay authoritative
    // while preserving user-configured `skills_target`, `prompt_target`, and `inject_skills` from hub.toml.
    upsert_agent(&mut hub_cfg, "antigravity", |a| {
        a.name = "Antigravity CLI".into();
        a.protocol = AgentProtocol::Acp;
        a.bin = cfg.antigravity_bin.clone();
        a.args = vec!["acp".into()];
        a.init_timeout_secs = 30;
        a.auth_method = Some("oauth-personal".into());
        a.auto_approve_permissions = true;
        a.remove_env = remove_env.clone();
    });

    upsert_agent(&mut hub_cfg, "kilo", |a| {
        a.name = "Kilo CLI".into();
        a.protocol = AgentProtocol::Acp;
        a.bin = cfg.kilo_bin.clone();
        a.args = vec!["acp".into()];
        a.init_timeout_secs = 90;
        a.auto_approve_permissions = true;
        a.remove_env = remove_env.clone();
        a.env.insert(
            "KILO_CONFIG_CONTENT".into(),
            json!({
                "model": "kilo/kilo-auto/free",
                "small_model": "kilo/kilo-auto/free",
                "agent": {
                    "build": {"model": "kilo/kilo-auto/free"},
                    "plan": {"model": "kilo/kilo-auto/free"},
                    "general": {"model": "kilo/kilo-auto/free"},
                    "explore": {"model": "kilo/kilo-auto/free"},
                    "compaction": {"model": "kilo/kilo-auto/free"},
                    "title": {"model": "kilo/kilo-auto/free"},
                    "summary": {"model": "kilo/kilo-auto/free"}
                }
            })
            .to_string(),
        );
    });

    upsert_agent(&mut hub_cfg, "trae", |a| {
        a.name = "TRAE 国内版".into();
        a.protocol = AgentProtocol::AppServer;
        a.bin = cfg.trae_bin.clone();
        a.args = vec!["app-server".into(), "--listen".into(), "stdio://".into()];
        a.init_timeout_secs = 30;
        a.auth_method = Some("trae".into());
        a.auto_approve_permissions = true;
        a.remove_env = remove_env.clone();
    });

    upsert_agent(&mut hub_cfg, "cline", |a| {
        a.name = "Cline CLI".into();
        a.protocol = AgentProtocol::Acp;
        a.bin = cfg.cline_bin.clone();
        a.args = vec!["--acp".into(), "--provider".into(), "cline".into()];
        a.init_timeout_secs = 30;
        a.auto_approve_permissions = true;
        a.remove_env = remove_env.clone();
        a.env
            .insert("CLINE_SESSION_BACKEND_MODE".into(), "local".into());
        if let Some(mcp_path) = &cline_mcp_path {
            a.env
                .insert("CLINE_MCP_SETTINGS_PATH".into(), mcp_path.clone());
        }
    });

    upsert_agent(&mut hub_cfg, "opencode", |a| {
        a.name = "OpenCode".into();
        a.protocol = AgentProtocol::Http;
        a.endpoint = Some(cfg.opencode_url.clone());
        a.username = Some(cfg.username.clone());
        a.password = Some(cfg.password.clone());
        a.agent_name = Some(cfg.agent.clone());
        a.default_model = cfg.model.clone();
        a.init_timeout_secs = 30;
    });

    upsert_agent(&mut hub_cfg, "openrouter", |a| {
        a.name = "OpenRouter".into();
        a.protocol = AgentProtocol::Http;
        a.endpoint = Some("https://openrouter.ai/api/v1".into());
        a.init_timeout_secs = 30;
    });

    let hub = CliHub::new(hub_cfg)?;
    // OpenCode V2 uses cli-hub-core's built-in `OpenCodeBackend` (AgentProtocol::Http).
    hub.agents()
        .register_agent_backend("openrouter", Arc::new(OpenRouterHubBackend { openrouter }));
    Ok(hub)
}

fn load_base_config(_cfg: &Config) -> Result<HubConfig> {
    if let Ok(explicit) = std::env::var("MR_LI_HUB_CONFIG")
        && !explicit.trim().is_empty()
    {
        return HubConfig::from_file(cli_hub_core::config::expand_path(&explicit))
            .with_context(|| format!("无法加载 MR_LI_HUB_CONFIG={explicit}"));
    }
    if !cfg!(test) {
        let default_path = HubConfig::default_config_path();
        if default_path.is_file() {
            return HubConfig::from_file(&default_path);
        }
    }
    Ok(HubConfig::default())
}

fn upsert_agent(cfg: &mut HubConfig, id: &str, update: impl FnOnce(&mut AgentConfig)) {
    let entry = cfg
        .agents
        .entry(id.to_string())
        .or_insert_with(|| AgentConfig {
            name: id.to_string(),
            protocol: AgentProtocol::Acp,
            bin: String::new(),
            args: Vec::new(),
            endpoint: None,
            username: None,
            password: None,
            password_env: None,
            agent_name: None,
            env: BTreeMap::new(),
            env_from: BTreeMap::new(),
            remove_env: Vec::new(),
            init_timeout_secs: 30,
            auth_method: None,
            default_model: None,
            auto_approve_permissions: true,
            skills_target: None,
            prompt_target: None,
            inject_skills: vec!["*".to_string()],
        });
    update(entry);
}

/// Handle `/hub [status|config|skills|sync|upgrade|doctor]` for both Feishu slash commands and CLI.
pub async fn command(hub: &CliHub, args: &str) -> Result<String> {
    let sub = args.split_whitespace().next().unwrap_or("status");
    match sub {
        "status" => {
            let st = hub.status()?;
            let cli_ok = st.clis.iter().filter(|c| c.available).count();
            let agent_ok = st.agents.iter().filter(|a| a.available).count();
            let mut lines = vec![
                format!("状态目录：{}", st.state_dir.display()),
                format!("已注册 CLI：{cli_ok}/{} 可用", st.clis.len()),
                format!("已发现 Skill：{} 个", st.skills_count),
                format!("已注册 Agent：{agent_ok}/{} 可用", st.agents.len()),
            ];
            if !st.doctor.broken_symlinks.is_empty() {
                lines.push(format!("失效软链：{} 处", st.doctor.broken_symlinks.len()));
            }
            if !st.doctor.missing_cli_bins.is_empty() {
                lines.push(format!(
                    "缺失 CLI：{}",
                    st.doctor.missing_cli_bins.join("、")
                ));
            }
            Ok(lines.join("\n"))
        }
        "config" => {
            let mut cfg = hub.export_config_toml()?;
            if cfg.len() > 3500 {
                cfg.truncate(3500);
                cfg.push_str("\n...（已截断）");
            }
            Ok(cfg)
        }
        "skills" => format_skills(hub),
        "sync" => {
            let report = hub.skills().sync(None)?;
            let mut lines = Vec::new();
            for a in report.agents {
                if a.skills_target.is_none() && a.prompt_updated.is_none() {
                    continue;
                }
                lines.push(format!(
                    "{}：新增 {} / 更新 {} / 未变 {} / 清理 {} / 冲突 {}",
                    a.agent_id,
                    a.created.len(),
                    a.updated.len(),
                    a.unchanged.len(),
                    a.removed.len(),
                    a.conflicts.len()
                ));
            }
            if lines.is_empty() {
                Ok("未配置 Agent 的 skills_target，已跳过软链同步。".into())
            } else {
                Ok(lines.join("\n"))
            }
        }
        "upgrade" => {
            let report = hub.upgrade_all().await?;
            let mut lines: Vec<String> = report
                .cli_updates
                .iter()
                .map(|r| {
                    let tag = if r.skipped {
                        "跳过"
                    } else if r.success {
                        "成功"
                    } else {
                        "失败"
                    };
                    format!("[{tag}] {}：{}", r.cli_id, r.message)
                })
                .collect();
            if lines.is_empty() {
                lines.push("当前未注册需要升级的外部 CLI。".into());
            }
            lines.push(format!(
                "已同步 {} 个 Agent 的 Skill 目录。",
                report.skill_sync.agents.len()
            ));
            Ok(lines.join("\n"))
        }
        "doctor" => {
            let doc = hub.skills().doctor()?;
            let mut lines = vec![format!("已发现 Skill：{} 个", doc.total_skills)];
            if doc.broken_symlinks.is_empty() && doc.missing_cli_bins.is_empty() {
                lines.push("健康检查通过，无失效软链或缺失 CLI。".into());
            } else {
                for b in doc.broken_symlinks {
                    lines.push(format!("失效软链：{b}"));
                }
                for m in doc.missing_cli_bins {
                    lines.push(format!("缺失 CLI：{m}"));
                }
            }
            Ok(lines.join("\n"))
        }
        _ => bail!("用法：/hub [status|config|skills|sync|upgrade|doctor]"),
    }
}

pub fn format_skills(hub: &CliHub) -> Result<String> {
    let skills = hub.skills().scan()?;
    if skills.is_empty() {
        return Ok("cli-hub 暂未扫描到可用技能（可在 ~/.config/cli-hub/hub.toml 中配置 skills_dirs 或 scan_dirs）。".into());
    }
    Ok(skills
        .into_iter()
        .map(|s| {
            let owner = s.owner_cli.as_deref().unwrap_or("local");
            if s.description.is_empty() {
                format!("{} [{}]", s.name, owner)
            } else {
                format!("{} [{}]：{}", s.name, owner, s.description)
            }
        })
        .collect::<Vec<_>>()
        .join("\n"))
}

// ============================================================================
// Custom AgentBackend adapter wrapping mr-li's OpenRouter backend
// (OpenCode V2 is now handled natively by cli-hub-core's built-in OpenCodeBackend)
// ============================================================================

struct OpenRouterHubBackend {
    openrouter: Arc<OpenRouterBackend>,
}

impl AgentBackend for OpenRouterHubBackend {
    fn create_session<'a>(
        &'a self,
        _preview_key: &'a str,
        _agent_id: &'a str,
        _agent_cfg: &'a AgentConfig,
        opts: &'a SessionOptions,
        _cwd: &'a Path,
    ) -> BoxFuture<'a, Result<SessionCreated>> {
        Box::pin(async move {
            let raw = self.openrouter.create(opts.model.as_deref()).await?;
            Ok(SessionCreated {
                raw_session_id: raw,
                available_models: Vec::new(),
            })
        })
    }

    fn resume_session<'a>(
        &'a self,
        _qualified_session_id: &'a str,
        _agent_id: &'a str,
        _agent_cfg: &'a AgentConfig,
        raw_session_id: &'a str,
        _opts: &'a SessionOptions,
        _cwd: &'a Path,
    ) -> BoxFuture<'a, Result<SessionCreated>> {
        Box::pin(async move {
            self.openrouter.validate(raw_session_id).await?;
            Ok(SessionCreated {
                raw_session_id: raw_session_id.to_string(),
                available_models: Vec::new(),
            })
        })
    }

    fn is_live<'a>(&'a self, _qualified_session_id: &'a str) -> BoxFuture<'a, bool> {
        Box::pin(async { true })
    }

    fn bind_session_id<'a>(
        &'a self,
        _preview_key: &'a str,
        _qualified_session_id: &'a str,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async {})
    }

    fn prompt<'a, 'b>(
        &'a self,
        qualified_session_id: &'a str,
        req: &'a PromptRequest,
        _handler: Arc<dyn InteractionHandler>,
        progress: Option<&'a mut ProgressObserver<'b>>,
    ) -> BoxFuture<'a, Result<String>> {
        Box::pin(async move {
            let (_, raw) = decode_session_id(qualified_session_id)?;
            let files: Vec<Value> = req
                .images
                .iter()
                .map(|img| {
                    json!({
                        "mime": img.mime_type,
                        "uri": format!("data:{};base64,{}", img.mime_type, img.base64_data),
                    })
                })
                .collect();
            self.openrouter
                .prompt_with_progress(&raw, &req.text, None, &files, progress)
                .await
        })
    }

    fn set_model<'a>(
        &'a self,
        _qualified_session_id: &'a str,
        _model_id: &'a str,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    fn models<'a>(
        &'a self,
        _qualified_session_id: &'a str,
    ) -> BoxFuture<'a, Result<Vec<ModelInfo>>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn abort<'a>(&'a self, qualified_session_id: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let (_, raw) = decode_session_id(qualified_session_id)?;
            self.openrouter.abort(&raw).await
        })
    }
}
