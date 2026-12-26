use crate::{
    agent::{ProgressObserver, mcp_servers_for, rpc::Rpc},
    config::Config,
};
use anyhow::{Context, Result, bail, ensure};
use futures_util::StreamExt;
use openrouter_rs::{
    OpenRouterClient,
    api::chat::{ChatCompletionRequest, Message},
    types::{Role, Tool, ToolCall, stream::UnifiedStreamEvent},
};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};
use tokio::{
    process::Command,
    sync::{Mutex as AsyncMutex, oneshot},
};
use uuid::Uuid;

pub const MODEL: &str = "openrouter/free";
const MAX_HISTORY_MESSAGES: usize = 40;
const MAX_HISTORY_TOOL_BYTES: usize = 8 * 1024;
const MAX_TEXT: usize = 2 * 1024 * 1024;
const MAX_TOOL_STEPS: usize = 6;
const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(90);
const MAX_STREAM_ATTEMPTS: usize = 2;
const STREAM_RETRY_BACKOFF: Duration = Duration::from_millis(500);
const CANCELLED_MSG: &str = "OpenRouter 任务已取消";
const MCP_TIMEOUT: Duration = Duration::from_secs(20);
const CMD_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_CMD_OUTPUT_BYTES: usize = 8 * 1024;
const MAX_SKILL_BYTES: usize = 16 * 1024;
const READ_SKILL_TOOL: &str = "read_skill";
const RUN_COMMAND_TOOL: &str = "run_command";
const AMAP_MCP_URL: &str = "https://mcp.amap.com/mcp";

#[derive(Clone, Debug)]
struct SkillEntry {
    name: String,
    description: String,
    path: PathBuf,
}

#[derive(Clone)]
enum McpTransport {
    Stdio(Arc<Rpc>),
    Http {
        url: String,
        http: reqwest::Client,
        session_id: Option<String>,
    },
}

struct McpToolBinding {
    transport: McpTransport,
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
    client: OnceLock<OpenRouterClient>,
    sessions: AsyncMutex<HashMap<String, Arc<Session>>>,
    mcp: AsyncMutex<McpPool>,
}

impl OpenRouterBackend {
    pub fn new(cfg: Arc<Config>) -> Self {
        Self {
            cfg,
            client: OnceLock::new(),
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

    fn client(&self) -> Result<&OpenRouterClient> {
        let api_key = self.cfg.openrouter_api_key.trim();
        ensure!(
            !api_key.is_empty(),
            "未配置 OPENROUTER_API_KEY，请在当前环境或 .env 中配置"
        );
        if let Some(client) = self.client.get() {
            return Ok(client);
        }
        let client = OpenRouterClient::builder()
            .api_key(api_key)
            .build()
            .context("无法初始化 OpenRouter 客户端")?;
        Ok(self.client.get_or_init(|| client))
    }

    async fn ensure_mcp_tools(&self) -> Vec<Tool> {
        let mut pool = self.mcp.lock().await;
        if pool.initialized {
            let mut alive = true;
            for binding in pool.bindings.values() {
                if let McpTransport::Stdio(rpc) = &binding.transport
                    && !rpc.alive().await
                {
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
        if let Ok(servers) = mcp_servers_for(&self.cfg)
            && let Some(list) = servers.as_array()
        {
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
                        if let (Some(k), Some(v)) =
                            (entry["name"].as_str(), entry["value"].as_str())
                        {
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
                register_mcp_tools(&mut pool, server_name, &listed, McpTransport::Stdio(rpc));
            }
        }
        let amap_key = self.cfg.amap_api_key.trim();
        if !amap_key.is_empty() {
            self.load_http_mcp(&mut pool, "amap", &format!("{AMAP_MCP_URL}?key={amap_key}"))
                .await;
        }
        pool.tools.clone()
    }

    async fn load_http_mcp(&self, pool: &mut McpPool, server_name: &str, url: &str) {
        let Ok(http) = reqwest::Client::builder().timeout(MCP_TIMEOUT).build() else {
            return;
        };
        let init_body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {"name": "mr-li-openrouter", "version": env!("CARGO_PKG_VERSION")}
            }
        });
        let session_id = match http_mcp_post(&http, url, None, &init_body).await {
            Ok((_, sid)) => sid,
            Err(e) => {
                tracing::warn!(server = server_name, error = %e, "OpenRouter HTTP MCP 初始化失败，已跳过");
                return;
            }
        };
        let list_body = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}});
        let Ok((listed, sid2)) = http_mcp_post(&http, url, session_id.as_deref(), &list_body).await
        else {
            tracing::warn!(
                server = server_name,
                "OpenRouter HTTP MCP 获取工具列表失败，已跳过"
            );
            return;
        };
        register_mcp_tools(
            pool,
            server_name,
            &listed,
            McpTransport::Http {
                url: url.to_string(),
                http,
                session_id: sid2.or(session_id),
            },
        );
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
        if name == RUN_COMMAND_TOOL {
            let command = args["command"].as_str().unwrap_or("").trim();
            return run_shell_command(&self.cfg.workspace, command).await;
        }
        let binding = {
            let pool = self.mcp.lock().await;
            resolve_mcp_binding(&pool, name)
        };
        let Some((transport, orig_name)) = binding else {
            return format!("未知工具: {name}");
        };
        match transport {
            McpTransport::Stdio(rpc) => match rpc
                .request(
                    "tools/call",
                    json!({"name": orig_name, "arguments": args}),
                    MCP_TIMEOUT,
                )
                .await
            {
                Ok(result) => extract_mcp_text(&result),
                Err(e) => format!("工具 {name} 执行失败: {e}"),
            },
            McpTransport::Http {
                url,
                http,
                session_id,
            } => {
                let body = json!({
                    "jsonrpc": "2.0",
                    "id": 3,
                    "method": "tools/call",
                    "params": {"name": orig_name, "arguments": args}
                });
                match http_mcp_post(&http, &url, session_id.as_deref(), &body).await {
                    Ok((result, _)) => extract_mcp_text(&result),
                    Err(e) => format!("工具 {name} 执行失败: {e}"),
                }
            }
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

    async fn get_or_create_session(&self, raw: &str) -> Arc<Session> {
        let mut sessions = self.sessions.lock().await;
        if let Some(existing) = sessions.get(raw) {
            return existing.clone();
        }
        if sessions.len() >= 16 {
            if let Some(evict) = sessions
                .iter()
                .find(|(_, s)| !*s.active.lock().unwrap())
                .map(|(k, _)| k.clone())
            {
                sessions.remove(&evict);
            }
        }
        let session = Arc::new(Session {
            history: AsyncMutex::new(Vec::new()),
            active: Mutex::new(false),
            cancel: Mutex::new(None),
        });
        sessions.insert(raw.to_string(), session.clone());
        session
    }

    pub async fn validate(&self, raw: &str) -> Result<()> {
        let _ = self.client()?;
        ensure!(!raw.trim().is_empty(), "OpenRouter 会话标识无效");
        let _ = self.get_or_create_session(raw).await;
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
        let session = self.get_or_create_session(raw).await;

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
        tools.push(Tool::new(
            RUN_COMMAND_TOOL,
            "在工作目录中执行本地命令行指令（如 cyeam、ls、cat、date 等，超时 30 秒）",
            json!({
                "type": "object",
                "properties": {
                    "command": {"type": "string", "description": "要执行的 shell 命令"}
                },
                "required": ["command"]
            }),
        ));
        let base_messages = {
            let history = session.history.lock().await;
            let mut msgs = Vec::with_capacity(history.len() + 2);
            if let Some(sys) = build_system_prompt(
                &skills,
                !tools.is_empty(),
                self.cfg.profile.system_prompt(),
            ) {
                msgs.push(Message::new(Role::System, sys));
            }
            msgs.extend(history.iter().cloned());
            msgs.push(Message::new(Role::User, text));
            msgs
        };

        let run = async {
            let mut messages = base_messages;
            let mut turn_messages = vec![Message::new(Role::User, text)];
            for step in 0..MAX_TOOL_STEPS {
                let result = stream_chat_with_retry(
                    client,
                    model,
                    &messages,
                    &tools,
                    &mut cancel_rx,
                    progress.as_deref_mut(),
                )
                .await;

                let (content, calls) = match result {
                    Ok(result) => result,
                    Err(e) if step == 0 && !tools.is_empty() && !is_cancelled(&e) => {
                        tracing::warn!(
                            error = %e,
                            "OpenRouter 带 tools 请求失败，自动降级为纯对话模式"
                        );
                        let (reply, _) = stream_chat_with_retry(
                            client,
                            model,
                            &messages,
                            &[],
                            &mut cancel_rx,
                            progress,
                        )
                        .await?;
                        let reply = reply.trim().to_string();
                        ensure!(!reply.is_empty(), "OpenRouter 未返回有效内容");
                        turn_messages.push(Message::new(Role::Assistant, reply.as_str()));
                        return Ok((reply, turn_messages));
                    }
                    Err(e) => return Err(e),
                };

                if calls.is_empty() {
                    let content = content.trim().to_string();
                    ensure!(!content.is_empty(), "OpenRouter 未返回有效内容");
                    turn_messages.push(Message::new(Role::Assistant, content.as_str()));
                    return Ok((content, turn_messages));
                }

                let assistant_msg = Message::assistant_with_tool_calls(content, calls.clone());
                messages.push(assistant_msg.clone());
                turn_messages.push(assistant_msg);
                for call in calls {
                    if let Some(observer) = progress.as_deref_mut() {
                        observer(&format!("正在调用工具：{}…", call.function.name));
                    }
                    let tool_output = tokio::select! {
                        biased;
                        _ = &mut cancel_rx => bail!("{CANCELLED_MSG}"),
                        out = self.call_tool(&call.function.name, &call.function.arguments, &skills) => out,
                    };
                    let history_output = truncate_utf8(&tool_output, MAX_HISTORY_TOOL_BYTES);
                    messages.push(Message::tool_response(&call.id, tool_output));
                    turn_messages.push(Message::tool_response(&call.id, history_output));
                }
            }
            bail!("OpenRouter 工具调用步数超过上限");
        };

        let result = tokio::time::timeout(self.cfg.task_timeout, run).await;
        *session.cancel.lock().unwrap() = None;
        *session.active.lock().unwrap() = false;

        match result {
            Ok(Ok((reply, turn_messages))) => {
                let mut history = session.history.lock().await;
                history.extend(turn_messages);
                trim_history(&mut history, MAX_HISTORY_MESSAGES);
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

fn is_cancelled(err: &anyhow::Error) -> bool {
    err.to_string().contains(CANCELLED_MSG)
}

async fn stream_chat_with_retry(
    client: &OpenRouterClient,
    model: &str,
    messages: &[Message],
    tools: &[Tool],
    cancel_rx: &mut oneshot::Receiver<()>,
    mut progress: Option<&mut ProgressObserver<'_>>,
) -> Result<(String, Vec<ToolCall>)> {
    let mut last_err = None;
    for attempt in 1..=MAX_STREAM_ATTEMPTS {
        let res = stream_chat(
            client,
            model,
            messages.to_vec(),
            tools,
            cancel_rx,
            progress.as_deref_mut(),
            STREAM_IDLE_TIMEOUT,
        )
        .await
        .and_then(|(content, calls)| {
            if calls.is_empty() && content.trim().is_empty() {
                bail!("OpenRouter 未返回有效内容");
            }
            Ok((content, calls))
        });

        match res {
            Ok(ok) => return Ok(ok),
            Err(e) if is_cancelled(&e) => return Err(e),
            Err(e) => {
                if attempt < MAX_STREAM_ATTEMPTS {
                    tracing::warn!(
                        attempt,
                        error = %e,
                        "OpenRouter 单步响应超时或为空，就地重试"
                    );
                    if let Some(observer) = progress.as_deref_mut() {
                        observer("响应超时或为空，正在自动重试…");
                    }
                    tokio::select! {
                        biased;
                        _ = &mut *cancel_rx => bail!("{CANCELLED_MSG}"),
                        _ = tokio::time::sleep(STREAM_RETRY_BACKOFF) => {}
                    }
                }
                last_err = Some(e);
            }
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("OpenRouter 未返回有效内容")))
}

async fn stream_chat(
    client: &OpenRouterClient,
    model: &str,
    messages: Vec<Message>,
    tools: &[Tool],
    cancel_rx: &mut oneshot::Receiver<()>,
    mut progress: Option<&mut ProgressObserver<'_>>,
    idle_timeout: Duration,
) -> Result<(String, Vec<ToolCall>)> {
    let mut builder = ChatCompletionRequest::builder();
    builder.model(model).messages(messages);
    if !tools.is_empty() {
        builder.tools(tools.to_vec());
    }
    let request = builder.build().context("构建 OpenRouter 请求失败")?;

    let chat = client.chat();
    let mut stream = tokio::select! {
        biased;
        _ = &mut *cancel_rx => bail!("{CANCELLED_MSG}"),
        result = tokio::time::timeout(idle_timeout, chat.stream_unified(&request)) => {
            match result {
                Ok(Ok(stream)) => stream,
                Ok(Err(e)) => bail!("OpenRouter 请求失败: {e}"),
                Err(_) => bail!("OpenRouter 响应超时（{}秒无响应）", idle_timeout.as_secs()),
            }
        }
    };
    let mut output = String::new();
    let mut calls = Vec::new();
    // 仅在收到有效正文或 Done 事件时顺延超时；上游空挂或无限思考不续期。
    let mut deadline = tokio::time::Instant::now() + idle_timeout;
    loop {
        tokio::select! {
            biased;
            _ = &mut *cancel_rx => {
                bail!("{CANCELLED_MSG}");
            }
            _ = tokio::time::sleep_until(deadline) => {
                bail!("OpenRouter 流式响应超时（{}秒无有效输出）", idle_timeout.as_secs());
            }
            item = stream.next() => {
                let Some(event) = item else {
                    break;
                };
                match event {
                    UnifiedStreamEvent::ContentDelta(delta) => {
                        if !delta.is_empty() && output.len() + delta.len() <= MAX_TEXT {
                            deadline = tokio::time::Instant::now() + idle_timeout;
                            output.push_str(&delta);
                            if let Some(observer) = progress.as_deref_mut() {
                                observer(&output);
                            }
                        }
                    }
                    UnifiedStreamEvent::Done { tool_calls, .. } => {
                        deadline = tokio::time::Instant::now() + idle_timeout;
                        calls = tool_calls;
                    }
                    UnifiedStreamEvent::Error(e) => {
                        bail!("读取 OpenRouter 流式响应失败: {e}");
                    }
                    _ => {}
                }
            }
        }
    }
    Ok((output, calls))
}

fn register_mcp_tools(
    pool: &mut McpPool,
    server_name: &str,
    listed: &Value,
    transport: McpTransport,
) {
    let Some(tools) = listed["tools"].as_array() else {
        return;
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
        pool.tools
            .push(Tool::new(&exposed_name, description, schema));
        pool.bindings.insert(
            exposed_name,
            McpToolBinding {
                transport: transport.clone(),
                original_name: orig_name.to_string(),
            },
        );
    }
}

async fn http_mcp_post(
    http: &reqwest::Client,
    url: &str,
    session_id: Option<&str>,
    body: &Value,
) -> Result<(Value, Option<String>)> {
    let mut req = http
        .post(url)
        .header("Accept", "application/json, text/event-stream")
        .header("Content-Type", "application/json")
        .json(body);
    if let Some(sid) = session_id {
        req = req.header("Mcp-Session-Id", sid);
    }
    let resp = req.send().await.context("HTTP MCP 请求失败")?;
    let status = resp.status();
    let new_sid = resp
        .headers()
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let text = resp.text().await.context("读取 HTTP MCP 响应失败")?;
    ensure!(status.is_success(), "HTTP MCP 状态码 {status}");
    let payload = parse_http_mcp_payload(&text)?;
    if let Some(err) = payload.get("error") {
        bail!("HTTP MCP 返回错误: {err}");
    }
    Ok((payload.get("result").cloned().unwrap_or(payload), new_sid))
}

fn parse_http_mcp_payload(text: &str) -> Result<Value> {
    let trimmed = text.trim();
    if trimmed.starts_with('{') {
        return serde_json::from_str(trimmed).context("解析 HTTP MCP JSON 失败");
    }
    for line in trimmed.lines().rev() {
        if let Some(data) = line.strip_prefix("data:") {
            let data = data.trim();
            if data.starts_with('{')
                && let Ok(val) = serde_json::from_str::<Value>(data)
            {
                return Ok(val);
            }
        }
    }
    bail!("无法解析 HTTP MCP 响应")
}

async fn run_shell_command(workspace: &Path, command: &str) -> String {
    if command.is_empty() {
        return "命令不能为空".into();
    }
    let lower = command.to_lowercase();
    const BLOCKED: &[&str] = &[
        "rm -rf /", "rm -fr /", "sudo ", "shutdown", "reboot", "mkfs", ":(){",
    ];
    if BLOCKED.iter().any(|b| lower.contains(b)) {
        return "已拒绝执行高风险系统命令".into();
    }
    let mut cmd = Command::new("/bin/sh");
    cmd.arg("-c").arg(command).current_dir(workspace);
    if let Ok(home) = std::env::var("HOME") {
        let base_path = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into());
        let local_bin = format!("{home}/.local/bin");
        if !base_path.split(':').any(|p| p == local_bin) {
            cmd.env("PATH", format!("{local_bin}:{base_path}"));
        }
    }
    for secret in [
        "FEISHU_APP_SECRET",
        "WECHAT_BOT_TOKEN",
        "OPENCODE_SERVER_PASSWORD",
        "XIAOLI_HA_TOKEN",
        "OPENROUTER_API_KEY",
        "AMAP_API_KEY",
        "AMAP_KEY",
    ] {
        cmd.env_remove(secret);
    }
    match tokio::time::timeout(CMD_TIMEOUT, cmd.output()).await {
        Ok(Ok(out)) => {
            let mut text = String::from_utf8_lossy(&out.stdout).to_string();
            let err = String::from_utf8_lossy(&out.stderr);
            if !err.trim().is_empty() {
                if !text.is_empty() && !text.ends_with('\n') {
                    text.push('\n');
                }
                text.push_str(&err);
            }
            if text.trim().is_empty() {
                text = format!("(退出码: {})", out.status.code().unwrap_or(-1));
            }
            if text.len() > MAX_CMD_OUTPUT_BYTES {
                let mut end = MAX_CMD_OUTPUT_BYTES;
                while !text.is_char_boundary(end) {
                    end -= 1;
                }
                text.truncate(end);
                text.push_str("\n...[输出已截断]");
            }
            text
        }
        Ok(Err(e)) => format!("命令执行失败: {e}"),
        Err(_) => "命令执行超时（30秒）".into(),
    }
}

fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n[输出过长已截断]", &s[..end])
}

/// 裁剪历史消息并保证第一条为 `Role::User`，避免留下孤立的 `Role::Tool` 触发 API 400。
fn trim_history(history: &mut Vec<Message>, max_messages: usize) {
    if history.len() > max_messages {
        let drop_count = history.len() - max_messages;
        history.drain(0..drop_count);
    }
    if let Some(first_user) = history.iter().position(|m| m.role == Role::User) {
        if first_user > 0 {
            history.drain(0..first_user);
        }
    } else {
        history.clear();
    }
}

fn resolve_mcp_binding(pool: &McpPool, name: &str) -> Option<(McpTransport, String)> {
    if let Some(b) = pool.bindings.get(name) {
        return Some((b.transport.clone(), b.original_name.clone()));
    }
    let trimmed = name.trim();
    if trimmed != name
        && let Some(b) = pool.bindings.get(trimmed)
    {
        return Some((b.transport.clone(), b.original_name.clone()));
    }
    // 兼容模型按原始 MCP 工具名调用（如 ha_devices、teacher_download）
    let mut orig_matches = pool
        .bindings
        .values()
        .filter(|b| b.original_name == trimmed);
    if let Some(first) = orig_matches.next()
        && orig_matches.next().is_none()
    {
        return Some((first.transport.clone(), first.original_name.clone()));
    }
    // 兼容旧历史会话中残留的双重前缀（如 teacher_teacher_download）
    let mut suffix_matches = pool.bindings.values().filter(|b| {
        trimmed
            .strip_suffix(&b.original_name)
            .is_some_and(|prefix| prefix.ends_with('_'))
    });
    if let Some(first) = suffix_matches.next()
        && suffix_matches.next().is_none()
    {
        return Some((first.transport.clone(), first.original_name.clone()));
    }
    None
}

fn sanitize_tool_name(server: &str, tool: &str) -> String {
    let prefix = format!("{server}_");
    let raw = if tool.starts_with(&prefix) {
        tool.to_string()
    } else {
        format!("{server}_{tool}")
    };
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

fn build_system_prompt(
    skills: &[SkillEntry],
    has_tools: bool,
    custom_prompt: Option<&str>,
) -> Option<String> {
    let custom = custom_prompt.map(str::trim).filter(|s| !s.is_empty());
    if custom.is_none() && skills.is_empty() && !has_tools {
        return None;
    }
    let mut prompt = match custom {
        Some(text) => text.to_string(),
        None => String::from("你是一个简洁、高效的个人智能助手。"),
    };
    if has_tools && custom.is_none() {
        prompt.push_str("需要查询设备、家居、拍照、提醒或执行特定技能时，请优先调用提供的工具。");
    }
    if !skills.is_empty() {
        prompt.push_str(
            "\n\n可用 Skills（如需遵循某个 skill 的流程，请先调用 read_skill 工具读取详情）：\n",
        );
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
    fn trim_history_preserves_tool_turns_and_drops_orphaned_tool_prefix() {
        let call: ToolCall = serde_json::from_value(json!({
            "id": "call_1",
            "type": "function",
            "function": {
                "name": "teacher_download",
                "arguments": r#"{"action":"search","query":"Top Gun Maverick"}"#
            }
        }))
        .unwrap();
        let mut history = vec![
            Message::new(Role::User, "搜一下 Top Gun Maverick"),
            Message::assistant_with_tool_calls("", vec![call]),
            Message::tool_response("call_1", "1. Top Gun\nmagnet:?xt=urn:btih:ABC"),
            Message::new(Role::Assistant, "找到了几个版本"),
            Message::new(Role::User, "就第一个吧"),
            Message::new(Role::Assistant, "已开始下载"),
        ];
        // 保留全部 6 条时，工具调用与工具结果均保留
        trim_history(&mut history, 10);
        assert_eq!(history.len(), 6);
        assert_eq!(history[2].role, Role::Tool);

        // 裁剪到 4 条会落在 tool_response 上，必须顺延丢弃到下一条 User，避免孤立 Tool 消息
        trim_history(&mut history, 4);
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].role, Role::User);
        assert_eq!(history[1].role, Role::Assistant);
    }

    #[test]
    fn recognizes_cancellation_errors_without_retrying() {
        assert!(is_cancelled(&anyhow::anyhow!("{CANCELLED_MSG}")));
        assert!(!is_cancelled(&anyhow::anyhow!("OpenRouter 未返回有效内容")));
        assert!(!is_cancelled(&anyhow::anyhow!(
            "OpenRouter 流式响应超时（90秒无有效输出）"
        )));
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
        let sys = build_system_prompt(&skills, true, None).unwrap();
        assert!(sys.contains("demo-skill: 示例技能"));
        let custom = build_system_prompt(&[], false, Some("Custom assistant prompt.")).unwrap();
        assert_eq!(custom, "Custom assistant prompt.");
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[tokio::test]
    async fn run_shell_command_executes_and_blocks_dangerous() {
        let dir = std::env::temp_dir();
        let out = run_shell_command(&dir, "echo hello-openrouter").await;
        assert!(out.contains("hello-openrouter"));
        let blocked = run_shell_command(&dir, "sudo rm -rf /").await;
        assert!(blocked.contains("已拒绝"));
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
        backend.validate("restored-after-restart").await?;
        assert!(backend.validate("").await.is_err());
        Ok(())
    }

    #[test]
    fn mcp_tool_names_deduplicate_prefix_and_resolve_aliases() {
        assert_eq!(
            sanitize_tool_name("teacher", "teacher_download"),
            "teacher_download"
        );
        assert_eq!(
            sanitize_tool_name("home_assistant", "ha_devices"),
            "home_assistant_ha_devices"
        );

        let mut pool = McpPool::default();
        let dummy_transport = McpTransport::Http {
            url: "http://127.0.0.1:0/mcp".into(),
            http: reqwest::Client::new(),
            session_id: None,
        };
        register_mcp_tools(
            &mut pool,
            "teacher",
            &json!({
                "tools": [
                    {"name": "teacher_download", "description": "download & search torrents"}
                ]
            }),
            dummy_transport.clone(),
        );
        register_mcp_tools(
            &mut pool,
            "home_assistant",
            &json!({
                "tools": [
                    {"name": "ha_devices", "description": "list HA devices"}
                ]
            }),
            dummy_transport,
        );

        // 1. 直接匹配去重后的名称 teacher_download（与桥接提示词一致）
        let (_, orig) = resolve_mcp_binding(&pool, "teacher_download")
            .expect("teacher_download should resolve");
        assert_eq!(orig, "teacher_download");

        // 2. 兼容历史会话残留的双重前缀 teacher_teacher_download
        let (_, orig_legacy) = resolve_mcp_binding(&pool, "teacher_teacher_download")
            .expect("legacy double-prefixed teacher_teacher_download should resolve");
        assert_eq!(orig_legacy, "teacher_download");

        // 3. 兼容带 server 前缀及不带前缀的 HA 工具名
        let (_, ha_full) = resolve_mcp_binding(&pool, "home_assistant_ha_devices")
            .expect("home_assistant_ha_devices should resolve");
        assert_eq!(ha_full, "ha_devices");
        let (_, ha_short) = resolve_mcp_binding(&pool, "ha_devices")
            .expect("short alias ha_devices should resolve");
        assert_eq!(ha_short, "ha_devices");

        // 4. 真正不存在的工具仍返回 None
        assert!(resolve_mcp_binding(&pool, "nonexistent_tool").is_none());
    }

    #[tokio::test]
    #[ignore = "requires live OPENROUTER_API_KEY and network access"]
    async fn live_openrouter_free_smoke() -> Result<()> {
        let mut cfg = Config::fixture();
        cfg.openrouter_api_key = dotenvy::var("OPENROUTER_API_KEY")?;
        cfg.task_timeout = Duration::from_secs(180);
        let backend = OpenRouterBackend::new(Arc::new(cfg));
        let id = backend.create(Some("openrouter/free")).await?;
        let started = std::time::Instant::now();
        let mut first_progress = None;
        let mut progress_count = 0;
        let mut observe = |_: &str| {
            progress_count += 1;
            first_progress.get_or_insert_with(|| started.elapsed());
        };
        let reply = backend
            .prompt_with_progress(
                &id,
                "用中文分三点介绍流式响应，每点一句话。",
                Some("openrouter/free"),
                &[],
                Some(&mut observe),
            )
            .await?;
        assert!(!reply.trim().is_empty());
        assert!(progress_count > 1, "响应应分多次流式推送");
        println!(
            "first_progress={:?} total={:?} progress_count={progress_count}",
            first_progress,
            started.elapsed()
        );

        let tool_started = std::time::Instant::now();
        let reply = backend
            .prompt_with_progress(
                &id,
                "调用 run_command 执行 printf hello-stream，然后简短告诉我命令输出。",
                Some("openrouter/free"),
                &[],
                None,
            )
            .await?;
        assert!(reply.contains("hello-stream"), "工具调用回复：{reply}");
        println!("tool_roundtrip={:?}", tool_started.elapsed());
        Ok(())
    }
}
