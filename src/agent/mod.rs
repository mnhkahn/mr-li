//! Agent boundary powered by `cli-hub-core`: session IDs, cancellation, free-model policy,
//! and interactive forms are decoupled from underlying wire protocols.

pub(crate) mod openrouter;
mod rpc;

use crate::{config::Config, hub, opencode::OpenCode};
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use cli_hub_core::{
    CliHub,
    agent::{
        BoxFuture, ImageAttachment, InteractionHandler, PermissionDecision, PermissionRequest,
        PromptRequest, QuestionRequest, SessionOptions, decode_session_id, encode_session_id,
    },
};
use openrouter::OpenRouterBackend;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::oneshot;

pub(crate) type ProgressObserver<'a> = dyn FnMut(&str) + Send + 'a;
pub use rpc::worker;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    OpenCode,
    Antigravity,
    Kilo,
    Trae,
    Cline,
    OpenRouter,
}

impl Kind {
    pub const ALL: [Self; 6] = [
        Self::OpenCode,
        Self::Antigravity,
        Self::Kilo,
        Self::Trae,
        Self::Cline,
        Self::OpenRouter,
    ];
    pub fn id(self) -> &'static str {
        match self {
            Self::OpenCode => "opencode",
            Self::Antigravity => "antigravity",
            Self::Kilo => "kilo",
            Self::Trae => "trae",
            Self::Cline => "cline",
            Self::OpenRouter => "openrouter",
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            Self::OpenCode => "OpenCode",
            Self::Antigravity => "Antigravity CLI",
            Self::Kilo => "Kilo CLI",
            Self::Trae => "TRAE 国内版",
            Self::Cline => "Cline CLI",
            Self::OpenRouter => "OpenRouter",
        }
    }
    pub fn parse(s: &str) -> Result<Self> {
        let s = if s == "gemini" { "antigravity" } else { s };
        Self::ALL
            .into_iter()
            .find(|k| k.id() == s)
            .context("Agent 选项无效")
    }
    pub fn transport(self) -> &'static str {
        match self {
            Self::OpenCode => "HTTP",
            Self::Trae => "app-server / stdio",
            Self::OpenRouter => "HTTPS API",
            _ => "ACP / stdio",
        }
    }
}

fn qualified(kind: Kind, raw: &str) -> String {
    format!("agent_{}_{}", kind.id(), URL_SAFE_NO_PAD.encode(raw))
}

fn split(id: &str) -> Result<(Kind, String)> {
    if !id.starts_with("agent_") {
        return Ok((Kind::OpenCode, id.into()));
    }
    let (kind, raw) = id[6..].split_once('_').context("Agent 会话格式无效")?;
    let kind = Kind::parse(kind)?;
    ensure!(kind != Kind::OpenCode, "Agent 会话格式无效");
    let raw = String::from_utf8(URL_SAFE_NO_PAD.decode(raw)?)?;
    ensure!(!raw.is_empty() && raw.len() < 1024, "Agent 会话标识无效");
    Ok((kind, raw))
}

fn to_hub_session_id(mr_li_id: &str) -> Result<(Kind, String, String)> {
    let (kind, raw) = split(mr_li_id)?;
    let hub_id = encode_session_id(kind.id(), &raw);
    Ok((kind, raw, hub_id))
}

struct PendingForm {
    reply_tx: oneshot::Sender<Value>,
    value: Value,
}

type FormsMap = Arc<Mutex<HashMap<String, HashMap<String, PendingForm>>>>;

struct MrLiInteractionHandler {
    mr_li_session_id: String,
    forms: FormsMap,
}

impl InteractionHandler for MrLiInteractionHandler {
    fn on_permission(&self, req: PermissionRequest) -> BoxFuture<'_, PermissionDecision> {
        Box::pin(async move {
            if let Some(opt) = req
                .options
                .iter()
                .find(|o| o["kind"] == "allow_once")
                .and_then(|o| o["optionId"].as_str())
            {
                PermissionDecision::SelectOption(opt.to_owned())
            } else {
                PermissionDecision::Cancel
            }
        })
    }

    fn on_question(&self, req: QuestionRequest) -> BoxFuture<'_, Option<Value>> {
        Box::pin(async move {
            let p = &req.raw["params"];
            let questions = p["questions"].as_array()?;
            let mut fields = Vec::with_capacity(questions.len());
            for q in questions {
                if q["isSecret"] == true {
                    return None;
                }
                let options = q["options"]
                    .as_array()
                    .map(|opts| {
                        opts.iter()
                            .map(|o| json!({"label": o["label"], "value": o["label"]}))
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                fields.push(json!({
                    "key": q["id"],
                    "type": if q["multiSelect"] == true { "multiselect" } else { "string" },
                    "required": true,
                    "title": q["header"],
                    "description": q["question"],
                    "custom": q["isOther"] == true || q["options"].is_null(),
                    "options": options,
                }));
            }
            if fields.is_empty() || fields.len() > 20 {
                return None;
            }
            let token = uuid::Uuid::new_v4().simple().to_string();
            let (tx, rx) = oneshot::channel();
            {
                let mut all = self.forms.lock().unwrap();
                let session_forms = all.entry(self.mr_li_session_id.clone()).or_default();
                if session_forms.len() >= 20 {
                    return None;
                }
                session_forms.insert(
                    token.clone(),
                    PendingForm {
                        reply_tx: tx,
                        value: json!({
                            "id": token,
                            "sessionID": self.mr_li_session_id,
                            "title": "Agent 需要补充信息",
                            "fields": fields,
                        }),
                    },
                );
            }
            rx.await.ok()
        })
    }
}

pub struct AgentHub {
    cfg: Arc<Config>,
    pub hub: CliHub,
    pub open: Arc<OpenCode>,
    openrouter: Arc<OpenRouterBackend>,
    forms: FormsMap,
}

impl AgentHub {
    pub fn new(cfg: Arc<Config>) -> Result<Self> {
        let open = Arc::new(OpenCode::new(cfg.clone())?);
        let openrouter = Arc::new(OpenRouterBackend::new(cfg.clone()));
        let cline_mcp = cline_mcp_settings(&cfg)
            .ok()
            .map(|p| p.to_string_lossy().into_owned());
        let cli_hub = hub::build(cfg.clone(), openrouter.clone(), cline_mcp)?;
        Ok(Self {
            cfg,
            hub: cli_hub,
            open,
            openrouter,
            forms: Default::default(),
        })
    }

    pub fn binary(&self, kind: Kind) -> &str {
        match kind {
            Kind::OpenCode => &self.cfg.opencode_bin,
            Kind::Antigravity => &self.cfg.antigravity_bin,
            Kind::Kilo => &self.cfg.kilo_bin,
            Kind::Trae => &self.cfg.trae_bin,
            Kind::Cline => &self.cfg.cline_bin,
            Kind::OpenRouter => "",
        }
    }

    pub fn installed(&self, kind: Kind) -> bool {
        if kind == Kind::OpenRouter {
            return self.openrouter.configured();
        }
        cli_hub_core::config::is_executable_available(self.binary(kind))
    }

    pub fn diagnostics(&self) -> String {
        Kind::ALL
            .iter()
            .map(|k| {
                let status = if *k == Kind::OpenRouter {
                    if self.installed(*k) {
                        "已配置 OPENROUTER_API_KEY（固定使用 openrouter/free）"
                    } else {
                        "未配置 OPENROUTER_API_KEY"
                    }
                } else if self.installed(*k) {
                    "已找到程序（登录与额度待实际请求确认）"
                } else {
                    "未安装或路径不可用"
                };
                format!("{} · {} · {}", k.name(), k.transport(), status)
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn mcp_servers_vec(&self) -> Result<Vec<Value>> {
        Ok(mcp_servers_for(&self.cfg)?
            .as_array()
            .cloned()
            .unwrap_or_default())
    }

    async fn select_free(
        &self,
        kind: Kind,
        hub_session_id: &str,
        preferred: Option<&str>,
    ) -> Result<()> {
        let models = self.hub.agents().models(hub_session_id).await?;
        let model = match kind {
            Kind::Antigravity => {
                let model = "gemini-3.8-flash-high";
                ensure!(
                    models.iter().any(|m| m.id == model),
                    "Antigravity 未提供免费档 Gemini 3.8 Flash 模型，不会切换到其他模型"
                );
                model.to_owned()
            }
            Kind::Kilo => "kilo/kilo-auto/free".to_owned(),
            Kind::Cline => {
                let catalog = self.cline_catalog().await?;
                let preferred = preferred.unwrap_or(&self.cfg.cline_model);
                let session_json = json!({
                    "models": {
                        "availableModels": models.iter().map(|m| json!({"modelId": m.id})).collect::<Vec<_>>()
                    }
                });
                cline_choice(
                    &catalog,
                    &session_json,
                    if preferred == "auto" { "" } else { preferred },
                )?
            }
            _ => return Ok(()),
        };
        self.hub.agents().set_model(hub_session_id, &model).await?;
        Ok(())
    }

    pub async fn create_for(&self, kind: Kind, selected: Option<&str>) -> Result<String> {
        if kind == Kind::OpenCode {
            return self.open.create(selected).await;
        }
        if kind == Kind::OpenRouter {
            let raw = self.openrouter.create(selected).await?;
            return Ok(qualified(Kind::OpenRouter, &raw));
        }
        let mcp_servers = self.mcp_servers_vec()?;
        let hub_id = self
            .hub
            .agents()
            .create_session(
                kind.id(),
                SessionOptions {
                    cwd: Some(self.cfg.workspace.clone()),
                    model: None,
                    mcp_servers,
                },
            )
            .await
            .with_context(|| {
                format!(
                    "{} 无法创建会话，请在部署用户下先登录；额度或账号权限不足时不会切换到付费后端",
                    kind.name()
                )
            })?;

        self.select_free(kind, &hub_id, selected).await?;
        let (_, raw) = decode_session_id(&hub_id)?;
        Ok(qualified(kind, &raw))
    }

    pub async fn validate_session(&self, id: &str) -> Result<()> {
        let (kind, raw, hub_id) = to_hub_session_id(id)?;
        if kind == Kind::OpenCode {
            self.open.get(&format!("/api/session/{id}")).await?;
        } else if kind == Kind::OpenRouter {
            self.openrouter.validate(&raw).await?;
        } else {
            self.hub.agents().ensure_session(&hub_id).await?;
        }
        Ok(())
    }

    pub async fn prompt(&self, id: &str, text: &str, selected: Option<&str>) -> Result<String> {
        self.prompt_with_files(id, text, selected, &[]).await
    }

    pub async fn prompt_with_files(
        &self,
        id: &str,
        text: &str,
        selected: Option<&str>,
        files: &[Value],
    ) -> Result<String> {
        self.prompt_with_progress(id, text, selected, files, None)
            .await
    }

    pub async fn prompt_with_progress(
        &self,
        id: &str,
        text: &str,
        selected: Option<&str>,
        files: &[Value],
        progress: Option<&mut ProgressObserver<'_>>,
    ) -> Result<String> {
        let (kind, raw, hub_id) = to_hub_session_id(id)?;
        if kind == Kind::OpenCode {
            return match progress {
                Some(observer) => {
                    self.open
                        .prompt_with_progress(id, text, selected, files, Some(observer))
                        .await
                }
                None => self.open.prompt_with_files(id, text, selected, files).await,
            };
        }
        if kind == Kind::OpenRouter {
            return self
                .openrouter
                .prompt_with_progress(&raw, text, selected, files, progress)
                .await;
        }

        ensure!(
            files.is_empty() || kind != Kind::Trae,
            "当前 TRAE 后端暂不支持图片，请切换 Agent"
        );

        // Ensure session is live/resumed before model check.
        self.hub.agents().ensure_session(&hub_id).await?;
        if kind == Kind::Cline {
            self.select_free(kind, &hub_id, selected).await?;
        }

        let mut images = Vec::with_capacity(files.len());
        for file in files {
            let uri = file["uri"].as_str().context("图片缺少 URI")?;
            let (_, data) = uri.split_once(',').context("图片 URI 无效")?;
            let mime = file["mime"].as_str().unwrap_or("image/png").to_string();
            images.push(ImageAttachment {
                mime_type: mime,
                base64_data: data.to_string(),
            });
        }

        let req = PromptRequest {
            text: text.to_string(),
            images,
            timeout: self.cfg.task_timeout,
        };
        let handler = Arc::new(MrLiInteractionHandler {
            mr_li_session_id: id.to_string(),
            forms: self.forms.clone(),
        });

        let result = self
            .hub
            .agents()
            .prompt_with_handler(&hub_id, req, handler, progress)
            .await;

        self.forms.lock().unwrap().remove(id);
        match result {
            Ok(text) => Ok(text),
            Err(e) => {
                let _ = self.hub.agents().abort(&hub_id).await;
                let msg = e.to_string();
                if msg.contains("timed out") {
                    anyhow::bail!("Agent 任务超时，进程已停止；请用 /new 创建新会话");
                }
                Err(e)
            }
        }
    }

    pub async fn abort(&self, id: &str) -> Result<()> {
        let (kind, raw, hub_id) = to_hub_session_id(id)?;
        if kind == Kind::OpenCode {
            return self.open.abort(id).await;
        }
        if kind == Kind::OpenRouter {
            return self.openrouter.abort(&raw).await;
        }
        self.forms.lock().unwrap().remove(id);
        self.hub
            .agents()
            .abort(&hub_id)
            .await
            .map_err(|_| crate::opencode::AbortUnconfirmed.into())
    }

    pub async fn forms(&self, id: &str) -> Result<Value> {
        if split(id)?.0 == Kind::OpenCode {
            return self.open.get(&format!("/api/session/{id}/form")).await;
        }
        Ok(self
            .forms
            .lock()
            .unwrap()
            .get(id)
            .map(|map| Value::Array(map.values().map(|f| f.value.clone()).collect()))
            .unwrap_or(json!([])))
    }

    pub async fn answer_form(&self, id: &str, form: &str, answer: Option<Value>) -> Result<()> {
        if split(id)?.0 == Kind::OpenCode {
            if let Some(answer) = answer {
                self.open
                    .post(
                        &format!("/api/session/{id}/form/{form}/reply"),
                        json!({"answer": answer}),
                    )
                    .await?;
            } else {
                self.open
                    .delete(&format!("/api/session/{id}/form/{form}"))
                    .await?;
            }
            return Ok(());
        }
        let answer = answer.context("此 Agent 的提问不能单独取消，请用 /stop 停止任务")?;
        let pending = {
            let mut all = self.forms.lock().unwrap();
            let session_forms = all.get_mut(id).context("Agent 表单已失效")?;
            session_forms.remove(form).context("提问已处理或失效")?
        };

        let mut answers = serde_json::Map::new();
        for field in pending.value["fields"].as_array().context("提问字段无效")? {
            let key = field["key"].as_str().context("提问字段无效")?;
            let input = answer.get(key).context("提问答案缺失")?;
            let values = if let Some(v) = input.as_array() {
                v.clone()
            } else {
                vec![input.clone()]
            };
            ensure!(values.iter().all(Value::is_string), "提问答案必须是文字");
            answers.insert(key.into(), json!({"answers": values}));
        }
        pending
            .reply_tx
            .send(json!({"answers": answers}))
            .map_err(|_| anyhow::anyhow!("Agent 提问通道已关闭"))?;
        Ok(())
    }

    pub async fn cline_catalog(&self) -> Result<Value> {
        let response = reqwest::Client::new()
            .get("https://api.cline.bot/api/v1/ai/cline/recommended-models")
            .timeout(Duration::from_secs(15))
            .send()
            .await
            .context("无法获取 Cline 官方免费模型目录")?;
        let mut response = response.error_for_status()?;
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            ensure!(
                bytes.len() + chunk.len() <= 2 * 1024 * 1024,
                "Cline 模型目录响应过大"
            );
            bytes.extend_from_slice(&chunk);
        }
        let catalog: Value = serde_json::from_slice(&bytes)?;
        Ok(catalog)
    }

    // OpenCode-specific capabilities stay behind this boundary.
    pub async fn catalog(&self) -> Result<Value> {
        self.open.catalog().await
    }
    pub async fn get(&self, path: &str) -> Result<Value> {
        self.open.get(path).await
    }
    pub async fn post(&self, path: &str, body: Value) -> Result<Value> {
        self.open.post(path, body).await
    }
    pub async fn approve_pending(&self, id: &str) -> Result<usize> {
        if split(id)?.0 == Kind::OpenCode {
            self.open.approve_pending(id).await
        } else {
            Ok(0)
        }
    }

    #[cfg(test)]
    pub(crate) fn mcp_servers(&self) -> Result<Value> {
        mcp_servers_for(&self.cfg)
    }
}

fn cline_mcp_settings(cfg: &Config) -> Result<std::path::PathBuf> {
    use std::{io::Write, os::unix::fs::OpenOptionsExt};
    std::fs::create_dir_all(&cfg.data_dir)?;
    let directory = cfg.data_dir.join("agents/cline");
    std::fs::create_dir_all(&directory)?;
    let directory = std::fs::canonicalize(directory)?;
    let path = directory.join("mcp-settings.json");
    let mut servers = serde_json::Map::new();
    for server in mcp_servers_for(cfg)?.as_array().unwrap() {
        let env: serde_json::Map<String, Value> = server["env"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| (e["name"].as_str().unwrap().into(), e["value"].clone()))
            .collect();
        servers.insert(
            server["name"].as_str().unwrap().into(),
            json!({
                "command": server["command"],
                "args": server["args"],
                "env": env,
                "disabled": false,
                "autoApprove": []
            }),
        );
    }
    let temporary = directory.join(format!(".mcp-{}.json", uuid::Uuid::new_v4()));
    let result = (|| -> Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)?;
        file.write_all(&serde_json::to_vec_pretty(&json!({"mcpServers": servers}))?)?;
        std::fs::rename(&temporary, &path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result.context("无法生成 Cline 内置工具配置")?;
    Ok(path)
}

pub(super) fn mcp_servers_for(cfg: &Config) -> Result<Value> {
    let mut servers = Vec::new();
    if !cfg.tablet_public_url.is_empty() {
        servers.push(json!({
            "name": "homework",
            "command": std::env::current_exe()?,
            "args": ["tablet-mcp"],
            "env": [
                {"name": "MR_LI_DATA_DIR", "value": std::fs::canonicalize(&cfg.data_dir)?},
                {"name": "MR_LI_TABLET_LISTEN", "value": cfg.tablet_listen}
            ]
        }));
    }
    if let Some(ha) = &cfg.home_assistant {
        servers.push(ha.mcp_acp()?)
    }
    servers.push(crate::builtin::mcp_acp(cfg)?);
    Ok(json!(servers))
}

fn cline_choice(catalog: &Value, session: &Value, preferred: &str) -> Result<String> {
    let free: HashSet<&str> = catalog["free"]
        .as_array()
        .context("Cline 免费模型目录格式不兼容")?
        .iter()
        .filter_map(|m| m["id"].as_str())
        .collect();
    let models = session["models"]["availableModels"]
        .as_array()
        .context("Cline 未返回模型目录，请先运行 cline auth 登录 Cline 账号")?;
    let offered = models
        .iter()
        .filter_map(|m| m["modelId"].as_str())
        .find(|id| free.contains(id) && (preferred.is_empty() || *id == preferred));
    let promo = catalog["free"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| m["id"].as_str())
        .find(|id| id.starts_with("cline-free/") && (preferred.is_empty() || *id == preferred));
    offered.or(promo).map(str::to_owned).context(
        "Cline 当前账号没有可验证的免费模型；请在 cline 中选择 Cline 账户提供方，或用 /new 刷新免费目录",
    )
}

pub fn picker(current: Kind, token: &str, switched: bool) -> Value {
    json!({
        "schema": "2.0",
        "config": {
            "update_multi": true,
            "enable_forward": false,
            "summary": {"content": format!("李老师 · Agent · {}", current.name())}
        },
        "header": {
            "title": {"tag": "plain_text", "content": "选择 Agent"},
            "template": if switched { "green" } else { "blue" }
        },
        "body": {
            "elements": [
                {"tag": "markdown", "content": format!("**{}：{}**", if switched { "已切换" } else { "当前 Agent" }, current.name())},
                {
                    "tag": "select_static",
                    "name": "agent_selector",
                    "width": "fill",
                    "initial_option": current.id(),
                    "placeholder": {"tag": "plain_text", "content": "展开选择 Agent"},
                    "options": Kind::ALL.iter().map(|k| json!({"text": {"tag": "plain_text", "content": k.name()}, "value": k.id()})).collect::<Vec<_>>(),
                    "behaviors": [{"type": "callback", "value": {"action": "select_agent", "token": token}}]
                },
                {"tag": "markdown", "text_size": "notation", "content": "选择只影响你在当前聊天的任务。各 Agent 分别保留会话；首次使用需在服务运行的电脑上安装并登录。卡片 30 分钟内有效。"}
            ]
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cline_only_accepts_live_free_models_and_never_falls_back_to_paid() {
        let catalog = json!({"free":[{"id":"free-a"}],"recommended":[{"id":"paid"}]});
        let session =
            json!({"models":{"availableModels":[{"modelId":"paid"},{"modelId":"free-a"}]}});
        assert_eq!(cline_choice(&catalog, &session, "").unwrap(), "free-a");
        assert!(cline_choice(&catalog, &session, "paid").is_err());
        assert!(cline_choice(&json!({"free":[]}), &session, "").is_err());
        assert!(
            cline_choice(
                &catalog,
                &json!({"models":{"availableModels":[{"modelId":"paid"}]}}),
                ""
            )
            .is_err()
        );
        assert!(cline_choice(&json!({}), &session, "").is_err());
        let promo = json!({"free":[{"id":"cline-free/test"}]});
        assert_eq!(
            cline_choice(&promo, &session, "").unwrap(),
            "cline-free/test"
        );
        assert!(cline_choice(&promo, &session, "paid").is_err());
        assert!(cline_choice(&json!({"free":[]}), &session, "cline-free/test").is_err());
    }
    #[test]
    fn session_ids_round_trip_without_path_injection() {
        for kind in [Kind::Antigravity, Kind::Kilo, Kind::Trae, Kind::Cline] {
            let id = qualified(kind, "a/b?c#中文");
            assert!(!id.contains('/'));
            assert_eq!(split(&id).unwrap(), (kind, "a/b?c#中文".into()));
        }
        assert_eq!(
            split("ses_legacy").unwrap(),
            (Kind::OpenCode, "ses_legacy".into())
        );
        assert!(split("agent_paid_bad").is_err());
    }
    #[test]
    fn dropdown_only_contains_supported_agents() {
        let c = picker(Kind::OpenCode, "token", false);
        let options = c["body"]["elements"][1]["options"].as_array().unwrap();
        assert_eq!(options.len(), Kind::ALL.len());
        assert!(
            options
                .iter()
                .all(|o| Kind::parse(o["value"].as_str().unwrap()).is_ok())
        );
    }
}

#[cfg(test)]
#[path = "tests.rs"]
mod protocol_tests;
