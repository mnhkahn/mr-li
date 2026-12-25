//! Persistent file downloader backed by a shared aria2 RPC daemon with automatic Clash/Mihomo proxy routing.
mod rpc;

use crate::config::Config;
use anyhow::{Context, Result, bail, ensure};
use axum::{
    Router,
    body::Body,
    extract::{Path as AxumPath, State},
    http::{HeaderMap, Method, StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::any,
};
use futures_util::stream;
use reqwest::{Client, Url};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
    future::Future,
    net::IpAddr,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{Arc, Mutex, Once, OnceLock},
    time::{Duration, Instant},
};
use tokio::sync::watch;

pub const HELP: &str = "/download <链接...> [选项] 高并发下载文件（外网自动走 Clash 代理）\n\
选项：\n\
  --proxy / --clash   强制走 Clash 代理\n\
  --direct / --no-proxy 强制直连（不走代理）\n\
  --name <文件名>      指定保存文件名（仅单链接有效）\n\
  --dir <子目录>       保存到子目录（支持多级树结构，如 movies/2026）\n\
  -x <1-16>           单文件并发连接数（默认 16）\n\
管理：\n\
  /download list                 查看进行中任务与最近记录\n\
  /download status [任务ID]       查看进度与详情\n\
  /download pause <任务ID|all>    暂停下载\n\
  /download resume <任务ID|all>   继续下载（失败/已取消任务重试也用它）\n\
  /download cancel <任务ID|all>   取消并移除任务\n\
搜索：\n\
  /download search <关键词>       在 torrentGalaxy 搜索种子磁力链接（按做种数排序）\n\
也可以直接在飞书发送 .torrent 种子文件（含图文消息中的种子），自动开始下载种子内容。";

pub const DEFAULT_MAX_CONCURRENT: usize = 8;
pub const DEFAULT_CONNECTIONS: u8 = 16;
pub const DEFAULT_RPC_PORT: u16 = 16800;
const QUICK_WAIT: Duration = Duration::from_secs(5);
const MAX_HISTORY: usize = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProxyMode {
    Auto,
    On,
    Off,
}

impl ProxyMode {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::On => "on",
            Self::Off => "off",
        }
    }

    fn parse(s: &str) -> Self {
        match s {
            "on" => Self::On,
            "off" => Self::Off,
            _ => Self::Auto,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskStatus {
    Queued,
    Downloading,
    Paused,
    Completed,
    Failed,
    Cancelled,
}

impl TaskStatus {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Queued => "排队中",
            Self::Downloading => "下载中",
            Self::Paused => "已暂停",
            Self::Completed => "已完成",
            Self::Failed => "失败",
            Self::Cancelled => "已取消",
        }
    }

    fn as_str(&self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Downloading => "downloading",
            Self::Paused => "paused",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    fn parse(s: &str) -> Self {
        match s {
            "downloading" => Self::Downloading,
            "paused" => Self::Paused,
            "completed" => Self::Completed,
            "failed" => Self::Failed,
            "cancelled" => Self::Cancelled,
            _ => Self::Queued,
        }
    }

    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotifyRoute {
    pub kind: String,
    pub target: String,
}

type NotifySender =
    Arc<dyn Fn(String, String, String) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

static NOTIFY_SENDER: OnceLock<NotifySender> = OnceLock::new();

pub fn set_notify_sender(sender: NotifySender) {
    let _ = NOTIFY_SENDER.set(sender);
}

fn now_ts() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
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
    pub created_at: i64,
    pub finished_at: Option<i64>,
    pub error: Option<String>,
    pub gid: Option<String>,
    pub downloaded: u64,
    pub total_size: u64,
    pub speed: u64,
    proxy_mode: ProxyMode,
    notify_on_finish: bool,
    notified: bool,
    notify_route: Option<NotifyRoute>,
    pub torrent_name: String,
    pub torrent_path: String,
}

impl DownloadTask {
    fn elapsed(&self) -> Duration {
        let end = self.finished_at.unwrap_or_else(now_ts);
        Duration::from_secs(end.saturating_sub(self.created_at).max(0) as u64)
    }

    fn target_label(&self) -> String {
        if !self.torrent_name.is_empty() {
            return self.torrent_name.clone();
        }
        self.saved_path
            .as_ref()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .or(self.requested_name.as_deref())
            .or_else(|| {
                self.url
                    .rsplit('/')
                    .next()
                    .filter(|s| !s.is_empty() && s.len() <= 80 && !s.starts_with('?'))
            })
            .unwrap_or(&self.url)
            .to_owned()
    }

    pub fn summary_line(&self) -> String {
        let target = self.target_label();
        let extra = match self.status {
            TaskStatus::Downloading if self.downloaded > 0 || self.total_size > 0 => {
                format!(" · {} · {}", self.progress_detail(), self.speed_detail())
            }
            TaskStatus::Paused if self.downloaded > 0 || self.total_size > 0 => {
                format!(" · 已下 {}", self.progress_detail())
            }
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

    fn speed_detail(&self) -> String {
        if self.speed > 0 {
            format!("速度 {}/s", format_bytes(self.speed))
        } else {
            "速度 0 B/s（当前无速度）".to_owned()
        }
    }

    fn progress_detail(&self) -> String {
        if self.total_size > 0 {
            let pct = (self.downloaded as f64 * 100.0 / self.total_size as f64).min(100.0);
            format!(
                "{pct:.1}%（{} / {}）",
                format_bytes(self.downloaded),
                format_bytes(self.total_size)
            )
        } else {
            format!("已下载 {}", format_bytes(self.downloaded))
        }
    }

    pub fn detail(&self) -> String {
        let mut lines = vec![
            format!("任务 ID：{}", self.id),
            format!("状态：{}", self.status.label()),
        ];
        if !self.torrent_name.is_empty() {
            lines.push(format!("种子文件：{}", self.torrent_name));
        } else {
            lines.push(format!("链接：{}", self.url));
        }
        lines.push(format!(
            "网络：{}（{} 线程并发）",
            self.proxy_label, self.connections
        ));
        if let Some(path) = &self.saved_path {
            lines.push(format!("保存路径：{}", path.display()));
            if let Some(url) = share_url_for_path(path) {
                lines.push(format!("局域网下载：{url}"));
            }
        } else {
            lines.push(format!("保存目录：{}", self.target_dir.display()));
            if let Some(base) = share_base_url() {
                lines.push(format!("文件浏览：{base}/"));
            }
        }
        if self.status == TaskStatus::Completed
            && let Some(cinema_url) = crate::jellyfin::global_public_url()
        {
            lines.push(format!("家庭影院：{cinema_url}"));
        }
        if let Some(size) = self
            .file_size
            .filter(|_| self.status == TaskStatus::Completed)
        {
            lines.push(format!("文件大小：{}", format_bytes(size)));
        }
        if matches!(
            self.status,
            TaskStatus::Downloading | TaskStatus::Paused | TaskStatus::Queued
        ) && (self.downloaded > 0 || self.total_size > 0)
        {
            let speed = if self.status == TaskStatus::Downloading {
                format!(" · {}", self.speed_detail())
            } else {
                String::new()
            };
            lines.push(format!("当前进度：{}{speed}", self.progress_detail()));
        }
        if self.status.is_terminal() {
            lines.push(format!("耗时：{}", format_duration(self.elapsed())));
        }
        if let Some(err) = &self.error {
            lines.push(format!("错误：{err}"));
        }
        if !self.status.is_terminal() {
            lines.push(format!(
                "操作：/download pause {} · /download resume {} · /download cancel {}",
                self.id, self.id, self.id
            ));
        }
        lines.join("\n")
    }
}

const DB_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS download_tasks (
    id TEXT PRIMARY KEY,
    url TEXT NOT NULL,
    target_dir TEXT NOT NULL,
    requested_name TEXT,
    proxy_mode TEXT NOT NULL DEFAULT 'auto',
    proxy_label TEXT NOT NULL DEFAULT '',
    connections INTEGER NOT NULL DEFAULT 16,
    gid TEXT,
    status TEXT NOT NULL,
    downloaded INTEGER NOT NULL DEFAULT 0,
    total_size INTEGER NOT NULL DEFAULT 0,
    speed INTEGER NOT NULL DEFAULT 0,
    file_size INTEGER,
    saved_path TEXT,
    error TEXT,
    created_at INTEGER NOT NULL,
    finished_at INTEGER,
    notify INTEGER NOT NULL DEFAULT 0,
    notified INTEGER NOT NULL DEFAULT 0,
    notify_kind TEXT,
    notify_target TEXT,
    torrent_name TEXT NOT NULL DEFAULT '',
    torrent_path TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS download_tasks_status ON download_tasks(status, created_at);
";

fn open_db(path: Option<&Path>) -> Result<Connection> {
    let conn = match path {
        Some(p) => Connection::open(p)?,
        None => Connection::open_in_memory()?,
    };
    conn.execute_batch("PRAGMA busy_timeout=3000; PRAGMA synchronous=NORMAL;")?;
    if path.is_some() {
        conn.execute_batch("PRAGMA journal_mode=WAL;")?;
    }
    conn.execute_batch(DB_SCHEMA)?;
    let columns = conn
        .prepare("PRAGMA table_info(download_tasks)")?
        .query_map([], |r| r.get::<_, String>(1))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if !columns.iter().any(|c| c == "torrent_name") {
        conn.execute_batch(
            "ALTER TABLE download_tasks ADD COLUMN torrent_name TEXT NOT NULL DEFAULT '';
             ALTER TABLE download_tasks ADD COLUMN torrent_path TEXT NOT NULL DEFAULT '';",
        )?;
    }
    conn.execute(
        "DELETE FROM download_tasks WHERE status IN ('completed','failed','cancelled') AND id NOT IN (
            SELECT id FROM download_tasks WHERE status IN ('completed','failed','cancelled') ORDER BY COALESCE(finished_at, created_at) DESC LIMIT 200
        )",
        [],
    )?;
    Ok(conn)
}

fn db_upsert(conn: &Connection, t: &DownloadTask) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO download_tasks (
            id, url, target_dir, requested_name, proxy_mode, proxy_label, connections, gid, status,
            downloaded, total_size, speed, file_size, saved_path, error, created_at, finished_at,
            notify, notified, notify_kind, notify_target, torrent_name, torrent_path
        ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23)",
        params![
            t.id,
            t.url,
            t.target_dir.to_string_lossy(),
            t.requested_name,
            t.proxy_mode.as_str(),
            t.proxy_label,
            t.connections,
            t.gid,
            t.status.as_str(),
            t.downloaded as i64,
            t.total_size as i64,
            t.speed as i64,
            t.file_size.map(|v| v as i64),
            t.saved_path.as_ref().map(|p| p.to_string_lossy().into_owned()),
            t.error,
            t.created_at,
            t.finished_at,
            t.notify_on_finish,
            t.notified,
            t.notify_route.as_ref().map(|r| r.kind.as_str()),
            t.notify_route.as_ref().map(|r| r.target.as_str()),
            t.torrent_name,
            t.torrent_path,
        ],
    )?;
    Ok(())
}

fn db_row_to_task(r: &rusqlite::Row<'_>) -> rusqlite::Result<DownloadTask> {
    let target_dir: String = r.get(2)?;
    let saved_path: Option<String> = r.get(13)?;
    let proxy_mode_s: String = r.get(4)?;
    let status_s: String = r.get(8)?;
    let kind: Option<String> = r.get(19)?;
    let target: Option<String> = r.get(20)?;
    Ok(DownloadTask {
        id: r.get(0)?,
        url: r.get(1)?,
        target_dir: PathBuf::from(target_dir),
        requested_name: r.get(3)?,
        saved_path: saved_path.map(PathBuf::from),
        file_size: r.get::<_, Option<i64>>(12)?.map(|v| v.max(0) as u64),
        status: TaskStatus::parse(&status_s),
        progress: String::new(),
        proxy_label: r.get(5)?,
        connections: r.get::<_, i64>(6)? as u8,
        created_at: r.get(15)?,
        finished_at: r.get(16)?,
        error: r.get(14)?,
        gid: r.get(7)?,
        downloaded: r.get::<_, i64>(9)?.max(0) as u64,
        total_size: r.get::<_, i64>(10)?.max(0) as u64,
        speed: r.get::<_, i64>(11)?.max(0) as u64,
        proxy_mode: ProxyMode::parse(&proxy_mode_s),
        notify_on_finish: r.get(17)?,
        notified: r.get(18)?,
        notify_route: kind.and_then(|kind| target.map(|target| NotifyRoute { kind, target })),
        torrent_name: r.get(21)?,
        torrent_path: r.get(22)?,
    })
}

const TASK_COLS: &str = "id,url,target_dir,requested_name,proxy_mode,proxy_label,connections,gid,status,downloaded,total_size,speed,file_size,saved_path,error,created_at,finished_at,notify,notified,notify_kind,notify_target,torrent_name,torrent_path";

fn query_task_rows(conn: &Connection, sql: &str) -> Vec<DownloadTask> {
    let Ok(mut stmt) = conn.prepare(sql) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map([], db_row_to_task) else {
        return Vec::new();
    };
    rows.flatten().collect()
}

fn db_load_tasks(conn: &Connection) -> Vec<DownloadTask> {
    let mut out = query_task_rows(
        conn,
        &format!(
            "SELECT {TASK_COLS} FROM download_tasks WHERE status NOT IN ('completed','failed','cancelled') ORDER BY created_at ASC"
        ),
    );
    out.extend(query_task_rows(
        conn,
        &format!(
            "SELECT {TASK_COLS} FROM download_tasks WHERE status IN ('completed','failed','cancelled') ORDER BY COALESCE(finished_at, created_at) DESC LIMIT {MAX_HISTORY}"
        ),
    ));
    out
}

struct Inner {
    tasks: HashMap<String, DownloadTask>,
    order: VecDeque<String>,
    done_txs: HashMap<String, watch::Sender<bool>>,
}

pub struct DownloadManager {
    aria2_bin: String,
    data_dir: PathBuf,
    rpc_port: u16,
    proxy_explicit: String,
    max_concurrent: usize,
    db: Arc<Mutex<Connection>>,
    inner: Arc<Mutex<Inner>>,
    kick: Arc<tokio::sync::Notify>,
    reconcile_lock: tokio::sync::Mutex<()>,
    supervisor_once: Once,
    stopped: std::sync::atomic::AtomicBool,
}

impl DownloadManager {
    #[cfg(test)]
    pub fn new(max_concurrent: usize) -> Self {
        Self::with_options(
            max_concurrent,
            "aria2c".into(),
            std::env::temp_dir().join(format!("mr-li-dl-{}", uuid::Uuid::new_v4().simple())),
            None,
            default_rpc_port(),
            String::new(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn with_options(
        max_concurrent: usize,
        aria2_bin: String,
        data_dir: PathBuf,
        db_path: Option<PathBuf>,
        rpc_port: u16,
        proxy_explicit: String,
    ) -> Self {
        let max_concurrent = max_concurrent.clamp(1, 32);
        let _ = std::fs::create_dir_all(&data_dir);
        if let Some(parent) = db_path.as_ref().and_then(|p| p.parent()) {
            let _ = std::fs::create_dir_all(parent);
        }
        let conn = open_db(db_path.as_deref()).expect("初始化下载任务数据库失败");
        let loaded = db_load_tasks(&conn);
        let mut tasks = HashMap::new();
        let mut order = VecDeque::new();
        let mut done_txs = HashMap::new();
        for t in loaded {
            let (tx, _) = watch::channel(t.status.is_terminal());
            order.push_back(t.id.clone());
            done_txs.insert(t.id.clone(), tx);
            tasks.insert(t.id.clone(), t);
        }
        Self {
            aria2_bin,
            data_dir,
            rpc_port,
            proxy_explicit,
            max_concurrent,
            db: Arc::new(Mutex::new(conn)),
            inner: Arc::new(Mutex::new(Inner {
                tasks,
                order,
                done_txs,
            })),
            kick: Arc::new(tokio::sync::Notify::new()),
            reconcile_lock: tokio::sync::Mutex::new(()),
            supervisor_once: Once::new(),
            stopped: std::sync::atomic::AtomicBool::new(false),
        }
    }

    #[cfg(test)]
    pub fn stop_supervisor(&self) {
        self.stopped
            .store(true, std::sync::atomic::Ordering::Relaxed);
        self.kick.notify_one();
    }

    pub fn ensure_supervisor(self: &Arc<Self>) {
        let me = self.clone();
        self.supervisor_once.call_once(move || {
            tokio::spawn(async move {
                me.run_loop().await;
            });
        });
    }

    pub fn get(&self, id: &str) -> Option<DownloadTask> {
        let resolved = self.resolve_id(id).ok()?;
        self.inner.lock().unwrap().tasks.get(&resolved).cloned()
    }

    pub fn list(&self) -> Vec<DownloadTask> {
        let guard = self.inner.lock().unwrap();
        let mut all: Vec<DownloadTask> = guard.tasks.values().cloned().collect();
        all.sort_by(|a, b| {
            let a_active = !a.status.is_terminal();
            let b_active = !b.status.is_terminal();
            b_active
                .cmp(&a_active)
                .then_with(|| b.created_at.cmp(&a.created_at))
                .then_with(|| a.id.cmp(&b.id))
        });
        all
    }

    fn resolve_id(&self, raw: &str) -> Result<String> {
        let guard = self.inner.lock().unwrap();
        let raw = raw.trim();
        if guard.tasks.contains_key(raw) {
            return Ok(raw.to_owned());
        }
        let prefixed = format!("dl-{raw}");
        if guard.tasks.contains_key(&prefixed) {
            return Ok(prefixed);
        }
        let needle = raw.strip_prefix("dl-").unwrap_or(raw);
        let matches: Vec<&String> = guard
            .tasks
            .keys()
            .filter(|id| {
                id.strip_prefix("dl-")
                    .is_some_and(|hex| !needle.is_empty() && hex.starts_with(needle))
            })
            .collect();
        match matches.len() {
            1 => Ok(matches[0].clone()),
            0 => bail!("未找到下载任务：{raw}（可用 /download list 查看任务 ID）"),
            _ => bail!("任务 ID 前缀 {raw} 不唯一，请补全几位"),
        }
    }

    fn target_ids(&self, target: &str) -> Result<Vec<String>> {
        if target.trim().eq_ignore_ascii_case("all") {
            let guard = self.inner.lock().unwrap();
            let mut ids: Vec<String> = guard
                .tasks
                .values()
                .filter(|t| !t.status.is_terminal())
                .map(|t| t.id.clone())
                .collect();
            ids.sort();
            if ids.is_empty() {
                bail!("当前没有进行中的下载任务。");
            }
            Ok(ids)
        } else {
            Ok(vec![self.resolve_id(target)?])
        }
    }

    pub fn enable_completion_notify(&self, id: &str) -> Option<DownloadTask> {
        let mut guard = self.inner.lock().unwrap();
        let task = guard.tasks.get_mut(id)?;
        if !task.status.is_terminal() {
            task.notify_on_finish = true;
            let snapshot = task.clone();
            drop(guard);
            if let Err(e) = db_upsert(&self.db.lock().unwrap(), &snapshot) {
                tracing::warn!(error = %e, task_id = %id, "保存下载通知标记失败");
            }
            return Some(snapshot);
        }
        Some(task.clone())
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn submit(
        self: &Arc<Self>,
        url: String,
        target_dir: PathBuf,
        requested_name: Option<String>,
        proxy_mode: ProxyMode,
        proxy_label: String,
        connections: u8,
        notify_route: Option<NotifyRoute>,
    ) -> Result<(String, watch::Receiver<bool>)> {
        self.ensure_supervisor();
        tokio::fs::create_dir_all(&target_dir)
            .await
            .with_context(|| format!("无法创建下载目录：{}", target_dir.display()))?;

        let id = format!("dl-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
        let (done_tx, done_rx) = watch::channel(false);
        let task = DownloadTask {
            id: id.clone(),
            url,
            target_dir,
            requested_name,
            saved_path: None,
            file_size: None,
            status: TaskStatus::Queued,
            progress: String::new(),
            proxy_label,
            connections: connections.clamp(1, 16),
            created_at: now_ts(),
            finished_at: None,
            error: None,
            gid: None,
            downloaded: 0,
            total_size: 0,
            speed: 0,
            proxy_mode,
            notify_on_finish: false,
            notified: false,
            notify_route,
            torrent_name: String::new(),
            torrent_path: String::new(),
        };

        {
            let mut guard = self.inner.lock().unwrap();
            guard.tasks.insert(id.clone(), task.clone());
            guard.order.push_back(id.clone());
            guard.done_txs.insert(id.clone(), done_tx);
        }
        if let Err(e) = db_upsert(&self.db.lock().unwrap(), &task) {
            tracing::warn!(error = %e, task_id = %id, "持久化下载任务失败");
        }
        self.prune_history();
        self.kick.notify_one();
        Ok((id, done_rx))
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn submit_torrent(
        self: &Arc<Self>,
        target_dir: PathBuf,
        file_name: String,
        bytes: Vec<u8>,
        proxy_mode: ProxyMode,
        connections: u8,
        notify_route: Option<NotifyRoute>,
    ) -> Result<(String, watch::Receiver<bool>)> {
        self.ensure_supervisor();
        tokio::fs::create_dir_all(&target_dir)
            .await
            .with_context(|| format!("无法创建下载目录：{}", target_dir.display()))?;
        let torrent_dir = self.data_dir.join("torrents");
        tokio::fs::create_dir_all(&torrent_dir).await?;
        let id = format!("dl-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
        let torrent_path = torrent_dir.join(format!("{id}.torrent"));
        tokio::fs::write(&torrent_path, &bytes)
            .await
            .with_context(|| "保存种子文件失败")?;

        let (done_tx, done_rx) = watch::channel(false);
        let task = DownloadTask {
            id: id.clone(),
            url: format!("torrent:{}", file_name),
            target_dir,
            requested_name: None,
            saved_path: None,
            file_size: None,
            status: TaskStatus::Queued,
            progress: String::new(),
            proxy_label: "BT 种子下载".into(),
            connections: connections.clamp(1, 16),
            created_at: now_ts(),
            finished_at: None,
            error: None,
            gid: None,
            downloaded: 0,
            total_size: 0,
            speed: 0,
            proxy_mode,
            notify_on_finish: false,
            notified: false,
            notify_route,
            torrent_name: file_name,
            torrent_path: torrent_path.to_string_lossy().into_owned(),
        };
        {
            let mut guard = self.inner.lock().unwrap();
            guard.tasks.insert(id.clone(), task.clone());
            guard.order.push_back(id.clone());
            guard.done_txs.insert(id.clone(), done_tx);
        }
        if let Err(e) = db_upsert(&self.db.lock().unwrap(), &task) {
            tracing::warn!(error = %e, task_id = %id, "持久化种子下载任务失败");
        }
        self.prune_history();
        self.kick.notify_one();
        Ok((id, done_rx))
    }

    async fn rpc(&self) -> Result<rpc::Aria2Rpc> {
        rpc::ensure_daemon(
            &self.aria2_bin,
            &self.data_dir,
            self.rpc_port,
            self.max_concurrent,
        )
        .await
    }

    async fn existing_rpc(&self) -> Option<rpc::Aria2Rpc> {
        rpc::Aria2Rpc::connect_existing(self.rpc_port, &self.data_dir)
            .await
            .ok()
    }

    pub async fn pause(&self, target: &str) -> Result<String> {
        let ids = self.target_ids(target)?;
        let rpc = self.existing_rpc().await;
        let mut paused = 0usize;
        let mut skipped = Vec::new();
        for id in ids {
            let (snapshot, gid) = {
                let mut guard = self.inner.lock().unwrap();
                let Some(t) = guard.tasks.get_mut(&id) else {
                    continue;
                };
                if t.status == TaskStatus::Paused {
                    skipped.push(format!("{id} 已是暂停状态"));
                    continue;
                }
                t.status = TaskStatus::Paused;
                t.speed = 0;
                (t.clone(), t.gid.clone())
            };
            if let (Some(client), Some(gid)) = (&rpc, gid) {
                if let Ok(st) = client.tell_status(&gid).await {
                    for child in followed_gids(&st) {
                        let _ = client.pause(&child).await;
                    }
                }
                let _ = client.pause(&gid).await;
            }
            if let Err(e) = db_upsert(&self.db.lock().unwrap(), &snapshot) {
                tracing::warn!(error = %e, "更新暂停状态失败");
            }
            paused += 1;
        }
        self.kick.notify_one();
        let mut msg = if paused > 0 {
            format!("已暂停 {paused} 个下载任务，随时可用 /download resume <任务ID> 继续。")
        } else {
            "没有可暂停的任务。".to_owned()
        };
        if !skipped.is_empty() {
            msg.push_str(&format!("\n（{}）", skipped.join("；")));
        }
        Ok(msg)
    }

    pub async fn resume(&self, target: &str) -> Result<String> {
        let (ids, resume_all) = if target.trim().eq_ignore_ascii_case("all") {
            (self.target_ids("all")?, true)
        } else {
            (self.target_ids(target)?, false)
        };
        let rpc = self.existing_rpc().await;
        let mut resumed = 0usize;
        let mut retried = 0usize;
        let mut notes = Vec::new();
        for id in ids {
            enum Action {
                Unpause(Option<String>),
                Retry,
                Skip(String),
            }
            let action = {
                let mut guard = self.inner.lock().unwrap();
                let Some(t) = guard.tasks.get_mut(&id) else {
                    continue;
                };
                match t.status {
                    TaskStatus::Paused => {
                        t.status = TaskStatus::Queued;
                        t.error = None;
                        Action::Unpause(t.gid.clone())
                    }
                    TaskStatus::Failed | TaskStatus::Cancelled if !resume_all => {
                        t.status = TaskStatus::Queued;
                        t.error = None;
                        t.gid = None;
                        t.saved_path = None;
                        t.file_size = None;
                        t.downloaded = 0;
                        t.total_size = 0;
                        t.speed = 0;
                        t.progress.clear();
                        t.finished_at = None;
                        t.notified = false;
                        t.notify_on_finish = false;
                        let (tx, _) = watch::channel(false);
                        guard.done_txs.insert(id.clone(), tx);
                        Action::Retry
                    }
                    TaskStatus::Failed | TaskStatus::Cancelled => Action::Skip(format!(
                        "{id} 已结束，如需重试请单独执行 /download resume {id}"
                    )),
                    TaskStatus::Completed => Action::Skip(format!("{id} 已完成，无需继续")),
                    TaskStatus::Queued | TaskStatus::Downloading => {
                        Action::Skip(format!("{id} 正在下载或排队中"))
                    }
                }
            };
            match action {
                Action::Unpause(gid) => {
                    if let (Some(client), Some(gid)) = (&rpc, gid)
                        && client.unpause(&gid).await.is_err()
                    {
                        let mut guard = self.inner.lock().unwrap();
                        if let Some(t) = guard.tasks.get_mut(&id) {
                            t.gid = None;
                        }
                    }
                    self.persist_one(&id);
                    resumed += 1;
                }
                Action::Retry => {
                    self.persist_one(&id);
                    retried += 1;
                }
                Action::Skip(note) => notes.push(note),
            }
        }
        self.kick.notify_one();
        let mut parts = Vec::new();
        if resumed > 0 {
            parts.push(format!("已继续 {resumed} 个暂停任务"));
        }
        if retried > 0 {
            parts.push(format!("已重新排队 {retried} 个任务（自动断点续传）"));
        }
        let mut msg = if parts.is_empty() {
            "没有需要继续的任务。".to_owned()
        } else {
            format!("{}。", parts.join("，"))
        };
        if !notes.is_empty() {
            msg.push_str(&format!("\n{}", notes.join("\n")));
        }
        Ok(msg)
    }

    pub async fn cancel(&self, target: &str) -> Result<String> {
        let ids = self.target_ids(target)?;
        let mut to_remove = Vec::new();
        let mut cancelled = 0usize;
        let mut notes = Vec::new();
        for id in ids {
            let snapshot = {
                let mut guard = self.inner.lock().unwrap();
                let Some(t) = guard.tasks.get_mut(&id) else {
                    continue;
                };
                if t.status.is_terminal() {
                    notes.push(format!("{id} 已处于「{}」状态，无需取消", t.status.label()));
                    continue;
                }
                t.status = TaskStatus::Cancelled;
                t.speed = 0;
                t.finished_at = Some(now_ts());
                let snapshot = t.clone();
                if let Some(tx) = guard.done_txs.get(&id) {
                    let _ = tx.send(true);
                }
                if let Some(gid) = snapshot.gid.clone() {
                    to_remove.push(gid);
                }
                snapshot
            };
            if let Err(e) = db_upsert(&self.db.lock().unwrap(), &snapshot) {
                tracing::warn!(error = %e, "更新取消状态失败");
            }
            cancelled += 1;
        }
        if !to_remove.is_empty()
            && let Some(client) = self.existing_rpc().await
        {
            for gid in &to_remove {
                if let Ok(st) = client.tell_status(gid).await {
                    for child in followed_gids(&st) {
                        let _ = client.remove(&child).await;
                        let _ = client.remove_result(&child).await;
                    }
                }
                let _ = client.remove(gid).await;
                let _ = client.remove_result(gid).await;
            }
        }
        self.kick.notify_one();
        let mut msg = if cancelled > 0 {
            format!("已取消 {cancelled} 个下载任务（已下载的部分文件保留在磁盘上）。")
        } else {
            "没有可取消的任务。".to_owned()
        };
        if !notes.is_empty() {
            msg.push_str(&format!("\n{}", notes.join("\n")));
        }
        Ok(msg)
    }

    fn persist_one(&self, id: &str) {
        let snapshot = self.inner.lock().unwrap().tasks.get(id).cloned();
        if let Some(t) = snapshot
            && let Err(e) = db_upsert(&self.db.lock().unwrap(), &t)
        {
            tracing::warn!(error = %e, task_id = %id, "保存下载任务状态失败");
        }
    }

    fn persist_batch(&self, snapshots: &[DownloadTask], removed_ids: &[String]) {
        let mut conn = self.db.lock().unwrap();
        if let Ok(tx) = conn.transaction() {
            for t in snapshots {
                let _ = db_upsert(&tx, t);
            }
            for id in removed_ids {
                let _ = tx.execute("DELETE FROM download_tasks WHERE id=?1", params![id]);
            }
            let _ = tx.commit();
        }
    }

    fn prune_history(&self) {
        let (pruned, _) = {
            let mut guard = self.inner.lock().unwrap();
            let mut to_remove = Vec::new();
            while guard.order.len() > MAX_HISTORY * 2 {
                let pos = guard
                    .order
                    .iter()
                    .position(|id| guard.tasks.get(id).is_some_and(|t| t.status.is_terminal()));
                let Some(pos) = pos else { break };
                if let Some(old_id) = guard.order.remove(pos) {
                    guard.tasks.remove(&old_id);
                    guard.done_txs.remove(&old_id);
                    to_remove.push(old_id);
                }
            }
            (to_remove, ())
        };
        if !pruned.is_empty() {
            let conn = self.db.lock().unwrap();
            for id in &pruned {
                let _ = conn.execute("DELETE FROM download_tasks WHERE id=?1", params![id]);
            }
        }
    }

    fn signal_done(&self, id: &str) {
        let guard = self.inner.lock().unwrap();
        if let Some(tx) = guard.done_txs.get(id) {
            let _ = tx.send(true);
        }
    }

    fn update_field<F>(&self, id: &str, f: F) -> Option<DownloadTask>
    where
        F: FnOnce(&mut DownloadTask),
    {
        let mut guard = self.inner.lock().unwrap();
        let t = guard.tasks.get_mut(id)?;
        f(t);
        Some(t.clone())
    }

    fn update_active<F>(&self, id: &str, f: F) -> Option<DownloadTask>
    where
        F: FnOnce(&mut DownloadTask),
    {
        let mut guard = self.inner.lock().unwrap();
        let t = guard.tasks.get_mut(id)?;
        if t.status.is_terminal() {
            return None;
        }
        f(t);
        Some(t.clone())
    }

    async fn run_loop(self: Arc<Self>) {
        loop {
            if self.stopped.load(std::sync::atomic::Ordering::Relaxed) {
                break;
            }
            if let Err(e) = self.reconcile_once().await {
                tracing::warn!(error = %e, "下载状态同步异常");
            }
            if self.stopped.load(std::sync::atomic::Ordering::Relaxed) {
                break;
            }
            let has_active = self
                .inner
                .lock()
                .unwrap()
                .tasks
                .values()
                .any(|t| !t.status.is_terminal());
            let interval = if has_active {
                Duration::from_secs(2)
            } else {
                Duration::from_secs(15)
            };
            tokio::select! {
                _ = tokio::time::sleep(interval) => {},
                _ = self.kick.notified() => {},
            }
        }
    }

    async fn reconcile_once(&self) -> Result<()> {
        let Ok(_guard) = self.reconcile_lock.try_lock() else {
            return Ok(());
        };
        let active: Vec<DownloadTask> = {
            let guard = self.inner.lock().unwrap();
            guard
                .tasks
                .values()
                .filter(|t| !t.status.is_terminal())
                .cloned()
                .collect()
        };
        if active.is_empty() {
            self.prune_history();
            return Ok(());
        }

        let client = match self.rpc().await {
            Ok(c) => c,
            Err(e) => {
                if resolve_aria2_bin(&self.aria2_bin).is_err() {
                    let msg = format!("无法启动 aria2：{e:#}");
                    let mut changed = Vec::new();
                    for t in active {
                        if let Some(t) = self.update_field(&t.id, |t| {
                            t.status = TaskStatus::Failed;
                            t.error = Some(msg.clone());
                            t.finished_at = Some(now_ts());
                            t.speed = 0;
                        }) {
                            self.signal_done(&t.id);
                            changed.push(t);
                        }
                    }
                    self.persist_batch(&changed, &[]);
                } else {
                    tracing::warn!(error = %e, "aria2 RPC 守护进程暂不可用，稍后重试");
                }
                return Ok(());
            }
        };

        let mut to_save: Vec<DownloadTask> = Vec::new();
        let mut to_notify: Vec<DownloadTask> = Vec::new();

        for task in active {
            let Some(cur) = self.inner.lock().unwrap().tasks.get(&task.id).cloned() else {
                continue;
            };
            if cur.status.is_terminal() || cur.status == TaskStatus::Cancelled {
                continue;
            }

            if cur.gid.is_none() {
                let is_torrent = !cur.torrent_path.is_empty();
                let (proxy_url, proxy_label) = if is_torrent {
                    (None, cur.proxy_label.clone())
                } else {
                    match resolve_proxy(cur.proxy_mode, &cur.url, &self.proxy_explicit).await {
                        Ok(p) => p,
                        Err(e) => {
                            if let Some(t) = self.update_active(&cur.id, |t| {
                                t.status = TaskStatus::Failed;
                                t.error = Some(e.to_string());
                                t.finished_at = Some(now_ts());
                            }) {
                                self.signal_done(&t.id);
                                to_save.push(t.clone());
                                if t.notify_on_finish {
                                    to_notify.push(t);
                                }
                            }
                            continue;
                        }
                    }
                };
                let mut options = json!({
                    "dir": cur.target_dir.to_string_lossy(),
                    "max-connection-per-server": cur.connections.to_string(),
                    "split": cur.connections.to_string(),
                    "continue": "true",
                    "pause": if cur.status == TaskStatus::Paused { "true" } else { "false" },
                });
                if !is_torrent {
                    options["all-proxy"] = json!(proxy_url.unwrap_or_default());
                }
                if let Some(name) = &cur.requested_name {
                    options["out"] = json!(name);
                }
                let add_result = if is_torrent {
                    use base64::Engine;
                    match tokio::fs::read(&cur.torrent_path).await {
                        Ok(bytes) => {
                            let b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
                            client.add_torrent(&b64, options).await
                        }
                        Err(e) => Err(anyhow::anyhow!("读取缓存的种子文件失败：{e}")),
                    }
                } else {
                    client.add_uri(&cur.url, options).await
                };
                match add_result {
                    Ok(gid) => {
                        if let Some(updated) = self.update_active(&cur.id, |t| {
                            t.gid = Some(gid.clone());
                            t.proxy_label = proxy_label;
                        }) {
                            to_save.push(updated);
                        } else {
                            let _ = client.remove(&gid).await;
                            let _ = client.remove_result(&gid).await;
                        }
                    }
                    Err(e) => {
                        if let Some(t) = self.update_active(&cur.id, |t| {
                            t.status = TaskStatus::Failed;
                            t.error = Some(e.to_string());
                            t.finished_at = Some(now_ts());
                        }) {
                            self.signal_done(&t.id);
                            to_save.push(t.clone());
                            if t.notify_on_finish {
                                to_notify.push(t);
                            }
                        }
                    }
                }
                continue;
            }

            let gid = cur.gid.clone().unwrap();
            let st = match client.tell_status(&gid).await {
                Ok(st) => st,
                Err(e) => {
                    let msg = e.to_string();
                    if msg.contains("not found") {
                        if let Some(updated) = self.update_active(&cur.id, |t| {
                            t.gid = None;
                        }) {
                            to_save.push(updated);
                        }
                    } else {
                        tracing::debug!(task_id = %cur.id, error = %msg, "查询 aria2 任务状态失败");
                    }
                    continue;
                }
            };

            let next_gids = followed_gids(&st);
            if !next_gids.is_empty() {
                let next_gid = next_gids[next_gids.len() - 1].clone();
                if cur.status == TaskStatus::Paused {
                    let _ = client.pause(&next_gid).await;
                }
                if let Some(updated) = self.update_active(&cur.id, |t| {
                    t.gid = Some(next_gid);
                }) {
                    to_save.push(updated);
                }
                continue;
            }

            let aria_status = st["status"].as_str().unwrap_or("");
            let total = st["totalLength"]
                .as_str()
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
            let completed = st["completedLength"]
                .as_str()
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
            let speed = st["downloadSpeed"]
                .as_str()
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
            let info_hash = st["infoHash"].as_str().unwrap_or("");
            let bt_done = !info_hash.is_empty() && total > 0 && completed >= total;

            let next_status = match aria_status {
                "complete" => Some(TaskStatus::Completed),
                "active" if bt_done => Some(TaskStatus::Completed),
                "active" => Some(TaskStatus::Downloading),
                "waiting" if cur.status == TaskStatus::Paused => Some(TaskStatus::Paused),
                "waiting" => Some(TaskStatus::Queued),
                "paused" => Some(TaskStatus::Paused),
                "removed" => Some(TaskStatus::Cancelled),
                "error" => Some(TaskStatus::Failed),
                _ => None,
            };

            let Some(next) = next_status else { continue };
            let terminal_now = next.is_terminal();

            if terminal_now {
                let saved_path = if next == TaskStatus::Completed {
                    Some(resolve_saved_path(&st, &cur))
                } else {
                    None
                };
                let fs_size = match &saved_path {
                    Some(p) => tokio::fs::metadata(p).await.ok().map(|m| m.len()),
                    None => None,
                };
                let err_msg = st["errorMessage"].as_str().unwrap_or("").to_string();
                let err_code = st["errorCode"].as_str().unwrap_or("");
                let updated = self.update_active(&cur.id, |t| {
                    t.status = next;
                    t.finished_at = Some(now_ts());
                    t.speed = 0;
                    t.downloaded = completed;
                    if total > 0 {
                        t.total_size = total;
                    }
                    if let Some(p) = saved_path {
                        t.saved_path = Some(p);
                    }
                    t.file_size = fs_size.or((total > 0).then_some(total));
                    t.progress = if next == TaskStatus::Completed {
                        "100%".into()
                    } else {
                        String::new()
                    };
                    if next == TaskStatus::Failed {
                        t.error = Some(if err_msg.is_empty() {
                            format!("aria2 错误码 {err_code}")
                        } else {
                            err_msg
                        });
                    }
                });
                if let Some(t) = updated {
                    if next == TaskStatus::Completed || next == TaskStatus::Failed {
                        let _ = client.remove(&gid).await;
                        let _ = client.remove_result(&gid).await;
                    }
                    self.signal_done(&cur.id);
                    to_save.push(t.clone());
                    if next != TaskStatus::Cancelled && t.notify_on_finish && !t.notified {
                        to_notify.push(t);
                    }
                }
            } else {
                if let Some(updated) = self.update_active(&cur.id, |t| {
                    t.status = next;
                    t.downloaded = completed;
                    if total > 0 {
                        t.total_size = total;
                    }
                    t.speed = if next == TaskStatus::Downloading {
                        speed
                    } else {
                        0
                    };
                    t.progress = t.progress_detail();
                }) {
                    to_save.push(updated);
                }
            }
        }

        // 节流写入：批量事务落库本轮所有变更
        self.persist_batch(&to_save, &[]);

        let any_completed = to_save.iter().any(|t| t.status == TaskStatus::Completed);
        let jellyfin_note = if any_completed {
            crate::jellyfin::notify_library_refresh().await
        } else {
            None
        };

        for task in to_notify {
            let mut text = format!(
                "{}\n{}",
                if task.status == TaskStatus::Completed {
                    "后台下载完成"
                } else {
                    "后台下载失败"
                },
                task.detail()
            );
            if task.status == TaskStatus::Completed
                && let Some(note) = &jellyfin_note
            {
                text.push('\n');
                text.push_str(note);
            }
            if let (Some(route), Some(sender)) = (&task.notify_route, NOTIFY_SENDER.get()) {
                sender(route.kind.clone(), route.target.clone(), text).await;
                let marked = self.update_field(&task.id, |t| {
                    t.notified = true;
                });
                if let Some(marked) = marked {
                    self.persist_batch(&[marked], &[]);
                }
            }
        }

        Ok(())
    }
}

fn followed_gids(st: &Value) -> Vec<String> {
    st["followedBy"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn resolve_saved_path(st: &Value, cur: &DownloadTask) -> PathBuf {
    let paths: Vec<PathBuf> = st["files"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|f| f["path"].as_str())
                .filter(|s| !s.is_empty() && !s.starts_with('['))
                .map(PathBuf::from)
                .collect()
        })
        .unwrap_or_default();
    if paths.len() == 1 {
        let p = &paths[0];
        if p.is_absolute() {
            return p.clone();
        }
        return cur.target_dir.join(p);
    }
    if paths.len() > 1 {
        return common_dir(&paths, &cur.target_dir);
    }
    cur.requested_name
        .as_ref()
        .map(|name| cur.target_dir.join(name))
        .unwrap_or_else(|| cur.target_dir.clone())
}

fn common_dir(paths: &[PathBuf], fallback: &Path) -> PathBuf {
    let Some(first) = paths.first() else {
        return fallback.to_path_buf();
    };
    let mut candidate = first.parent().unwrap_or(fallback).to_path_buf();
    while candidate != fallback && candidate.components().count() >= fallback.components().count() {
        if paths.iter().all(|p| p.starts_with(&candidate)) {
            return candidate;
        }
        if !candidate.pop() {
            break;
        }
    }
    fallback.to_path_buf()
}

fn default_rpc_port() -> u16 {
    std::env::var("MR_LI_ARIA2_RPC_PORT")
        .ok()
        .and_then(|s| s.trim().parse::<u16>().ok())
        .filter(|p| *p > 0)
        .unwrap_or(DEFAULT_RPC_PORT)
}

static GLOBAL_MANAGER: OnceLock<Arc<DownloadManager>> = OnceLock::new();

pub fn global_manager(cfg: &Config) -> Arc<DownloadManager> {
    let mgr = GLOBAL_MANAGER
        .get_or_init(|| {
            let mgr = Arc::new(DownloadManager::with_options(
                cfg.download_max_concurrent,
                cfg.aria2_bin.clone(),
                cfg.data_dir.clone(),
                Some(cfg.data_dir.join("downloads.db")),
                default_rpc_port(),
                cfg.download_proxy.clone(),
            ));
            mgr.ensure_supervisor();
            mgr
        })
        .clone();
    mgr.ensure_supervisor();
    mgr
}

pub async fn maintain(
    cfg: Arc<Config>,
    feishu: Arc<crate::feishu::Feishu>,
    store: Arc<crate::store::Store>,
) {
    let wechat_client = cfg.wechat.as_ref().map(|w| w.client.clone());
    set_notify_sender(Arc::new(move |kind, target, text| {
        let feishu = feishu.clone();
        let store = store.clone();
        let wechat_client = wechat_client.clone();
        Box::pin(async move {
            if kind == "wechat" {
                let Ok(Some(token)) = store.wechat_context(&target) else {
                    tracing::warn!(target = %target, "找不到微信会话 token，跳过下载完成通知");
                    return;
                };
                if let Some(client) = wechat_client
                    && let Err(e) = client.send_text(&target, &token, &text).await
                {
                    tracing::warn!(error = %e, "发送微信下载完成通知失败");
                }
            } else if let Err(e) = feishu
                .reply(&target, &text, &uuid::Uuid::new_v4().to_string(), false)
                .await
            {
                tracing::warn!(error = %e, "发送飞书下载完成通知失败");
            }
        })
    }));
    global_manager(&cfg);
    std::future::pending::<()>().await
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

    if let Some(proxy) = detect_from_mihomo_controller().await {
        return Some(proxy);
    }

    for key in [
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "ALL_PROXY",
        "all_proxy",
    ] {
        if let Ok(val) = std::env::var(key)
            && let trimmed = val.trim()
            && let Ok(u) = Url::parse(trimmed)
            && matches!(u.scheme(), "http" | "https")
        {
            return Some(trimmed.to_owned());
        }
    }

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
    if let Ok(secret) = std::env::var("MR_LI_PROXY_SECRET")
        && !secret.is_empty()
    {
        req = req.bearer_auth(secret);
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
    ensure!(sub.len() <= 240, "子目录路径过长（最多 240 字符）");
    ensure!(
        !sub.starts_with('/') && !sub.starts_with('\\') && !sub.contains('\0'),
        "子目录必须是相对路径"
    );
    let mut target = base;
    let mut depth = 0usize;
    for comp in Path::new(sub).components() {
        match comp {
            std::path::Component::Normal(part) => {
                depth += 1;
                ensure!(depth <= 8, "子目录最多支持 8 层嵌套");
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
    Search(String),
    List,
    Status(Option<String>),
    Pause(String),
    Resume(String),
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
    parse_command_for("", raw)
}

pub fn parse_command_for(session_key: &str, raw: &str) -> Result<ParsedCommand> {
    let trimmed = raw.trim();
    let tokens = split_args(trimmed)?;
    if tokens.is_empty() {
        return Ok(ParsedCommand::Help);
    }
    if tokens[0] == "search" || tokens[0] == "so" {
        let rest = trimmed[tokens[0].len()..].trim();
        return Ok(ParsedCommand::Search(rest.to_owned()));
    }
    match tokens[0].as_str() {
        "help" | "-h" | "--help" => return Ok(ParsedCommand::Help),
        "list" | "ls" => return Ok(ParsedCommand::List),
        "status" | "ps" => return Ok(ParsedCommand::Status(tokens.get(1).cloned())),
        "pause" => {
            let id = tokens
                .get(1)
                .map(String::as_str)
                .unwrap_or("all")
                .to_owned();
            return Ok(ParsedCommand::Pause(id));
        }
        "resume" | "retry" => {
            let id = tokens
                .get(1)
                .map(String::as_str)
                .unwrap_or("all")
                .to_owned();
            return Ok(ParsedCommand::Resume(id));
        }
        "cancel" | "stop" | "kill" => {
            let id = tokens
                .get(1)
                .cloned()
                .context("请提供要取消的任务 ID（或 all），例如 /download cancel dl-12345678")?;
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
                let resolved = if let Some(idx) = crate::torrent_search::parse_index(url) {
                    crate::torrent_search::resolve_cached_index(session_key, idx)?.magnet
                } else {
                    url.to_owned()
                };
                urls.push(validate_url(&resolved)?);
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
    notify: Option<NotifyRoute>,
) -> Result<String> {
    command_for(cfg, "", args, wait_until_done, notify).await
}

pub async fn command_for(
    cfg: &Config,
    session_key: &str,
    args: &str,
    wait_until_done: bool,
    notify: Option<NotifyRoute>,
) -> Result<String> {
    let parsed = parse_command_for(session_key, args)?;
    if let ParsedCommand::Search(q) = &parsed {
        return crate::torrent_search::command_for(cfg, session_key, q).await;
    }
    let mgr = global_manager(cfg);
    match parsed {
        ParsedCommand::Help => Ok(HELP.into()),
        ParsedCommand::Search(_) => unreachable!(),
        ParsedCommand::List => {
            let tasks = mgr.list();
            if tasks.is_empty() {
                return Ok("暂无下载任务。直接发送 /download <链接> 即可下载。".into());
            }
            let active = tasks.iter().filter(|t| !t.status.is_terminal()).count();
            let paused = tasks
                .iter()
                .filter(|t| t.status == TaskStatus::Paused)
                .count();
            let mut lines = vec![format!(
                "下载任务（进行中 {active} · 暂停 {paused} / 并发上限 {}）：",
                mgr.max_concurrent
            )];
            for task in tasks.iter().filter(|t| !t.status.is_terminal()).take(20) {
                lines.push(task.summary_line());
            }
            for task in tasks.iter().filter(|t| t.status.is_terminal()).take(8) {
                lines.push(task.summary_line());
            }
            if let Some(base) = share_base_url() {
                lines.push(format!("文件目录：{base}/"));
            }
            lines.push("管理：/download pause <ID|all> · resume <ID|all> · cancel <ID>".into());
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
            let active: Vec<_> = tasks.iter().filter(|t| !t.status.is_terminal()).collect();
            if active.is_empty() {
                if let Some(last) = tasks.iter().find(|t| t.status.is_terminal()) {
                    return Ok(format!("当前无进行中的下载，最近一条：\n{}", last.detail()));
                }
                return Ok("当前没有下载任务。".into());
            }
            let mut lines = vec![format!("进行中任务 {} 个：", active.len())];
            for t in active.iter().take(20) {
                lines.push(t.summary_line());
            }
            Ok(lines.join("\n"))
        }
        ParsedCommand::Pause(id) => mgr.pause(&id).await,
        ParsedCommand::Resume(id) => mgr.resume(&id).await,
        ParsedCommand::Cancel(id) => mgr.cancel(&id).await,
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
                let (_proxy_url, proxy_label) =
                    resolve_proxy(proxy, &url, &cfg.download_proxy).await?;
                let req_name = if idx == 0 { file_name.clone() } else { None };
                let (id, notify_rx) = mgr
                    .submit(
                        url,
                        target_dir.clone(),
                        req_name,
                        proxy,
                        proxy_label,
                        conns,
                        notify.clone(),
                    )
                    .await?;
                submitted.push((id, notify_rx));
            }

            if wait_until_done {
                for (_, done_rx) in &mut submitted {
                    let _ = done_rx.wait_for(|done| *done).await;
                }
            } else {
                let deadline = Instant::now() + QUICK_WAIT;
                for (_, done_rx) in &mut submitted {
                    if *done_rx.borrow() {
                        continue;
                    }
                    let remaining = deadline.saturating_duration_since(Instant::now());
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
                    "已开始后台下载（完成后自动通知）：\n{}\n可用 /download status {} 查看进度。",
                    task.detail(),
                    task.id
                ));
            }

            let all_done = tasks.iter().all(|t| t.status.is_terminal());
            let header = if all_done {
                format!("批量下载已结束（共 {} 项）：", tasks.len())
            } else {
                format!(
                    "已提交 {} 项后台下载（单文件 {} 线程，完成后自动通知）：",
                    tasks.len(),
                    conns
                )
            };
            let mut lines = vec![header];
            for t in &tasks {
                lines.push(t.summary_line());
            }
            if !all_done {
                lines.push("可用 /download list 查看全部任务，/download pause <ID> 暂停。".into());
            }
            Ok(lines.join("\n"))
        }
    }
}

pub fn looks_like_torrent(bytes: &[u8]) -> bool {
    bytes.len() >= 32
        && bytes.len() <= 20 * 1024 * 1024
        && bytes.first() == Some(&b'd')
        && bytes.windows(6).any(|w| w == b"pieces")
}

/// Entry point when the user sends a file attachment (expected .torrent) in Feishu.
pub async fn submit_torrent_file(
    cfg: &Config,
    file_name: &str,
    bytes: &[u8],
    proxy: ProxyMode,
    notify: Option<NotifyRoute>,
) -> Result<String> {
    if !looks_like_torrent(bytes) {
        if file_name.to_ascii_lowercase().ends_with(".torrent") {
            return Ok(format!(
                "文件「{file_name}」不是有效的 BT 种子文件（缺少标准种子结构），请确认文件未损坏后重新发送。"
            ));
        }
        return Ok(format!(
            "收到文件「{file_name}」。目前直接发文件只支持 .torrent 种子自动下载；普通文件请直接发送下载链接。"
        ));
    }

    let mgr = global_manager(cfg);
    let target_dir = resolve_download_dir(cfg, None)?;
    let conns = cfg.download_connections.clamp(1, 16);
    let (id, mut done_rx) = mgr
        .submit_torrent(
            target_dir,
            file_name.to_owned(),
            bytes.to_vec(),
            proxy,
            conns,
            notify,
        )
        .await?;

    let _ = tokio::time::timeout(QUICK_WAIT, done_rx.wait_for(|done| *done)).await;
    let task = mgr
        .enable_completion_notify(&id)
        .unwrap_or_else(|| mgr.get(&id).unwrap());
    if task.status.is_terminal() {
        return Ok(task.detail());
    }
    Ok(format!(
        "已收到种子文件「{file_name}」，开始下载种子内容（完成后自动通知）：\n{}\n可用 /download status {id} 查看进度，/download pause {id} 暂停。",
        task.detail()
    ))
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
// LAN HTTP file sharing + read-only WebDAV on the unchanged /downloads entry
// ---------------------------------------------------------------------------

use axum::http::HeaderValue;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

static SHARE_ROOT: OnceLock<PathBuf> = OnceLock::new();

pub fn set_share_root(root: PathBuf) {
    let _ = SHARE_ROOT.set(root);
}

pub(crate) fn lan_ip() -> Option<String> {
    if let Some(ip) = private_lan_ip() {
        return Some(ip);
    }
    let sock = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("1.1.1.1:80").ok()?;
    match sock.local_addr().ok()?.ip() {
        IpAddr::V4(v4) if !v4.is_loopback() => Some(v4.to_string()),
        _ => None,
    }
}

fn private_lan_ip() -> Option<String> {
    unsafe {
        let mut ifaddrs: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut ifaddrs) != 0 || ifaddrs.is_null() {
            return None;
        }
        struct Guard(*mut libc::ifaddrs);
        impl Drop for Guard {
            fn drop(&mut self) {
                unsafe { libc::freeifaddrs(self.0) };
            }
        }
        let _guard = Guard(ifaddrs);
        let mut candidates: Vec<(u8, String)> = Vec::new();
        let mut cur = ifaddrs;
        while !cur.is_null() {
            let entry = &*cur;
            let flags = entry.ifa_flags as u32;
            if !entry.ifa_addr.is_null()
                && flags & (libc::IFF_UP as u32) != 0
                && flags & (libc::IFF_LOOPBACK as u32) == 0
            {
                let family = (*entry.ifa_addr).sa_family as libc::c_int;
                if family == libc::AF_INET {
                    let sa = &*(entry.ifa_addr as *const libc::sockaddr_in);
                    let ip = std::net::Ipv4Addr::from(sa.sin_addr.s_addr.to_ne_bytes());
                    if ip.is_private() && !ip.is_link_local() {
                        let name = std::ffi::CStr::from_ptr(entry.ifa_name)
                            .to_string_lossy()
                            .into_owned();
                        let rank = if name.starts_with("utun") {
                            2
                        } else if name.starts_with("en") {
                            0
                        } else {
                            1
                        };
                        candidates.push((rank, ip.to_string()));
                    }
                }
            }
            cur = entry.ifa_next;
        }
        candidates.sort_by_key(|(rank, _)| *rank);
        candidates.into_iter().next().map(|(_, ip)| ip)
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
        .route("/downloads", any(serve_root))
        .route("/downloads/", any(serve_root))
        .route("/downloads/{*path}", any(serve_subpath))
        .with_state(state)
}

async fn serve_root(
    State(root): State<Arc<PathBuf>>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    dispatch_download_request(&root, "", &method, &headers).await
}

async fn serve_subpath(
    State(root): State<Arc<PathBuf>>,
    AxumPath(subpath): AxumPath<String>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    dispatch_download_request(&root, &subpath, &method, &headers).await
}

async fn dispatch_download_request(
    root: &Path,
    subpath: &str,
    method: &Method,
    headers: &HeaderMap,
) -> Response {
    match *method {
        Method::GET => serve_path(root, subpath, headers, false).await,
        Method::HEAD => serve_path(root, subpath, headers, true).await,
        Method::OPTIONS => webdav_options(),
        _ if method.as_str() == "PROPFIND" => webdav_propfind(root, subpath, headers).await,
        _ => {
            let mut resp = (StatusCode::METHOD_NOT_ALLOWED, "不支持的操作").into_response();
            resp.headers_mut().insert(
                header::ALLOW,
                HeaderValue::from_static("OPTIONS, GET, HEAD, PROPFIND"),
            );
            resp
        }
    }
}

fn resolve_share_target(
    root: &Path,
    subpath: &str,
) -> std::result::Result<(PathBuf, PathBuf, Vec<String>), (StatusCode, &'static str)> {
    let root_canon = std::fs::canonicalize(root)
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "无法解析下载根目录"))?;
    let mut target = root_canon.clone();
    let mut rel_segments: Vec<String> = Vec::new();
    for seg in subpath.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." || seg.contains('\\') || seg.contains('\0') {
            return Err((StatusCode::BAD_REQUEST, "非法路径"));
        }
        target.push(seg);
        rel_segments.push(seg.to_owned());
    }
    let target_canon =
        std::fs::canonicalize(&target).map_err(|_| (StatusCode::NOT_FOUND, "文件或目录不存在"))?;
    if !target_canon.starts_with(&root_canon) {
        return Err((StatusCode::FORBIDDEN, "禁止访问目录之外的文件"));
    }
    Ok((target_canon, root_canon, rel_segments))
}

async fn serve_path(root: &Path, subpath: &str, headers: &HeaderMap, head_only: bool) -> Response {
    if let Err(e) = tokio::fs::create_dir_all(root).await {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("下载目录不可用：{e}"),
        )
            .into_response();
    }
    let (target_canon, _, rel_segments) = match resolve_share_target(root, subpath) {
        Ok(v) => v,
        Err((status, msg)) => return (status, msg).into_response(),
    };
    let Ok(meta) = tokio::fs::metadata(&target_canon).await else {
        return (StatusCode::NOT_FOUND, "无法读取文件信息").into_response();
    };

    if meta.is_dir() {
        if head_only {
            let mut resp = StatusCode::OK.into_response();
            resp.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/html; charset=utf-8"),
            );
            return resp;
        }
        return render_directory(&target_canon, &rel_segments).await;
    }
    if meta.is_file() {
        if head_only {
            let builder = Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "application/octet-stream")
                .header(header::ACCEPT_RANGES, "bytes")
                .header(header::CONTENT_LENGTH, meta.len());
            return builder
                .body(Body::empty())
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
        }
        return stream_file(&target_canon, meta.len(), headers).await;
    }
    (StatusCode::NOT_FOUND, "不支持的文件类型").into_response()
}

async fn render_directory(dir: &Path, rel_segments: &[String]) -> Response {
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
            let parent = rel_segments[..rel_segments.len() - 1]
                .iter()
                .map(|s| percent_encode_segment(s))
                .collect::<Vec<_>>()
                .join("/");
            format!("/downloads/{parent}/")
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

    let mount_hint = share_base_url()
        .map(|u| format!("macOS 挂载：访达 → 前往 → 连接服务器 → {u}/"))
        .unwrap_or_default();
    let cinema_link = crate::jellyfin::global_public_url()
        .map(|u| {
            let esc = html_escape(&u);
            format!(" · <a href=\"{esc}\" target=\"_blank\" rel=\"noopener\">🎬 打开家庭影院 (Jellyfin)</a>")
        })
        .unwrap_or_default();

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
  .sub {{ color:#8b949e; font-size:13px; margin-bottom:6px; }}
  .hint {{ color:#6e7681; font-size:12px; margin-bottom:16px; word-break:break-all; }}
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
  <div class="sub">当前路径：{path} · 点击文件即可高速下载/复制（支持断点续传）{cinema_link}</div>
  <div class="hint">{mount_hint}</div>
  <table>
    <thead><tr><th>名称</th><th>大小</th><th>修改时间</th></tr></thead>
    <tbody>{rows}</tbody>
  </table>
</div>
</body>
</html>"#,
        path = html_escape(&current_path),
        mount_hint = html_escape(&mount_hint),
    );
    Html(html).into_response()
}

fn webdav_options() -> Response {
    let mut resp = StatusCode::OK.into_response();
    let headers = resp.headers_mut();
    headers.insert(
        header::ALLOW,
        HeaderValue::from_static("OPTIONS, GET, HEAD, PROPFIND"),
    );
    headers.insert("DAV", HeaderValue::from_static("1"));
    headers.insert("MS-Author-Via", HeaderValue::from_static("DAV"));
    headers.insert(header::CONTENT_LENGTH, HeaderValue::from_static("0"));
    resp
}

fn http_date(secs: u64) -> String {
    chrono::DateTime::from_timestamp(secs as i64, 0)
        .map(|dt| dt.format("%a, %d %b %Y %H:%M:%S GMT").to_string())
        .unwrap_or_else(|| "Thu, 01 Jan 1970 00:00:00 GMT".into())
}

fn prop_entry(href: &str, name: &str, is_dir: bool, size: u64, modified: u64) -> String {
    let resourcetype = if is_dir {
        "<D:resourcetype><D:collection/></D:resourcetype>"
    } else {
        "<D:resourcetype/>"
    };
    format!(
        "<D:response><D:href>{}</D:href><D:propstat><D:prop><D:displayname>{}</D:displayname>{}<D:getcontentlength>{}</D:getcontentlength><D:getlastmodified>{}</D:getlastmodified></D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>",
        html_escape(href),
        html_escape(name),
        resourcetype,
        size,
        http_date(modified)
    )
}

async fn webdav_propfind(root: &Path, subpath: &str, headers: &HeaderMap) -> Response {
    let (target_canon, _, rel_segments) = match resolve_share_target(root, subpath) {
        Ok(v) => v,
        Err((status, msg)) => return (status, msg).into_response(),
    };
    let Ok(meta) = tokio::fs::metadata(&target_canon).await else {
        return (StatusCode::NOT_FOUND, "无法读取文件信息").into_response();
    };
    let depth_zero = headers
        .get("Depth")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim() == "0");

    let rel_encoded = rel_segments
        .iter()
        .map(|s| percent_encode_segment(s))
        .collect::<Vec<_>>()
        .join("/");
    let mut xml = String::new();
    if meta.is_dir() {
        let self_href = if rel_encoded.is_empty() {
            "/downloads/".to_owned()
        } else {
            format!("/downloads/{rel_encoded}/")
        };
        xml.push_str(&prop_entry(
            &self_href,
            &rel_segments.last().cloned().unwrap_or_default(),
            true,
            0,
            0,
        ));
        if !depth_zero && let Ok(mut rd) = tokio::fs::read_dir(&target_canon).await {
            let mut children = Vec::new();
            while let Ok(Some(entry)) = rd.next_entry().await {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.starts_with('.') {
                    continue;
                }
                let Ok(m) = entry.metadata().await else {
                    continue;
                };
                children.push((
                    m.is_dir(),
                    name,
                    if m.is_dir() { 0 } else { m.len() },
                    m.modified()
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_secs())
                        .unwrap_or(0),
                ));
            }
            children.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
            for (is_dir, name, size, modified) in children {
                let href = if is_dir {
                    format!("{self_href}{}/", percent_encode_segment(&name))
                } else {
                    format!("{self_href}{}", percent_encode_segment(&name))
                };
                xml.push_str(&prop_entry(&href, &name, is_dir, size, modified));
            }
        }
    } else {
        let name = target_canon
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let modified = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let href = format!("/downloads/{rel_encoded}");
        xml.push_str(&prop_entry(&href, &name, false, meta.len(), modified));
    }

    let body = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?><D:multistatus xmlns:D=\"DAV:\">{xml}</D:multistatus>"
    );
    Response::builder()
        .status(StatusCode::MULTI_STATUS)
        .header(header::CONTENT_TYPE, "application/xml; charset=utf-8")
        .header("DAV", "1")
        .header("MS-Author-Via", "DAV")
        .body(Body::from(body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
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
    use axum::routing::get;

    fn free_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    fn sample_torrent_bytes() -> Vec<u8> {
        let announce = "http://127.0.0.1:9/announce";
        let pieces = [0x11u8; 20];
        let mut out = Vec::new();
        out.extend_from_slice(b"d8:announce");
        out.extend_from_slice(format!("{}:", announce.len()).as_bytes());
        out.extend_from_slice(announce.as_bytes());
        out.extend_from_slice(
            b"4:infod6:lengthi1024e4:name8:demo.txt12:piece lengthi16384e6:pieces",
        );
        out.extend_from_slice(format!("{}:", pieces.len()).as_bytes());
        out.extend_from_slice(&pieces);
        out.extend_from_slice(b"ee");
        out
    }

    #[tokio::test]
    async fn non_torrent_files_get_friendly_prompt() -> Result<()> {
        let cfg = Config::fixture();
        let msg = submit_torrent_file(
            &cfg,
            "报告.pdf",
            b"%PDF-1.7 not a torrent",
            ProxyMode::Off,
            None,
        )
        .await?;
        assert!(msg.contains("只支持 .torrent 种子"), "{msg}");
        let bad =
            submit_torrent_file(&cfg, "bad.torrent", b"d3:foo3:bare", ProxyMode::Off, None).await?;
        assert!(bad.contains("不是有效的 BT 种子文件"), "{bad}");
        assert!(looks_like_torrent(&sample_torrent_bytes()));
        let common = common_dir(
            &[
                PathBuf::from("/tmp/dl/剧名A/第01集.mp4"),
                PathBuf::from("/tmp/dl/剧名A/第02集.mp4"),
            ],
            Path::new("/tmp/dl"),
        );
        assert_eq!(common, PathBuf::from("/tmp/dl/剧名A"));
        let loose = common_dir(
            &[
                PathBuf::from("/tmp/dl/a.mp4"),
                PathBuf::from("/tmp/dl/b.mp4"),
            ],
            Path::new("/tmp/dl"),
        );
        assert_eq!(loose, PathBuf::from("/tmp/dl"));
        Ok(())
    }

    #[tokio::test]
    async fn torrent_file_submits_via_add_torrent_and_persists() -> Result<()> {
        if resolve_aria2_bin("aria2c").is_err() {
            return Ok(());
        }
        let root = std::env::temp_dir().join(format!(
            "mr-li-torrent-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let data_dir = root.join("data");
        let target_dir = root.join("downloads");
        tokio::fs::create_dir_all(&data_dir).await?;
        std::fs::create_dir_all(&target_dir)?;
        let rpc_port = free_port();

        let res: Result<()> = async {
            let mgr = Arc::new(DownloadManager::with_options(
                2,
                "aria2c".into(),
                data_dir.clone(),
                Some(data_dir.join("downloads.db")),
                rpc_port,
                String::new(),
            ));
            mgr.ensure_supervisor();
            let (id, _) = mgr
                .submit_torrent(
                    target_dir.clone(),
                    "demo.torrent".into(),
                    sample_torrent_bytes(),
                    ProxyMode::Off,
                    4,
                    None,
                )
                .await?;
            mgr.reconcile_once().await?;
            tokio::time::sleep(Duration::from_millis(500)).await;
            let t = mgr.get(&id).context("缺少种子任务")?;
            assert!(
                t.gid.is_some(),
                "addTorrent 未返回 GID，状态={:?} 错误={:?}",
                t.status,
                t.error
            );
            assert_ne!(t.status, TaskStatus::Failed);
            assert!(
                data_dir
                    .join("torrents")
                    .join(format!("{id}.torrent"))
                    .is_file()
            );

            let paused = mgr.pause(&id).await?;
            assert!(paused.contains("已暂停"), "{paused}");
            assert!(mgr.get(&id).unwrap().torrent_name == "demo.torrent");
            Ok(())
        }
        .await;

        if let Ok(secret) = rpc::load_or_create_secret(&data_dir)
            && let Ok(client) = rpc::Aria2Rpc::new(rpc_port, &secret)
        {
            let _ = client.call("aria2.shutdown", json!([])).await;
        }
        tokio::time::sleep(Duration::from_millis(400)).await;
        let _ = std::fs::remove_dir_all(&root);
        res
    }

    #[tokio::test]
    async fn magnet_metadata_follows_child_gid_before_completing() -> Result<()> {
        use std::sync::{Arc as StdArc, Mutex as StdMutex};

        #[derive(Default)]
        struct MockState {
            meta_done: bool,
            child_done: bool,
        }

        let state = StdArc::new(StdMutex::new(MockState::default()));
        let closure_state = state.clone();
        let app = axum::Router::new().route(
            "/jsonrpc",
            axum::routing::post(move |body: axum::Json<Value>| {
                let body = body.0;
                let method = body["method"].as_str().unwrap_or("").to_owned();
                let params = body["params"].clone();
                let st = closure_state.clone();
                async move {
                    let result = match method.as_str() {
                        "aria2.getVersion" => json!("1.37.0"),
                        "aria2.tellStatus" => {
                            let gid = params[1].as_str().unwrap_or("");
                            let s = st.lock().unwrap();
                            if gid == "meta-gid" {
                                if s.meta_done {
                                    json!({
                                        "gid": "meta-gid",
                                        "status": "complete",
                                        "totalLength": "8128",
                                        "completedLength": "8128",
                                        "infoHash": "74c36821bf9766649ea51d082ed330b99047f5b6",
                                        "followedBy": ["child-gid"]
                                    })
                                } else {
                                    json!({
                                        "gid": "meta-gid",
                                        "status": "active",
                                        "totalLength": "8128",
                                        "completedLength": "0",
                                        "infoHash": "74c36821bf9766649ea51d082ed330b99047f5b6"
                                    })
                                }
                            } else if gid == "child-gid" {
                                if s.child_done {
                                    json!({
                                        "gid": "child-gid",
                                        "status": "active",
                                        "totalLength": "3354917144",
                                        "completedLength": "3354917144",
                                        "downloadSpeed": "0",
                                        "infoHash": "74c36821bf9766649ea51d082ed330b99047f5b6",
                                        "following": "meta-gid",
                                        "files": [{"path": "/tmp/movie.mkv"}]
                                    })
                                } else {
                                    json!({
                                        "gid": "child-gid",
                                        "status": "active",
                                        "totalLength": "3354917144",
                                        "completedLength": "12451840",
                                        "downloadSpeed": "14834",
                                        "infoHash": "74c36821bf9766649ea51d082ed330b99047f5b6",
                                        "following": "meta-gid",
                                        "files": [{"path": "/tmp/movie.mkv"}]
                                    })
                                }
                            } else {
                                json!({})
                            }
                        }
                        _ => json!("OK"),
                    };
                    axum::Json(json!({"jsonrpc": "2.0", "id": body["id"], "result": result}))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let rpc_port = listener.local_addr()?.port();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let root = std::env::temp_dir().join(format!(
            "mr-li-magnet-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let data_dir = root.join("data");
        tokio::fs::create_dir_all(&data_dir).await?;
        rpc::load_or_create_secret(&data_dir)?;

        let mgr = DownloadManager::with_options(
            2,
            "aria2c".into(),
            data_dir.clone(),
            Some(data_dir.join("downloads.db")),
            rpc_port,
            String::new(),
        );
        let id = "dl-magnet01".to_owned();
        let (tx, done_rx) = watch::channel(false);
        let task = DownloadTask {
            id: id.clone(),
            url: "magnet:?xt=urn:btih:74c36821bf9766649ea51d082ed330b99047f5b6".into(),
            target_dir: root.join("downloads"),
            requested_name: None,
            saved_path: None,
            file_size: None,
            status: TaskStatus::Queued,
            progress: String::new(),
            proxy_label: String::new(),
            connections: 16,
            created_at: now_ts(),
            finished_at: None,
            error: None,
            gid: Some("meta-gid".into()),
            downloaded: 0,
            total_size: 0,
            speed: 0,
            proxy_mode: ProxyMode::Off,
            notify_on_finish: false,
            notified: false,
            notify_route: None,
            torrent_name: String::new(),
            torrent_path: String::new(),
        };
        mgr.inner.lock().unwrap().tasks.insert(id.clone(), task);
        mgr.inner.lock().unwrap().done_txs.insert(id.clone(), tx);

        mgr.reconcile_once().await?;
        let t = mgr.get(&id).unwrap();
        assert_eq!(t.gid.as_deref(), Some("meta-gid"));
        assert!(!*done_rx.borrow());

        state.lock().unwrap().meta_done = true;
        mgr.reconcile_once().await?;
        let t = mgr.get(&id).unwrap();
        assert_ne!(
            t.status,
            TaskStatus::Completed,
            "元数据完成不能标记整部电影完成"
        );
        assert_eq!(t.gid.as_deref(), Some("child-gid"));
        assert!(!*done_rx.borrow());

        mgr.reconcile_once().await?;
        let t = mgr.get(&id).unwrap();
        assert_eq!(t.status, TaskStatus::Downloading);
        assert_eq!(t.downloaded, 12_451_840);
        assert_eq!(t.total_size, 3_354_917_144);
        assert_eq!(t.speed, 14_834);
        assert!(!*done_rx.borrow());

        state.lock().unwrap().child_done = true;
        mgr.reconcile_once().await?;
        let t = mgr.get(&id).unwrap();
        assert_eq!(t.status, TaskStatus::Completed);
        assert!(*done_rx.borrow());

        server.abort();
        let _ = std::fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn lan_ip_prefers_real_private_lan() {
        if let Some(ip) = private_lan_ip() {
            let v4: std::net::Ipv4Addr = ip.parse().unwrap();
            assert!(v4.is_private(), "{ip} 应为私有局域网地址");
        }
    }

    #[test]
    fn direct_vs_proxy_domain_rules() {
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
            parse_command("pause dl-abc12345")?,
            ParsedCommand::Pause("dl-abc12345".into())
        );
        assert_eq!(parse_command("pause")?, ParsedCommand::Pause("all".into()));
        assert_eq!(
            parse_command("resume 12345678")?,
            ParsedCommand::Resume("12345678".into())
        );
        assert_eq!(
            parse_command("cancel dl-abc12345")?,
            ParsedCommand::Cancel("dl-abc12345".into())
        );

        let parsed = parse_command(
            "https://github.com/a/b.tar.gz --proxy --name out.tar.gz --dir movies/2026 -x 16",
        )?;
        assert_eq!(
            parsed,
            ParsedCommand::Start {
                urls: vec!["https://github.com/a/b.tar.gz".into()],
                proxy: ProxyMode::On,
                file_name: Some("out.tar.gz".into()),
                sub_dir: Some("movies/2026".into()),
                connections: Some(16),
            }
        );

        assert!(parse_command("file:///etc/passwd").is_err());
        assert!(parse_command("https://a.com/1 https://a.com/2 --name x.bin").is_err());
        assert!(parse_command("https://a.com/1 -x 32").is_err());
        Ok(())
    }

    #[test]
    fn resolve_download_dir_blocks_path_traversal() {
        let cfg = Config::fixture();
        assert!(resolve_download_dir(&cfg, Some("../escape")).is_err());
        assert!(resolve_download_dir(&cfg, Some("/etc")).is_err());
        assert!(resolve_download_dir(&cfg, Some("a/b/c/d/e/f/g/h/i")).is_err());
        let ok = resolve_download_dir(&cfg, Some("movies/2026")).unwrap();
        assert!(ok.ends_with("downloads/movies/2026"));
    }

    #[tokio::test]
    async fn download_pause_resume_and_persist_across_manager_restart() -> Result<()> {
        if resolve_aria2_bin("aria2c").is_err() {
            return Ok(());
        }
        let total_bytes = 8 * 1024 * 1024usize;
        let chunk_size = 32 * 1024usize;
        let app = Router::new().route(
            "/big.bin",
            get(move |headers: HeaderMap| async move {
                let range_start = headers
                    .get(header::RANGE)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.strip_prefix("bytes="))
                    .and_then(|v| v.split('-').next())
                    .and_then(|s| s.parse::<usize>().ok());
                let start = range_start.unwrap_or(0).min(total_bytes);
                let s = futures_util::stream::unfold(start, move |offset| async move {
                    if offset >= total_bytes {
                        return None;
                    }
                    tokio::time::sleep(Duration::from_millis(30)).await;
                    let end = (offset + chunk_size).min(total_bytes);
                    Some((Ok::<_, std::io::Error>(vec![b'A'; end - offset]), end))
                });
                let mut builder = axum::response::Response::builder()
                    .header(header::ACCEPT_RANGES, "bytes")
                    .header(header::CONTENT_LENGTH, (total_bytes - start).to_string());
                if range_start.is_some() {
                    builder = builder.status(StatusCode::PARTIAL_CONTENT).header(
                        header::CONTENT_RANGE,
                        format!("bytes {start}-{}/{total_bytes}", total_bytes - 1),
                    );
                }
                builder.body(Body::from_stream(s)).unwrap()
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let root =
            std::env::temp_dir().join(format!("mr-li-dl-rpc-{}", uuid::Uuid::new_v4().simple()));
        let data_dir = root.join("data");
        let download_dir = root.join("downloads");
        tokio::fs::create_dir_all(&data_dir).await?;
        std::fs::create_dir_all(&download_dir)?;
        let db_path = data_dir.join("downloads.db");
        let rpc_port = free_port();

        let body_res: Result<()> = async {
            let mgr = Arc::new(DownloadManager::with_options(
                4,
                "aria2c".into(),
                data_dir.clone(),
                Some(db_path.clone()),
                rpc_port,
                String::new(),
            ));
            mgr.ensure_supervisor();

            let url = format!("http://{addr}/big.bin");
            let (id, _) = mgr
                .submit(
                    url.clone(),
                    download_dir.join("movies/2026"),
                    Some("big.bin".into()),
                    ProxyMode::Off,
                    "直连".into(),
                    1,
                    None,
                )
                .await?;

            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if mgr.get(&id).is_some_and(|t| t.downloaded > 0) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            })
            .await
            .context("暂停前等待已下载进度超时")?;
            let p1 = mgr.pause(&id).await?;
            assert!(p1.contains("已暂停"), "{p1}");
            tokio::time::sleep(Duration::from_millis(300)).await;
            let paused_snap = mgr.get(&id).unwrap();
            assert_eq!(paused_snap.status, TaskStatus::Paused);
            assert!(paused_snap.downloaded > 0, "暂停前应已下载部分内容");
            mgr.stop_supervisor();

            // Simulate mr-li restart: a fresh manager reads SQLite and takes over via RPC.
            let restored = Arc::new(DownloadManager::with_options(
                4,
                "aria2c".into(),
                data_dir.clone(),
                Some(db_path.clone()),
                rpc_port,
                String::new(),
            ));
            restored.ensure_supervisor();
            let restored_task = restored.get(&id).context("任务未从 SQLite 恢复")?;
            assert_eq!(restored_task.status, TaskStatus::Paused);

            let p2 = restored.resume(&id).await?;
            assert!(p2.contains("已继续"), "{p2}");
            tokio::time::timeout(Duration::from_secs(30), async {
                loop {
                    let t = restored.get(&id).unwrap();
                    if t.status == TaskStatus::Completed {
                        break;
                    }
                    assert_ne!(t.status, TaskStatus::Failed, "下载失败: {:?}", t.error);
                    tokio::time::sleep(Duration::from_millis(300)).await;
                }
            })
            .await
            .with_context(|| format!("等待续传完成超时，当前状态：{:?}", restored.get(&id)))?;

            let saved = download_dir.join("movies/2026/big.bin");
            assert_eq!(tokio::fs::read(&saved).await?.len(), total_bytes);

            assert!(restored.cancel("nonexistent").await.is_err());
            let cancel_done = restored.cancel(&id).await?;
            assert!(cancel_done.contains("无需取消"), "{cancel_done}");
            restored.stop_supervisor();
            Ok(())
        }
        .await;

        // Shut down the test-only aria2 daemon so no background processes leak.
        if let Ok(secret) = rpc::load_or_create_secret(&data_dir)
            && let Ok(client) = rpc::Aria2Rpc::new(rpc_port, &secret)
        {
            let _ = client.call("aria2.shutdown", json!([])).await;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        server.abort();
        let _ = std::fs::remove_dir_all(&root);
        body_res
    }

    #[tokio::test]
    async fn task_id_prefix_resolution_and_resume_failed() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("mr-li-dl-unit-{}", uuid::Uuid::new_v4()));
        let mgr = DownloadManager::new(2);
        let t = DownloadTask {
            id: "dl-abcd1234".into(),
            url: "https://example.com/a.bin".into(),
            target_dir: dir.clone(),
            requested_name: None,
            saved_path: None,
            file_size: None,
            status: TaskStatus::Failed,
            progress: String::new(),
            proxy_label: "直连".into(),
            connections: 16,
            created_at: 100,
            finished_at: Some(200),
            error: Some("timeout".into()),
            gid: None,
            downloaded: 10,
            total_size: 100,
            speed: 0,
            proxy_mode: ProxyMode::Off,
            notify_on_finish: false,
            notified: false,
            notify_route: None,
            torrent_name: String::new(),
            torrent_path: String::new(),
        };
        mgr.inner.lock().unwrap().tasks.insert(t.id.clone(), t);
        assert_eq!(mgr.resolve_id("dl-abcd")?, "dl-abcd1234");
        assert_eq!(mgr.resolve_id("abcd")?, "dl-abcd1234");
        assert!(mgr.resolve_id("missing").is_err());

        let msg = mgr.resume("abcd").await?;
        assert!(msg.contains("重新排队"), "{msg}");
        let after = mgr.get("abcd").unwrap();
        assert_eq!(after.status, TaskStatus::Queued);
        assert_eq!(after.error, None);
        assert_eq!(after.finished_at, None);
        assert_eq!(after.downloaded, 0);
        Ok(())
    }

    #[test]
    fn search_subcommand_preserves_full_query() -> Result<()> {
        assert_eq!(
            parse_command("search Pirates Caribbean 2017")?,
            ParsedCommand::Search("Pirates Caribbean 2017".into())
        );
        assert_eq!(
            parse_command("so tt0133093")?,
            ParsedCommand::Search("tt0133093".into())
        );
        assert_eq!(
            parse_command("search")?,
            ParsedCommand::Search(String::new())
        );
        Ok(())
    }

    #[test]
    fn zero_speed_is_shown_in_detail_and_summary() {
        let mut t = DownloadTask {
            id: "dl-speed01".into(),
            url: "torrent:demo.torrent".into(),
            target_dir: PathBuf::from("/tmp/dl"),
            requested_name: None,
            saved_path: None,
            file_size: None,
            status: TaskStatus::Downloading,
            progress: "95.7%（4.25 GB / 4.44 GB）".into(),
            proxy_label: "BT 种子下载".into(),
            connections: 16,
            created_at: 100,
            finished_at: None,
            error: None,
            gid: Some("abc".into()),
            downloaded: 95,
            total_size: 100,
            speed: 0,
            proxy_mode: ProxyMode::Auto,
            notify_on_finish: false,
            notified: false,
            notify_route: None,
            torrent_name: "demo.torrent".into(),
            torrent_path: String::new(),
        };
        assert!(t.detail().contains("速度 0 B/s（当前无速度）"));
        assert!(t.summary_line().contains("速度 0 B/s（当前无速度）"));
        t.progress.clear();
        assert!(t.summary_line().contains("95.0%"));
        assert!(t.summary_line().contains("速度 0 B/s（当前无速度）"));

        t.speed = 2 * 1024 * 1024;
        assert!(t.detail().contains("速度 2.00 MB/s"));
        assert!(t.summary_line().contains("速度 2.00 MB/s"));
    }

    #[tokio::test]
    async fn lan_share_router_lists_streams_and_supports_webdav() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("mr-li-share-test-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir_all(dir.join("movies/2026")).await?;
        tokio::fs::write(dir.join("movies/2026/测试 视频.mp4"), b"0123456789abcdef").await?;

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
        assert!(listing.contains("movies"));

        let partial = client
            .get(format!(
                "http://{addr}/downloads/movies/2026/测试%20视频.mp4"
            ))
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

        let propfind = client
            .request(
                Method::from_bytes(b"PROPFIND").unwrap(),
                format!("http://{addr}/downloads/movies/2026/"),
            )
            .header("Depth", "1")
            .send()
            .await?;
        assert_eq!(propfind.status(), StatusCode::MULTI_STATUS);
        let xml = propfind.text().await?;
        assert!(xml.contains("<D:collection/>"));
        assert!(
            xml.contains("%E6%B5%8B%E8%AF%95%20%E8%A7%86%E9%A2%91.mp4"),
            "{xml}"
        );

        let options = client
            .request(Method::OPTIONS, format!("http://{addr}/downloads/"))
            .send()
            .await?;
        assert_eq!(options.status(), StatusCode::OK);
        assert!(options.headers().get("DAV").is_some());

        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn parse_command_for_resolves_cached_search_index() -> Result<()> {
        let key = "test-download-index-session";
        crate::torrent_search::cache_results(
            key,
            &[
                crate::torrent_search::TorrentHit {
                    title: "Movie A".into(),
                    infohash: "74C36821BF9766649EA51D082ED330B99047F5B6".into(),
                    size: 1_000_000,
                    seeders: 10,
                    leechers: 2,
                    category: "Movies".into(),
                    magnet: "magnet:?xt=urn:btih:74C36821BF9766649EA51D082ED330B99047F5B6".into(),
                },
                crate::torrent_search::TorrentHit {
                    title: "Movie B".into(),
                    infohash: "604461F80B48E0C2957ECA9DBDC4EAFCF48BE6C0".into(),
                    size: 2_000_000,
                    seeders: 20,
                    leechers: 1,
                    category: "Movies".into(),
                    magnet: "magnet:?xt=urn:btih:604461F80B48E0C2957ECA9DBDC4EAFCF48BE6C0".into(),
                },
            ],
        );

        let parsed = parse_command_for(key, "#2 --dir movies")?;
        assert_eq!(
            parsed,
            ParsedCommand::Start {
                urls: vec!["magnet:?xt=urn:btih:604461F80B48E0C2957ECA9DBDC4EAFCF48BE6C0".into()],
                proxy: ProxyMode::Auto,
                file_name: None,
                sub_dir: Some("movies".into()),
                connections: None,
            }
        );
        assert!(parse_command_for(key, "9").is_err());
        Ok(())
    }
}
