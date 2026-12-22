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

async fn api_traces(State(hub): State<Arc<TraceHub>>) -> Json<Vec<SessionTrace>> {
    Json(hub.list())
}

async fn api_stream(
    State(hub): State<Arc<TraceHub>>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let mut rx = hub.tx.subscribe();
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
    State(hub): State<Arc<TraceHub>>,
    Json(req): Json<TestRouteReq>,
) -> Json<SessionTrace> {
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

pub async fn serve(data_dir: PathBuf, download_dir: PathBuf) -> Result<()> {
    let hub = TraceHub::init(&data_dir);
    let addr = listen_addr();
    let ha = crate::home_assistant::Settings::load().ok().flatten();
    let kindle_state = Arc::new(crate::kindle::KindleState::new(ha));
    crate::kindle::spawn_state_watcher(kindle_state.clone());
    let app = Router::new()
        .route("/", get(ui_page))
        .route("/debug/traces", get(ui_page))
        .route("/api/traces", get(api_traces))
        .route("/api/traces/stream", get(api_stream))
        .route("/api/test-route", post(api_test_route))
        .with_state(hub)
        .merge(crate::kindle::router(kindle_state))
        .merge(crate::download::router(download_dir));
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    tracing::info!(addr = %addr, "Web 服务已启动（Trace: / ，Kindle 中控: /kindle ，共享下载: /downloads/）");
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
