mod agent;
mod bridge;
mod builtin;
mod camera;
mod commands;
mod config;
mod download;
mod feishu;
mod files;
mod forms;
mod home_assistant;
mod hub;
mod inbox;
mod jellyfin;
mod kindle;
mod lamp;
mod media_rename;
mod memory;
mod models;
mod music;
mod news;
mod notices;
mod opencode;
mod plugin;
mod posture;
mod profile;
mod proxy;
mod reminders;
mod reply;
mod router;
mod service;
mod speech;
mod store;
mod subtitles;
mod system;
mod tablet;
mod torrent_search;
mod trace;
mod tv;
mod voice;
mod wechat;
mod welcome;
use anyhow::{Context, Result};
use std::sync::Arc;
#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    // openrouter-rs brings in aws-lc-rs next to our ring-based rustls, so rustls can no
    // longer pick a default provider; the Feishu WebSocket would panic on connect.
    let _ = rustls::crypto::ring::default_provider().install_default();
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "mr_li=info".into()),
        )
        .init();
    let mode = std::env::args().nth(1).unwrap_or_else(|| "bridge".into());
    if mode == "proxy" {
        let args = std::env::args().skip(2).collect::<Vec<_>>().join(" ");
        println!("{}", proxy::command(&args).await?);
        return Ok(());
    }
    if mode == "download" {
        let args = std::env::args().skip(2).collect::<Vec<_>>().join(" ");
        let cfg = config::Config::load(true).unwrap_or_else(|_| {
            let mut c = config::Config::load(true).ok();
            c.take().unwrap_or_else(|| {
                // Allow standalone CLI `mr-li download <url>` even without Feishu/OpenCode env vars.
                let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
                config::Config::standalone_download(cwd)
            })
        });
        println!("{}", download::command(&cfg, &args, true, None).await?);
        return Ok(());
    }
    if mode == "music-playlist-worker" {
        let spec = std::env::args().nth(2).context("缺少本地歌单播放文件")?;
        return music::playlist_worker(std::path::Path::new(&spec));
    }
    if mode == "music" {
        let args = std::env::args().skip(2).collect::<Vec<_>>().join(" ");
        let storefront = music::local_setting(music::STOREFRONT_KEY, music::DEFAULT_STOREFRONT);
        let media_dir = music::local_setting(music::MEDIA_DIR_KEY, "");
        let data_dir = music::local_setting("MR_LI_DATA_DIR", ".data");
        println!(
            "{}",
            music::command(
                &args,
                &storefront,
                &media_dir,
                std::path::Path::new(&data_dir)
            )
            .await?
        );
        return Ok(());
    }
    if mode == "reply-check" {
        return reply::check_stdio().await;
    }
    if mode == "wechat-login" {
        // 只需要网络，不读 .env：登录结果要手动写进部署机的 .env。
        return wechat::login_command().await;
    }
    if mode == "builtin-mcp" {
        return builtin::stdio().await;
    }
    if mode == "ha-mcp" {
        return home_assistant::stdio().await;
    }
    if mode == "ha" {
        let settings = home_assistant::Settings::load()?;
        let args = std::env::args().skip(2).collect::<Vec<_>>().join(" ");
        println!(
            "{}",
            serde_json::to_string_pretty(
                &home_assistant::command(settings.as_ref(), &args).await?
            )?
        );
        return Ok(());
    }
    if mode == "cinema" || mode == "jellyfin" {
        let settings = jellyfin::Settings::load()?;
        let args = std::env::args().skip(2).collect::<Vec<_>>().join(" ");
        let dl_dir = config::Config::load(true)
            .and_then(|c| download::resolve_download_dir(&c, None))
            .unwrap_or_else(|_| {
                std::env::var("MR_LI_DOWNLOAD_DIR")
                    .map(std::path::PathBuf::from)
                    .unwrap_or_else(|_| std::path::PathBuf::from("downloads"))
            });
        println!(
            "{}",
            jellyfin::command_with_download_dir(settings.as_ref(), Some(&dl_dir), &args).await?
        );
        return Ok(());
    }
    if mode == "agent-worker" {
        return agent::worker().await;
    }
    if mode == "tablet-mcp" {
        return tablet::stdio().await;
    }
    if mode == "plugins" {
        let json_mode = std::env::args().skip(2).any(|a| a == "--json");
        let cfg = config::Config::load(true).unwrap_or_else(|_| {
            let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
            let mut c = config::Config::standalone_download(cwd.clone());
            c.profile = profile::Profile::load(&cwd);
            c
        });
        let registry = plugin::PluginRegistry::from_config(&cfg);
        if json_mode {
            println!("{}", serde_json::to_string_pretty(&registry.statuses())?);
        } else {
            println!("{}", registry.render_summary());
        }
        return Ok(());
    }
    if mode == "trace-server" {
        let data_dir = std::env::var("MR_LI_DATA_DIR").unwrap_or_else(|_| ".data".into());
        let download_dir = std::env::var("MR_LI_DOWNLOAD_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|_| std::path::PathBuf::from("downloads"));
        return trace::serve(std::path::PathBuf::from(data_dir), download_dir).await;
    }
    if mode == "dashboard" {
        let mut port: u16 = trace::listen_addr()
            .rsplit(':')
            .next()
            .and_then(|p| p.parse::<u16>().ok())
            .unwrap_or(18081);
        let mut no_open = false;
        let mut args = std::env::args().skip(2);
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "-h" | "--help" => {
                    println!("Usage: mr-li dashboard [--port 18081] [--no-open]");
                    return Ok(());
                }
                "--no-open" => no_open = true,
                "--port" => {
                    let val = args.next().context("--port 需要指定端口号")?;
                    port = val.parse::<u16>().context("无效端口号")?;
                }
                _ if arg.starts_with("--port=") => {
                    let val = arg.trim_start_matches("--port=");
                    port = val.parse::<u16>().context("无效端口号")?;
                }
                other => anyhow::bail!(
                    "未知参数：{other}（用法：mr-li dashboard [--port 18081] [--no-open]）"
                ),
            }
        }
        let overview_url = format!("http://127.0.0.1:{port}/api/dashboard/overview");
        let dashboard_url = format!("http://127.0.0.1:{port}/dashboard");
        let reachable = reqwest::Client::builder()
            .no_proxy()
            .timeout(std::time::Duration::from_secs(2))
            .build()
            .ok()
            .map(|client| async move {
                client
                    .get(&overview_url)
                    .send()
                    .await
                    .map(|r| r.status().is_success())
                    .unwrap_or(false)
            });
        let is_up = match reachable {
            Some(fut) => fut.await,
            None => false,
        };
        if is_up {
            println!("Control UI is running: {dashboard_url}");
            if cfg!(target_os = "macos") && !no_open {
                let _ = std::process::Command::new("open")
                    .arg(&dashboard_url)
                    .status();
            }
        } else {
            println!("Control UI 未在 127.0.0.1:{port} 响应。");
            println!("请先启动服务：mr-li trace-server  或检查  scripts/mrli.sh service status");
            println!("启动后访问：{dashboard_url}");
        }
        return Ok(());
    }
    let cfg = Arc::new(config::Config::load(mode == "enroll")?);
    jellyfin::init(cfg.jellyfin.clone());
    if mode == "memory-import" {
        let path = std::env::args_os()
            .nth(2)
            .context("用法：memory-import <Memory.md>")?;
        println!(
            "已导入 {} 条旧小李记忆。",
            memory::import(&cfg, std::path::Path::new(&path))?
        );
        return Ok(());
    }
    if mode == "enroll" {
        let chat = std::env::args()
            .nth(2)
            .context("enroll 需要群 chat_id 或 p2p")?;
        let challenge = std::env::args()
            .nth(3)
            .context("enroll 需要匹配的确认短语")?;
        anyhow::ensure!(challenge.len() >= 8, "确认短语至少 8 字节");
        let feishu = feishu::Feishu::new(cfg)?;
        feishu.identify().await?;
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! {
            r=feishu.observe(&chat,&challenge)=>r?,
            _=tokio::signal::ctrl_c()=>{},
            _=terminate.recv()=>{},
            _=tokio::time::sleep(std::time::Duration::from_secs(600))=>{},
        }
        return Ok(());
    }
    if mode.starts_with("tablet-") {
        return tablet::command(&cfg, &mode).await;
    }
    if mode == "play-news-audio" {
        let path = std::env::args_os().nth(2).context("缺少早间新闻音频")?;
        let text = std::env::args().nth(3).context("缺少早间新闻稿")?;
        if let speech::Delivery::Queued(id) =
            speech::play_news_audio(&cfg, std::path::Path::new(&path), &text).await?
        {
            println!("queued {id}");
        }
        return Ok(());
    }
    if matches!(mode.as_str(), "news-preview" | "news-prepare" | "news-play") {
        return news::command(&cfg, &mode).await;
    }
    if mode == "welcome-preview" {
        return welcome::command(&cfg, &mode).await;
    }
    if mode == "speak" || mode == "speak-news" {
        let text = std::env::args().skip(2).collect::<Vec<_>>().join(" ");
        let delivery = if mode == "speak-news" {
            speech::speak_news(&cfg, &text).await?
        } else {
            speech::speak(&cfg, &text, None).await?
        };
        if let speech::Delivery::Queued(id) = delivery {
            println!("queued {id}");
        }
        return Ok(());
    }
    if mode == "voice" || mode == "voice-check" {
        return voice::run(cfg, mode == "voice-check").await;
    }
    let oc = Arc::new(opencode::OpenCode::new(cfg.clone())?);
    if mode == "opencode" {
        return service::opencode(&cfg);
    }
    if mode == "watchdog" {
        let domain = std::env::args()
            .nth(2)
            .context("watchdog 需要 launchd domain")?;
        return service::watchdog(cfg.clone(), &oc, &domain).await;
    }
    if mode == "probe" {
        // OpenCode has its own watchdog. Its outage must not restart other Agents.
        let age = std::fs::metadata(cfg.data_dir.join("heartbeat"))?
            .modified()?
            .elapsed()?;
        anyhow::ensure!(age < std::time::Duration::from_secs(180), "桥接心跳过期");
        return Ok(());
    }
    if std::env::args().nth(1).as_deref() == Some("health") {
        oc.health().await?;
        println!("OpenCode V2 healthy");
        return Ok(());
    }
    if mode == "agents" {
        println!("{}", agent::AgentHub::new(cfg.clone())?.diagnostics());
        return Ok(());
    }
    if mode == "hub" {
        let args = std::env::args().skip(2).collect::<Vec<_>>().join(" ");
        let agents = agent::AgentHub::new(cfg.clone())?;
        println!("{}", hub::command(&agents.hub, &args).await?);
        return Ok(());
    }
    if std::env::args().nth(1).as_deref() == Some("check") {
        println!("配置检查通过（未连接飞书或调用模型）");
        return Ok(());
    }
    std::fs::create_dir_all(&cfg.data_dir)?;
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(cfg.data_dir.join("bridge.lock"))?;
    fs2::FileExt::try_lock_exclusive(&lock).context("已有一个李老师进程使用此数据目录")?;
    let store = Arc::new(store::Store::open(&cfg.data_dir.join("mr-li.sqlite3"))?);
    let feishu = Arc::new(feishu::Feishu::new(cfg.clone())?);
    // OpenCode 探测放到后台，避免 OpenCode 暂不可用或超时时阻塞 bridge 启动和心跳写入。
    {
        let oc = oc.clone();
        tokio::spawn(async move {
            if let Err(e) = oc.health().await {
                tracing::warn!(error=%e,"OpenCode 暂不可用；其他 Agent 仍可通过 /model 选择");
            }
        });
    }
    let agents = Arc::new(agent::AgentHub::new(cfg.clone())?);
    match agents.hub.skills().sync(None) {
        Ok(report) => {
            let created: usize = report.agents.iter().map(|a| a.created.len()).sum();
            let updated: usize = report.agents.iter().map(|a| a.updated.len()).sum();
            if created > 0 || updated > 0 {
                tracing::info!(created, updated, "cli-hub 已同步 Skill 符号链接");
            }
        }
        Err(e) => {
            tracing::warn!(error = %e, "cli-hub 启动同步 Skill 失败，继续运行桥接服务");
        }
    }
    store.use_v2_sessions()?;
    let tablet = tablet::Gateway::open(cfg.clone())?;
    let bridge = Arc::new(bridge::Bridge {
        tablet: Some(tablet.clone()),
        cfg,
        store: store.clone(),
        feishu: feishu.clone(),
        agents: agents.clone(),
    });
    let builtin = builtin::Server::bind(bridge.clone()).await?;
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    // 飞书初始化放到后台循环执行，避免网络抖动或限流时阻塞本地语音、Web 中控与心跳启动。
    let feishu_loop = async {
        let mut feishu_identified = false;
        let mut first_attempt = true;
        loop {
            if !feishu_identified {
                let was_first = first_attempt;
                first_attempt = false;
                if !was_first {
                    tokio::time::sleep(std::time::Duration::from_secs(300)).await;
                }
                match feishu.identify().await {
                    Ok(()) => {
                        if !was_first {
                            tracing::info!("飞书连接已恢复");
                        }
                        feishu_identified = true;
                    }
                    Err(e) => {
                        if was_first {
                            tracing::warn!(
                                error = %e,
                                "飞书初始化失败（可能触发限流或额度耗尽），先降级运行本地语音与智能家居服务，后台定期重试"
                            );
                        } else {
                            tracing::warn!(error = %e, "飞书仍不可用，5 分钟后继续重试");
                        }
                        continue;
                    }
                }
            }
            if let Err(e) = feishu.run(store.clone()).await {
                tracing::warn!(error = %e, "飞书通道异常，60 秒后重连（本地语音与智能家居不受影响）");
                feishu_identified = false;
                tokio::time::sleep(std::time::Duration::from_secs(60)).await;
            }
        }
    };
    let wechat_loop = async {
        if bridge.cfg.wechat.is_none() {
            std::future::pending::<()>().await;
        }
        let mut notified = false;
        loop {
            let Err(e) = wechat::run(bridge.cfg.clone(), bridge.store.clone()).await else {
                unreachable!("微信轮询循环只在出错时返回");
            };
            if wechat::is_expired(&e) {
                tracing::error!(error=%e, "微信登录已失效，10 分钟后重试；请运行 mr-li wechat-login 重新扫码并更新 .env");
                if !notified {
                    notified = true;
                    if let Err(n) = bridge.notify_wechat_expired().await {
                        tracing::warn!(error=%n, "无法在飞书提醒微信登录失效");
                    }
                }
                tokio::time::sleep(std::time::Duration::from_secs(600)).await;
            } else {
                tracing::warn!(error=%e, "微信通道异常，60 秒后重连");
                tokio::time::sleep(std::time::Duration::from_secs(60)).await;
            }
        }
    };
    let registry = plugin::PluginRegistry::from_config(&bridge.cfg);
    let wechat_enabled = registry.is_enabled("wechat");
    let news_enabled = registry.is_enabled("news");
    let lamp_enabled = registry.is_enabled("lamp");
    let camera_enabled = registry.is_enabled("camera");
    let voice_enabled = registry.is_enabled("voice");
    let tablet_enabled = registry.is_enabled("tablet");
    let download_enabled = registry.is_enabled("download");
    let ha_enabled = registry.is_enabled("ha");
    let welcome_enabled = registry.is_enabled("welcome");
    tokio::select! {
        r=builtin.serve()=>r?,
        _=builtin::maintain(&bridge.cfg, &oc)=>{},
        _=feishu_loop=>{},
        _=async { if wechat_enabled { wechat_loop.await } else { std::future::pending::<()>().await } }=>{},
        r=bridge.clone().run()=>r?,
        _=async { if news_enabled { news::maintain(&bridge.cfg).await } else { std::future::pending::<()>().await } }=>{},
        _=async { if lamp_enabled { lamp::maintain(&bridge.cfg).await } else { std::future::pending::<()>().await } }=>{},
        _=async { if camera_enabled { camera::maintain_reminder(&bridge.cfg).await } else { std::future::pending::<()>().await } }=>{},
        _=async { if voice_enabled { inbox::maintain(&bridge.cfg).await } else { std::future::pending::<()>().await } }=>{},
        _=async { if voice_enabled { voice::maintain(bridge.cfg.clone()).await } else { std::future::pending::<()>().await } }=>{},
        r=async { if camera_enabled { posture::follow_homework(&bridge.cfg, &store).await } else { std::future::pending::<Result<()>>().await } }=>r?,
        r=async { if tablet_enabled { tablet.serve().await } else { std::future::pending::<Result<()>>().await } }=>r?,
        r=trace::serve_with_config((*bridge.cfg).clone())=>r?,
        _=async { if download_enabled { download::maintain(bridge.cfg.clone(), bridge.feishu.clone(), bridge.store.clone()).await } else { std::future::pending::<()>().await } }=>{},
        _=async { if ha_enabled && let Some(ha)=&bridge.cfg.home_assistant { ha.maintain(&oc).await } else { std::future::pending::<()>().await } }=>{},
        _=async { if welcome_enabled { welcome::maintain(bridge.cfg.clone()).await } else { std::future::pending::<()>().await } }=>{},
        _=tokio::signal::ctrl_c()=>{},
        _=terminate.recv()=>{},
    }
    tracing::info!("正在停止李老师");
    for j in store.jobs("running")? {
        if camera::is_capture(&j.text) || speech::is_command(&j.text) {
            continue;
        }
        let selected = store.agent(&models::scope(&j.key)?)?;
        if let Some(sid) = store.agent_session(&j.key, &selected)?
            && let Err(e) = agents.abort(&sid).await
        {
            tracing::warn!(error=%e,"退出时中止任务失败，重启后将再次尝试");
        }
    }
    Ok(())
}
