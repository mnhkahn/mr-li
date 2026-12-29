//! JSON-RPC client and lifecycle management for a shared local aria2 daemon.

use super::resolve_aria2_bin;
use anyhow::{Context, Result, bail};
use reqwest::Client;
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};
use tokio::{process::Command, sync::Mutex};

static DAEMON_LOCK: Mutex<()> = Mutex::const_new(());
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

const DEFAULT_BT_TRACKERS: &str = concat!(
    "udp://tracker.opentrackr.org:1337/announce,",
    "udp://open.stealth.si:80/announce,",
    "udp://exodus.desync.com:6969/announce,",
    "udp://tracker.therarbg.to:6969/announce,",
    "udp://tracker.qu.ax:6969/announce,",
    "udp://open.demonii.com:1337/announce,",
    "udp://tracker.torrent.eu.org:451/announce,",
    "http://tracker2.dler.org:80/announce,",
    "http://tracker.dler.org:6969/announce"
);

pub struct Aria2Rpc {
    client: Client,
    endpoint: String,
    token_param: String,
}

const STATUS_KEYS: [&str; 14] = [
    "gid",
    "status",
    "totalLength",
    "completedLength",
    "downloadSpeed",
    "uploadSpeed",
    "errorCode",
    "errorMessage",
    "dir",
    "files",
    "bittorrent",
    "infoHash",
    "followedBy",
    "following",
];

impl Aria2Rpc {
    pub fn new(port: u16, secret: &str) -> Result<Self> {
        let client = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(10))
            .build()?;
        Ok(Self {
            client,
            endpoint: format!("http://127.0.0.1:{port}/jsonrpc"),
            token_param: format!("token:{secret}"),
        })
    }

    pub async fn call(&self, method: &str, params: Value) -> Result<Value> {
        let mut p = vec![Value::String(self.token_param.clone())];
        match params {
            Value::Array(arr) => p.extend(arr),
            Value::Null => {}
            other => p.push(other),
        }
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let resp = self
            .client
            .post(&self.endpoint)
            .json(&json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": method,
                "params": p,
            }))
            .send()
            .await
            .context("连接 aria2 RPC 失败")?
            .error_for_status()
            .context("aria2 RPC HTTP 状态异常")?;
        let body: Value = resp.json().await.context("解析 aria2 RPC 响应失败")?;
        if let Some(err) = body.get("error").filter(|e| !e.is_null()) {
            let code = err["code"].as_i64().unwrap_or(0);
            let msg = err["message"].as_str().unwrap_or("未知 RPC 错误");
            bail!("aria2 RPC {code}: {msg}");
        }
        Ok(body["result"].clone())
    }

    pub async fn connect_existing(port: u16, data_dir: &Path) -> Result<Self> {
        let secret =
            std::fs::read_to_string(secret_path(data_dir)).context("尚未创建 aria2 RPC 密钥")?;
        let rpc = Self::new(port, secret.trim())?;
        rpc.get_version().await?;
        Ok(rpc)
    }

    pub async fn get_version(&self) -> Result<String> {
        let v = self.call("aria2.getVersion", json!([])).await?;
        Ok(v["version"].as_str().unwrap_or("").to_owned())
    }

    pub async fn add_uri(&self, url: &str, options: Value) -> Result<String> {
        let v = self.call("aria2.addUri", json!([[url], options])).await?;
        v.as_str()
            .map(str::to_owned)
            .context("aria2 未返回任务 GID")
    }

    pub async fn add_torrent(&self, torrent_b64: &str, options: Value) -> Result<String> {
        let v = self
            .call("aria2.addTorrent", json!([torrent_b64, [], options]))
            .await?;
        v.as_str()
            .map(str::to_owned)
            .context("aria2 未返回种子任务 GID")
    }

    pub async fn tell_status(&self, gid: &str) -> Result<Value> {
        self.call("aria2.tellStatus", json!([gid, STATUS_KEYS]))
            .await
    }

    pub async fn tell_active(&self) -> Result<Vec<Value>> {
        let v = self.call("aria2.tellActive", json!([STATUS_KEYS])).await?;
        Ok(v.as_array().cloned().unwrap_or_default())
    }

    pub async fn tell_waiting(&self, offset: i64, num: i64) -> Result<Vec<Value>> {
        let v = self
            .call("aria2.tellWaiting", json!([offset, num, STATUS_KEYS]))
            .await?;
        Ok(v.as_array().cloned().unwrap_or_default())
    }

    pub async fn tell_stopped(&self, offset: i64, num: i64) -> Result<Vec<Value>> {
        let v = self
            .call("aria2.tellStopped", json!([offset, num, STATUS_KEYS]))
            .await?;
        Ok(v.as_array().cloned().unwrap_or_default())
    }

    pub async fn pause(&self, gid: &str) -> Result<()> {
        self.call("aria2.pause", json!([gid])).await?;
        Ok(())
    }

    pub async fn unpause(&self, gid: &str) -> Result<()> {
        self.call("aria2.unpause", json!([gid])).await?;
        Ok(())
    }

    pub async fn remove(&self, gid: &str) -> Result<()> {
        self.call("aria2.remove", json!([gid])).await?;
        Ok(())
    }

    pub async fn remove_result(&self, gid: &str) -> Result<()> {
        self.call("aria2.removeDownloadResult", json!([gid]))
            .await?;
        Ok(())
    }
}

pub fn secret_path(data_dir: &Path) -> PathBuf {
    data_dir.join("aria2-rpc.secret")
}

pub fn load_or_create_secret(data_dir: &Path) -> Result<String> {
    std::fs::create_dir_all(data_dir)?;
    let path = secret_path(data_dir);
    if let Ok(existing) = std::fs::read_to_string(&path) {
        let trimmed = existing.trim();
        if trimmed.len() >= 16 {
            return Ok(trimmed.to_owned());
        }
    }
    let secret = format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    std::fs::write(&path, &secret)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(secret)
}

fn write_daemon_config(
    data_dir: &Path,
    port: u16,
    secret: &str,
    max_concurrent: usize,
) -> Result<PathBuf> {
    let config_path = data_dir.join("aria2-daemon.conf");
    let content = format!(
        "enable-rpc=true\n\
         rpc-listen-all=false\n\
         rpc-listen-port={port}\n\
         rpc-secret={secret}\n\
         max-concurrent-downloads={max_concurrent}\n\
         continue=true\n\
         max-connection-per-server=16\n\
         split=16\n\
         min-split-size=1M\n\
         auto-file-renaming=true\n\
         allow-overwrite=false\n\
         file-allocation=none\n\
         max-tries=5\n\
         retry-wait=3\n\
         connect-timeout=15\n\
         timeout=60\n\
         seed-time=30\n\
         enable-dht=true\n\
         bt-tracker={DEFAULT_BT_TRACKERS}\n\
         summary-interval=0\n\
         console-log-level=warn\n"
    );
    std::fs::write(&config_path, content)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&config_path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(config_path)
}

/// Ensure a shared aria2 daemon is listening on 127.0.0.1:port and return a connected RPC client.
/// The daemon is deliberately left running when mr-li exits so downloads survive service restarts.
pub async fn ensure_daemon(
    configured_bin: &str,
    data_dir: &Path,
    port: u16,
    max_concurrent: usize,
) -> Result<Aria2Rpc> {
    let _guard = DAEMON_LOCK.lock().await;
    let secret = load_or_create_secret(data_dir)?;
    let rpc = Aria2Rpc::new(port, &secret)?;
    if rpc.get_version().await.is_ok() {
        let _ = rpc
            .call(
                "aria2.changeGlobalOption",
                json!([{"enable-dht": "true", "bt-tracker": DEFAULT_BT_TRACKERS}]),
            )
            .await;
        return Ok(rpc);
    }

    let bin = resolve_aria2_bin(configured_bin)?;
    tokio::fs::create_dir_all(data_dir).await?;
    let config_path = write_daemon_config(data_dir, port, &secret, max_concurrent)?;
    let log_path = data_dir.join("aria2-daemon.log");
    let log_file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)?;
    let err_file = log_file.try_clone()?;

    let mut cmd = Command::new(&bin);
    cmd.arg(format!("--conf-path={}", config_path.display()))
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(err_file))
        .kill_on_drop(false);
    #[cfg(unix)]
    {
        cmd.process_group(0);
    }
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

    let child = cmd
        .spawn()
        .with_context(|| format!("无法启动 aria2c（{}）", bin.display()))?;
    drop(child);

    for _ in 0..60 {
        tokio::time::sleep(Duration::from_millis(150)).await;
        if rpc.get_version().await.is_ok() {
            return Ok(rpc);
        }
    }
    bail!(
        "aria2 RPC 守护进程启动超时（端口 {port}），请查看日志 {}",
        log_path.display()
    );
}
