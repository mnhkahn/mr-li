//! High-concurrency file downloader backed by aria2c with automatic Clash/Mihomo proxy routing.
use crate::config::Config;
use anyhow::{Context, Result, bail, ensure};
use axum::{
    Router,
    body::Body,
    extract::{Path as AxumPath, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::get,
};
use futures_util::stream;
use reqwest::{Client, Url};
use serde_json::Value;
use std::{
    collections::{HashMap, VecDeque},
    future::Future,
    net::IpAddr,
    path::{Path, PathBuf},
    pin::Pin,
    process::Stdio,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncSeekExt, BufReader},
    process::Command,
    sync::{Semaphore, watch},
};

pub const HELP: &str = "/download <链接...> [选项] 高并发下载文件（外网自动走 Clash 代理）\n\
选项：\n\
  --proxy / --clash   强制走 Clash 代理\n\
  --direct / --no-proxy 强制直连（不走代理）\n\
  --name <文件名>      指定保存文件名（仅单链接有效）\n\
  --dir <子目录>       保存到下载目录下的子目录\n\
  -x <1-16>           单文件并发连接数（默认 16）\n\
/download status [任务ID] 查看下载进度与结果\n\
/download list 查看全部进行中及最近下载任务\n\
/download cancel <任务ID> 取消正在进行或排队中的下载";

pub const DEFAULT_MAX_CONCURRENT: usize = 8;
pub const DEFAULT_CONNECTIONS: u8 = 16;
const QUICK_WAIT: Duration = Duration::from_secs(5);
const MAX_HISTORY: usize = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProxyMode {
    Auto,
    On,
    Off,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskStatus {
    Queued,
    Downloading,
    Completed,
    Failed,
    Cancelled,
}

impl TaskStatus {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Queued => "排队中",
            Self::Downloading => "下载中",
            Self::Completed => "已完成",
            Self::Failed => "失败",
            Self::Cancelled => "已取消",
        }
    }

    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }
}

#[derive(Debug, Clone)]
pub struct DownloadTask {
    pub id: String,
    pub url: String,
    pub target_dir: PathBuf,
    pub requested_name: Option<String>,
    pub saved_path: Option<PathBuf>,
    pub file_size: Option<u64>,
    pub status: TaskStatus,
    pub progress: String,
    pub proxy_label: String,
    pub connections: u8,
    pub created_at: Instant,
    pub finished_at: Option<Instant>,
    pub error: Option<String>,
    notify_on_finish: bool,
}

impl DownloadTask {
    fn elapsed(&self) -> Duration {
        self.finished_at
            .unwrap_or_else(Instant::now)
            .saturating_duration_since(self.created_at)
    }

    pub fn summary_line(&self) -> String {
        let target = self
            .saved_path
            .as_ref()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .or(self.requested_name.as_deref())
            .unwrap_or(&self.url);
        let extra = match self.status {
            TaskStatus::Downloading if !self.progress.is_empty() => format!(" · {}", self.progress),
            TaskStatus::Completed => {
                let size = self
                    .file_size
                    .map(|s| format!(" · {}", format_bytes(s)))
                    .unwrap_or_default();
                format!("{size} · 耗时 {}", format_duration(self.elapsed()))
            }
            TaskStatus::Failed => self
                .error
                .as_deref()
                .map(|e| format!(" · {e}"))
                .unwrap_or_default(),
            _ => String::new(),
        };
        format!(
            "[{}] {} · {} · {}{}",
            self.id,
            self.status.label(),
            target,
            self.proxy_label,
            extra
        )
    }

    pub fn detail(&self) -> String {
        let mut lines = vec![
            format!("任务 ID：{}", self.id),
            format!("状态：{}", self.status.label()),
            format!("链接：{}", self.url),
            format!(
                "网络：{}（{} 线程并发）",
                self.proxy_label, self.connections
            ),
        ];
        if let Some(path) = &self.saved_path {
            lines.push(format!("保存路径：{}", path.display()));
            if let Some(url) = share_url_for_path(path) {
                lines.push(format!("局域网下载：{url}"));
            }
        } else {
            lines.push(format!("保存目录：{}", self.target_dir.display()));
        }
        if let Some(size) = self.file_size {
            lines.push(format!("文件大小：{}", format_bytes(size)));
        }
        if self.status == TaskStatus::Downloading && !self.progress.is_empty() {
            lines.push(format!("当前进度：{}", self.progress));
        }
        if self.status.is_terminal() {
            lines.push(format!("耗时：{}", format_duration(self.elapsed())));
        }
        if let Some(err) = &self.error {
            lines.push(format!("错误：{err}"));
        }
        lines.join("\n")
    }
}

pub type CompletionCallback =
    Arc<dyn Fn(DownloadTask) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

struct Inner {
    tasks: HashMap<String, DownloadTask>,
    order: VecDeque<String>,
    cancels: HashMap<String, watch::Sender<bool>>,
    done_txs: HashMap<String, watch::Sender<bool>>,
}

pub struct DownloadManager {
    semaphore: Arc<Semaphore>,
    max_concurrent: usize,
    inner: Arc<Mutex<Inner>>,
}

static MANAGER: OnceLock<Arc<DownloadManager>> = OnceLock::new();

pub fn manager(max_concurrent: usize) -> Arc<DownloadManager> {
    MANAGER
        .get_or_init(|| Arc::new(DownloadManager::new(max_concurrent)))
        .clone()
}

impl DownloadManager {
    pub fn new(max_concurrent: usize) -> Self {
        let max_concurrent = max_concurrent.clamp(1, 32);
        Self {
            semaphore: Arc::new(Semaphore::new(max_concurrent)),
            max_concurrent,
            inner: Arc::new(Mutex::new(Inner {
                tasks: HashMap::new(),
                order: VecDeque::new(),
                cancels: HashMap::new(),
                done_txs: HashMap::new(),
            })),
        }
    }

    pub fn get(&self, id: &str) -> Option<DownloadTask> {
        self.inner.lock().unwrap().tasks.get(id).cloned()
    }

    pub fn list(&self) -> Vec<DownloadTask> {
        let guard = self.inner.lock().unwrap();
        guard
            .order
            .iter()
            .rev()
            .filter_map(|id| guard.tasks.get(id).cloned())
            .collect()
    }

    pub fn cancel(&self, id: &str) -> Result<String> {
        let mut guard = self.inner.lock().unwrap();
        let status = guard
            .tasks
            .get(id)
            .with_context(|| format!("未找到下载任务：{id}"))?
            .status
            .clone();
        if status.is_terminal() {
            return Ok(format!(
                "任务 {id} 已处于「{}」状态，无需取消。",
                status.label()
            ));
        }
        if let Some(tx) = guard.cancels.get(id) {
            let _ = tx.send(true);
        }
        if let Some(task) = guard.tasks.get_mut(id) {
            task.status = TaskStatus::Cancelled;
            task.finished_at = Some(Instant::now());
        }
        if let Some(done_tx) = guard.done_txs.get(id) {
            let _ = done_tx.send(true);
        }
        Ok(format!("已发送取消信号给下载任务：{id}"))
    }

    pub fn enable_completion_notify(&self, id: &str) -> Option<DownloadTask> {
        let mut guard = self.inner.lock().unwrap();
        let task = guard.tasks.get_mut(id)?;
        if !task.status.is_terminal() {
            task.notify_on_finish = true;
        }
        Some(task.clone())
    }

    fn prune_locked(inner: &mut Inner) {
        while inner.order.len() > MAX_HISTORY {
            if let Some(pos) = inner
                .order
                .iter()
                .position(|id| inner.tasks.get(id).is_some_and(|t| t.status.is_terminal()))
            {
                if let Some(old_id) = inner.order.remove(pos) {
                    inner.tasks.remove(&old_id);
                    inner.cancels.remove(&old_id);
                    inner.done_txs.remove(&old_id);
                }
            } else {
                break;
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn submit(
        self: &Arc<Self>,
        aria2_bin: String,
        url: String,
        target_dir: PathBuf,
        requested_name: Option<String>,
        proxy_url: Option<String>,
        proxy_label: String,
        connections: u8,
        on_complete: Option<CompletionCallback>,
    ) -> Result<(String, watch::Receiver<bool>)> {
        tokio::fs::create_dir_all(&target_dir)
            .await
            .with_context(|| format!("无法创建下载目录：{}", target_dir.display()))?;

        let id = format!("dl-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
        let (cancel_tx, mut cancel_rx) = watch::channel(false);
        let (done_tx, done_rx) = watch::channel(false);

        let task = DownloadTask {
            id: id.clone(),
            url: url.clone(),
            target_dir: target_dir.clone(),
            requested_name: requested_name.clone(),
            saved_path: None,
            file_size: None,
            status: TaskStatus::Queued,
            progress: String::new(),
            proxy_label: proxy_label.clone(),
            connections,
            created_at: Instant::now(),
            finished_at: None,
            error: None,
            notify_on_finish: false,
        };

        {
            let mut guard = self.inner.lock().unwrap();
            guard.tasks.insert(id.clone(), task);
            guard.order.push_back(id.clone());
            guard.cancels.insert(id.clone(), cancel_tx);
            guard.done_txs.insert(id.clone(), done_tx.clone());
            Self::prune_locked(&mut guard);
        }

        let inner = self.inner.clone();
        let semaphore = self.semaphore.clone();
        let task_id = id.clone();

        tokio::spawn(async move {
            let permit = tokio::select! {
                p = semaphore.acquire_owned() => match p {
                    Ok(p) => p,
                    Err(_) => return,
                },
                _ = cancel_rx.changed() => {
                    if *cancel_rx.borrow() {
                        finish_task(&inner, &task_id, TaskStatus::Cancelled, None, None, None);
                        let _ = done_tx.send(true);
                        return;
                    }
                    return;
                }
            };

            if *cancel_rx.borrow() {
                drop(permit);
                finish_task(&inner, &task_id, TaskStatus::Cancelled, None, None, None);
                let _ = done_tx.send(true);
                return;
            }

            {
                let mut guard = inner.lock().unwrap();
                if let Some(t) = guard.tasks.get_mut(&task_id) {
                    if t.status == TaskStatus::Cancelled {
                        drop(permit);
                        let _ = done_tx.send(true);
                        return;
                    }
                    t.status = TaskStatus::Downloading;
                }
            }

            let run_result = run_aria2(
                &aria2_bin,
                &url,
                &target_dir,
                requested_name.as_deref(),
                proxy_url.as_deref(),
                connections,
                &inner,
                &task_id,
                &mut cancel_rx,
            )
            .await;

            drop(permit);

            let finished = match run_result {
                Ok(RunOutcome::Completed { saved_path, size }) => finish_task(
                    &inner,
                    &task_id,
                    TaskStatus::Completed,
                    saved_path,
                    size,
                    None,
                ),
                Ok(RunOutcome::Cancelled) => {
                    finish_task(&inner, &task_id, TaskStatus::Cancelled, None, None, None)
                }
                Err(err) => finish_task(
                    &inner,
                    &task_id,
                    TaskStatus::Failed,
                    None,
                    None,
                    Some(err.to_string()),
                ),
            };

            let _ = done_tx.send(true);

            if let (Some(cb), Some((task, should_notify))) = (on_complete, finished) {
                if should_notify && task.status != TaskStatus::Cancelled {
                    cb(task).await;
                }
            }
        });

        Ok((id, done_rx))
    }
}

fn finish_task(
    inner: &Arc<Mutex<Inner>>,
    task_id: &str,
    status: TaskStatus,
    saved_path: Option<PathBuf>,
    file_size: Option<u64>,
    error: Option<String>,
) -> Option<(DownloadTask, bool)> {
    let mut guard = inner.lock().unwrap();
    guard.cancels.remove(task_id);
    let task = guard.tasks.get_mut(task_id)?;
    task.status = status;
    task.finished_at = Some(Instant::now());
    if saved_path.is_some() {
        task.saved_path = saved_path;
    }
    if file_size.is_some() {
        task.file_size = file_size;
    }
    if error.is_some() {
        task.error = error;
    }
    let should_notify = task.notify_on_finish;
    Some((task.clone(), should_notify))
}

enum RunOutcome {
    Completed {
        saved_path: Option<PathBuf>,
        size: Option<u64>,
    },
    Cancelled,
}

#[allow(clippy::too_many_arguments)]
async fn run_aria2(
    aria2_bin: &str,
    url: &str,
    target_dir: &Path,
    requested_name: Option<&str>,
    proxy_url: Option<&str>,
    connections: u8,
    inner: &Arc<Mutex<Inner>>,
    task_id: &str,
    cancel_rx: &mut watch::Receiver<bool>,
) -> Result<RunOutcome> {
    let bin = resolve_aria2_bin(aria2_bin)?;
    let mut cmd = Command::new(&bin);
    let conn = connections.clamp(1, 16).to_string();

    cmd.arg(format!("--dir={}", target_dir.display()))
        .arg("-x")
        .arg(&conn)
        .arg("-s")
        .arg(&conn)
        .arg("-k")
        .arg("1M")
        .arg("--continue=true")
        .arg("--auto-file-renaming=true")
        .arg("--allow-overwrite=false")
        .arg("--file-allocation=none")
        .arg("--max-tries=5")
        .arg("--retry-wait=3")
        .arg("--connect-timeout=15")
        .arg("--timeout=60")
        .arg("--summary-interval=2")
        .arg("--download-result=full")
        .arg("--console-log-level=warn")
        .arg("--show-console-readout=true")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    if let Some(name) = requested_name {
        cmd.arg("-o").arg(name);
    }

    if let Some(proxy) = proxy_url {
        cmd.arg(format!("--all-proxy={proxy}"));
    } else {
        cmd.arg("--all-proxy=");
        for key in [
            "http_proxy",
            "https_proxy",
            "all_proxy",
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
        ] {
            cmd.env_remove(key);
        }
    }

    cmd.arg("--").arg(url);

    let mut child = cmd
        .spawn()
        .with_context(|| format!("无法启动 aria2c（{}），请确认已安装 aria2", bin.display()))?;

    let stdout = child.stdout.take().context("无法读取 aria2c 标准输出")?;
    let stderr = child.stderr.take().context("无法读取 aria2c 错误输出")?;

    let inner_out = inner.clone();
    let id_out = task_id.to_owned();
    let stdout_task = tokio::spawn(async move {
        let mut reader = BufReader::new(stdout);
        let mut buf = Vec::new();
        let mut saved_path: Option<PathBuf> = None;
        let mut last_error_lines: VecDeque<String> = VecDeque::with_capacity(8);

        loop {
            buf.clear();
            let n = match reader.read_until(b'\n', &mut buf).await {
                Ok(n) => n,
                Err(_) => break,
            };
            if n == 0 {
                break;
            }
            let chunk = String::from_utf8_lossy(&buf);
            // aria2c console readout often uses '\r' to update progress in place.
            for segment in chunk.split(['\r', '\n']) {
                let line = segment.trim();
                if line.is_empty() {
                    continue;
                }
                if let Some(progress) = parse_progress_line(line) {
                    if let Ok(mut guard) = inner_out.lock() {
                        if let Some(t) = guard.tasks.get_mut(&id_out) {
                            t.progress = progress;
                        }
                    }
                }
                if let Some(path) = parse_result_path(line) {
                    saved_path = Some(path);
                }
                if line.contains("[ERROR]") || line.contains("|ERR") {
                    if last_error_lines.len() >= 5 {
                        last_error_lines.pop_front();
                    }
                    last_error_lines.push_back(line.to_owned());
                }
            }
        }
        (saved_path, last_error_lines.into_iter().collect::<Vec<_>>())
    });

    let stderr_task = tokio::spawn(async move {
        let mut reader = BufReader::new(stderr).lines();
        let mut lines = VecDeque::with_capacity(8);
        while let Ok(Some(line)) = reader.next_line().await {
            let trimmed = line.trim();
            if !trimmed.is_empty() {
                if lines.len() >= 5 {
                    lines.pop_front();
                }
                lines.push_back(trimmed.to_owned());
            }
        }
        lines.into_iter().collect::<Vec<_>>()
    });

    let status = tokio::select! {
        status = child.wait() => status.context("等待 aria2c 进程失败")?,
        _ = cancel_rx.changed() => {
            if *cancel_rx.borrow() {
                let _ = child.kill().await;
                let _ = child.wait().await;
                let _ = stdout_task.await;
                let _ = stderr_task.await;
                return Ok(RunOutcome::Cancelled);
            }
            child.wait().await.context("等待 aria2c 进程失败")?
        }
    };

    let (parsed_path, out_errors) = stdout_task.await.unwrap_or((None, Vec::new()));
    let err_lines = stderr_task.await.unwrap_or_default();

    if !status.success() {
        let detail = if !out_errors.is_empty() {
            out_errors.join(" | ")
        } else if !err_lines.is_empty() {
            err_lines.join(" | ")
        } else {
            format!("aria2c 退出码 {:?}", status.code())
        };
        bail!("下载失败：{detail}");
    }

    let saved_path = parsed_path.or_else(|| requested_name.map(|name| target_dir.join(name)));
    let size = match &saved_path {
        Some(p) => tokio::fs::metadata(p).await.ok().map(|m| m.len()),
        None => None,
    };

    Ok(RunOutcome::Completed { saved_path, size })
}

pub fn resolve_aria2_bin(configured: &str) -> Result<PathBuf> {
    let trimmed = configured.trim();
    let candidate = if trimmed.is_empty() {
        "aria2c"
    } else {
        trimmed
    };
    let path = Path::new(candidate);
    if path.components().count() > 1 {
        ensure!(
            path.is_file(),
            "未找到 aria2c 可执行文件：{}",
            path.display()
        );
        return Ok(path.to_path_buf());
    }
    if let Ok(path_env) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_env) {
            let full = dir.join(candidate);
            if full.is_file() {
                return Ok(full);
            }
        }
    }
    for fallback in [
        "/opt/homebrew/bin/aria2c",
        "/usr/local/bin/aria2c",
        "/usr/bin/aria2c",
    ] {
        let p = Path::new(fallback);
        if p.is_file() {
            return Ok(p.to_path_buf());
        }
    }
    bail!("未找到 aria2c，请先安装 aria2（macOS 可执行 brew install aria2）");
}

pub fn parse_progress_line(line: &str) -> Option<String> {
    // Example aria2c progress line:
    // [#2089b0 400KiB/33MiB(1%) CN:16 DL:12MiB ETA:2s]
    let trimmed = line.trim();
    if !trimmed.starts_with("[#") || !trimmed.ends_with(']') {
        return None;
    }
    let body = &trimmed[1..trimmed.len() - 1];
    let parts: Vec<&str> = body.split_whitespace().collect();
    if parts.len() < 2 {
        return None;
    }
    Some(parts[1..].join(" "))
}

pub fn parse_result_path(line: &str) -> Option<PathBuf> {
    // aria2c summary rows can have 4 or 5 columns depending on version/options:
    //   2089b0|OK  |    12MiB/s|/Users/name/downloads/file.tar.gz
    //   2089b0|OK  |    12MiB/s|100%|/Users/name/downloads/file.tar.gz
    if !line.contains('|') {
        return None;
    }
    let cols: Vec<&str> = line.split('|').map(str::trim).collect();
    if cols.len() >= 4 && cols[1] == "OK" {
        let candidate = *cols.last()?;
        if !candidate.is_empty() && candidate != "-" {
            return Some(PathBuf::from(candidate));
        }
    }
    None
}

pub fn validate_url(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    ensure!(!trimmed.is_empty(), "请提供下载链接");
    ensure!(
        !trimmed.chars().any(char::is_control),
        "下载链接不能包含控制字符"
    );
    if trimmed.starts_with("magnet:?") {
        ensure!(trimmed.len() <= 4096, "磁力链接过长");
        return Ok(trimmed.to_owned());
    }
    let url = Url::parse(trimmed).with_context(|| format!("无效的下载链接：{trimmed}"))?;
    ensure!(
        matches!(url.scheme(), "http" | "https" | "ftp" | "sftp"),
        "仅支持 http / https / ftp / sftp / magnet 链接，不支持 {}",
        url.scheme()
    );
    ensure!(url.host_str().is_some(), "下载链接缺少主机名");
    Ok(trimmed.to_owned())
}

const DIRECT_DOMAINS: &[&str] = &[
    "cn",
    "baidu.com",
    "bdstatic.com",
    "qq.com",
    "gtimg.com",
    "aliyuncs.com",
    "aliyun.com",
    "alicdn.com",
    "taobao.com",
    "tmall.com",
    "jd.com",
    "360buyimg.com",
    "163.com",
    "126.net",
    "bilibili.com",
    "bilivideo.com",
    "hdslb.com",
    "douyin.com",
    "byteimg.com",
    "feishu.cn",
    "larkoffice.com",
    "gitee.com",
    "zhihu.com",
    "zhimg.com",
    "douban.com",
    "xiaomi.com",
    "mi.com",
    "huawei.com",
    "huaweicloud.com",
    "myqcloud.com",
    "qiniucdn.com",
    "upyun.com",
    "weibo.com",
    "dingtalk.com",
    "cyeam.com",
];

fn is_local_or_private_host(host: &str) -> bool {
    let host = host
        .trim_matches(|c| c == '[' || c == ']')
        .to_ascii_lowercase();
    if host == "localhost"
        || host.ends_with(".local")
        || host.ends_with(".lan")
        || host.ends_with(".internal")
        || host.ends_with(".home.arpa")
    {
        return true;
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        return match ip {
            IpAddr::V4(v4) => {
                v4.is_loopback() || v4.is_private() || v4.is_link_local() || v4.is_unspecified()
            }
            IpAddr::V6(v6) => {
                v6.is_loopback()
                    || v6.is_unspecified()
                    || (v6.segments()[0] & 0xfe00) == 0xfc00
                    || (v6.segments()[0] & 0xffc0) == 0xfe80
            }
        };
    }
    false
}

/// Returns `true` when the URL should bypass proxy in `Auto` mode (LAN or known domestic CN site).
pub fn is_direct_url(raw: &str) -> bool {
    if raw.starts_with("magnet:?") {
        return false;
    }
    let Ok(url) = Url::parse(raw) else {
        return false;
    };
    let Some(host) = url.host_str() else {
        return false;
    };
    if is_local_or_private_host(host) {
        return true;
    }
    let lower = host.to_ascii_lowercase();
    DIRECT_DOMAINS
        .iter()
        .any(|suffix| lower == *suffix || lower.ends_with(&format!(".{suffix}")))
}

/// Detect a usable local Clash/Mihomo HTTP proxy URL.
pub async fn detect_clash_proxy(explicit: &str) -> Option<String> {
    let explicit = explicit.trim();
    if !explicit.is_empty() {
        return Some(explicit.to_owned());
    }

    // 1. Ask local Mihomo/Clash controller `/configs` for its active mixed-port or HTTP port.
    if let Some(proxy) = detect_from_mihomo_controller().await {
        return Some(proxy);
    }

    // 2. Check standard HTTP proxy environment variables.
    for key in [
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "ALL_PROXY",
        "all_proxy",
    ] {
        if let Ok(val) = std::env::var(key) {
            let trimmed = val.trim();
            if let Ok(u) = Url::parse(trimmed) {
                if matches!(u.scheme(), "http" | "https") {
                    return Some(trimmed.to_owned());
                }
            }
        }
    }

    // 3. Probe common local Clash / Mihomo HTTP/mixed ports.
    for port in [7890u16, 7897, 17890, 7891] {
        if tokio::time::timeout(
            Duration::from_millis(150),
            tokio::net::TcpStream::connect(("127.0.0.1", port)),
        )
        .await
        .is_ok_and(|r| r.is_ok())
        {
            return Some(format!("http://127.0.0.1:{port}"));
        }
    }

    None
}

async fn detect_from_mihomo_controller() -> Option<String> {
    let base =
        std::env::var("MR_LI_PROXY_CONTROLLER").unwrap_or_else(|_| "http://127.0.0.1:17990".into());
    let url = Url::parse(&base).ok()?;
    if url.scheme() != "http"
        || !matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))
    {
        return None;
    }
    let client = Client::builder()
        .no_proxy()
        .timeout(Duration::from_millis(1500))
        .build()
        .ok()?;
    let mut configs_url = url;
    configs_url.set_path("/configs");
    let mut req = client.get(configs_url);
    if let Ok(secret) = std::env::var("MR_LI_PROXY_SECRET") {
        if !secret.is_empty() {
            req = req.bearer_auth(secret);
        }
    }
    let resp = req.send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let body: Value = resp.json().await.ok()?;
    let port = body["mixed-port"]
        .as_u64()
        .filter(|p| *p > 0 && *p <= 65535)
        .or_else(|| body["port"].as_u64().filter(|p| *p > 0 && *p <= 65535))?;
    Some(format!("http://127.0.0.1:{port}"))
}

pub async fn resolve_proxy(
    mode: ProxyMode,
    url: &str,
    explicit_proxy: &str,
) -> Result<(Option<String>, String)> {
    match mode {
        ProxyMode::Off => Ok((None, "直连（已禁用代理）".into())),
        ProxyMode::On => {
            let proxy = detect_clash_proxy(explicit_proxy).await.context(
                "未检测到可用的 Clash 代理端口；请确认 Clash/Mihomo 已启动，或配置 MR_LI_DOWNLOAD_PROXY",
            )?;
            let label = format!("Clash 代理（{proxy}）");
            Ok((Some(proxy), label))
        }
        ProxyMode::Auto => {
            if is_direct_url(url) {
                Ok((None, "直连（内网/国内）".into()))
            } else if let Some(proxy) = detect_clash_proxy(explicit_proxy).await {
                let label = format!("Clash 代理（{proxy}）");
                Ok((Some(proxy), label))
            } else {
                Ok((None, "直连（未检测到 Clash，已回退直连）".into()))
            }
        }
    }
}

pub fn resolve_download_dir(cfg: &Config, sub_dir: Option<&str>) -> Result<PathBuf> {
    let base = if cfg.download_dir.is_absolute() {
        cfg.download_dir.clone()
    } else {
        cfg.workspace.join(&cfg.download_dir)
    };
    let Some(sub) = sub_dir.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(base);
    };
    ensure!(
        !sub.starts_with('/') && !sub.starts_with('\\') && !sub.contains('\0'),
        "子目录必须是相对路径"
    );
    let mut target = base;
    for comp in Path::new(sub).components() {
        match comp {
            std::path::Component::Normal(part) => {
                let s = part.to_str().context("子目录包含无效字符")?;
                ensure!(!s.chars().any(char::is_control), "子目录包含控制字符");
                target.push(part);
            }
            std::path::Component::CurDir => {}
            _ => bail!("子目录不允许包含 .. 或绝对路径"),
        }
    }
    Ok(target)
}

#[derive(Debug, PartialEq, Eq)]
pub enum ParsedCommand {
    Help,
    List,
    Status(Option<String>),
    Cancel(String),
    Start {
        urls: Vec<String>,
        proxy: ProxyMode,
        file_name: Option<String>,
        sub_dir: Option<String>,
        connections: Option<u8>,
    },
}

pub fn parse_command(raw: &str) -> Result<ParsedCommand> {
    let tokens = split_args(raw.trim())?;
    if tokens.is_empty() {
        return Ok(ParsedCommand::Help);
    }
    match tokens[0].as_str() {
        "help" | "-h" | "--help" => return Ok(ParsedCommand::Help),
        "list" | "ls" => return Ok(ParsedCommand::List),
        "status" | "ps" => return Ok(ParsedCommand::Status(tokens.get(1).cloned())),
        "cancel" | "stop" | "kill" => {
            let id = tokens
                .get(1)
                .cloned()
                .context("请提供要取消的任务 ID，例如 /download cancel dl-12345678")?;
            return Ok(ParsedCommand::Cancel(id));
        }
        _ => {}
    }

    let mut start_idx = 0;
    if tokens[0] == "start" || tokens[0] == "add" {
        start_idx = 1;
    }

    let mut urls = Vec::new();
    let mut proxy = ProxyMode::Auto;
    let mut file_name = None;
    let mut sub_dir = None;
    let mut connections = None;

    let mut i = start_idx;
    while i < tokens.len() {
        match tokens[i].as_str() {
            "--proxy" | "--clash" => {
                proxy = ProxyMode::On;
                i += 1;
            }
            "--direct" | "--no-proxy" => {
                proxy = ProxyMode::Off;
                i += 1;
            }
            "--auto-proxy" => {
                proxy = ProxyMode::Auto;
                i += 1;
            }
            "--name" | "-o" => {
                let v = tokens.get(i + 1).context("--name 缺少文件名参数")?;
                crate::files::validate_name(v)?;
                file_name = Some(v.clone());
                i += 2;
            }
            "--dir" | "-d" => {
                let v = tokens.get(i + 1).context("--dir 缺少子目录参数")?;
                sub_dir = Some(v.clone());
                i += 2;
            }
            "-x" | "--connections" => {
                let v = tokens.get(i + 1).context("-x 缺少并发连接数参数")?;
                let n: u8 = v.parse().context("并发连接数必须是 1–16 的整数")?;
                ensure!((1..=16).contains(&n), "并发连接数支持 1–16");
                connections = Some(n);
                i += 2;
            }
            other if other.starts_with('-') => {
                bail!("未知选项：{other}\n{HELP}");
            }
            url => {
                urls.push(validate_url(url)?);
                i += 1;
            }
        }
    }

    ensure!(!urls.is_empty(), "请提供至少一个下载链接。\n{HELP}");
    if urls.len() > 1 && file_name.is_some() {
        bail!("同时下载多个链接时不能指定 --name");
    }

    Ok(ParsedCommand::Start {
        urls,
        proxy,
        file_name,
        sub_dir,
        connections,
    })
}

fn split_args(input: &str) -> Result<Vec<String>> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut chars = input.chars().peekable();

    while let Some(c) = chars.next() {
        if let Some(q) = quote {
            if c == q {
                quote = None;
            } else if c == '\\' && q == '"' {
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            } else {
                current.push(c);
            }
        } else if c == '\'' || c == '"' {
            quote = Some(c);
        } else if c.is_whitespace() {
            if !current.is_empty() {
                args.push(std::mem::take(&mut current));
            }
        } else {
            current.push(c);
        }
    }
    ensure!(quote.is_none(), "命令引号未闭合");
    if !current.is_empty() {
        args.push(current);
    }
    Ok(args)
}

pub async fn command(
    cfg: &Config,
    args: &str,
    wait_until_done: bool,
    on_complete: Option<CompletionCallback>,
) -> Result<String> {
    let mgr = manager(cfg.download_max_concurrent);
    match parse_command(args)? {
        ParsedCommand::Help => Ok(HELP.into()),
        ParsedCommand::List => {
            let tasks = mgr.list();
            if tasks.is_empty() {
                return Ok("暂无下载任务。使用 /download <链接> 开始高并发下载。".into());
            }
            let active = tasks.iter().filter(|t| !t.status.is_terminal()).count();
            let mut lines = vec![format!(
                "下载任务（进行中 {active} / 并发上限 {}，共 {} 条）：",
                mgr.max_concurrent,
                tasks.len()
            )];
            for task in tasks.iter().take(20) {
                lines.push(task.summary_line());
            }
            Ok(lines.join("\n"))
        }
        ParsedCommand::Status(Some(id)) => {
            let task = mgr
                .get(&id)
                .with_context(|| format!("未找到下载任务：{id}"))?;
            Ok(task.detail())
        }
        ParsedCommand::Status(None) => {
            let tasks = mgr.list();
            if tasks.is_empty() {
                return Ok("当前没有下载任务。".into());
            }
            let active: Vec<_> = tasks.iter().filter(|t| !t.status.is_terminal()).collect();
            if active.is_empty() {
                Ok(format!(
                    "当前无进行中的下载，最近一条：\n{}",
                    tasks[0].detail()
                ))
            } else {
                let mut lines = vec![format!("正在下载 {} 项：", active.len())];
                for t in active {
                    lines.push(t.summary_line());
                }
                Ok(lines.join("\n"))
            }
        }
        ParsedCommand::Cancel(id) => mgr.cancel(&id),
        ParsedCommand::Start {
            urls,
            proxy,
            file_name,
            sub_dir,
            connections,
        } => {
            let target_dir = resolve_download_dir(cfg, sub_dir.as_deref())?;
            let conns = connections.unwrap_or(cfg.download_connections).clamp(1, 16);

            let mut submitted = Vec::with_capacity(urls.len());
            for (idx, url) in urls.into_iter().enumerate() {
                let (proxy_url, proxy_label) =
                    resolve_proxy(proxy, &url, &cfg.download_proxy).await?;
                let req_name = if idx == 0 { file_name.clone() } else { None };
                let (id, notify) = mgr
                    .submit(
                        cfg.aria2_bin.clone(),
                        url,
                        target_dir.clone(),
                        req_name,
                        proxy_url,
                        proxy_label,
                        conns,
                        on_complete.clone(),
                    )
                    .await?;
                submitted.push((id, notify));
            }

            if wait_until_done {
                for (_, done_rx) in &mut submitted {
                    let _ = done_rx.wait_for(|done| *done).await;
                }
            } else {
                let deadline = tokio::time::Instant::now() + QUICK_WAIT;
                for (_, done_rx) in &mut submitted {
                    if *done_rx.borrow() {
                        continue;
                    }
                    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                    if remaining.is_zero() {
                        break;
                    }
                    let _ = tokio::time::timeout(remaining, done_rx.wait_for(|done| *done)).await;
                }
            }

            let tasks: Vec<DownloadTask> = submitted
                .iter()
                .filter_map(|(id, _)| {
                    if wait_until_done {
                        mgr.get(id)
                    } else {
                        mgr.enable_completion_notify(id)
                    }
                })
                .collect();

            if tasks.len() == 1 {
                let task = &tasks[0];
                if task.status.is_terminal() {
                    return Ok(task.detail());
                }
                return Ok(format!(
                    "已开始高并发后台下载（完成后自动通知）：\n{}\n可用 /download status {} 查看进度，/download cancel {} 取消。",
                    task.detail(),
                    task.id,
                    task.id
                ));
            }

            let all_done = tasks.iter().all(|t| t.status.is_terminal());
            let header = if all_done {
                format!("批量下载已结束（共 {} 项）：", tasks.len())
            } else {
                format!(
                    "已提交 {} 项高并发下载（单文件 {} 线程，完成后自动通知）：",
                    tasks.len(),
                    conns
                )
            };
            let mut lines = vec![header];
            for t in &tasks {
                lines.push(t.summary_line());
            }
            if !all_done {
                lines.push(
                    "可用 /download status 查看进度，/download cancel <任务ID> 取消。".into(),
                );
            }
            Ok(lines.join("\n"))
        }
    }
}

pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut size = bytes as f64;
    let mut unit = 0;
    while size >= 1024.0 && unit < UNITS.len() - 1 {
        size /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{size:.2} {}", UNITS[unit])
    }
}

pub fn format_duration(d: Duration) -> String {
    let secs = d.as_secs();
    if secs < 60 {
        format!("{:.1}s", d.as_secs_f64())
    } else if secs < 3600 {
        format!("{}m{}s", secs / 60, secs % 60)
    } else {
        format!("{}h{}m{}s", secs / 3600, (secs % 3600) / 60, secs % 60)
    }
}

// ---------------------------------------------------------------------------
// LAN HTTP File Sharing (/downloads on the existing :18081 web server)
// ---------------------------------------------------------------------------

static SHARE_ROOT: OnceLock<PathBuf> = OnceLock::new();

pub fn set_share_root(root: PathBuf) {
    let _ = SHARE_ROOT.set(root);
}

fn lan_ip() -> Option<String> {
    let sock = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("1.1.1.1:80").ok()?;
    match sock.local_addr().ok()?.ip() {
        IpAddr::V4(v4) if !v4.is_loopback() => Some(v4.to_string()),
        _ => None,
    }
}

pub fn share_base_url() -> Option<String> {
    if let Ok(explicit) = std::env::var("MR_LI_DOWNLOAD_PUBLIC_URL") {
        let trimmed = explicit.trim().trim_end_matches('/');
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
    }
    let listen = crate::trace::listen_addr();
    let port = listen
        .rsplit_once(':')
        .and_then(|(_, p)| p.parse::<u16>().ok())
        .unwrap_or(18081);
    let ip = lan_ip()?;
    Some(format!("http://{ip}:{port}/downloads"))
}

pub fn share_url_for_path(saved: &Path) -> Option<String> {
    let root = SHARE_ROOT.get()?;
    let root_canon = std::fs::canonicalize(root).unwrap_or_else(|_| root.clone());
    let saved_canon = std::fs::canonicalize(saved).unwrap_or_else(|_| saved.to_path_buf());
    let rel = saved_canon.strip_prefix(&root_canon).ok()?;
    let base = share_base_url()?;
    let mut encoded = String::new();
    for comp in rel.components() {
        if let std::path::Component::Normal(part) = comp {
            if !encoded.is_empty() {
                encoded.push('/');
            }
            encoded.push_str(&percent_encode_segment(&part.to_string_lossy()));
        }
    }
    Some(format!("{base}/{encoded}"))
}

fn percent_encode_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(*b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

pub fn router(download_root: PathBuf) -> Router {
    set_share_root(download_root.clone());
    let state = Arc::new(download_root);
    Router::new()
        .route("/downloads", get(serve_root))
        .route("/downloads/", get(serve_root))
        .route("/downloads/{*path}", get(serve_subpath))
        .with_state(state)
}

async fn serve_root(State(root): State<Arc<PathBuf>>, headers: HeaderMap) -> Response {
    serve_path(&root, "", &headers).await
}

async fn serve_subpath(
    State(root): State<Arc<PathBuf>>,
    AxumPath(subpath): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    serve_path(&root, &subpath, &headers).await
}

async fn serve_path(root: &Path, subpath: &str, headers: &HeaderMap) -> Response {
    if let Err(e) = tokio::fs::create_dir_all(root).await {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("下载目录不可用：{e}"),
        )
            .into_response();
    }
    let Ok(root_canon) = tokio::fs::canonicalize(root).await else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "无法解析下载根目录").into_response();
    };

    let mut target = root_canon.clone();
    let mut rel_segments = Vec::new();
    for seg in subpath.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." || seg.contains('\\') || seg.contains('\0') {
            return (StatusCode::BAD_REQUEST, "非法路径").into_response();
        }
        target.push(seg);
        rel_segments.push(seg);
    }

    let Ok(target_canon) = tokio::fs::canonicalize(&target).await else {
        return (StatusCode::NOT_FOUND, "文件或目录不存在").into_response();
    };
    if !target_canon.starts_with(&root_canon) {
        return (StatusCode::FORBIDDEN, "禁止访问目录之外的文件").into_response();
    }

    let Ok(meta) = tokio::fs::metadata(&target_canon).await else {
        return (StatusCode::NOT_FOUND, "无法读取文件信息").into_response();
    };

    if meta.is_dir() {
        return render_directory(&target_canon, &rel_segments).await;
    }
    if meta.is_file() {
        return stream_file(&target_canon, meta.len(), headers).await;
    }
    (StatusCode::NOT_FOUND, "不支持的文件类型").into_response()
}

async fn render_directory(dir: &Path, rel_segments: &[&str]) -> Response {
    let mut entries = Vec::new();
    if let Ok(mut rd) = tokio::fs::read_dir(dir).await {
        while let Ok(Some(entry)) = rd.next_entry().await {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            let Ok(meta) = entry.metadata().await else {
                continue;
            };
            let is_dir = meta.is_dir();
            let size = if is_dir { 0 } else { meta.len() };
            let modified = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            entries.push((is_dir, modified, name, size));
        }
    }
    // Directories first, then newest files first.
    entries.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)).then(a.2.cmp(&b.2)));

    let current_path = if rel_segments.is_empty() {
        "/".to_owned()
    } else {
        format!("/{}/", rel_segments.join("/"))
    };
    let href_prefix = if rel_segments.is_empty() {
        "/downloads".to_owned()
    } else {
        let enc: Vec<String> = rel_segments
            .iter()
            .map(|s| percent_encode_segment(s))
            .collect();
        format!("/downloads/{}", enc.join("/"))
    };

    let mut rows = String::new();
    if !rel_segments.is_empty() {
        let parent_href = if rel_segments.len() == 1 {
            "/downloads/".to_owned()
        } else {
            let enc: Vec<String> = rel_segments[..rel_segments.len() - 1]
                .iter()
                .map(|s| percent_encode_segment(s))
                .collect();
            format!("/downloads/{}/", enc.join("/"))
        };
        rows.push_str(&format!(
            "<tr><td><a href=\"{parent_href}\">⬆️ 返回上一级</a></td><td>-</td><td>-</td></tr>"
        ));
    }

    for (is_dir, modified, name, size) in &entries {
        let href = if *is_dir {
            format!("{href_prefix}/{}/", percent_encode_segment(name))
        } else {
            format!("{href_prefix}/{}", percent_encode_segment(name))
        };
        let icon = if *is_dir { "📁" } else { "📄" };
        let size_str = if *is_dir {
            "目录".to_owned()
        } else {
            format_bytes(*size)
        };
        let time_str = chrono::DateTime::from_timestamp((*modified as i64) + 8 * 3600, 0)
            .map(|dt| dt.format("%Y-%m-%d %H:%M").to_string())
            .unwrap_or_else(|| "-".into());
        rows.push_str(&format!(
            "<tr><td><a href=\"{href}\">{icon} {}</a></td><td>{size_str}</td><td>{time_str}</td></tr>",
            html_escape(name)
        ));
    }
    if rows.is_empty() {
        rows.push_str("<tr><td colspan=\"3\" class=\"empty\">目录为空，在飞书发送 /download &lt;链接&gt; 即可下载到此目录</td></tr>");
    }

    let html = format!(
        r#"<!doctype html>
<html lang="zh-CN">
<head>
<meta charset="utf-8"/>
<meta name="viewport" content="width=device-width,initial-scale=1"/>
<title>李老师共享下载目录 - {path}</title>
<style>
  body {{ margin:0; padding:24px; background:#0d1117; color:#e6edf3; font-family:-apple-system,BlinkMacSystemFont,"SF Pro Text",sans-serif; }}
  .wrap {{ max-width:960px; margin:0 auto; }}
  h1 {{ font-size:20px; margin:0 0 6px; }}
  .sub {{ color:#8b949e; font-size:13px; margin-bottom:18px; }}
  table {{ width:100%; border-collapse:collapse; background:#161b22; border:1px solid #30363d; border-radius:8px; overflow:hidden; }}
  th, td {{ padding:11px 14px; text-align:left; border-bottom:1px solid #21262d; font-size:14px; }}
  th {{ color:#8b949e; font-weight:600; background:#1c2128; }}
  a {{ color:#58a6ff; text-decoration:none; word-break:break-all; }}
  a:hover {{ text-decoration:underline; }}
  .empty {{ color:#8b949e; text-align:center; padding:32px; }}
</style>
</head>
<body>
<div class="wrap">
  <h1>📦 共享下载目录</h1>
  <div class="sub">当前路径：{path} · 点击文件即可高速下载/复制（支持断点续传）</div>
  <table>
    <thead><tr><th>名称</th><th>大小</th><th>修改时间</th></tr></thead>
    <tbody>{rows}</tbody>
  </table>
</div>
</body>
</html>"#,
        path = html_escape(&current_path),
    );
    Html(html).into_response()
}

fn parse_byte_range(header_val: &str, total: u64) -> Option<(u64, u64)> {
    if total == 0 {
        return None;
    }
    let spec = header_val.strip_prefix("bytes=")?;
    let first = spec.split(',').next()?.trim();
    let (start_s, end_s) = first.split_once('-')?;
    if start_s.is_empty() {
        let suffix: u64 = end_s.parse().ok()?;
        if suffix == 0 {
            return None;
        }
        let start = total.saturating_sub(suffix);
        return Some((start, total - 1));
    }
    let start: u64 = start_s.parse().ok()?;
    if start >= total {
        return None;
    }
    let end = if end_s.is_empty() {
        total - 1
    } else {
        end_s.parse::<u64>().ok()?.min(total - 1)
    };
    if start > end {
        return None;
    }
    Some((start, end))
}

async fn stream_file(path: &Path, total_len: u64, headers: &HeaderMap) -> Response {
    let Ok(mut file) = tokio::fs::File::open(path).await else {
        return (StatusCode::NOT_FOUND, "无法打开文件").into_response();
    };

    let (status, start, end) = match headers.get(header::RANGE).and_then(|v| v.to_str().ok()) {
        Some(range_str) => match parse_byte_range(range_str, total_len) {
            Some((s, e)) => (StatusCode::PARTIAL_CONTENT, s, e),
            None => {
                let mut resp =
                    (StatusCode::RANGE_NOT_SATISFIABLE, "无效的 Range 请求").into_response();
                if let Ok(v) = HeaderValue::from_str(&format!("bytes */{total_len}")) {
                    resp.headers_mut().insert(header::CONTENT_RANGE, v);
                }
                return resp;
            }
        },
        None => (StatusCode::OK, 0, total_len.saturating_sub(1)),
    };

    let content_len = if total_len == 0 { 0 } else { end - start + 1 };
    if start > 0 && file.seek(std::io::SeekFrom::Start(start)).await.is_err() {
        return (StatusCode::INTERNAL_SERVER_ERROR, "文件定位失败").into_response();
    }

    let file_stream = stream::try_unfold((file, content_len), |(mut f, remaining)| async move {
        if remaining == 0 {
            return Ok::<_, std::io::Error>(None);
        }
        let chunk_size = remaining.min(64 * 1024) as usize;
        let mut buf = vec![0u8; chunk_size];
        let n = f.read(&mut buf).await?;
        if n == 0 {
            return Ok(None);
        }
        buf.truncate(n);
        Ok(Some((buf, (f, remaining - n as u64))))
    });

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("download.bin");
    let encoded_name = percent_encode_segment(file_name);

    let mut builder = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_LENGTH, content_len.to_string())
        .header(
            header::CONTENT_DISPOSITION,
            format!("attachment; filename*=UTF-8''{encoded_name}"),
        );

    if status == StatusCode::PARTIAL_CONTENT {
        builder = builder.header(
            header::CONTENT_RANGE,
            format!("bytes {start}-{end}/{total_len}"),
        );
    }

    builder
        .body(Body::from_stream(file_stream))
        .unwrap_or_else(|_| (StatusCode::INTERNAL_SERVER_ERROR, "响应构建失败").into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_vs_foreign_url_classification() {
        assert!(is_direct_url("http://127.0.0.1:8080/file.bin"));
        assert!(is_direct_url("http://localhost:3000/a.zip"));
        assert!(is_direct_url("http://192.168.1.10/nas.iso"));
        assert!(is_direct_url(
            "https://mirrors.tuna.tsinghua.edu.cn/ubuntu.iso"
        ));
        assert!(is_direct_url("https://dldir1.qq.com/weixin/mac.dmg"));
        assert!(is_direct_url(
            "https://gitee.com/user/repo/archive/main.zip"
        ));

        assert!(!is_direct_url(
            "https://github.com/rust-lang/rust/releases/download/1.0/a.tar.gz"
        ));
        assert!(!is_direct_url(
            "https://huggingface.co/model/resolve/main/weights.bin"
        ));
        assert!(!is_direct_url(
            "https://dl.google.com/chrome/mac/stable/GGRO/googlechrome.dmg"
        ));
        assert!(!is_direct_url("magnet:?xt=urn:btih:0123456789abcdef"));
    }

    #[test]
    fn parse_command_supports_urls_flags_and_subcommands() -> Result<()> {
        assert_eq!(parse_command("")?, ParsedCommand::Help);
        assert_eq!(parse_command("help")?, ParsedCommand::Help);
        assert_eq!(parse_command("list")?, ParsedCommand::List);
        assert_eq!(parse_command("status")?, ParsedCommand::Status(None));
        assert_eq!(
            parse_command("status dl-abc12345")?,
            ParsedCommand::Status(Some("dl-abc12345".into()))
        );
        assert_eq!(
            parse_command("cancel dl-abc12345")?,
            ParsedCommand::Cancel("dl-abc12345".into())
        );

        let parsed = parse_command(
            "https://github.com/a/b.tar.gz --proxy --name out.tar.gz --dir releases -x 16",
        )?;
        assert_eq!(
            parsed,
            ParsedCommand::Start {
                urls: vec!["https://github.com/a/b.tar.gz".into()],
                proxy: ProxyMode::On,
                file_name: Some("out.tar.gz".into()),
                sub_dir: Some("releases".into()),
                connections: Some(16),
            }
        );

        let multi = parse_command("https://example.com/1.bin https://example.com/2.bin --direct")?;
        assert_eq!(
            multi,
            ParsedCommand::Start {
                urls: vec![
                    "https://example.com/1.bin".into(),
                    "https://example.com/2.bin".into()
                ],
                proxy: ProxyMode::Off,
                file_name: None,
                sub_dir: None,
                connections: None,
            }
        );

        assert!(parse_command("file:///etc/passwd").is_err());
        assert!(parse_command("https://a.com/1 https://a.com/2 --name x.bin").is_err());
        assert!(parse_command("https://a.com/1 -x 32").is_err());
        Ok(())
    }

    #[test]
    fn parse_aria2_progress_and_result_lines() {
        assert_eq!(
            parse_progress_line("[#2089b0 400KiB/33MiB(1%) CN:16 DL:12MiB ETA:2s]").as_deref(),
            Some("400KiB/33MiB(1%) CN:16 DL:12MiB ETA:2s")
        );
        assert_eq!(parse_progress_line("normal log line"), None);

        assert_eq!(
            parse_result_path("2089b0|OK  |    12MiB/s|/tmp/downloads/test.bin"),
            Some(PathBuf::from("/tmp/downloads/test.bin"))
        );
        assert_eq!(
            parse_result_path("2089b0|OK  |    12MiB/s|100%|/tmp/downloads/test.bin"),
            Some(PathBuf::from("/tmp/downloads/test.bin"))
        );
        assert_eq!(
            parse_result_path("2089b0|ERR |        0B/s|/tmp/downloads/test.bin"),
            None
        );
    }

    #[test]
    fn resolve_download_dir_blocks_path_traversal() {
        let cfg = Config::fixture();
        assert!(resolve_download_dir(&cfg, Some("../escape")).is_err());
        assert!(resolve_download_dir(&cfg, Some("/etc")).is_err());
        let ok = resolve_download_dir(&cfg, Some("movies/2026")).unwrap();
        assert!(ok.ends_with("downloads/movies/2026"));
    }

    #[tokio::test]
    async fn download_local_http_file_with_aria2c() -> Result<()> {
        if resolve_aria2_bin("aria2c").is_err() {
            return Ok(());
        }
        use axum::{Router, routing::get};
        let payload = vec![b'A'; 64 * 1024];
        let body = payload.clone();
        let app = Router::new().route("/sample.bin", get(move || async move { body.clone() }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = std::env::temp_dir().join(format!("mr-li-dl-test-{}", uuid::Uuid::new_v4()));
        let mgr = Arc::new(DownloadManager::new(4));
        let url = format!("http://{addr}/sample.bin");
        let (id, mut done_rx) = mgr
            .submit(
                "aria2c".into(),
                url,
                dir.clone(),
                Some("sample.bin".into()),
                None,
                "直连".into(),
                8,
                None,
            )
            .await?;
        let _ = done_rx.wait_for(|done| *done).await;

        let task = mgr.get(&id).context("missing task")?;
        assert_eq!(
            task.status,
            TaskStatus::Completed,
            "error: {:?}",
            task.error
        );
        assert_eq!(task.file_size, Some(payload.len() as u64));
        let saved = dir.join("sample.bin");
        assert_eq!(tokio::fs::read(&saved).await?, payload);

        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[tokio::test]
    async fn lan_share_router_lists_and_streams_files_with_range_support() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("mr-li-share-test-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir_all(&dir).await?;
        tokio::fs::write(dir.join("hello.txt"), b"0123456789abcdef").await?;

        let app = router(dir.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = Client::builder().no_proxy().build()?;
        let listing = client
            .get(format!("http://{addr}/downloads/"))
            .send()
            .await?
            .text()
            .await?;
        assert!(listing.contains("hello.txt"));

        let full = client
            .get(format!("http://{addr}/downloads/hello.txt"))
            .send()
            .await?
            .bytes()
            .await?;
        assert_eq!(&full[..], b"0123456789abcdef");

        let partial = client
            .get(format!("http://{addr}/downloads/hello.txt"))
            .header(header::RANGE, "bytes=4-9")
            .send()
            .await?;
        assert_eq!(partial.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(&partial.bytes().await?[..], b"456789");

        let traversal = client
            .get(format!("http://{addr}/downloads/..%2Fetc%2Fpasswd"))
            .send()
            .await?;
        assert!(traversal.status().is_client_error());

        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
