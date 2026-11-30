use crate::{
    agent::{ProgressObserver, mcp_servers_for, rpc::Rpc},
    config::Config,
};
use anyhow::{Context, Result, bail, ensure};
use futures_util::StreamExt;
use openrouter_rs::{
    OpenRouterClient,
    api::chat::{ChatCompletionRequest, Message},
    types::{Role, Tool},
};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    process::Command,
    sync::{Mutex as AsyncMutex, oneshot},
};
use uuid::Uuid;

pub const MODEL: &str = "openrouter/free";
const MAX_HISTORY_MESSAGES: usize = 40;
const MAX_TEXT: usize = 2 * 1024 * 1024;
const MAX_TOOL_STEPS: usize = 6;
const MCP_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_SKILL_BYTES: usize = 16 * 1024;
const READ_SKILL_TOOL: &str = "read_skill";

#[derive(Clone, Debug)]
struct SkillEntry {
    name: String,
    description: String,
    path: PathBuf,
}

struct McpToolBinding {
    rpc: Arc<Rpc>,
    original_name: String,
}

#[derive(Default)]
struct McpPool {
    initialized: bool,
    tools: Vec<Tool>,
    bindings: HashMap<String, McpToolBinding>,
}

struct Session {
    history: AsyncMutex<Vec<Message>>,
    active: Mutex<bool>,
    cancel: Mutex<Option<oneshot::Sender<()>>>,
}

pub struct OpenRouterBackend {
    cfg: Arc<Config>,
    sessions: AsyncMutex<HashMap<String, Arc<Session>>>,
    mcp: AsyncMutex<McpPool>,
}

impl OpenRouterBackend {
    pub fn new(cfg: Arc<Config>) -> Self {
        Self {
            cfg,
            sessions: Default::default(),
            mcp: Default::default(),
        }
    }

    pub fn configured(&self) -> bool {
        !self.cfg.openrouter_api_key.trim().is_empty()
    }

    fn validate_model(selected: Option<&str>) -> Result<&'static str> {
        match selected {
            None | Some("") | Some("auto") | Some(MODEL) => Ok(MODEL),
            Some(other) => bail!("OpenRouter 仅允许使用免费模型 {MODEL}，不支持 {other}"),
        }
    }

    fn client(&self) -> Result<OpenRouterClient> {
        let api_key = self.cfg.openrouter_api_key.trim();
        ensure!(
            !api_key.is_empty(),
            "未配置 OPENROUTER_API_KEY，请在当前环境或 .env 中配置"
        );
        OpenRouterClient::builder()
            .api_key(api_key)
            .build()
            .context("无法初始化 OpenRouter 客户端")
    }

    async fn ensure_mcp_tools(&self) -> Vec<Tool> {
        let mut pool = self.mcp.lock().await;
        if pool.initialized {
            let mut alive = true;
            for binding in pool.bindings.values() {
                if !binding.rpc.alive().await {
                    alive = false;
                    break;
                }
            }
            if alive {
                return pool.tools.clone();
            }
            pool.tools.clear();
            pool.bindings.clear();
        }
        pool.initialized = true;
        let Ok(servers) = mcp_servers_for(&self.cfg) else {
            return Vec::new();
        };
        let Some(list) = servers.as_array() else {
            return Vec::new();
        };
        for server in list {
            let Some(server_name) = server["name"].as_str() else {
                continue;
            };
            let Some(cmd) = server["command"].as_str() else {
                continue;
            };
            let mut command = Command::new(cmd);
            if let Some(args) = server["args"].as_array() {
                for arg in args.iter().filter_map(Value::as_str) {
                    command.arg(arg);
                }
            }
            if let Some(envs) = server["env"].as_array() {
                for entry in envs {
                    if let (Some(k), Some(v)) = (entry["name"].as_str(), entry["value"].as_str()) {
                        command.env(k, v);
                    }
                }
            }
            command.current_dir(&self.cfg.workspace);
            let Ok(rpc) = Rpc::spawn(&mut command) else {
                tracing::warn!(server = server_name, "OpenRouter MCP 服务启动失败，已跳过");
                continue;
            };
            let init = rpc
                .request(
                    "initialize",
                    json!({
                        "protocolVersion": "2024-11-05",
                        "capabilities": {},
                        "clientInfo": {"name": "mr-li-openrouter", "version": env!("CARGO_PKG_VERSION")}
                    }),
                    MCP_TIMEOUT,
                )
                .await;
            if init.is_err() {
                let _ = rpc.kill().await;
                tracing::warn!(server = server_name, "OpenRouter MCP 初始化失败，已跳过");
                continue;
            }
            let _ = rpc.notify("notifications/initialized", json!({})).await;
            let Ok(listed) = rpc.request("tools/list", json!({}), MCP_TIMEOUT).await else {
                let _ = rpc.kill().await;
                continue;
            };
            let Some(tools) = listed["tools"].as_array() else {
                continue;
            };
            for item in tools {
                let Some(orig_name) = item["name"].as_str() else {
                    continue;
                };
                let exposed_name = sanitize_tool_name(server_name, orig_name);
                if pool.bindings.contains_key(&exposed_name) {
                    continue;
                }
                let description = item["description"].as_str().unwrap_or(orig_name);
                let schema = if item["inputSchema"].is_object() {
                    item["inputSchema"].clone()
                } else {
                    json!({"type": "object", "properties": {}})
                };
                pool.tools.push(Tool::new(&exposed_name, description, schema));
                pool.bindings.insert(
                    exposed_name,
                    McpToolBinding {
                        rpc: rpc.clone(),
                        original_name: orig_name.to_string(),
                    },
                );
            }
        }
        pool.tools.clone()
    }

    async fn call_tool(&self, name: &str, args_raw: &str, skills: &[SkillEntry]) -> String {
        let args: Value = serde_json::from_str(args_raw).unwrap_or_else(|_| json!({}));
        if name == READ_SKILL_TOOL {
            let target = args["name"].as_str().unwrap_or("").trim();
            return match skills.iter().find(|s| s.name == target) {
                Some(skill) => read_skill_file(&skill.path),
                None => format!("未找到名为 {target} 的 skill"),
            };
        }
        let binding = {
            let pool = self.mcp.lock().await;
            pool.bindings
                .get(name)
                .map(|b| (b.rpc.clone(), b.original_name.clone()))
        };
        let Some((rpc, orig_name)) = binding else {
            return format!("未知工具: {name}");
        };
        match rpc
            .request(
                "tools/call",
                json!({"name": orig_name, "arguments": args}),
                MCP_TIMEOUT,
            )
            .await
        {
            Ok(result) => extract_mcp_text(&result),
            Err(e) => format!("工具 {name} 执行失败: {e}"),
        }
    }

    pub async fn create(&self, selected: Option<&str>) -> Result<String> {
        let _ = self.client()?;
        let _ = Self::validate_model(selected)?;
        let raw = Uuid::new_v4().to_string();
        let mut sessions = self.sessions.lock().await;
        if sessions.len() >= 16 {
            if let Some(evict) = sessions
                .iter()
                .find(|(_, s)| !*s.active.lock().unwrap())
                .map(|(k, _)| k.clone())
            {
                sessions.remove(&evict);
            }
        }
        sessions.insert(
            raw.clone(),
            Arc::new(Session {
                history: AsyncMutex::new(Vec::new()),
                active: Mutex::new(false),
                cancel: Mutex::new(None),
            }),
        );
        Ok(raw)
    }

    pub async fn validate(&self, raw: &str) -> Result<()> {
        let _ = self.client()?;
        ensure!(
            self.sessions.lock().await.contains_key(raw),
            "OpenRouter 会话已失效，请用 /new 创建新会话"
        );
        Ok(())
    }

    pub async fn prompt_with_progress(
        &self,
        raw: &str,
        text: &str,
        selected: Option<&str>,
        files: &[Value],
        mut progress: Option<&mut ProgressObserver<'_>>,
    ) -> Result<String> {
        ensure!(
            files.is_empty(),
            "当前 OpenRouter 后端暂不支持图片或附件，请切换 Agent"
        );
        let model = Self::validate_model(selected)?;
        let client = self.client()?;
        let session = self
            .sessions
            .lock()
            .await
            .get(raw)
            .cloned()
            .context("OpenRouter 会话已失效，请用 /new 创建新会话")?;

        let (cancel_tx, mut cancel_rx) = oneshot::channel();
        {
            let mut active = session.active.lock().unwrap();
            ensure!(!*active, "此 Agent 会话已有任务");
            *active = true;
            *session.cancel.lock().unwrap() = Some(cancel_tx);
        }

        let skills = discover_skills(&self.cfg.workspace);
        let mut tools = self.ensure_mcp_tools().await;
        if !skills.is_empty() {
            tools.push(Tool::new(
                READ_SKILL_TOOL,
                "读取指定名称的 SKILL.md 详细操作说明",
                json!({
                    "type": "object",
                    "properties": {
                        "name": {"type": "string", "description": "Skill 名称"}
                    },
                    "required": ["name"]
                }),
            ));
        }
        let base_messages = {
            let history = session.history.lock().await;
            let mut msgs = Vec::with_capacity(history.len() + 2);
            if let Some(sys) = build_system_prompt(&skills, !tools.is_empty()) {
                msgs.push(Message::new(Role::System, sys));
            }
            msgs.extend(history.iter().cloned());
            msgs.push(Message::new(Role::User, text));
            msgs
        };

        let run = async {
            if !tools.is_empty() {
                let mut messages = base_messages.clone();
                for step in 0..MAX_TOOL_STEPS {
                    let request = ChatCompletionRequest::builder()
                        .model(model)
                        .messages(messages.clone())
                        .tools(tools.clone())
                        .build()
                        .context("构建 OpenRouter 工具请求失败")?;

                    let chat = client.chat();
                    let resp = tokio::select! {
                        biased;
                        _ = &mut cancel_rx => bail!("OpenRouter 任务已取消"),
                        res = chat.create(&request) => res,
                    };

                    let response = match resp {
                        Ok(r) => r,
                        Err(e) if step == 0 => {
                            tracing::warn!(
                                error = %e,
                                "OpenRouter 带 tools 请求失败，自动降级为纯对话模式"
                            );
                            return stream_plain_chat(
                                &client,
                                model,
                                base_messages,
                                &mut cancel_rx,
                                progress,
                            )
                            .await;
                        }
                        Err(e) => bail!("OpenRouter 请求失败: {e}"),
                    };

                    let choice = response
                        .choices
                        .first()
                        .context("OpenRouter 未返回有效选项")?;
                    let calls = choice.tool_calls().unwrap_or(&[]).to_vec();
                    if calls.is_empty() {
                        let content = choice.content().unwrap_or("").trim().to_string();
                        ensure!(!content.is_empty(), "OpenRouter 未返回有效内容");
                        if let Some(observer) = progress.as_deref_mut() {
                            observer(&content);
                        }
                        return Ok(content);
                    }

                    let assistant_text = choice.content().unwrap_or("").to_string();
                    messages.push(Message::assistant_with_tool_calls(
                        assistant_text,
                        calls.clone(),
                    ));

                    for call in calls {
                        if let Some(observer) = progress.as_deref_mut() {
                            observer(&format!("正在调用工具：{}…", call.function.name));
                        }
                        let tool_output = tokio::select! {
                            biased;
                            _ = &mut cancel_rx => bail!("OpenRouter 任务已取消"),
                            out = self.call_tool(&call.function.name, &call.function.arguments, &skills) => out,
                        };
                        messages.push(Message::tool_response(&call.id, tool_output));
                    }
                }
                bail!("OpenRouter 工具调用步数超过上限");
            }

            stream_plain_chat(&client, model, base_messages, &mut cancel_rx, progress).await
        };

        let result = tokio::time::timeout(self.cfg.task_timeout, run).await;
        *session.cancel.lock().unwrap() = None;
        *session.active.lock().unwrap() = false;

        match result {
            Ok(Ok(reply)) => {
                let mut history = session.history.lock().await;
                history.push(Message::new(Role::User, text));
                history.push(Message::new(Role::Assistant, reply.as_str()));
                if history.len() > MAX_HISTORY_MESSAGES {
                    let drop_count = history.len() - MAX_HISTORY_MESSAGES;
                    history.drain(0..drop_count);
                }
                Ok(reply)
            }
            Ok(Err(e)) => Err(e),
            Err(_) => bail!("OpenRouter 任务超时，请稍后重试"),
        }
    }

    pub async fn abort(&self, raw: &str) -> Result<()> {
        if let Some(session) = self.sessions.lock().await.get(raw).cloned() {
            if let Some(tx) = session.cancel.lock().unwrap().take() {
                let _ = tx.send(());
            }
        }
        Ok(())
    }
}

async fn stream_plain_chat(
    client: &OpenRouterClient,
    model: &str,
    messages: Vec<Message>,
    cancel_rx: &mut oneshot::Receiver<()>,
    mut progress: Option<&mut ProgressObserver<'_>>,
) -> Result<String> {
    let request = ChatCompletionRequest::builder()
        .model(model)
        .messages(messages)
        .build()
        .context("构建 OpenRouter 请求失败")?;

    let mut stream = client
        .chat()
        .stream(&request)
        .await
        .map_err(|e| anyhow::anyhow!("OpenRouter 请求失败: {e}"))?;
    let mut output = String::new();
    loop {
        tokio::select! {
            biased;
            _ = &mut *cancel_rx => {
                bail!("OpenRouter 任务已取消");
            }
            item = stream.next() => {
                let Some(event) = item else {
                    break;
                };
                let chunk = event.map_err(|e| anyhow::anyhow!("读取 OpenRouter 流式响应失败: {e}"))?;
                if let Some(delta) = chunk.choices.first().and_then(|c| c.content()) {
                    if !delta.is_empty() && output.len() + delta.len() <= MAX_TEXT {
                        output.push_str(delta);
                        if let Some(observer) = progress.as_deref_mut() {
                            observer(&output);
                        }
                    }
                }
            }
        }
    }
    let trimmed = output.trim().to_string();
    ensure!(!trimmed.is_empty(), "OpenRouter 未返回有效内容");
    Ok(trimmed)
}

fn sanitize_tool_name(server: &str, tool: &str) -> String {
    let raw = format!("{server}_{tool}");
    let mut out: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if out.len() > 64 {
        out.truncate(64);
    }
    out
}

fn extract_mcp_text(result: &Value) -> String {
    if let Some(items) = result["content"].as_array() {
        let texts: Vec<&str> = items
            .iter()
            .filter_map(|item| item["text"].as_str())
            .collect();
        if !texts.is_empty() {
            return texts.join("\n");
        }
    }
    serde_json::to_string(result).unwrap_or_else(|_| "{}".into())
}

fn discover_skills(workspace: &Path) -> Vec<SkillEntry> {
    let mut roots = vec![
        workspace.join(".agents/skills"),
        workspace.join(".opencode/skills"),
        workspace.join("skills"),
    ];
    if let Ok(home) = std::env::var("HOME") {
        roots.push(PathBuf::from(home).join(".agents/skills"));
    }
    let mut seen = HashMap::new();
    for root in roots {
        let Ok(entries) = std::fs::read_dir(root) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path().join("SKILL.md");
            if !path.is_file() {
                continue;
            }
            if let Some(skill) = parse_skill_frontmatter(&path) {
                seen.entry(skill.name.clone()).or_insert(skill);
                if seen.len() >= 32 {
                    break;
                }
            }
        }
    }
    let mut skills: Vec<SkillEntry> = seen.into_values().collect();
    skills.sort_by(|a, b| a.name.cmp(&b.name));
    skills
}

fn parse_skill_frontmatter(path: &Path) -> Option<SkillEntry> {
    let content = std::fs::read_to_string(path).ok()?;
    let mut lines = content.lines();
    if lines.next()?.trim() != "---" {
        return None;
    }
    let mut name = None;
    let mut description = None;
    for line in lines {
        let trimmed = line.trim();
        if trimmed == "---" {
            break;
        }
        if let Some(rest) = trimmed.strip_prefix("name:") {
            name = Some(rest.trim().trim_matches('"').trim_matches('\'').to_string());
        } else if let Some(rest) = trimmed.strip_prefix("description:") {
            description = Some(rest.trim().trim_matches('"').trim_matches('\'').to_string());
        }
    }
    let name = name.filter(|s| !s.is_empty())?;
    let description = description.unwrap_or_default();
    Some(SkillEntry {
        name,
        description,
        path: path.to_path_buf(),
    })
}

fn read_skill_file(path: &Path) -> String {
    match std::fs::read_to_string(path) {
        Ok(mut text) => {
            if text.len() > MAX_SKILL_BYTES {
                let mut end = MAX_SKILL_BYTES;
                while !text.is_char_boundary(end) {
                    end -= 1;
                }
                text.truncate(end);
                text.push_str("\n...[已截断]");
            }
            text
        }
        Err(e) => format!("读取 skill 失败: {e}"),
    }
}

fn build_system_prompt(skills: &[SkillEntry], has_tools: bool) -> Option<String> {
    if skills.is_empty() && !has_tools {
        return None;
    }
    let mut prompt = String::from("你是李老师，请用简洁自然的中文回答。");
    if has_tools {
        prompt.push_str("需要查询设备、家居、拍照、提醒或执行特定技能时，请优先调用提供的工具。");
    }
    if !skills.is_empty() {
        prompt.push_str("\n\n可用 Skills（如需遵循某个 skill 的流程，请先调用 read_skill 工具读取详情）：\n");
        for skill in skills {
            if skill.description.is_empty() {
                prompt.push_str(&format!("- {}\n", skill.name));
            } else {
                prompt.push_str(&format!("- {}: {}\n", skill.name, skill.description));
            }
        }
    }
    Some(prompt)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_openrouter_free_model_only() {
        assert_eq!(OpenRouterBackend::validate_model(None).unwrap(), MODEL);
        assert_eq!(OpenRouterBackend::validate_model(Some("")).unwrap(), MODEL);
        assert_eq!(
            OpenRouterBackend::validate_model(Some("auto")).unwrap(),
            MODEL
        );
        assert_eq!(
            OpenRouterBackend::validate_model(Some("openrouter/free")).unwrap(),
            MODEL
        );
        assert!(OpenRouterBackend::validate_model(Some("openai/gpt-4o")).is_err());
        assert!(OpenRouterBackend::validate_model(Some("anthropic/claude-3.5-sonnet")).is_err());
    }

    #[test]
    fn discovers_and_parses_workspace_skills() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("mr-li-skill-test-{}", Uuid::new_v4()));
        let skill_dir = dir.join(".agents/skills/demo-skill");
        std::fs::create_dir_all(&skill_dir)?;
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: demo-skill\ndescription: 示例技能\n---\n# Demo\n步骤1\n",
        )?;
        let skills = discover_skills(&dir);
        let found = skills.iter().find(|s| s.name == "demo-skill").unwrap();
        assert_eq!(found.description, "示例技能");
        assert!(read_skill_file(&found.path).contains("步骤1"));
        let sys = build_system_prompt(&skills, true).unwrap();
        assert!(sys.contains("demo-skill: 示例技能"));
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[tokio::test]
    async fn requires_api_key_and_tracks_sessions() -> Result<()> {
        let mut cfg = Config::fixture();
        cfg.openrouter_api_key.clear();
        let backend = OpenRouterBackend::new(Arc::new(cfg.clone()));
        assert!(!backend.configured());
        assert!(backend.create(None).await.is_err());

        cfg.openrouter_api_key = "sk-or-test".into();
        let backend = OpenRouterBackend::new(Arc::new(cfg));
        assert!(backend.configured());
        let id = backend.create(Some("openrouter/free")).await?;
        backend.validate(&id).await?;
        assert!(backend.validate("missing").await.is_err());
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires live OPENROUTER_API_KEY and network access"]
    async fn live_openrouter_free_smoke() -> Result<()> {
        let mut cfg = Config::fixture();
        cfg.openrouter_api_key = std::env::var("OPENROUTER_API_KEY")?;
        let backend = OpenRouterBackend::new(Arc::new(cfg));
        let id = backend.create(Some("openrouter/free")).await?;
        let reply = backend
            .prompt_with_progress(&id, "Reply with OK only.", Some("openrouter/free"), &[], None)
            .await?;
        assert!(!reply.trim().is_empty());
        Ok(())
    }
}
