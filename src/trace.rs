//! Unified session trace recorder (JSONL + in-memory ring + SSE) and lightweight web viewer.
use anyhow::Result;
use axum::{
    Json, Router,
    extract::State,
    response::{
        Html,
        sse::{Event, KeepAlive, Sse},
    },
    routing::{get, post},
};
use chrono::DateTime;
use futures_util::stream::Stream;
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    convert::Infallible,
    fs::{self, OpenOptions},
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};
use tokio::sync::broadcast;
use uuid::Uuid;

const MAX_IN_MEMORY_TRACES: usize = 200;
const DEFAULT_TRACE_LISTEN: &str = "0.0.0.0:18081";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCallTrace {
    pub name: String,
    pub args: String,
    pub result: String,
    pub latency_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionTrace {
    pub id: String,
    pub ts: String,
    pub session_key: String,
    pub source: String, // feishu | voice | test
    pub input: String,
    pub route: String, // rule | local_llm | cloud
    pub route_reason: String,
    pub route_latency_ms: u64,
    pub router_raw: Option<String>,
    pub model: String,
    pub thinking: Option<String>,
    pub tool_calls: Vec<ToolCallTrace>,
    pub reply: String,
    pub total_latency_ms: u64,
    pub status: String, // ok | error
}

pub struct TraceHub {
    file_path: PathBuf,
    records: Mutex<VecDeque<SessionTrace>>,
    tx: broadcast::Sender<SessionTrace>,
}

static GLOBAL_HUB: OnceLock<Arc<TraceHub>> = OnceLock::new();

impl TraceHub {
    pub fn init(data_dir: &Path) -> Arc<Self> {
        GLOBAL_HUB
            .get_or_init(|| {
                let _ = fs::create_dir_all(data_dir);
                let file_path = data_dir.join("traces.jsonl");
                let mut records = VecDeque::with_capacity(MAX_IN_MEMORY_TRACES);
                if let Ok(f) = fs::File::open(&file_path) {
                    for line in BufReader::new(f).lines().map_while(Result::ok) {
                        if let Ok(rec) = serde_json::from_str::<SessionTrace>(&line) {
                            if records.len() >= MAX_IN_MEMORY_TRACES {
                                records.pop_front();
                            }
                            records.push_back(rec);
                        }
                    }
                }
                let (tx, _) = broadcast::channel(128);
                Arc::new(Self {
                    file_path,
                    records: Mutex::new(records),
                    tx,
                })
            })
            .clone()
    }

    pub fn global() -> Option<Arc<Self>> {
        GLOBAL_HUB.get().cloned()
    }

    pub fn record(&self, trace: SessionTrace) {
        if let Ok(mut guard) = self.records.lock() {
            if guard.len() >= MAX_IN_MEMORY_TRACES {
                guard.pop_front();
            }
            guard.push_back(trace.clone());
        }
        if let Ok(line) = serde_json::to_string(&trace)
            && let Ok(mut f) = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.file_path)
        {
            let _ = writeln!(f, "{line}");
        }
        let _ = self.tx.send(trace);
    }

    pub fn list(&self) -> Vec<SessionTrace> {
        self.records
            .lock()
            .map(|g| g.iter().rev().cloned().collect())
            .unwrap_or_default()
    }
}

pub fn record(trace: SessionTrace) {
    if let Some(hub) = TraceHub::global() {
        hub.record(trace);
    }
}

pub fn new_id() -> String {
    Uuid::new_v4().to_string()[..8].to_string()
}

pub fn now_str() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    // Display in UTC+8 (Asia/Shanghai)
    DateTime::from_timestamp(secs + 8 * 3600, 0)
        .map(|dt| dt.format("%Y-%m-%d %H:%M:%S").to_string())
        .unwrap_or_else(|| secs.to_string())
}

pub fn listen_addr() -> String {
    std::env::var("MR_LI_TRACE_LISTEN").unwrap_or_else(|_| DEFAULT_TRACE_LISTEN.to_string())
}

#[derive(Deserialize)]
struct TestRouteReq {
    text: String,
}

#[derive(Clone)]
struct ServerState {
    hub: Arc<TraceHub>,
    cfg: Arc<crate::config::Config>,
    registry: Arc<crate::plugin::PluginRegistry>,
}

async fn api_traces(State(state): State<ServerState>) -> Json<Vec<SessionTrace>> {
    Json(state.hub.list())
}

async fn api_plugins(State(state): State<ServerState>) -> Json<Vec<crate::plugin::PluginStatus>> {
    Json(state.registry.statuses())
}

async fn api_schedules(
    State(state): State<ServerState>,
) -> Json<Vec<crate::plugin::ScheduledJobSpec>> {
    Json(state.registry.scheduled_jobs(&state.cfg))
}

#[derive(Debug, Clone, Serialize)]
pub struct DashboardCoreStatus {
    pub feishu_configured: bool,
    pub openrouter_configured: bool,
    pub ha_configured: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct DashboardOverview {
    pub assistant_name: String,
    pub profile_dir: Option<String>,
    pub service_prefix: String,
    pub location: crate::profile::ResolvedLocation,
    pub plugins_total: usize,
    pub plugins_enabled: usize,
    pub schedules_total: usize,
    pub core: DashboardCoreStatus,
}

async fn api_dashboard_overview(State(state): State<ServerState>) -> Json<DashboardOverview> {
    let plugins = state.registry.statuses();
    let plugins_total = plugins.len();
    let plugins_enabled = plugins.iter().filter(|p| p.enabled).count();
    let schedules_total = state.registry.scheduled_jobs(&state.cfg).len();
    let assistant_name = state
        .cfg
        .profile
        .assistant_name()
        .unwrap_or("Mr.Li")
        .to_string();
    let profile_dir = state
        .cfg
        .profile
        .source_dir
        .as_ref()
        .map(|p| p.display().to_string());
    let service_prefix = state.cfg.service_label_prefix.clone();
    let location = state.cfg.profile.resolved_location();
    let core = DashboardCoreStatus {
        feishu_configured: !state.cfg.app_id.trim().is_empty()
            && !state.cfg.app_secret.trim().is_empty(),
        openrouter_configured: !state.cfg.openrouter_api_key.trim().is_empty(),
        ha_configured: state.cfg.home_assistant.is_some(),
    };
    Json(DashboardOverview {
        assistant_name,
        profile_dir,
        service_prefix,
        location,
        plugins_total,
        plugins_enabled,
        schedules_total,
        core,
    })
}

async fn dashboard_page() -> Html<&'static str> {
    Html(DASHBOARD_HTML)
}

async fn api_stream(
    State(state): State<ServerState>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let mut rx = state.hub.tx.subscribe();
    let stream = async_stream(move |tx| async move {
        while let Ok(item) = rx.recv().await {
            if let Ok(data) = serde_json::to_string(&item) {
                let _ = tx.send(Ok(Event::default().data(data))).await;
            }
        }
    });
    Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
}

fn async_stream<F, Fut>(f: F) -> impl Stream<Item = Result<Event, Infallible>>
where
    F: FnOnce(tokio::sync::mpsc::Sender<Result<Event, Infallible>>) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let (tx, rx) = tokio::sync::mpsc::channel(32);
    tokio::spawn(f(tx));
    ReceiverStream(rx)
}

struct ReceiverStream<T>(tokio::sync::mpsc::Receiver<T>);

impl<T> Stream for ReceiverStream<T> {
    type Item = T;
    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        self.0.poll_recv(cx)
    }
}

async fn api_test_route(
    State(state): State<ServerState>,
    Json(req): Json<TestRouteReq>,
) -> Json<SessionTrace> {
    let hub = &state.hub;
    let text = req.text.trim().to_string();
    let decision = crate::router::route(&text).await;
    let trace = match decision {
        crate::router::RouteDecision::Local {
            source,
            intent,
            param,
            raw_output,
            latency_ms,
        } => SessionTrace {
            id: new_id(),
            ts: now_str(),
            session_key: "local-test".into(),
            source: "test".into(),
            input: text,
            route: source.into(),
            route_reason: format!("matched:{source}"),
            route_latency_ms: latency_ms,
            router_raw: Some(raw_output),
            model: if source == "rule" {
                "rust-rule".into()
            } else {
                "qwen2.5-0.5b-local".into()
            },
            thinking: None,
            tool_calls: vec![ToolCallTrace {
                name: intent.as_str().into(),
                args: param.clone().unwrap_or_else(|| "{}".into()),
                result: format!(
                    "[模拟执行] 将直接调用本地指令: {} {}",
                    intent.as_str(),
                    param.as_deref().unwrap_or("")
                ),
                latency_ms: 0,
            }],
            reply: format!(
                "命中本地路由 ({source}) → {} {}",
                intent.as_str(),
                param.as_deref().unwrap_or("")
            )
            .trim()
            .to_string(),
            total_latency_ms: latency_ms,
            status: "ok".into(),
        },
        crate::router::RouteDecision::Cloud {
            reason,
            raw_output,
            latency_ms,
        } => SessionTrace {
            id: new_id(),
            ts: now_str(),
            session_key: "local-test".into(),
            source: "test".into(),
            input: text,
            route: "cloud".into(),
            route_reason: reason.clone(),
            route_latency_ms: latency_ms,
            router_raw: raw_output,
            model: "opencode-cloud".into(),
            thinking: Some("本地路由判定为复杂任务或非硬件控制，已交由云端 OpenCode 处理。".into()),
            tool_calls: vec![],
            reply: format!("转交云端 OpenCode 处理（原因：{reason}）"),
            total_latency_ms: latency_ms,
            status: "ok".into(),
        },
    };
    hub.record(trace.clone());
    Json(trace)
}

async fn ui_page() -> Html<&'static str> {
    Html(TRACE_HTML)
}

pub fn build_app(
    hub: Arc<TraceHub>,
    cfg: Arc<crate::config::Config>,
    ha: Option<Arc<crate::home_assistant::Settings>>,
) -> Router {
    let registry = Arc::new(crate::plugin::PluginRegistry::from_config(&cfg));
    let state = ServerState {
        hub,
        cfg: cfg.clone(),
        registry: registry.clone(),
    };
    let base = Router::new()
        .route("/", get(ui_page))
        .route("/dashboard", get(dashboard_page))
        .route("/debug/traces", get(ui_page))
        .route("/api/dashboard/overview", get(api_dashboard_overview))
        .route("/api/traces", get(api_traces))
        .route("/api/traces/stream", get(api_stream))
        .route("/api/test-route", post(api_test_route))
        .route("/api/plugins", get(api_plugins))
        .route("/api/schedules", get(api_schedules))
        .with_state(state);
    registry.merge_http_routers(base, &cfg, ha)
}

pub async fn serve(data_dir: PathBuf, download_dir: PathBuf) -> Result<()> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let mut cfg = crate::config::Config::standalone_download(cwd.clone());
    cfg.data_dir = data_dir;
    cfg.download_dir = download_dir;
    cfg.profile = crate::profile::Profile::load(&cwd);
    cfg.home_assistant = crate::home_assistant::Settings::load().ok().flatten();
    serve_with_config(cfg).await
}

pub async fn serve_with_config(cfg: crate::config::Config) -> Result<()> {
    let hub = TraceHub::init(&cfg.data_dir);
    let addr = listen_addr();
    let ha = cfg
        .home_assistant
        .clone()
        .or_else(|| crate::home_assistant::Settings::load().ok().flatten())
        .map(Arc::new);
    let app = build_app(hub, Arc::new(cfg), ha);
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    tracing::info!(addr = %addr, "Web 服务已启动（Control UI: /dashboard ，Trace: /debug/traces ，Kindle 中控: /kindle ，共享下载: /downloads/ ，插件: /api/plugins）");
    axum::serve(listener, app).await?;
    Ok(())
}

const TRACE_HTML: &str = r#"<!doctype html>
<html lang="zh-CN">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width,initial-scale=1" />
<title>Mr.Li Session Trace</title>
<style>
  :root { --bg:#0d1117; --card:#161b22; --border:#30363d; --text:#e6edf3; --muted:#8b949e; --rule:#2ea043; --local:#58a6ff; --cloud:#a371f7; --err:#f85149; }
  * { box-sizing:border-box; }
  body { margin:0; background:var(--bg); color:var(--text); font-family:-apple-system,BlinkMacSystemFont,"SF Pro Text",sans-serif; padding:20px; }
  .wrap { max-width:1040px; margin:0 auto; }
  header { display:flex; align-items:center; justify-content:space-between; gap:12px; flex-wrap:wrap; margin-bottom:16px; }
  h1 { font-size:20px; margin:0; }
  .sub { color:var(--muted); font-size:13px; }
  .bar { display:flex; gap:8px; margin-bottom:16px; flex-wrap:wrap; }
  input[type=text] { flex:1; min-width:240px; background:var(--card); border:1px solid var(--border); color:var(--text); padding:10px 12px; border-radius:8px; font-size:14px; }
  button { background:#238636; color:#fff; border:none; padding:10px 16px; border-radius:8px; cursor:pointer; font-size:14px; font-weight:600; }
  button:hover { opacity:.9; }
  .filters { display:flex; gap:8px; margin-bottom:14px; }
  .chip { background:var(--card); border:1px solid var(--border); color:var(--muted); padding:5px 12px; border-radius:999px; font-size:12px; cursor:pointer; }
  .chip.active { color:var(--text); border-color:var(--local); }
  .card { background:var(--card); border:1px solid var(--border); border-radius:10px; padding:14px 16px; margin-bottom:12px; }
  .top { display:flex; align-items:center; justify-content:space-between; gap:8px; flex-wrap:wrap; margin-bottom:8px; }
  .badge { display:inline-block; padding:2px 8px; border-radius:999px; font-size:12px; font-weight:600; }
  .b-rule { background:rgba(46,160,67,.18); color:#3fb950; }
  .b-local_llm { background:rgba(88,166,255,.18); color:#58a6ff; }
  .b-cloud { background:rgba(163,113,247,.18); color:#bc8cff; }
  .b-err { background:rgba(248,81,73,.18); color:#f85149; }
  .meta { color:var(--muted); font-size:12px; }
  .input { font-size:15px; font-weight:600; margin:6px 0; }
  .reply { color:#c9d1d9; font-size:14px; margin:6px 0; white-space:pre-wrap; }
  details { margin-top:8px; border-top:1px solid var(--border); padding-top:8px; }
  summary { cursor:pointer; color:var(--muted); font-size:13px; }
  pre { background:#0b0f14; border:1px solid var(--border); border-radius:6px; padding:10px; overflow:auto; font-size:12px; color:#c9d1d9; margin:6px 0; }
  .empty { text-align:center; color:var(--muted); padding:40px 0; }
</style>
</head>
<body>
<div class="wrap">
  <header>
    <div>
      <h1>Mr.Li Session Trace</h1>
      <div class="sub">实时查看本地规则 / Qwen2.5-0.5B 路由 / OpenCode 思考与工具调用</div>
    </div>
    <div class="sub" id="conn">连接中...</div>
  </header>

  <div class="bar">
    <input id="testInput" type="text" placeholder="输入一句话实时测试本地路由（例如：把台灯关了 / 下一首歌 / 帮我讲讲鸡兔同笼）" />
    <button onclick="sendTest()">测试路由</button>
  </div>

  <div class="filters">
    <div class="chip active" data-f="all" onclick="setFilter('all')">全部</div>
    <div class="chip" data-f="rule" onclick="setFilter('rule')">规则快路径</div>
    <div class="chip" data-f="local_llm" onclick="setFilter('local_llm')">本地 0.5B</div>
    <div class="chip" data-f="cloud" onclick="setFilter('cloud')">云端 OpenCode</div>
  </div>

  <div id="list"></div>
</div>
<script>
let items = [];
let filter = 'all';

function esc(s) {
  return String(s ?? '').replace(/[&<>"]/g, c => ({'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;'}[c]));
}

function setFilter(f) {
  filter = f;
  document.querySelectorAll('.chip').forEach(el => el.classList.toggle('active', el.dataset.f === f));
  render();
}

function render() {
  const list = document.getElementById('list');
  const shown = filter === 'all' ? items : items.filter(x => x.route === filter);
  if (!shown.length) {
    list.innerHTML = '<div class="empty">暂无 Session 记录，可以在上方输入一句话测试</div>';
    return;
  }
  list.innerHTML = shown.map(t => {
    const cls = t.status === 'error' ? 'b-err' : ('b-' + t.route);
    const label = t.route === 'rule' ? '规则快路径' : (t.route === 'local_llm' ? '本地 0.5B' : '云端 OpenCode');
    const toolsHtml = (t.tool_calls || []).map(tc =>
      `<div><b>${esc(tc.name)}</b> (${tc.latency_ms}ms)<pre>args: ${esc(tc.args)}\nresult: ${esc(tc.result)}</pre></div>`
    ).join('');
    const thinkHtml = t.thinking ? `<div><b>思考过程</b><pre>${esc(t.thinking)}</pre></div>` : '';
    const rawHtml = t.router_raw ? `<div><b>本地路由原始输出</b> (${t.route_latency_ms}ms, ${esc(t.route_reason)})<pre>${esc(t.router_raw)}</pre></div>` : `<div class="meta">路由耗时: ${t.route_latency_ms}ms (${esc(t.route_reason)})</div>`;
    return `<div class="card">
      <div class="top">
        <div>
          <span class="badge ${cls}">${label}</span>
          <span class="meta"> · ${esc(t.model)} · 总耗时 <b>${t.total_latency_ms}ms</b> · ${esc(t.source)} · #${esc(t.id)}</span>
        </div>
        <div class="meta">${esc(t.ts)} · session: ${esc(t.session_key)}</div>
      </div>
      <div class="input">👤 ${esc(t.input)}</div>
      <div class="reply">🤖 ${esc(t.reply)}</div>
      <details>
        <summary>展开详情（路由输出 / 思考过程 / 工具调用 ${t.tool_calls ? t.tool_calls.length : 0} 次）</summary>
        ${rawHtml}
        ${thinkHtml}
        ${toolsHtml}
      </details>
    </div>`;
  }).join('');
}

async function load() {
  const r = await fetch('/api/traces');
  items = await r.json();
  render();
}

async function sendTest() {
  const el = document.getElementById('testInput');
  const text = el.value.trim();
  if (!text) return;
  el.value = '';
  await fetch('/api/test-route', {
    method: 'POST',
    headers: {'Content-Type':'application/json'},
    body: JSON.stringify({ text })
  });
}

document.getElementById('testInput').addEventListener('keydown', e => {
  if (e.key === 'Enter') sendTest();
});

const es = new EventSource('/api/traces/stream');
es.onopen = () => document.getElementById('conn').textContent = '● 实时连接已建立';
es.onerror = () => document.getElementById('conn').textContent = '○ 重连中...';
es.onmessage = e => {
  const t = JSON.parse(e.data);
  items = [t, ...items.filter(x => x.id !== t.id)].slice(0, 200);
  render();
};

load();
</script>
</body>
</html>"#;

const DASHBOARD_HTML: &str = r#"<!doctype html>
<html lang="zh-CN">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width,initial-scale=1" />
<title>Mr.Li Control UI</title>
<style>
  :root { --bg:#0d1117; --card:#161b22; --panel:#11161d; --border:#30363d; --text:#e6edf3; --muted:#8b949e; --accent:#58a6ff; --ok:#3fb950; --warn:#d29922; --off:#6e7681; }
  * { box-sizing:border-box; }
  body { margin:0; background:var(--bg); color:var(--text); font-family:-apple-system,BlinkMacSystemFont,"SF Pro Text","Segoe UI",sans-serif; padding:24px 20px 48px; line-height:1.5; }
  .wrap { max-width:1120px; margin:0 auto; }
  header { display:flex; align-items:flex-start; justify-content:space-between; gap:16px; flex-wrap:wrap; margin-bottom:20px; padding-bottom:16px; border-bottom:1px solid var(--border); }
  h1 { font-size:22px; margin:0 0 4px; }
  h2 { font-size:16px; margin:0 0 12px; display:flex; align-items:center; justify-content:space-between; }
  .sub { color:var(--muted); font-size:13px; }
  .nav { display:flex; gap:8px; flex-wrap:wrap; }
  .nav a { color:var(--text); text-decoration:none; background:var(--card); border:1px solid var(--border); padding:7px 12px; border-radius:8px; font-size:13px; font-weight:500; }
  .nav a:hover { border-color:var(--accent); color:var(--accent); }
  .grid { display:grid; grid-template-columns:repeat(auto-fit,minmax(220px,1fr)); gap:12px; margin-bottom:20px; }
  .card { background:var(--card); border:1px solid var(--border); border-radius:10px; padding:16px; }
  .section { background:var(--card); border:1px solid var(--border); border-radius:10px; padding:18px; margin-bottom:18px; }
  .label { color:var(--muted); font-size:12px; margin-bottom:6px; }
  .val { font-size:18px; font-weight:600; word-break:break-all; }
  .small { font-size:12px; color:var(--muted); margin-top:4px; word-break:break-all; }
  .badges { display:flex; gap:8px; flex-wrap:wrap; margin-top:8px; }
  .badge { display:inline-flex; align-items:center; gap:5px; padding:3px 10px; border-radius:999px; font-size:12px; font-weight:600; }
  .b-ok { background:rgba(63,185,80,.16); color:var(--ok); }
  .b-off { background:rgba(110,118,129,.18); color:var(--muted); }
  .b-cat { background:rgba(88,166,255,.16); color:var(--accent); }
  table { width:100%; border-collapse:collapse; font-size:13px; }
  th, td { text-align:left; padding:10px 8px; border-bottom:1px solid var(--border); vertical-align:top; }
  th { color:var(--muted); font-weight:600; font-size:12px; }
  tr:last-child td { border-bottom:none; }
  code { background:var(--panel); border:1px solid var(--border); padding:2px 6px; border-radius:5px; font-family:ui-monospace,SFMono-Regular,Menlo,monospace; font-size:12px; color:#c9d1d9; }
  pre { background:var(--panel); border:1px solid var(--border); border-radius:8px; padding:12px; overflow:auto; font-size:12px; color:#c9d1d9; margin:8px 0 0; }
  .cmd-grid { display:grid; grid-template-columns:repeat(auto-fit,minmax(280px,1fr)); gap:12px; }
  .cmd-box { background:var(--panel); border:1px solid var(--border); border-radius:8px; padding:12px; }
  .cmd-title { font-size:13px; font-weight:600; margin-bottom:6px; }
  .muted { color:var(--muted); }
  button.refresh { background:#238636; color:#fff; border:none; padding:6px 12px; border-radius:8px; cursor:pointer; font-size:12px; font-weight:600; }
  button.refresh:hover { opacity:.9; }
</style>
</head>
<body>
<div class="wrap">
  <header>
    <div>
      <h1 id="title">Mr.Li Control UI</h1>
      <div class="sub" id="subtitle">本地离线控制台 · Core + Plugins + Schedules + AI Agents</div>
    </div>
    <div class="nav">
      <a href="/debug/traces">Session Traces</a>
      <a href="/downloads">Downloads</a>
      <a href="/kindle">Kindle 中控</a>
      <button class="refresh" onclick="loadAll()">刷新状态</button>
    </div>
  </header>

  <section id="overview">
    <div class="grid">
      <div class="card">
        <div class="label">Core 通道与引擎</div>
        <div class="badges" id="core-badges"><span class="badge b-off">加载中...</span></div>
        <div class="small" id="service-prefix">Service Prefix: --</div>
      </div>
      <div class="card">
        <div class="label">Profile 配置</div>
        <div class="val" id="assistant-name">--</div>
        <div class="small" id="profile-dir">未加载自定义 Profile（使用通用默认值）</div>
      </div>
      <div class="card">
        <div class="label">地理位置与时区</div>
        <div class="val" id="location-city">未配置</div>
        <div class="small" id="location-detail">--</div>
      </div>
      <div class="card">
        <div class="label">能力与任务总览</div>
        <div class="val" id="counts">--</div>
        <div class="small" id="counts-sub">--</div>
      </div>
    </div>
  </section>

  <section class="section" id="plugins-section">
    <h2>
      <span>Plugins 插件列表</span>
      <span class="sub">通过 <code>profiles/personal/profile.json</code> 的 <code>plugins.enabled</code> 控制启停</span>
    </h2>
    <div style="overflow-x:auto">
      <table>
        <thead>
          <tr><th>ID</th><th>名称 / 说明</th><th>分类</th><th>状态</th><th>命令与 HTTP 挂载</th><th>CLI 管理提示</th></tr>
        </thead>
        <tbody id="plugins-body"><tr><td colspan="6" class="muted">加载中...</td></tr></tbody>
      </table>
    </div>
  </section>

  <section class="section" id="schedules-section">
    <h2>
      <span>Schedules 定时任务</span>
      <span class="sub">汇总已启用插件内置任务 + <code>schedules.json</code> 自定义任务</span>
    </h2>
    <div style="overflow-x:auto">
      <table>
        <thead>
          <tr><th>ID</th><th>名称</th><th>计划</th><th>来源</th><th>状态</th><th>说明</th></tr>
        </thead>
        <tbody id="schedules-body"><tr><td colspan="6" class="muted">加载中...</td></tr></tbody>
      </table>
    </div>
  </section>

  <section class="section" id="agents-section">
    <h2>
      <span>AI Agents &amp; Onboarding 自助接入</span>
      <span class="sub">开箱即用命令参考</span>
    </h2>
    <div class="cmd-grid">
      <div class="cmd-box">
        <div class="cmd-title">1. 一键引导向导（Onboard）</div>
        <div class="small">初始化个人 Profile、城市、核心通道与插件开关</div>
        <pre>scripts/mrli.sh onboard --quickstart
scripts/mrli.sh onboard --manual</pre>
      </div>
      <div class="cmd-box">
        <div class="cmd-title">2. AI Agent 后端配置（OpenRouter / OpenCode / CLI）</div>
        <div class="small">查看支持的 AI 后端、引导配置密钥并做只读体检</div>
        <pre>scripts/mrli.sh agent list
scripts/mrli.sh agent setup
scripts/mrli.sh agent test</pre>
      </div>
      <div class="cmd-box">
        <div class="cmd-title">3. MCP 工具与后台服务</div>
        <div class="small">查看内置 MCP 能力与 launchd 服务状态</div>
        <pre>mr-li builtin-mcp   # 内置工具 MCP
mr-li ha-mcp        # Home Assistant MCP
scripts/mrli.sh service status user</pre>
      </div>
    </div>
  </section>
</div>
<script>
function esc(s) {
  return String(s ?? '').replace(/[&<>"]/g, c => ({'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;'}[c]));
}

function badge(ok, onText, offText) {
  return `<span class="badge ${ok ? 'b-ok' : 'b-off'}">${ok ? '● ' + onText : '○ ' + offText}</span>`;
}

async function loadAll() {
  try {
    const [ovRes, plRes, scRes] = await Promise.all([
      fetch('/api/dashboard/overview'),
      fetch('/api/plugins'),
      fetch('/api/schedules')
    ]);
    const ov = await ovRes.json();
    const plugins = await plRes.json();
    const schedules = await scRes.json();

    document.getElementById('title').textContent = `${ov.assistant_name || 'Mr.Li'} · Control UI`;
    document.getElementById('assistant-name').textContent = ov.assistant_name || 'Mr.Li';
    document.getElementById('profile-dir').textContent = ov.profile_dir || '未加载自定义 Profile（使用通用默认值）';
    document.getElementById('service-prefix').textContent = `Service Prefix: ${ov.service_prefix || 'com.mr-li'}`;

    const core = ov.core || {};
    document.getElementById('core-badges').innerHTML = [
      badge(core.feishu_configured, '飞书已配置', '飞书未配置'),
      badge(core.openrouter_configured, 'OpenRouter 已配置', 'OpenRouter 未配置'),
      badge(core.ha_configured, 'HA 已连接', 'HA 未配置')
    ].join('');

    const loc = ov.location || {};
    document.getElementById('location-city').textContent = loc.city || '未配置城市';
    const coords = (loc.latitude != null && loc.longitude != null) ? `${loc.latitude}, ${loc.longitude}` : '未解析经纬度';
    document.getElementById('location-detail').textContent = `${coords} · ${loc.timezone || '默认时区'}`;

    document.getElementById('counts').textContent = `${ov.plugins_enabled} / ${ov.plugins_total} 插件`;
    document.getElementById('counts-sub').textContent = `已注册定时任务：${ov.schedules_total} 项`;

    const pb = document.getElementById('plugins-body');
    if (!plugins.length) {
      pb.innerHTML = '<tr><td colspan="6" class="muted">暂无已注册插件</td></tr>';
    } else {
      pb.innerHTML = plugins.map(p => {
        const cmds = (p.commands || []).map(c => `<code>${esc(c)}</code>`).join(' ');
        const mounts = (p.http_mounts || []).map(m => `<code>${esc(m)}</code>`).join(' ');
        const combined = [cmds, mounts].filter(Boolean).join('<br/>') || '<span class="muted">-</span>';
        return `<tr>
          <td><code>${esc(p.id)}</code></td>
          <td><b>${esc(p.name)}</b><div class="small">${esc(p.description)}</div></td>
          <td><span class="badge b-cat">${esc(p.category)}</span></td>
          <td>${badge(p.enabled, '已启用', '已禁用')}</td>
          <td>${combined}</td>
          <td><code>scripts/mrli.sh plugin ${esc(p.id)} status</code></td>
        </tr>`;
      }).join('');
    }

    const sb = document.getElementById('schedules-body');
    if (!schedules.length) {
      sb.innerHTML = '<tr><td colspan="6" class="muted">当前无定时任务</td></tr>';
    } else {
      sb.innerHTML = schedules.map(s => `<tr>
        <td><code>${esc(s.id)}</code></td>
        <td><b>${esc(s.name)}</b></td>
        <td><code>${esc(s.schedule)}</code></td>
        <td><code>${esc(s.source)}</code></td>
        <td>${badge(s.enabled, '启用', '停用')}</td>
        <td>${esc(s.description)}</td>
      </tr>`).join('');
    }
  } catch (err) {
    document.getElementById('subtitle').textContent = '加载失败：' + err;
  }
}

loadAll();
</script>
</body>
</html>"#;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::ScheduleSpec;

    fn test_state(cfg: crate::config::Config) -> ServerState {
        let dir = std::env::temp_dir().join(format!("mr-li-trace-test-{}", Uuid::new_v4()));
        let hub = TraceHub::init(&dir);
        let cfg = Arc::new(cfg);
        let registry = Arc::new(crate::plugin::PluginRegistry::from_config(&cfg));
        ServerState { hub, cfg, registry }
    }

    #[tokio::test]
    async fn api_plugins_and_schedules_reflect_registry_state() {
        let mut cfg = crate::config::Config::fixture();
        cfg.profile.plugins.enabled = vec!["ha".into(), "news".into()];
        cfg.news_enabled = true;
        cfg.profile.schedules.push(ScheduleSpec {
            id: "bedtime".into(),
            name: "晚间关灯".into(),
            cron: "0 22 * * *".into(),
            enabled: true,
            action_type: "ha_service".into(),
            target: "light.bedroom".into(),
        });
        let state = test_state(cfg.clone());
        let Json(plugins) = api_plugins(State(state.clone())).await;
        assert_eq!(plugins.len(), 13);
        assert_eq!(plugins.iter().filter(|p| p.enabled).count(), 2);
        assert!(plugins.iter().any(|p| p.id == "ha" && p.enabled));
        assert!(plugins.iter().any(|p| p.id == "kindle" && !p.enabled));

        let Json(schedules) = api_schedules(State(state.clone())).await;
        assert!(
            schedules
                .iter()
                .any(|s| s.id == "news" && s.source == "plugin:news")
        );
        assert!(
            schedules
                .iter()
                .any(|s| s.id == "bedtime" && s.source == "profile")
        );
        assert!(!schedules.iter().any(|s| s.id == "posture"));

        // Ensure router merges cleanly without panicking (both minimal and full).
        let _minimal_router = build_app(state.hub.clone(), Arc::new(cfg), None);
        let full_cfg = Arc::new(crate::config::Config::fixture());
        let _full_router = build_app(state.hub, full_cfg, None);
    }

    #[tokio::test]
    async fn dashboard_page_and_overview_api_work() {
        let mut cfg = crate::config::Config::fixture();
        cfg.profile.assistant_name = Some("Studio Assistant".into());
        cfg.profile.location.city = Some("Tokyo".into());
        cfg.profile.plugins.enabled = vec!["ha".into(), "kindle".into()];
        cfg.openrouter_api_key = "sk-test-key".into();

        let state = test_state(cfg);
        let Html(html) = dashboard_page().await;
        assert!(html.contains("Control UI"));
        assert!(html.contains("/api/dashboard/overview"));
        assert!(html.contains("/api/plugins"));
        assert!(html.contains("/api/schedules"));
        assert!(html.contains("scripts/mrli.sh onboard"));

        let Json(overview) = api_dashboard_overview(State(state)).await;
        assert_eq!(overview.assistant_name, "Studio Assistant");
        assert_eq!(
            overview.service_prefix,
            crate::service::DEFAULT_SERVICE_PREFIX
        );
        assert_eq!(overview.location.city.as_deref(), Some("Tokyo"));
        assert_eq!(overview.location.latitude, Some(35.6762));
        assert_eq!(overview.location.longitude, Some(139.6503));
        assert_eq!(overview.location.timezone.as_deref(), Some("Asia/Tokyo"));
        assert_eq!(overview.plugins_total, 13);
        assert_eq!(overview.plugins_enabled, 2);
        assert!(overview.core.feishu_configured);
        assert!(overview.core.openrouter_configured);
        assert!(!overview.core.ha_configured);
    }
}
