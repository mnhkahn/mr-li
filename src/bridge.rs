use crate::{
    agent::{AgentHub, Kind},
    camera, commands,
    config::Config,
    feishu::Feishu,
    forms, models, speech,
    store::{Job, Store},
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{collections::HashSet, sync::Arc, time::Duration};
use tokio::task::JoinHandle;

pub struct Bridge {
    pub cfg: Arc<Config>,
    pub store: Arc<Store>,
    pub feishu: Arc<Feishu>,
    pub agents: Arc<AgentHub>,
    pub tablet: Option<Arc<crate::tablet::Gateway>>,
}
const HELP: &str = commands::HELP;
pub(crate) fn image_message(image_key: &str, note: Option<&str>) -> Value {
    if let Some(note) = note.filter(|note| !note.is_empty()) {
        let mut rows: Vec<Value> = note
            .lines()
            .map(|line| json!([{"tag":"text","text":line}]))
            .collect();
        rows.push(json!([{"tag":"img","image_key":image_key}]));
        json!({"msg_type":"post","content":{"zh_cn":{"content":rows}}})
    } else {
        json!({"msg_type":"image","content":{"image_key":image_key}})
    }
}

fn report_message(note: &str, images: &[(String, String)]) -> Value {
    let mut rows: Vec<Value> = note
        .lines()
        .map(|line| json!([{"tag":"text","text":line}]))
        .collect();
    for (label, key) in images {
        rows.push(json!([{"tag":"text","text":label}]));
        rows.push(json!([{"tag":"img","image_key":key}]));
    }
    json!({"msg_type":"post","content":{"zh_cn":{"content":rows}}})
}
/// 飞书富文本 post 在微信只剩文字：标题 + 各行 text 标签，图片标签跳过。
fn post_text(content: &Value) -> String {
    let mut lines = Vec::new();
    if let Some(title) = content["zh_cn"]["title"].as_str().filter(|s| !s.is_empty()) {
        lines.push(title.to_owned());
    }
    for row in content["zh_cn"]["content"].as_array().into_iter().flatten() {
        let mut line = String::new();
        for tag in row.as_array().into_iter().flatten() {
            if matches!(tag["tag"].as_str(), Some("text" | "md"))
                && let Some(t) = tag["text"].as_str()
            {
                line.push_str(t);
            }
        }
        if !line.trim().is_empty() {
            lines.push(line);
        }
    }
    crate::wechat::plain_text(&lines.join("\n"))
}
fn capture_time(at: u64) -> String {
    let seconds = (at + 8 * 3600) % 86400;
    format!("北京时间 {:02}:{:02}", seconds / 3600, seconds % 3600 / 60)
}

fn destination(j: &Job) -> Result<String> {
    let values: Vec<String> = serde_json::from_str(&j.key).context("会话标识无效")?;
    ensure!(values.len() == 4, "会话标识无效");
    if values[2] == crate::wechat::CHAT {
        return Ok(values[1].clone());
    }
    // Group messages and scheduled reminders go directly to the chat.
    Ok(if !values[3].is_empty() || j.id.starts_with("reminder:") {
        values[2].clone()
    } else {
        j.message_id.clone()
    })
}
fn is_command(j: &Job) -> bool {
    j.text.starts_with('/')
}
fn user_command(j: &Job) -> bool {
    j.id == j.message_id && is_command(j)
}
pub fn chunks(text: &str) -> Vec<String> {
    // Conservative bound in UTF-8 bytes, leaving room for JSON escaping and Feishu limits.
    split_text(text, 6000)
}
pub fn split_text(text: &str, limit: usize) -> Vec<String> {
    let mut result = Vec::new();
    let mut s = String::new();
    for c in text.chars() {
        if s.len() + c.len_utf8() > limit {
            result.push(std::mem::take(&mut s));
        }
        s.push(c);
    }
    if !s.is_empty() {
        result.push(s)
    }
    result
}
impl Bridge {
    fn wechat(&self) -> Result<&crate::wechat::Client> {
        self.cfg
            .wechat
            .as_ref()
            .map(|w| &w.client)
            .context("微信通道未启用")
    }
    async fn start_processing(&self, j: &Job) {
        if j.id.starts_with("builtin:") || crate::voice::is_job(j) {
            return;
        }
        if crate::wechat::is_wechat(j) {
            // 微信没有表情，用“对方正在输入”表示任务已开始。
            let typing = async {
                let to = destination(j)?;
                let token = self
                    .store
                    .wechat_context(&to)?
                    .context("微信会话上下文缺失")?;
                self.wechat()?.send_typing(&to, &token).await
            };
            match tokio::time::timeout(Duration::from_secs(8), typing).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => tracing::warn!(error=%e,"微信输入状态发送失败，继续任务"),
                Err(_) => tracing::warn!("微信输入状态发送超时，继续任务"),
            }
            return;
        }
        match tokio::time::timeout(
            Duration::from_secs(8),
            self.feishu.add_processing_reaction(&j.message_id),
        )
        .await
        {
            Ok(Ok(id)) => {
                if let Err(e) = self.store.save_processing_reaction(j, &id) {
                    tracing::warn!(error=%e,"保存处理表情失败");
                    let _ = self
                        .feishu
                        .remove_processing_reaction(&j.message_id, &id)
                        .await;
                }
            }
            Ok(Err(e)) => tracing::warn!(error=%e,"添加处理表情失败，继续任务"),
            Err(_) => tracing::warn!("添加处理表情超时，继续任务"),
        }
    }
    async fn clear_completed_reactions(&self) -> Result<()> {
        for r in self.store.completed_reactions()? {
            match tokio::time::timeout(
                Duration::from_secs(8),
                self.feishu
                    .remove_processing_reaction(&r.message_id, &r.reaction_id),
            )
            .await
            {
                Ok(Ok(())) => self.store.processing_reaction_removed(&r.job_id)?,
                _ => {
                    self.store.retry_reaction_cleanup(&r.job_id)?;
                    tracing::warn!(job=%r.job_id,"撤除处理表情失败，将重试");
                }
            }
        }
        Ok(())
    }
    /// 微信私聊与飞书主私聊共享同一套会话、Agent/模型配置、长期记忆和搜索缓存，
    /// 仅保留原始 `j.key` 用于区分消息投递通道。
    fn state_key(&self, key: &str) -> Result<String> {
        if crate::wechat::key_is_wechat(key)
            && let Some(feishu_key) = self
                .store
                .latest_feishu_p2p_key(&self.cfg.workspace, &self.cfg.allowed)?
        {
            return Ok(feishu_key);
        }
        Ok(key.to_owned())
    }
    fn same_state_key(&self, a: &str, b: &str) -> bool {
        if a == b {
            return true;
        }
        matches!(
            (self.state_key(a), self.state_key(b)),
            (Ok(ka), Ok(kb)) if ka == kb
        )
    }
    fn selected_agent(&self, key: &str) -> Result<Kind> {
        let key = self.state_key(key)?;
        Kind::parse(&self.store.agent(&models::scope(&key)?)?)
    }
    fn session(&self, key: &str) -> Result<Option<String>> {
        let key = self.state_key(key)?;
        self.store
            .agent_session(&key, self.selected_agent(&key)?.id())
    }
    fn selected_model(&self, key: &str) -> Result<String> {
        let key = self.state_key(key)?;
        let agent = self.selected_agent(&key)?;
        let saved = self
            .store
            .model(&models::model_scope(&models::scope(&key)?, agent))?;
        Ok(if agent == Kind::OpenCode {
            saved
                .filter(|s| s != "auto")
                .or_else(|| self.cfg.model.clone())
                .unwrap_or_else(|| "opencode/glm-5.3-flash-free".into())
        } else {
            saved.unwrap_or_else(|| {
                if agent == Kind::Cline && !self.cfg.cline_model.is_empty() {
                    self.cfg.cline_model.clone()
                } else {
                    models::default_model(agent).into()
                }
            })
        })
    }
    fn selected_choice(&self, key: &str) -> Result<String> {
        let key = self.state_key(key)?;
        let agent = self.selected_agent(&key)?;
        let saved = self
            .store
            .model(&models::model_scope(&models::scope(&key)?, agent))?;
        let model = saved.unwrap_or_else(|| {
            if agent == Kind::OpenCode {
                self.cfg.model.clone().unwrap_or_else(|| "auto".into())
            } else if agent == Kind::Cline && !self.cfg.cline_model.is_empty() {
                self.cfg.cline_model.clone()
            } else {
                models::default_model(agent).into()
            }
        });
        Ok(models::choice_id(agent, &model))
    }
    async fn runtime_choices(&self) -> Vec<models::FreeModel> {
        let (open, cline) = tokio::join!(
            tokio::time::timeout(Duration::from_secs(8), self.agents.catalog()),
            tokio::time::timeout(Duration::from_secs(8), self.agents.cline_catalog())
        );
        models::runtime_models(
            open.ok().and_then(Result::ok).as_ref(),
            cline.ok().and_then(Result::ok).as_ref(),
        )
    }
    async fn validate_choice(&self, agent: Kind, model: &str) -> Result<()> {
        let valid = if model == models::default_model(agent) {
            true
        } else {
            match agent {
                Kind::OpenCode => models::free_models(&self.agents.catalog().await?)
                    .iter()
                    .any(|m| m.id == model),
                Kind::Cline => self.agents.cline_catalog().await?["free"]
                    .as_array()
                    .is_some_and(|ms| ms.iter().any(|m| m["id"] == model)),
                _ => false,
            }
        };
        ensure!(
            valid,
            "此模型不属于该 Agent 的免费选项，或已下线，请重新输入 /model"
        );
        Ok(())
    }
    pub async fn recover(&self) -> Result<()> {
        for j in self.store.jobs("running")? {
            if j.id.starts_with("card:ha-inventory:") || j.id.starts_with("card:download-panel:") {
                self.store.status(&j.id, "queued")?;
                continue;
            }
            if j.id.starts_with("posture-sample:") {
                self.store
                    .finish_posture_sample(&j, "上次采样因服务中断未完成；等待下一次采样。")?;
                continue;
            }
            if !camera::is_capture(&j.text)
                && !crate::files::is_send(&j.text)
                && !speech::is_command(&j.text)
                && let Some(sid) = self.session(&j.key)?
            {
                self.agents.abort(&sid).await?;
            }
            self.store.finish(&j.id,"服务曾中断，已请求停止当时的任务。为避免重复副作用，没有自动重跑；请检查结果后重新发送任务。")?;
        }
        Ok(())
    }
    async fn capture_camera(&self, j: &Job) -> Result<()> {
        let background = j.id.starts_with("posture-sample:");
        if background && !self.store.posture_enabled(&j.key)? {
            self.store.status(&j.id, "done")?;
            return Ok(());
        }
        if !background {
            self.start_processing(j).await;
        }
        if j.text.split_whitespace().next() == Some("/reframe") {
            ensure!(j.text.split_whitespace().count() == 1, "用法：/reframe");
            let (_, note) = camera::reframe(&self.cfg).await?;
            return self.store.finish(&j.id, &note);
        }
        if crate::wechat::is_wechat(j)
            && matches!(
                camera::Capture::parse(&j.text),
                Ok(camera::Capture::Video(_))
            )
        {
            anyhow::bail!("微信暂不支持发送视频，请用 /photo 拍照");
        }
        let mut framing_note = None;
        let posture_check = camera::is_posture_check(&j.text);
        let mut media = if posture_check
            && self.cfg.posture_auto_frame
            && self
                .store
                .claim_daily_posture_framing(crate::posture::now_epoch())?
        {
            match camera::reframe(&self.cfg).await {
                Ok((media, note)) => {
                    if note.starts_with("画面中未找到人体")
                        || note.starts_with("人体目标太小")
                        || note.starts_with("画面中有多个人")
                    {
                        let _ = self
                            .store
                            .release_daily_posture_framing(crate::posture::now_epoch(), 300);
                    }
                    framing_note = Some(note);
                    media
                }
                Err(error) => {
                    let _ = self
                        .store
                        .release_daily_posture_framing(crate::posture::now_epoch(), 300);
                    tracing::warn!(%error, "作业自动构图失败，继续抓取坐姿照片");
                    framing_note = Some(format!("云台构图失败：{error}。"));
                    camera::capture(&self.cfg, camera::Capture::Photo).await?
                }
            }
        } else {
            camera::capture(&self.cfg, camera::Capture::parse(&j.text)?).await?
        };
        if background && !self.store.posture_enabled(&j.key)? {
            self.store.status(&j.id, "done")?;
            return Ok(());
        }
        if media.cover.is_none() {
            crate::posture::archive_photo(&self.cfg, &j.id, &media.path).context("照片归档失败")?;
        }
        let mut assessment = crate::posture::Assessment::Unknown;
        let note = if posture_check {
            let observation = crate::posture::analyze(&self.cfg, &media.path).await?;
            media.path = observation.image;
            assessment = observation.assessment;
            Some(match framing_note {
                Some(framing) => format!("{}\n{framing}", observation.note),
                None => observation.note,
            })
        } else {
            None
        };
        if background
            && self.store.posture_enabled(&j.key)?
            && let Err(e) = crate::posture::cache_frame(&self.cfg, &j.key, &media.path)
        {
            tracing::warn!(error=%e,"无法保留坐姿汇总图片");
        }
        if background {
            self.record_posture(j, note.as_deref().context("定时姿态结果缺失")?, assessment)
                .await?;
            return Ok(());
        }
        let video = media.cover.is_some();
        let payload = if crate::wechat::is_wechat(j) {
            let uploaded = self
                .wechat()?
                .upload_media(&media.path, &destination(j)?, crate::wechat::MEDIA_IMAGE)
                .await?;
            json!({"msg_type":"post", "content":{}, "note":note.as_deref().unwrap_or(""), "wechat":uploaded})
        } else {
            let key = self
                .feishu
                .upload_camera_media(&media.path, video, media.duration_ms)
                .await?;
            if let Some(cover) = &media.cover {
                let image_key = self.feishu.upload_camera_media(cover, false, 0).await?;
                json!({"msg_type":"media", "content":{"file_key":key,"image_key":image_key}})
            } else {
                image_message(&key, note.as_deref())
            }
        };
        // Persist uploaded keys before attempting delivery; retries never recapture video.
        self.store.finish_output(&j.id, "camera_media", &payload)?;
        Ok(())
    }
    async fn send_file(&self, j: &Job) -> Result<()> {
        ensure!(
            j.id.starts_with("builtin:"),
            "请通过 Agent 的文件发送工具发送附件"
        );
        let request = crate::files::parse(&j.text)?;
        let file = crate::files::prepare(&self.cfg, &request).await?;
        let mut payload = if crate::wechat::is_wechat(j) {
            let media_type = if request.image {
                crate::wechat::MEDIA_IMAGE
            } else {
                crate::wechat::MEDIA_FILE
            };
            let uploaded = self
                .wechat()?
                .upload_media(&file.path, &destination(j)?, media_type)
                .await?;
            json!({"msg_type": if request.image {"image"} else {"file"}, "content": {}, "wechat": uploaded})
        } else {
            let (kind, content) = if request.image {
                let key = self.feishu.upload_image(&file).await?;
                ("image", json!({"image_key":key}))
            } else {
                let key = self.feishu.upload_file(&file).await?;
                ("file", json!({"file_key":key}))
            };
            json!({"msg_type":kind, "content":content})
        };
        payload["file_name"] = json!(file.name);
        payload["size"] = json!(file.size);
        self.store
            .finish_output(&j.id, "file_attachment", &payload)?;
        Ok(())
    }
    async fn record_posture(
        &self,
        j: &Job,
        note: &str,
        assessment: crate::posture::Assessment,
    ) -> Result<()> {
        if !self.store.posture_enabled(&j.key)? {
            self.store.status(&j.id, "done")?;
            return Ok(());
        }
        let error = crate::posture::speak(&self.cfg, assessment, &models::scope(&j.key)?)
            .await
            .err()
            .map(|e| e.to_string());
        if let Some(e) = &error {
            tracing::warn!(error=%e,"坐姿语音播报失败");
        }
        let note = if let Some(e) = &error {
            format!("{note}\n语音播报失败：{e}")
        } else {
            note.to_owned()
        };
        self.store
            .finish_posture_observation(j, &note, assessment, error.as_deref())?;
        if self.cfg.tablet_public_url.is_empty()
            && self.store.posture_enabled(&j.key)?
            && let Some(tablet) = &self.tablet
            && let Err(error) = self
                .store
                .posture_capture_id(&j.key)
                .and_then(|id| tablet.report_capture(&id))
        {
            tracing::warn!(%error, "无法启动平板汇总采集");
        }
        Ok(())
    }
    async fn music_command(&self, args: &str) -> Result<String> {
        crate::music::command(
            args,
            &self.cfg.music_storefront,
            &self.cfg.music_media_dir,
            &self.cfg.data_dir,
        )
        .await
    }
    async fn upload_torrent_preview_images(
        &self,
        detail: &crate::torrent_search::TorrentDetail,
    ) -> (Vec<String>, bool) {
        let (urls, is_cover_fallback) = if !detail.screenshots.is_empty() {
            (detail.screenshots.clone(), false)
        } else if !detail.thumbnail.is_empty() {
            (vec![detail.thumbnail.clone()], true)
        } else {
            return (Vec::new(), false);
        };
        let futs = urls.into_iter().enumerate().map(|(i, url)| async move {
            match crate::torrent_search::download_screenshot_bytes(&self.cfg, &url).await {
                Ok((bytes, ext)) => {
                    let fname = format!("screen_{}.{ext}", i + 1);
                    match self.feishu.upload_image_bytes(&bytes, &fname).await {
                        Ok(key) => Some(key),
                        Err(e) => {
                            tracing::warn!(url = %url, error = %e, "上传种子画质截图到飞书失败");
                            None
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!(url = %url, error = %e, "下载种子画质截图失败");
                    None
                }
            }
        });
        let keys: Vec<String> = futures_util::future::join_all(futs)
            .await
            .into_iter()
            .flatten()
            .collect();
        (keys, is_cover_fallback)
    }
    fn download_notify_route(&self, j: &Job) -> Option<crate::download::NotifyRoute> {
        if crate::voice::is_job(j) {
            None
        } else if crate::wechat::is_wechat(j) {
            destination(j).ok().and_then(|to| {
                if self.cfg.wechat.is_some() {
                    Some(crate::download::NotifyRoute {
                        kind: "wechat".into(),
                        target: to,
                    })
                } else {
                    None
                }
            })
        } else {
            destination(j)
                .ok()
                .map(|target| crate::download::NotifyRoute {
                    kind: "feishu".into(),
                    target,
                })
        }
    }
    async fn download_command(&self, j: &Job, args: &str) -> Result<String> {
        let notify = self.download_notify_route(j);
        if args.trim() == "--feishu-file" {
            let (file_name, bytes) = self
                .feishu
                .download_message_file(&self.store, &j.message_id, 20 * 1024 * 1024)
                .await?;
            return crate::download::submit_torrent_file(
                &self.cfg,
                &file_name,
                &bytes,
                crate::download::ProxyMode::Auto,
                notify,
            )
            .await;
        }
        let skey = self.state_key(&j.key)?;
        crate::download::command_for(&self.cfg, &skey, args, false, notify).await
    }
    async fn execute(&self, j: &Job) -> Result<()> {
        let exec_start = std::time::Instant::now();
        let voice = crate::voice::is_job(j);
        let wechat = crate::wechat::is_wechat(j);
        let source = if voice {
            "voice"
        } else if wechat {
            crate::wechat::CHAT
        } else {
            "feishu"
        };
        if voice && let Some(args) = crate::music::voice_command(&j.text) {
            let t_tool = std::time::Instant::now();
            let result = match self.music_command(&args).await {
                Ok(result) => result,
                Err(e) => format!("音乐播放失败：{e}"),
            };
            crate::trace::record(crate::trace::SessionTrace {
                id: crate::trace::new_id(),
                ts: crate::trace::now_str(),
                session_key: j.key.clone(),
                source: source.into(),
                input: j.text.clone(),
                route: "rule".into(),
                route_reason: "voice_music_rule".into(),
                route_latency_ms: 0,
                router_raw: Some(args.clone()),
                model: "rust-rule".into(),
                thinking: None,
                tool_calls: vec![crate::trace::ToolCallTrace {
                    name: "music".into(),
                    args,
                    result: result.clone(),
                    latency_ms: t_tool.elapsed().as_millis() as u64,
                }],
                reply: result.clone(),
                total_latency_ms: exec_start.elapsed().as_millis() as u64,
                status: "ok".into(),
            });
            return self.store.finish(&j.id, &result);
        }
        let route_decision = crate::router::route(&j.text).await;
        if let crate::router::RouteDecision::Local {
            source: route_src,
            intent,
            ref param,
            ref raw_output,
            latency_ms: route_ms,
        } = route_decision
        {
            let music_args: Option<String> = match intent {
                crate::router::LocalIntent::MusicNext => Some("next".into()),
                crate::router::LocalIntent::MusicPrev => Some("prev".into()),
                crate::router::LocalIntent::MusicPause => Some("pause".into()),
                crate::router::LocalIntent::MusicPlay => Some("play".into()),
                crate::router::LocalIntent::MusicRandom => Some("random".into()),
                crate::router::LocalIntent::MusicStatus => Some("status".into()),
                crate::router::LocalIntent::MusicArtist => {
                    param.as_ref().map(|p| format!("artist {p}"))
                }
                crate::router::LocalIntent::MusicSong => {
                    param.as_ref().map(|p| format!("play {p}"))
                }
                crate::router::LocalIntent::MusicAlbum => {
                    param.as_ref().map(|p| format!("album {p}"))
                }
                crate::router::LocalIntent::MusicPlaylist => {
                    param.as_ref().map(|p| format!("playlist {p}"))
                }
                _ => None,
            };
            if let Some(args) = music_args {
                let t_tool = std::time::Instant::now();
                match self.music_command(&args).await {
                    Ok(result) => {
                        crate::trace::record(crate::trace::SessionTrace {
                            id: crate::trace::new_id(),
                            ts: crate::trace::now_str(),
                            session_key: j.key.clone(),
                            source: source.into(),
                            input: j.text.clone(),
                            route: route_src.into(),
                            route_reason: format!("matched:{route_src}"),
                            route_latency_ms: route_ms,
                            router_raw: Some(raw_output.clone()),
                            model: if route_src == "rule" {
                                "rust-rule".into()
                            } else {
                                "qwen2.5-0.5b-local".into()
                            },
                            thinking: None,
                            tool_calls: vec![crate::trace::ToolCallTrace {
                                name: intent.as_str().into(),
                                args,
                                result: result.clone(),
                                latency_ms: t_tool.elapsed().as_millis() as u64,
                            }],
                            reply: result.clone(),
                            total_latency_ms: exec_start.elapsed().as_millis() as u64,
                            status: "ok".into(),
                        });
                        return crate::reply::finish(&self.store, j, &result);
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, args = %args, "本地音乐指令失败，降级走 OpenCode");
                    }
                }
            }
            if matches!(
                intent,
                crate::router::LocalIntent::HaOn
                    | crate::router::LocalIntent::HaOff
                    | crate::router::LocalIntent::HaStatus
            ) && let Some(device) = param.as_deref()
                && let Some(ha) = &self.cfg.home_assistant
            {
                let act = match intent {
                    crate::router::LocalIntent::HaOn => "on",
                    crate::router::LocalIntent::HaOff => "off",
                    crate::router::LocalIntent::HaStatus => "status",
                    _ => unreachable!(),
                };
                let t_tool = std::time::Instant::now();
                match ha.local_control_by_name(act, device).await {
                    Ok(Some(res)) => {
                        crate::trace::record(crate::trace::SessionTrace {
                            id: crate::trace::new_id(),
                            ts: crate::trace::now_str(),
                            session_key: j.key.clone(),
                            source: source.into(),
                            input: j.text.clone(),
                            route: route_src.into(),
                            route_reason: format!("matched:{route_src}_ha"),
                            route_latency_ms: route_ms,
                            router_raw: Some(raw_output.clone()),
                            model: "qwen2.5-0.5b-local".into(),
                            thinking: None,
                            tool_calls: vec![crate::trace::ToolCallTrace {
                                name: "ha_control".into(),
                                args: format!("{} {}", res.entity_id, res.command),
                                result: res.reply.clone(),
                                latency_ms: t_tool.elapsed().as_millis() as u64,
                            }],
                            reply: res.reply.clone(),
                            total_latency_ms: exec_start.elapsed().as_millis() as u64,
                            status: "ok".into(),
                        });
                        crate::lamp::notify_external_command(&res.entity_id, &res.command);
                        return crate::reply::finish(&self.store, j, &res.reply);
                    }
                    Ok(None) => {}
                    Err(e) => {
                        tracing::warn!(error = %e, device = %device, "本地 0.5B HA 控制失败，降级走 OpenCode");
                    }
                }
            }
            if matches!(
                intent,
                crate::router::LocalIntent::LampOn
                    | crate::router::LocalIntent::LampOff
                    | crate::router::LocalIntent::LampStatus
                    | crate::router::LocalIntent::LampModeReading
                    | crate::router::LocalIntent::LampModeMusic
            ) {
                let t_tool = std::time::Instant::now();
                let (arg_label, res) = match intent {
                    crate::router::LocalIntent::LampOn => {
                        ("light.turn_on", crate::lamp::toggle(&self.cfg, true).await)
                    }
                    crate::router::LocalIntent::LampOff => (
                        "light.turn_off",
                        crate::lamp::toggle(&self.cfg, false).await,
                    ),
                    crate::router::LocalIntent::LampStatus => {
                        ("status", crate::lamp::status(&self.cfg).await)
                    }
                    crate::router::LocalIntent::LampModeReading => (
                        "effect:阅读",
                        crate::lamp::set_mode(&self.cfg, "阅读").await,
                    ),
                    crate::router::LocalIntent::LampModeMusic => (
                        "effect:音乐律动",
                        crate::lamp::set_mode(&self.cfg, "音乐律动").await,
                    ),
                    _ => unreachable!(),
                };
                let (status, result) = match res {
                    Ok(r) => ("ok", r),
                    Err(e) => ("error", format!("台灯控制失败：{e}")),
                };
                crate::trace::record(crate::trace::SessionTrace {
                    id: crate::trace::new_id(),
                    ts: crate::trace::now_str(),
                    session_key: j.key.clone(),
                    source: source.into(),
                    input: j.text.clone(),
                    route: route_src.into(),
                    route_reason: format!("matched:{route_src}"),
                    route_latency_ms: route_ms,
                    router_raw: Some(raw_output.clone()),
                    model: if route_src == "rule" {
                        "rust-rule".into()
                    } else {
                        "qwen2.5-0.5b-local".into()
                    },
                    thinking: None,
                    tool_calls: vec![crate::trace::ToolCallTrace {
                        name: intent.as_str().into(),
                        args: arg_label.into(),
                        result: result.clone(),
                        latency_ms: t_tool.elapsed().as_millis() as u64,
                    }],
                    reply: result.clone(),
                    total_latency_ms: exec_start.elapsed().as_millis() as u64,
                    status: status.into(),
                });
                return crate::reply::finish(&self.store, j, &result);
            }
        }
        // Dynamic local Home Assistant control for all HA devices (projector, curtains, switches, etc.)
        if let Some(ha) = &self.cfg.home_assistant {
            let t_ha = std::time::Instant::now();
            match ha.try_local_control(&j.text).await {
                Ok(Some(res)) => {
                    crate::trace::record(crate::trace::SessionTrace {
                        id: crate::trace::new_id(),
                        ts: crate::trace::now_str(),
                        session_key: j.key.clone(),
                        source: source.into(),
                        input: j.text.clone(),
                        route: "rule".into(),
                        route_reason: "ha_dynamic_match".into(),
                        route_latency_ms: t_ha.elapsed().as_millis() as u64,
                        router_raw: Some(format!("{} -> {}", res.entity_id, res.command)),
                        model: "ha-local".into(),
                        thinking: None,
                        tool_calls: vec![crate::trace::ToolCallTrace {
                            name: "ha_control".into(),
                            args: format!("{} {}", res.entity_id, res.command),
                            result: res.reply.clone(),
                            latency_ms: t_ha.elapsed().as_millis() as u64,
                        }],
                        reply: res.reply.clone(),
                        total_latency_ms: exec_start.elapsed().as_millis() as u64,
                        status: "ok".into(),
                    });
                    crate::lamp::notify_external_command(&res.entity_id, &res.command);
                    return crate::reply::finish(&self.store, j, &res.reply);
                }
                Ok(None) => {}
                Err(e) => {
                    tracing::warn!(error = %e, "通用 HA 本地控制失败，降级走 OpenCode");
                }
            }
        }
        // Freeze the choice when execution starts; later card clicks affect queued work only.
        let kind = self.selected_agent(&j.key)?;
        let model = self.selected_model(&j.key)?;
        let cloud_trace_id = crate::trace::new_id();
        let (route_reason, route_latency_ms, router_raw) = match &route_decision {
            crate::router::RouteDecision::Cloud {
                reason,
                raw_output,
                latency_ms,
            } => (reason.clone(), *latency_ms, raw_output.clone()),
            crate::router::RouteDecision::Local {
                intent,
                raw_output,
                latency_ms,
                ..
            } => (
                format!("fallback_cloud:{}", intent.as_str()),
                *latency_ms,
                Some(raw_output.clone()),
            ),
        };
        crate::trace::record(crate::trace::SessionTrace {
            id: cloud_trace_id.clone(),
            ts: crate::trace::now_str(),
            session_key: j.key.clone(),
            source: source.into(),
            input: j.text.clone(),
            route: "cloud".into(),
            route_reason: route_reason.clone(),
            route_latency_ms,
            router_raw: router_raw.clone(),
            model: format!("{}/{}", kind.id(), model),
            thinking: None,
            tool_calls: Vec::new(),
            reply: "处理中...".into(),
            total_latency_ms: exec_start.elapsed().as_millis() as u64,
            status: "running".into(),
        });
        if let Err(e) = crate::reply::acknowledge(self, j).await {
            tracing::warn!(error=%e,"更新已操作卡片失败，继续处理请求");
        }
        self.start_processing(j).await;
        let skey = self.state_key(&j.key)?;
        let sid = if let Some(sid) = self.session(&skey)? {
            // A missing session must not silently discard the conversation history.
            self.agents
                .validate_session(&sid)
                .await
                .context("会话不可用，请用 /new 创建新会话")?;
            sid
        } else {
            let sid = self.agents.create_for(kind, Some(&model)).await?;
            self.store.set_agent_session(&skey, kind.id(), &sid)?;
            sid
        };
        let files = if voice {
            Vec::new()
        } else if wechat {
            crate::wechat::incoming_images(&self.store, j).await?
        } else {
            self.feishu.incoming_images(&self.store, j).await?
        };
        let memory = crate::memory::prompt(&self.store, &skey)?;
        let token = self.store.builtin_context(&j.id)?;
        let prompt = format!(
            "{}\n\n[李老师内置工具上下文]\n本次请求的 request_token 为 {token}。调用 teacher_* 工具时传入它，不向用户展示。不要复用历史 token；它只在本次任务执行期间有效。用户要求说话、拍照录像、坐姿检测、平板通知、代理查询/测速/切换、下载链接、文件或询问下载进度/速度时优先用对应 teacher_* 工具；下载提交、下载进度/速度查询与种子链接搜索使用 teacher_download（start 提交下载，电影传 sub_dir=movies、电视剧/剧集传 sub_dir=tv，普通文件留空；status/list 查真实下载进度与速度，不要用 teacher_query 的 status/tasks 代替；search 按关键词聚合搜索 torrentGalaxy 与 TheRarBg 磁力链接供用户挑选（任一站点可用即成功，飞书回复展示搜索结果时，优先用 feishu_reply card 的 action_table 并在每行 action 填 download 编号与 sub_dir，方便家长直接点击按钮开始后台下载），用户要求查看画质截图/编码参数/辨别是否枪版时调用 preview（url 填搜索编号如 1，飞书会自动发出带实拍截图与下载按钮的预览卡），用户选定后 start 的 url 可直接传编号如 1 或磁力链接）；用户要求追踪写作业的人或调整学习摄像头构图时使用 teacher_reframe；需要用户补充信息或做选择时，用 teacher_ask_user_question 播报问题并等待一次语音回答；以返回的 answer 为准。代理使用 teacher_proxy，切换必须来自用户要求。播放、暂停、切歌、查询播放状态、搜歌或列出资料库歌曲时使用 teacher_music。用户请你唱歌或随便放一首时用 random；按歌手播放一首时用 artist 并传歌手名。用户明确点了一首歌时用 play 并传歌曲名，本地资料库支持直接点播。用户要求播放某个歌单时用 playlist 并传歌单名；列出本地歌单用 playlists。用户点播专辑时用 album 并传专辑名。用户要求发送图片时先保存到工作目录，再调用teacher_image发送原生图片；用户要求发送文件时，先将成果保存到工作目录，再调用 teacher_file 发送真实文件；本地路径或Markdown链接不能代替附件。file_delivery=pending只表示已上传等待发送，不得宣称已送达，也不要在最终富回复中重复附上同一文件；用teacher_query查询原任务。同一副作用重试沿用相同 operation_id。工具超时后先查询任务，不要换 operation_id 重做。权限批准、会话重置和 Agent/模型切换仍由用户操作。",
            j.text
        );
        let prompt = format!("{prompt}\n\n{memory}");
        let prompt = if voice {
            format!(
                "{prompt}\n\n[语音输入] 本次文字来自用户麦克风转写。用户要开关台灯或切换灯效时，通过 ha_devices 找到台灯，用 ha_commands 查询能力，再用 ha_control 调用 light.turn_on 或 light.turn_off。切换灯效使用实体 effect_list 中的名称。用适合朗读的简短中文纯文字回复，最多500字，不使用卡片或Markdown。执行多步任务时，可在工具调用前后用独立的 <voice-progress>简短进度</voice-progress> 报告正在执行的步骤、得到的结果或关键判断的简短摘要。每次最多32字，只报告可告诉用户的内容，不包含内部推理、敏感信息或原始工具输出。进度会即时尝试播报，最终回复单独自动播报，不要重复进度或调用teacher_speak。"
            )
        } else if wechat {
            format!("{prompt}\n\n{}", crate::wechat::INSTRUCTIONS)
        } else {
            format!("{prompt}\n\n{}", crate::reply::INSTRUCTIONS)
        };
        let result = if voice {
            let mut seen = std::collections::HashSet::new();
            let mut progress = |output: &str| {
                for update in crate::voice::progress_updates(output) {
                    if seen.insert(update.to_owned())
                        && let Err(error) = self.store.set_voice_progress(&j.id, update)
                    {
                        tracing::warn!(%error, "保存语音进度失败");
                    }
                }
            };
            let result = self
                .agents
                .prompt_with_progress(&sid, &prompt, Some(&model), &files, Some(&mut progress))
                .await;
            if let Err(error) = self.store.take_voice_progress(&j.id) {
                tracing::warn!(%error, "清理待播语音进度失败");
            }
            result.map(|text| crate::voice::final_reply(&text))
        } else if files.is_empty() {
            self.agents.prompt(&sid, &prompt, Some(&model)).await
        } else {
            self.agents
                .prompt_with_files(&sid, &prompt, Some(&model), &files)
                .await
        };
        self.store.revoke_builtin_context(&token)?;
        match result {
            Ok(text) => {
                crate::trace::record(crate::trace::SessionTrace {
                    id: cloud_trace_id,
                    ts: crate::trace::now_str(),
                    session_key: j.key.clone(),
                    source: source.into(),
                    input: j.text.clone(),
                    route: "cloud".into(),
                    route_reason,
                    route_latency_ms,
                    router_raw,
                    model: format!("{}/{}", kind.id(), model),
                    thinking: None,
                    tool_calls: Vec::new(),
                    reply: text.clone(),
                    total_latency_ms: exec_start.elapsed().as_millis() as u64,
                    status: "ok".into(),
                });
                crate::reply::finish(&self.store, j, &text)?;
                Ok(())
            }
            Err(e) => {
                crate::trace::record(crate::trace::SessionTrace {
                    id: cloud_trace_id,
                    ts: crate::trace::now_str(),
                    session_key: j.key.clone(),
                    source: source.into(),
                    input: j.text.clone(),
                    route: "cloud".into(),
                    route_reason,
                    route_latency_ms,
                    router_raw,
                    model: format!("{}/{}", kind.id(), model),
                    thinking: None,
                    tool_calls: Vec::new(),
                    reply: format!("执行失败：{e}"),
                    total_latency_ms: exec_start.elapsed().as_millis() as u64,
                    status: "error".into(),
                });
                Err(e)
            }
        }
    }
    async fn speak_job(&self, j: &Job) -> Result<()> {
        self.start_processing(j).await;
        if crate::voice::is_question(j) {
            let answer = crate::voice::ask(&self.cfg, &self.store, j).await;
            return self.store.finish(
                &j.id,
                &match answer {
                    Ok(answer) => json!({"answer": answer}).to_string(),
                    Err(error) => format!("提问失败：{error}"),
                },
            );
        }
        let text = speech::text(&j.text).context("请提供播报文字")?;
        let scope = models::scope(&j.key)?;
        let result = match speech::speak(&self.cfg, text, Some(&scope)).await? {
            speech::Delivery::Played => "已通过 Mac mini 连接的喇叭播报。",
            speech::Delivery::Queued(_) => {
                "已存入播报收件箱。退出免打扰后会自动播报，可用 /inbox 查看。"
            }
        };
        self.store.finish(&j.id, result)?;
        Ok(())
    }
    pub(crate) async fn command(&self, j: &Job, active: Option<&Job>) -> Result<String> {
        let (cmd, args) = j
            .text
            .split_once(char::is_whitespace)
            .unwrap_or((&j.text, ""));
        let args = args.trim();
        let skey = self.state_key(&j.key)?;
        let sid = self.session(&skey)?;
        match cmd {
            "/help" => Ok(HELP.into()),
            "/plugins" => {
                Ok(crate::plugin::PluginRegistry::from_config(&self.cfg).render_summary())
            }
            "/inbox" => crate::inbox::command(&self.cfg, &j.key, args),
            "/memory" => crate::memory::command(&self.store, &skey, args),
            "/proxy" => crate::proxy::command(args).await,
            "/mrli" => crate::system::command(args, &self.cfg.data_dir).await,
            "/download" => self.download_command(j, args).await,
            "/search" | "/torrents" | "/torrent" => {
                crate::torrent_search::command_for(&self.cfg, &skey, args).await
            }
            "/cinema" | "/jellyfin" => {
                let dl_dir = crate::download::resolve_download_dir(&self.cfg, None)
                    .unwrap_or_else(|_| self.cfg.download_dir.clone());
                crate::jellyfin::command_with_download_dir(
                    self.cfg.jellyfin.as_ref(),
                    Some(&dl_dir),
                    args,
                )
                .await
            }
            "/music" => self.music_command(args).await,
            "/ha" => {
                if args.is_empty() {
                    return Ok(format!(
                        "{}\n/ha commands <实体ID或设备ID>\n/ha control <实体ID> <domain.service> [JSON参数]",
                        commands::HA_DEVICES_USAGE
                    ));
                }
                let value =
                    crate::home_assistant::command(self.cfg.home_assistant.as_ref(), args).await?;
                match args.split_whitespace().next() {
                    Some("devices") => Ok(serde_json::to_string_pretty(&value)?),
                    action => commands::ha_result(action.unwrap_or(""), &value),
                }
            }
            "/hub" => crate::hub::command(&self.agents.hub, args).await,
            "/skills" if self.selected_agent(&j.key)? != Kind::OpenCode => {
                crate::hub::format_skills(&self.agents.hub)
            }
            "/mcp" if self.selected_agent(&j.key)? != Kind::OpenCode => Ok(
                "此 Agent 的技能和 MCP 由其 CLI 配置及会话管理；平板 MCP 会在创建会话时传入。"
                    .into(),
            ),
            "/skills" => commands::skills(&self.agents.get("/api/skill").await?),
            "/mcp" => commands::mcp(&self.agents.get("/api/mcp").await?),
            "/tasks" => Ok(commands::task_list(
                &self.store.command_tasks(&j.key, &j.id)?,
            )),
            "/task" => {
                let id = args.strip_prefix("status ").unwrap_or(args).trim();
                ensure!(
                    !id.is_empty(),
                    "用法：/task <任务ID> 或 /task status <任务ID>"
                );
                let task = self
                    .store
                    .command_task(&j.key, id)?
                    .context("任务不存在，或不属于当前会话")?;
                Ok(commands::task(&task))
            }
            "/tablet" | "/channel" => {
                let Some(tablet) = &self.tablet else {
                    return Ok("作业平板：尚未启用连接功能".into());
                };
                match tablet.channel_devices().await {
                    Ok(devices) if devices.is_empty() => Ok("作业平板：尚未配对".into()),
                    Ok(devices) => Ok(devices
                        .iter()
                        .map(|device| {
                            let name = device["name"]
                                .as_str()
                                .filter(|name| !name.trim().is_empty())
                                .unwrap_or("学习平板");
                            let status = match device["online"].as_bool() {
                                Some(true) => "作业应用已连接",
                                Some(false) => "作业应用未连接",
                                None => "连接状态未知",
                            };
                            format!("{}：{status}", commands::preview(name, 80))
                        })
                        .collect::<Vec<_>>()
                        .join("\n")),
                    Err(error) => {
                        tracing::warn!(%error, "查询作业平板连接状态失败");
                        Ok("作业平板：暂时查不到连接状态".into())
                    }
                }
            }
            "/cron" => {
                let words: Vec<_> = args.split_whitespace().collect();
                match words.as_slice() {
                    [] | ["list"] => {
                        let mut out = format!(
                            "Mac mini 定时任务：早间新闻播报（ID：news，每天北京时间 07:10 准备，08:15 播放）\n{}\n摄像头开关提醒（周一至周四工作日北京时间 18:00–20:00，每 5 分钟检测，未开启时语音提醒）\n{}\n\n当前聊天的定时任务：坐姿监测（ID：posture，每 10 分钟图文汇总）\n{}\n/cron run posture 立即检测一次",
                            crate::news::status(&self.cfg),
                            if self.cfg.home_assistant.is_some() {
                                "通过 Home Assistant 检测"
                            } else {
                                "未配置 Home Assistant"
                            },
                            self.store.posture_watch_status(&models::scope(&j.key)?)?
                        );
                        if !self.cfg.profile.schedules.is_empty() {
                            out.push_str("\n\n自定义定时任务（profile）：");
                            for s in &self.cfg.profile.schedules {
                                let state = if s.enabled { "已启用" } else { "已禁用" };
                                let action = if s.target.trim().is_empty() {
                                    s.action_type.trim().to_string()
                                } else if s.action_type.trim().is_empty() {
                                    s.target.trim().to_string()
                                } else {
                                    format!("{}: {}", s.action_type.trim(), s.target.trim())
                                };
                                out.push_str(&format!(
                                    "\n- {}（ID：{}，Cron：{}，{}）{}",
                                    s.name,
                                    s.id,
                                    s.cron,
                                    state,
                                    if action.is_empty() {
                                        String::new()
                                    } else {
                                        format!(" — {action}")
                                    }
                                ));
                            }
                        }
                        Ok(out)
                    }
                    ["run", id] => anyhow::bail!("未找到定时任务：{id}。用 /cron list 查看。"),
                    _ => Ok("/cron list 查看定时任务\n/cron run <任务ID> 立即执行".into()),
                }
            }
            "/reminder" => crate::reminders::command(&self.store, j, args),
            "/baby" | "/notify" => {
                let tablet = self.tablet.as_ref().context("平板网关未启用")?;
                let now = crate::posture::now_epoch() as i64;
                let owner = models::scope(&j.key)?;
                if args == "list" {
                    return tablet.notices.list(&owner, now);
                }
                if let Some(id) = args.strip_prefix("cancel ") {
                    tablet.notices.cancel(&owner, id.trim())?;
                    return Ok("已取消尚未送达的通知。".into());
                }
                if args.is_empty() || args == "send" || args == "cancel" || args == "help" {
                    return Ok(format!(
                        "{cmd} <内容> 给宝宝发消息，在平板作业首页显示\n{cmd} list 查看本聊天你的消息和送达状态\n{cmd} cancel <ID> 取消尚未发送的消息\n{cmd} send --device <设备ID> <内容> 指定平板\n首页仅显示最新消息，当天结束后消失；已送达消息不能远程撤回，可发送新消息替换。"
                    ));
                }
                let publish = crate::notices::parse_send(args)?;
                let devices = tablet.devices_status()?;
                let device = if let Some(id) = publish.device {
                    ensure!(
                        devices.iter().any(|device| device["id"] == id),
                        "设备尚未配对"
                    );
                    id
                } else {
                    ensure!(
                        devices.len() == 1,
                        "请先配对平板；多台设备时用 {cmd} send --device <设备ID> <内容>"
                    );
                    devices[0]["id"]
                        .as_str()
                        .context("设备 ID 缺失")?
                        .to_owned()
                };
                let id = tablet
                    .notices
                    .publish(&owner, &j.id, &device, &publish.body, now)?;
                Ok(format!(
                    "通知已保存，等待平板确认送达。离线时会在当天重连后补发。\n{id}\n{cmd} list 查看状态"
                ))
            }
            "/voice" => speech::voice_command(&self.cfg, args),
            "/speak" => {
                if args == "stop" {
                    for q in self.store.jobs("queued")? {
                        if q.key == j.key && speech::is_command(&q.text) {
                            self.store.finish(&q.id, "语音任务已取消。")?;
                        }
                    }
                    Ok("已停止本会话语音，并取消待播报文字。".into())
                } else {
                    Ok("/speak <文字> 将文字通过 Mac mini 连接的喇叭播放，最多 500 字\n/speak stop 停止本会话语音".into())
                }
            }

            "/posture" => {
                let words: Vec<_> = args.split_whitespace().collect();
                match words.as_slice() {
                    ["start"] | ["start",_] => {
                        ensure!(self.cfg.pose_model.is_file() && self.cfg.pose_detector.as_ref().is_none_or(|p|p.is_file()) && std::path::Path::new(&self.cfg.pose_bin).is_file(),"请先安装人体检测/姿态模型和程序");
                        let seconds=words.get(1).map(|s|s.parse::<u64>()).transpose()?.unwrap_or(60);
                        self.store.start_posture_watch(j,seconds)?;
                        Ok(format!("已启用作业联动。平板作业开始计时后每 {seconds} 秒检查，计时停止后结束。仅低头或歪头时在 Mac mini 播报，飞书每 10 分钟图文汇总。\n/posture status 查看最近结果\n/posture stop 停止\n/posture 查看单次关键点图片"))
                    }
                    ["stop"] => {self.store.stop_posture_watch(&models::scope(&j.key)?)?;crate::posture::clear_frames(&self.cfg,&j.key)?;Ok("已停止此聊天的定时姿态试验。".into())}
                    ["status"] => self.store.posture_watch_status(&models::scope(&j.key)?),
                    _=>Ok("/posture 单次关键点试验\n/posture start [间隔秒数] 平板作业计时期间检查，默认 60 秒，仅异常播报\n/posture status 最近结果\n/posture stop 停止".into()),
                }
            }
            "/status" => {
                let pending = self
                    .store
                    .jobs("queued")?
                    .iter()
                    .filter(|q| q.key == j.key && !is_command(q))
                    .count();
                let speaking = self
                    .store
                    .jobs("running")?
                    .iter()
                    .any(|q| q.key == j.key && speech::is_command(&q.text));
                let speech_queue = self
                    .store
                    .jobs("queued")?
                    .iter()
                    .filter(|q| q.key == j.key && speech::text(&q.text).is_some())
                    .count();
                let downloads = crate::download::command(&self.cfg, "status", false, None)
                    .await
                    .unwrap_or_else(|e| format!("查询失败：{e}"));
                Ok(format!(
                    "Agent：{}\n会话：{}\n模型：{}\n执行中：{}\n排队：{}\n语音播报中：{}\n待播报：{}\n下载状态：{}",
                    self.selected_agent(&skey)?.name(),
                    sid.as_deref().unwrap_or("尚未创建"),
                    self.selected_model(&skey)?,
                    active.is_some_and(|a| self.same_state_key(&a.key, &j.key)),
                    pending,
                    speaking,
                    speech_queue,
                    downloads
                ))
            }
            "/new" => {
                ensure!(
                    !active.is_some_and(|a| self.same_state_key(&a.key, &j.key)),
                    "有任务正在执行，请先 /stop"
                );
                ensure!(
                    !self
                        .store
                        .jobs("queued")?
                        .iter()
                        .any(|q| self.same_state_key(&q.key, &j.key) && !is_command(q)),
                    "有任务排队，请先 /stop"
                );
                self.store
                    .reset_agent_session(&skey, self.selected_agent(&skey)?.id())?;
                Ok("下条消息将创建新会话，旧会话仍保存在对应 Agent。".into())
            }
            "/stop" => {
                if let Ok(scope) = models::scope(&j.key) {
                    self.store.stop_posture_watch(&scope)?;
                    crate::posture::clear_frames(&self.cfg, &j.key)?;
                }
                if let Some(sid) = sid {
                    self.agents.abort(&sid).await?;
                }
                for q in self.store.jobs("queued")? {
                    if self.same_state_key(&q.key, &j.key)
                        && (!is_command(&q)
                            || camera::is_capture(&q.text)
                            || crate::files::is_send(&q.text)
                            || speech::is_command(&q.text))
                    {
                        self.store.finish(&q.id, "任务已由 /stop 取消。")?;
                    }
                }
                Ok("已请求停止当前会话任务和语音，并取消排队任务。".into())
            }
            "/approve" | "/deny" | "/answer" => {
                let sid = sid.context("尚无会话")?;
                let (id, answer) = args.split_once(char::is_whitespace).unwrap_or((args, ""));
                ensure!(
                    !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'),
                    "请提供有效请求 ID"
                );
                let permissions = if self.selected_agent(&j.key)? == Kind::OpenCode {
                    self.agents
                        .get(&format!("/api/session/{sid}/permission"))
                        .await?
                } else {
                    json!([])
                };
                let questions = self.agents.forms(&sid).await?;
                let owns = |v: &Value| {
                    v.as_array()
                        .is_some_and(|a| a.iter().any(|r| r["id"] == id && r["sessionID"] == sid))
                };
                if owns(&permissions) {
                    ensure!(cmd != "/answer", "权限请求请用 /approve 或 /deny");
                    self.agents
                        .post(
                            &format!("/api/session/{sid}/permission/{id}/reply"),
                            json!({"decision":if cmd=="/approve"{"once"}else{"reject"}}),
                        )
                        .await?;
                } else if owns(&questions) {
                    ensure!(cmd != "/approve", "提问请用 /answer 或 /deny");
                    if cmd == "/deny" {
                        self.agents.answer_form(&sid, id, None).await?;
                    } else {
                        let form = questions
                            .as_array()
                            .and_then(|forms| forms.iter().find(|f| f["id"] == id))
                            .context("表单已失效")?;
                        let answers = crate::opencode::form_answers(
                            form,
                            serde_json::from_str(answer.trim()).context("请输入 JSON 答案")?,
                        )?;
                        self.agents.answer_form(&sid, id, Some(answers)).await?;
                    }
                } else {
                    anyhow::bail!("请求不存在、已处理，或不属于当前用户和会话")
                }
                Ok("已提交。".into())
            }
            _ => Ok(HELP.into()),
        }
    }
    async fn handle_command(&self, j: &Job, active: Option<&Job>) -> Result<()> {
        // Card callbacks reuse a card message, rather than a new user command.
        if !j.id.starts_with("card:") && !j.id.starts_with("reply-action:") {
            self.start_processing(j).await;
        }
        let mut words = j.text.split_whitespace();
        let cmd = words.next().unwrap_or("");
        let args = j.text[cmd.len()..].trim_start();
        let torrent_preview_index = if !crate::wechat::is_wechat(j) && !crate::voice::is_job(j) {
            if matches!(cmd, "/search" | "/torrents" | "/torrent" | "/download") {
                crate::torrent_search::parse_preview_arg(args)
            } else {
                None
            }
        } else {
            None
        };
        let torrent_search_query = if torrent_preview_index.is_none()
            && !crate::wechat::is_wechat(j)
            && !crate::voice::is_job(j)
        {
            if matches!(cmd, "/search" | "/torrents" | "/torrent") {
                let q = args.trim();
                (!q.is_empty() && !matches!(q, "help" | "-h" | "--help")).then_some(q)
            } else if cmd == "/download" {
                args.trim().strip_prefix("search").and_then(|rest| {
                    if rest.is_empty() || rest.starts_with(char::is_whitespace) {
                        let q = rest.trim();
                        (!q.is_empty() && !matches!(q, "help" | "-h" | "--help")).then_some(q)
                    } else {
                        None
                    }
                })
            } else {
                None
            }
        } else {
            None
        };
        if let Some(preview_idx) = torrent_preview_index {
            let skey = self.state_key(&j.key)?;
            let hit = crate::torrent_search::resolve_cached_index(&skey, preview_idx)?;
            let detail = crate::torrent_search::fetch_detail(&self.cfg, &hit).await?;
            let (img_keys, is_cover_fallback) = self.upload_torrent_preview_images(&detail).await;
            let token = uuid::Uuid::new_v4().simple().to_string();
            let single_spec = crate::torrent_search::TorrentSearchCardSpec {
                query: detail.title.clone(),
                total: 1,
                hits: vec![hit],
                started: std::collections::HashMap::new(),
                notice: String::new(),
                sources: Vec::new(),
            };
            let output = crate::torrent_search::feishu_preview_output(
                &token,
                &detail,
                1,
                &img_keys,
                is_cover_fallback,
            );
            self.store.save_reply_card(
                &token,
                &j.key,
                &json!({"torrent_search": true, "data": single_spec}),
            )?;
            self.store
                .finish_output(&j.id, "rich_reply", &serde_json::to_value(output)?)?;
        } else if let Some(query) = torrent_search_query {
            let skey = self.state_key(&j.key)?;
            let spec = crate::torrent_search::search_for_card(&self.cfg, &skey, query).await?;
            if spec.hits.is_empty() {
                self.store.finish(
                    &j.id,
                    &crate::torrent_search::format_results_for_spec(&spec),
                )?;
            } else {
                let token = uuid::Uuid::new_v4().simple().to_string();
                let output = crate::torrent_search::feishu_search_output(&token, &spec);
                self.store.save_reply_card(
                    &token,
                    &j.key,
                    &json!({"torrent_search": true, "data": spec}),
                )?;
                self.store
                    .finish_output(&j.id, "rich_reply", &serde_json::to_value(output)?)?;
            }
        } else if cmd == "/_dl_search" {
            ensure!(
                j.id.starts_with("card:torrent-search:"),
                "请使用种子搜索卡片中的按钮"
            );
            let token = words.next().context("搜索卡片缺少标识")?;
            let op = words.next().context("缺少操作类型")?;
            let Some(card) = self.store.reply_card(token, "")? else {
                return self.store.status(&j.id, "done");
            };
            ensure!(
                card.origin_key == j.key && card.message_id == j.message_id,
                "搜索卡片不属于当前聊天"
            );
            let updated = if op == "panel" {
                crate::download::feishu_panel_card(&self.cfg, token, "tasks", "", None).await?
            } else if op == "back" {
                let spec: crate::torrent_search::TorrentSearchCardSpec =
                    serde_json::from_value(card.spec["data"].clone())
                        .context("搜索卡片数据已失效")?;
                crate::torrent_search::render_feishu_card(token, &spec)
            } else if op == "preview" {
                let index: usize = words
                    .next()
                    .context("缺少预览序号")?
                    .parse()
                    .context("预览序号无效")?;
                let mut spec: crate::torrent_search::TorrentSearchCardSpec =
                    serde_json::from_value(card.spec["data"].clone())
                        .context("搜索卡片数据已失效")?;
                ensure!((1..=spec.hits.len()).contains(&index), "预览序号超出范围");
                let hit = spec.hits[index - 1].clone();
                let started_id = spec.started.get(&index.to_string()).cloned();
                match crate::torrent_search::fetch_detail(&self.cfg, &hit).await {
                    Ok(detail) => {
                        let (img_keys, is_cover_fallback) =
                            self.upload_torrent_preview_images(&detail).await;
                        crate::torrent_search::render_feishu_preview_card(
                            token,
                            &detail,
                            index,
                            started_id.as_deref(),
                            &img_keys,
                            is_cover_fallback,
                            true,
                            "",
                        )
                    }
                    Err(e) => {
                        spec.notice = format!("❌ 获取画质截图失败：{e}");
                        self.store.update_reply_card_spec(
                            token,
                            &json!({"torrent_search": true, "data": &spec}),
                        )?;
                        crate::torrent_search::render_feishu_card(token, &spec)
                    }
                }
            } else {
                ensure!(op == "download", "不支持的搜索卡片操作");
                let index: usize = words
                    .next()
                    .context("缺少下载序号")?
                    .parse()
                    .context("下载序号无效")?;
                let mut spec: crate::torrent_search::TorrentSearchCardSpec =
                    serde_json::from_value(card.spec["data"].clone())
                        .context("搜索卡片数据已失效")?;
                ensure!((1..=spec.hits.len()).contains(&index), "下载序号超出范围");
                let idx_key = index.to_string();
                if let Some(existing_id) = spec.started.get(&idx_key) {
                    spec.notice = format!("第 {index} 项已在下载中（任务 ID：{existing_id}）");
                } else {
                    let hit = spec.hits[index - 1].clone();
                    let skey = self.state_key(&j.key)?;
                    let sub_dir = crate::download::infer_sub_dir_from_search_hit(&hit);
                    let notify = self.download_notify_route(j);
                    match crate::download::submit_direct_download(
                        &self.cfg,
                        &skey,
                        &hit.magnet,
                        sub_dir,
                        notify,
                    )
                    .await
                    {
                        Ok(task) if task.status == crate::download::TaskStatus::Failed => {
                            let err = task.error.as_deref().unwrap_or("未知错误");
                            spec.notice = format!("❌ 提交下载失败：{err}");
                        }
                        Ok(task) => {
                            spec.started.insert(idx_key, task.id.clone());
                            spec.notice = if task.status == crate::download::TaskStatus::Completed {
                                format!("✅ 已下载完成：{}（任务 ID：{}）", hit.title, task.id)
                            } else {
                                format!(
                                    "✅ 已开始后台下载：{}（任务 ID：{}，完成后自动通知）",
                                    hit.title, task.id
                                )
                            };
                        }
                        Err(e) => {
                            spec.notice = format!("❌ 提交下载失败：{e}");
                        }
                    }
                    self.store.update_reply_card_spec(
                        token,
                        &json!({"torrent_search": true, "data": &spec}),
                    )?;
                }
                crate::torrent_search::render_feishu_card(token, &spec)
            };
            self.store
                .finish_output(&j.id, "download_panel_update", &updated)?;
        } else if cmd == "/_reply_dl" {
            ensure!(
                j.id.starts_with("card:reply-download:"),
                "请使用卡片中的下载按钮"
            );
            let token = words.next().context("卡片缺少标识")?;
            let action_id = words.next().context("缺少下载按钮标识")?;
            let Some(card) = self.store.reply_card(token, "")? else {
                return self.store.status(&j.id, "done");
            };
            ensure!(
                card.origin_key == j.key && card.message_id == j.message_id,
                "下载卡片不属于当前聊天"
            );
            let reply_spec: crate::reply::Reply =
                serde_json::from_value(card.spec["reply"].clone()).context("下载卡片数据已失效")?;
            let mut started: std::collections::HashMap<String, String> =
                serde_json::from_value(card.spec["started"].clone()).unwrap_or_default();
            let target = reply_spec
                .all_actions()
                .into_iter()
                .find(|a| a.id == action_id && !a.download.is_empty())
                .cloned()
                .context("未找到对应的下载操作")?;
            let notice = if let Some(existing_id) = started.get(action_id) {
                format!("「{}」已在下载中（任务 ID：{existing_id}）", target.label)
            } else {
                let skey = self.state_key(&j.key)?;
                let sub_dir = (!target.sub_dir.is_empty()).then_some(target.sub_dir.as_str());
                let notify = self.download_notify_route(j);
                match crate::download::submit_direct_download(
                    &self.cfg,
                    &skey,
                    &target.download,
                    sub_dir,
                    notify,
                )
                .await
                {
                    Ok(task) if task.status == crate::download::TaskStatus::Failed => {
                        let err = task.error.as_deref().unwrap_or("未知错误");
                        format!("❌ 提交下载失败：{err}")
                    }
                    Ok(task) => {
                        started.insert(action_id.to_owned(), task.id.clone());
                        if task.status == crate::download::TaskStatus::Completed {
                            format!(
                                "✅ 已下载完成：{}（任务 ID：{}）",
                                task.display_title(),
                                task.id
                            )
                        } else {
                            format!(
                                "✅ 已开始后台下载：{}（任务 ID：{}，完成后自动通知）",
                                task.display_title(),
                                task.id
                            )
                        }
                    }
                    Err(e) => format!("❌ 提交下载失败：{e}"),
                }
            };
            self.store.update_reply_card_spec(
                token,
                &json!({
                    "reply_download": true,
                    "reply": &reply_spec,
                    "started": &started,
                    "notice": &notice
                }),
            )?;
            let updated = crate::reply::render_reply_download_update(
                &reply_spec,
                &self.store,
                &j.key,
                token,
                &started,
                &notice,
            )?;
            self.store
                .finish_output(&j.id, "download_panel_update", &updated)?;
        } else if cmd == "/ha" && args.split_whitespace().next() == Some("devices") {
            let query = args["devices".len()..].trim();
            let value =
                crate::home_assistant::hardware(self.cfg.home_assistant.as_ref(), query).await?;
            let inventory = commands::ha_devices(&value)?;
            let token = uuid::Uuid::new_v4().simple().to_string();
            let output = inventory.render(&self.store, &j.key, &token, 1)?;
            if output.packets[0].token == token {
                self.store
                    .save_reply_card(&token, &j.key, &json!({"ha_inventory":inventory}))?;
            }
            self.store
                .finish_output(&j.id, "rich_reply", &serde_json::to_value(output)?)?;
        } else if cmd == "/_ha_page" {
            ensure!(
                j.id.starts_with("card:ha-inventory:"),
                "请使用设备表格中的翻页按钮"
            );
            let token = words.next().context("设备卡片缺少标识")?;
            let page = words.next().context("缺少页码")?.parse()?;
            let Some(card) = self.store.reply_card(token, "")? else {
                return self.store.status(&j.id, "done");
            };
            ensure!(
                card.origin_key == j.key && card.message_id == j.message_id,
                "设备卡片不属于当前聊天"
            );
            let inventory: commands::HaInventory =
                serde_json::from_value(card.spec["ha_inventory"].clone())?;
            let output = inventory.render(&self.store, &j.key, token, page)?;
            self.store
                .finish_output(&j.id, "ha_page_update", &output.packets[0].content)?;
        } else if cmd == "/download"
            && !crate::wechat::is_wechat(j)
            && !crate::voice::is_job(j)
            && matches!(args.trim(), "list" | "ls" | "status" | "ps")
        {
            let token = uuid::Uuid::new_v4().simple().to_string();
            let output = crate::download::feishu_panel_output(&self.cfg, &token).await?;
            self.store
                .save_reply_card(&token, &j.key, &json!({"download_panel": true}))?;
            self.store
                .finish_output(&j.id, "rich_reply", &serde_json::to_value(output)?)?;
        } else if cmd == "/_dl_panel" {
            ensure!(
                j.id.starts_with("card:download-panel:"),
                "请使用下载中心卡片中的按钮"
            );
            let token = words.next().context("下载卡片缺少标识")?;
            let op = words.next().context("缺少操作类型")?;
            let rest = j.text.splitn(4, ' ').nth(3).unwrap_or("").trim();
            let Some(card) = self.store.reply_card(token, "")? else {
                return self.store.status(&j.id, "done");
            };
            ensure!(
                card.origin_key == j.key && card.message_id == j.message_id,
                "下载卡片不属于当前聊天"
            );
            let updated = crate::download::feishu_panel_action(&self.cfg, token, op, rest).await?;
            self.store
                .finish_output(&j.id, "download_panel_update", &updated)?;
        } else if cmd == "/_reply_cancel" {
            ensure!(j.id.starts_with("reply-action:"), "请使用卡片取消按钮");
            if let Err(e) = crate::reply::acknowledge(self, j).await {
                tracing::warn!(error=%e,"更新取消卡片失败");
            }
            self.store.status(&j.id, "done")?;
        } else if matches!(cmd, "/model" | "/models" | "/agent") && crate::wechat::is_wechat(j) {
            self.store.finish(
                &j.id,
                &format!(
                    "微信暂不支持切换卡片。当前 Agent：{}，模型：{}。需要切换请在飞书输入 /model。",
                    self.selected_agent(&j.key)?.name(),
                    self.selected_model(&j.key)?
                ),
            )?;
        } else if matches!(cmd, "/model" | "/models" | "/agent") {
            let token = uuid::Uuid::new_v4().simple().to_string();
            let available = self.runtime_choices().await;
            let current = self.selected_choice(&j.key)?;
            let card = models::runtime_picker(&available, &current, &token, false);
            self.store.register_runtime_card(&token, &j.key, &card)?;
            self.store
                .finish_output(&j.id, "model_card", &json!({"token":token,"card":card}))?;
        } else if cmd == "/_agent-select" {
            ensure!(j.id.starts_with("card:"), "请在 Agent 卡片中选择");
            let token = words.next().context("卡片标识缺失")?;
            let selected = Kind::parse(words.next().context("请选择 Agent")?)?;
            let card = self
                .store
                .agent_card(token)?
                .context("卡片已过期，请重新输入 /model")?;
            ensure!(
                card.origin_key == j.key && card.message_id == j.message_id,
                "卡片不属于当前会话"
            );
            let scope = models::scope(&j.key)?;
            ensure!(
                !active
                    .is_some_and(|a| models::scope(&a.key).ok().as_deref() == Some(scope.as_str())),
                "本聊天有任务正在执行，请先 /stop，再切换 Agent"
            );
            // Switching is allowed before installation/login, so the card always exposes
            // all five choices. Execution reports concrete setup failures lazily.
            let updated = crate::agent::picker(selected, token, true);
            self.store
                .switch_agent_and_finish(&j.id, &scope, selected.id(), &updated)?;
        } else if cmd == "/_form" {
            self.handle_form(j).await?;
        } else if cmd == "/_runtime-select" {
            ensure!(j.id.starts_with("card:"), "请在 /model 卡片中选择");
            let token = words.next().context("卡片标识缺失")?;
            let value = words.next().context("请选择 Agent 和模型")?;
            let (agent, model) = models::parse_choice(value)?;
            let card = self
                .store
                .model_card(token)?
                .context("卡片已过期，请重新输入 /model")?;
            ensure!(
                card.origin_key == j.key && card.message_id == j.message_id,
                "卡片不属于当前会话"
            );
            let mut snapshot = self.store.runtime_card(token)?;
            let selector = &snapshot["body"]["elements"][1];
            ensure!(
                selector["behaviors"][0]["value"]["action"] == "select_runtime"
                    && selector["options"]
                        .as_array()
                        .is_some_and(|opts| opts.iter().any(|o| o["value"] == value)),
                "请选择卡片中提供的 Agent 和模型"
            );
            let scope = models::scope(&j.key)?;
            ensure!(
                !active
                    .is_some_and(|a| models::scope(&a.key).ok().as_deref() == Some(scope.as_str())),
                "本聊天有任务正在执行，请先 /stop，再切换 Agent 和模型"
            );
            self.validate_choice(agent, model).await?;
            snapshot["header"]["template"] = json!("green");
            let updated = models::refresh_selection(&snapshot, value)?;
            self.store
                .switch_runtime_and_finish(&j.id, &scope, agent, model, &updated)?;
        } else if cmd == "/_model-select" {
            ensure!(
                self.selected_agent(&j.key)? == Kind::OpenCode,
                "当前 Agent 已切换，请用 /model 选择 Agent 和模型"
            );
            ensure!(j.id.starts_with("card:"), "请在模型选择卡片中点选模型");
            let token = words.next().context("卡片标识缺失")?;
            let selected = words.next().context("请选择模型")?;
            let card = self
                .store
                .model_card(token)?
                .context("卡片已过期，请重新打开模型选择")?;
            ensure!(
                card.origin_key == j.key && card.message_id == j.message_id,
                "卡片不属于当前会话"
            );
            let available = models::free_models(&self.agents.catalog().await?);
            ensure!(
                available.iter().any(|m| m.id == selected),
                "此模型已下线或不再免费，请重新打开模型选择"
            );
            let updated = models::picker(&available, selected, token, true);
            self.store.switch_model_and_finish(
                &j.id,
                &models::scope(&j.key)?,
                selected,
                &updated,
            )?;
        } else {
            let text = self.command(j, active).await?;
            self.store.finish(&j.id, &text)?;
        }
        Ok(())
    }
    async fn handle_form(&self, j: &Job) -> Result<()> {
        ensure!(j.id.starts_with("card:"), "请使用提问卡片操作");
        let payload: Value =
            serde_json::from_str(j.text.strip_prefix("/_form ").context("卡片操作缺失")?)?;
        let token = payload["token"].as_str().context("卡片标识缺失")?;
        let saved = self.store.form_card(token)?.context("卡片已失效")?;
        ensure!(
            saved.origin_key == j.key && saved.message_id == j.message_id,
            "卡片不属于当前会话"
        );
        let mut state = saved.state;
        if payload["revision"] != state["revision"] || state["done"] == true {
            self.store.status(&j.id, "done")?;
            return Ok(());
        }
        let sid = &saved.session;
        ensure!(
            self.session(&j.key)?.as_deref() == Some(sid),
            "会话已切换，旧提问已失效"
        );
        let id = state["form"]["id"]
            .as_str()
            .context("提问 ID 缺失")?
            .to_owned();
        let pending = self.agents.forms(sid).await?;
        let owned = pending
            .as_array()
            .context("提问列表无效")?
            .iter()
            .any(|f| f["id"] == id && f["sessionID"] == *sid);
        let mut message = None;
        let mut error = None;
        if !owned {
            message = Some("此提问已处理或失效。".to_owned());
        } else {
            let index = state["index"].as_u64().context("进度缺失")? as usize;
            match payload["operation"].as_str() {
                Some("cancel") => {
                    self.agents.answer_form(sid, &id, None).await?;
                    message = Some("已取消提问。".into());
                }
                Some("restart") => {
                    state["answers"] = json!({});
                    state["index"] = json!(
                        forms::next(&state["form"], &state["answers"], 0)
                            .unwrap_or(state["form"]["fields"].as_array().map_or(0, Vec::len))
                    );
                }
                Some("external_next") => {
                    ensure!(
                        state["form"]["fields"][index]["type"] == "external",
                        "此项不是外部操作"
                    );
                    state["index"] = json!(
                        forms::next(&state["form"], &state["answers"], index + 1)
                            .unwrap_or(state["form"]["fields"].as_array().map_or(0, Vec::len))
                    );
                }
                Some("next" | "skip") => {
                    let field = state["form"]["fields"]
                        .get(index)
                        .context("字段已失效")?
                        .clone();
                    let answer = if payload["operation"] == "skip" {
                        ensure!(field["required"] != true, "此项必填");
                        Ok(None)
                    } else {
                        forms::answer(&field, &payload["input"]).map(Some)
                    };
                    match answer {
                        Ok(value) => {
                            if let Some(value) = value {
                                let key = field["key"].as_str().context("字段标识缺失")?;
                                state["answers"][key] = value;
                            }
                            state["index"] = json!(
                                forms::next(&state["form"], &state["answers"], index + 1)
                                    .unwrap_or(
                                        state["form"]["fields"].as_array().map_or(0, Vec::len)
                                    )
                            );
                        }
                        Err(e) => error = Some(e.to_string()),
                    }
                }
                Some("submit") => {
                    ensure!(
                        index
                            >= state["form"]["fields"]
                                .as_array()
                                .context("字段缺失")?
                                .len(),
                        "请先完成填写"
                    );
                    // OpenCode is authoritative for pattern/format and other server constraints.
                    match self
                        .agents
                        .answer_form(sid, &id, Some(state["answers"].clone()))
                        .await
                    {
                        Ok(_) => message = Some("答案已提交，正在继续任务。".into()),
                        Err(e) => error = Some(format!("提交未成功：{e}。可重新填写后再提交。")),
                    }
                }
                _ => anyhow::bail!("未知卡片操作"),
            }
        }
        state["revision"] = json!(state["revision"].as_u64().unwrap_or(0) + 1);
        let card = if let Some(text) = message {
            state["done"] = json!(true);
            forms::status("提问处理结果", &text)
        } else {
            forms::card(&state, token, error.as_deref())?
        };
        state["card"] = card;
        self.store.finish_form_card(&j.id, token, &state)?;
        Ok(())
    }
    async fn close_resolved_forms(&self) -> Result<()> {
        for token in self.store.open_form_tokens()? {
            let Some(saved) = self.store.form_card(&token)? else {
                continue;
            };
            if saved.message_id.is_empty() {
                continue;
            }
            let same_session =
                self.session(&saved.origin_key)?.as_deref() == Some(saved.session.as_str());
            let pending = if same_session {
                self.agents.forms(&saved.session).await?
            } else {
                json!([])
            };
            if pending
                .as_array()
                .context("提问列表无效")?
                .iter()
                .any(|f| f["id"] == saved.state["form"]["id"] && f["sessionID"] == saved.session)
            {
                continue;
            }
            let card = forms::status("提问已结束", "此提问已处理、取消或随任务结束而失效。");
            self.feishu.update_card(&saved.message_id, &card).await?;
            let mut state = saved.state;
            state["done"] = json!(true);
            state["card"] = card;
            self.store
                .save_form_card(&token, &saved.origin_key, &saved.session, &state)?;
        }
        Ok(())
    }
    async fn notify_pending(&self, j: &Job, seen: &mut HashSet<String>) -> Result<()> {
        let Some(sid) = self.session(&j.key)? else {
            return Ok(());
        };
        self.agents.approve_pending(&sid).await?;
        if crate::wechat::is_wechat(j) {
            return Ok(());
        }
        let list = self.agents.forms(&sid).await?;
        for p in list.as_array().context("OpenCode 待处理提问格式不兼容")? {
            if p["sessionID"] != sid {
                continue;
            }
            let id = p["id"].as_str().context("待处理提问缺少 ID")?;
            if seen.contains(id) {
                continue;
            }
            ensure!(
                !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'),
                "表单 ID 无效"
            );
            let token = uuid::Uuid::new_v5(
                &uuid::Uuid::NAMESPACE_OID,
                format!("form:{}:{sid}:{id}", j.key).as_bytes(),
            )
            .to_string();
            let saved = self.store.form_card(&token)?;
            if saved.as_ref().is_some_and(|c| !c.message_id.is_empty()) {
                seen.insert(id.into());
                continue;
            }
            let state=saved.map(|c|c.state).unwrap_or_else(||json!({"form":p,"answers":{},"index":forms::next(p,&json!({}),0).unwrap_or(p["fields"].as_array().map_or(0,Vec::len)),"revision":0}));
            self.store.save_form_card(&token, &j.key, &sid, &state)?;
            let card = forms::card(&state, &token, None)?;
            let message = self
                .feishu
                .reply_card(&destination(j)?, &card, &token, false)
                .await?;
            self.store.attach_form_card(&token, &message)?;
            seen.insert(id.into());
            return Ok(());
        }
        Ok(())
    }
    async fn prepare_posture_report(&self, j: &Job) -> Result<()> {
        let mut payload = serde_json::from_str::<Value>(&j.result)
            .ok()
            .filter(|p| p["note"].is_string())
            .unwrap_or_else(|| json!({"note":j.result}));
        if !payload["assets"].is_array() {
            let frozen = if let Some(path) = payload["snapshot"].as_str() {
                Some((
                    std::path::PathBuf::from(path),
                    payload["captured_at"].as_u64().unwrap_or(0),
                ))
            } else {
                crate::posture::freeze_report_frame(&self.cfg, &j.key, &j.id)?
            };
            payload["assets"] = json!([]);
            if let Some((path, at)) = frozen {
                payload["assets"].as_array_mut().unwrap().push(json!({"kind":"posture","path":path,"label":format!("最近一次坐姿检测图（含关键点和连线，{}）",capture_time(at))}));
            } else {
                payload["note"] = json!(format!(
                    "{}\n本批未取得近 10 分钟内的坐姿检测图。",
                    payload["note"].as_str().unwrap_or("")
                ));
            }
            self.store
                .finish_output(&j.id, "posture_report", &payload)?;
        }
        let capture_id = payload["capture_id"].as_str().unwrap_or(&j.id).to_owned();
        if payload["tablet_done"] != true {
            let can_capture = payload["capture_tablet"] != false && self.store.homework_active();
            let attempted = match &self.tablet {
                Some(tablet) if can_capture => tablet.report_capture(&capture_id).map(Some),
                Some(tablet) => tablet.existing_report_capture(&capture_id),
                None => Ok(None),
            };
            let capture = attempted
                .unwrap_or_else(|e| {
                    Some(json!({"status":"failed","error":format!("平板采集失败：{e}")}))
                })
                .unwrap_or_else(
                    || json!({"status":"failed","error":"本段作业期间未取得平板照片和截屏"}),
                );
            if capture["status"] == "pending" {
                return Ok(());
            }
            let mut note = payload["note"].as_str().unwrap_or("").to_owned();
            if capture["status"] == "ready" {
                let cloud = capture["source"] == "cloud";
                let kind = if cloud { "tablet-cloud" } else { "tablet" };
                let images = capture["images"].as_array().context("平板汇总图片缺失")?;
                for image in images {
                    let label = match image["name"].as_str() {
                        Some("image") => "平板照片",
                        Some("screenshot") => "平板当前屏幕截图",
                        _ => continue,
                    };
                    let at = capture_time(
                        image["captured_at"]
                            .as_u64()
                            .or_else(|| capture["captured_at"].as_u64())
                            .unwrap_or(0),
                    );
                    payload["assets"].as_array_mut().unwrap().push(json!({"kind":kind,"device":capture["device"],"path":image["path"],"label":format!("{label}（{at}）")}));
                }
                if let Some(error) = capture["photo_error"].as_str() {
                    note.push_str(&format!("\n平板照片未取得：{error}"));
                }
                if !images.iter().any(|image| image["name"] == "screenshot") {
                    note.push_str(&format!(
                        "\n平板屏幕截图未取得：{}",
                        capture["screenshot_error"]
                            .as_str()
                            .filter(|e| !e.is_empty())
                            .unwrap_or("平板未返回截图")
                    ));
                }
            } else {
                note.push_str(&format!(
                    "\n{}",
                    capture["error"]
                        .as_str()
                        .unwrap_or("平板照片和屏幕截图未取得")
                ));
            }
            payload["note"] = json!(note);
            payload["tablet_done"] = json!(true);
            self.store
                .finish_output(&j.id, "posture_report", &payload)?;
        }
        let wechat = crate::wechat::is_wechat(j);
        for i in 0..payload["assets"].as_array().unwrap().len() {
            if (wechat && payload["assets"][i]["wechat"].is_object())
                || (!wechat && payload["assets"][i]["image_key"].is_string())
            {
                continue;
            }
            let asset = &payload["assets"][i];
            let path =
                std::path::PathBuf::from(asset["path"].as_str().context("汇总图片路径缺失")?);
            if asset["kind"] == "posture" {
                let expected = crate::posture::report_frame_path(&self.cfg, &j.key, &j.id)?;
                ensure!(
                    path == expected || path == expected.with_extension("jpg"),
                    "坐姿汇总图片路径不匹配"
                );
            } else if asset["kind"] == "tablet-cloud" {
                self.tablet
                    .as_ref()
                    .context("平板网关未启用")?
                    .validate_cloud_report_image(&capture_id, &path)?;
            } else {
                self.tablet
                    .as_ref()
                    .context("平板网关未启用")?
                    .validate_report_image(
                        asset["device"].as_str().context("平板设备缺失")?,
                        &path,
                    )?;
            }
            if wechat {
                let uploaded = self
                    .wechat()?
                    .upload_media(&path, &destination(j)?, crate::wechat::MEDIA_IMAGE)
                    .await?;
                payload["assets"][i]["wechat"] = json!(uploaded);
            } else {
                let key = self.feishu.upload_camera_media(&path, false, 0).await?;
                payload["assets"][i]["image_key"] = json!(key);
            }
            self.store
                .finish_output(&j.id, "posture_report", &payload)?;
            // Keep the bridge heartbeat/control loop responsive between media uploads.
            return Ok(());
        }
        let note = payload["note"].as_str().context("汇总文字缺失")?;
        if wechat {
            let assets = payload["assets"].as_array().unwrap();
            if assets.is_empty() {
                self.store.finish(&j.id, note)?;
            } else {
                let mut packets = vec![crate::reply::Packet {
                    kind: "text".into(),
                    content: json!({"text": note}),
                    token: String::new(),
                }];
                for asset in assets {
                    let uploaded = asset
                        .get("wechat")
                        .filter(|v| v.is_object())
                        .context("微信汇总图片上传信息缺失")?;
                    packets.push(crate::reply::Packet {
                        kind: "image".into(),
                        content: json!({"wechat": uploaded}),
                        token: String::new(),
                    });
                }
                let out = crate::reply::Output {
                    packets,
                    fallback: note.into(),
                };
                self.store
                    .finish_output(&j.id, "rich_reply", &serde_json::to_value(out)?)?;
            }
        } else {
            let images: Vec<(String, String)> = payload["assets"]
                .as_array()
                .unwrap()
                .iter()
                .map(|asset| {
                    Ok((
                        asset["label"].as_str().context("图片说明缺失")?.into(),
                        asset["image_key"]
                            .as_str()
                            .context("图片上传标识缺失")?
                            .into(),
                    ))
                })
                .collect::<Result<_>>()?;
            if images.is_empty() {
                self.store.finish(&j.id, note)?;
            } else {
                self.store
                    .finish_output(&j.id, "camera_media", &report_message(note, &images))?;
            }
        }
        for asset in payload["assets"].as_array().unwrap() {
            if (asset["kind"] == "posture" || asset["kind"] == "tablet-cloud")
                && let Some(path) = asset["path"].as_str()
            {
                let _ = std::fs::remove_file(path);
            }
        }
        Ok(())
    }

    async fn deliver_rich_reply(&self, j: &Job) -> Result<()> {
        let mut out: crate::reply::Output = serde_json::from_str(&j.result)?;
        let Some(packet) = out.packets.get(j.sent) else {
            self.store.status(&j.id, "done")?;
            return Ok(());
        };
        let uuid = uuid::Uuid::new_v5(
            &uuid::Uuid::NAMESPACE_OID,
            format!("rich:{}:{}:{}", j.id, j.sent, packet.kind).as_bytes(),
        )
        .to_string();
        let result: Result<()> = async {
            match packet.kind.as_str() {
                "text" => {
                    self.feishu
                        .reply(
                            &destination(j)?,
                            packet.content["text"].as_str().context("回复文字缺失")?,
                            &uuid,
                            false,
                        )
                        .await?
                }
                "interactive" => {
                    let message = self
                        .feishu
                        .reply_card(&destination(j)?, &packet.content, &uuid, false)
                        .await?;
                    if !packet.token.is_empty() {
                        self.store.attach_reply_card(&packet.token, &message)?;
                    }
                }
                "post" | "image" | "media" | "file" => {
                    self.feishu
                        .reply_camera_media(
                            &destination(j)?,
                            &json!({"msg_type":packet.kind,"content":packet.content}),
                            &uuid,
                            false,
                        )
                        .await?
                }
                _ => anyhow::bail!("未知富消息类型"),
            }
            Ok(())
        }
        .await;
        if let Err(e) = result {
            // Only an explicit API rejection allows fallback. A network timeout may have sent the card.
            if packet.kind != "text" && e.downcast_ref::<crate::feishu::MessageRejected>().is_some()
            {
                if !packet.token.is_empty() {
                    self.store.delete_reply_card(&packet.token)?;
                }
                let text = if j.sent == 0 {
                    out.fallback.clone()
                } else {
                    "附件暂时无法显示。".into()
                };
                let packets = chunks(&text).into_iter().map(|text| crate::reply::Packet {
                    kind: "text".into(),
                    content: json!({"text":text}),
                    token: String::new(),
                });
                out.packets.splice(j.sent..j.sent + 1, packets);
                self.store
                    .finish_output(&j.id, "rich_reply", &serde_json::to_value(&out)?)?;
                tracing::warn!(error=%e,"飞书拒绝富消息，已降级为文字");
                return Ok(());
            }
            self.store.retry_delivery(&j.id)?;
            return Err(e);
        }
        self.store.sent(&j.id, j.sent + 1)?;
        Ok(())
    }

    async fn prepare_command_reply(&self, j: &Job) -> Result<bool> {
        let result = if j.result.trim().is_empty() {
            "已处理。"
        } else {
            &j.result
        };
        let fallback = if result.len() <= 6000 {
            result.to_owned()
        } else {
            let end = (5797..=5800)
                .rfind(|&i| result.is_char_boundary(i))
                .unwrap();
            format!(
                "{}\n\n结果较长，此处仅显示开头。可缩小查询范围后重试。",
                &result[..end]
            )
        };
        let output = commands::presentation(&j.text, result).and_then(|card| {
            match crate::reply::render(&card, &self.store, &j.key, "") {
                Ok(output) => Some(output),
                Err(error) => {
                    tracing::warn!(%error, "命令卡片无法显示，改用文字或附件");
                    None
                }
            }
        });
        let packet = if let Some(mut output) = output {
            output.fallback = fallback;
            self.store
                .finish_output(&j.id, "rich_reply", &serde_json::to_value(output)?)?;
            return Ok(true);
        } else if result.len() > 6000 {
            let name = format!("{}-完整结果.txt", commands::title(&j.text));
            match self.feishu.upload_command_result(&name, result).await {
                Ok(key) => crate::reply::Packet {
                    kind: "file".into(),
                    content: json!({"file_key":key}),
                    token: String::new(),
                },
                Err(error) => {
                    tracing::warn!(%error, "命令结果附件上传失败");
                    crate::reply::Packet {
                        kind: "text".into(),
                        content: json!({"text":fallback}),
                        token: String::new(),
                    }
                }
            }
        } else if result != j.result {
            crate::reply::Packet {
                kind: "text".into(),
                content: json!({"text":result}),
                token: String::new(),
            }
        } else {
            return Ok(false);
        };
        let output = crate::reply::Output {
            fallback,
            packets: vec![packet],
        };
        self.store
            .finish_output(&j.id, "rich_reply", &serde_json::to_value(output)?)?;
        Ok(true)
    }

    /// 微信投递：只有文字、图片、文件；飞书卡片类消息不应进入微信会话。
    async fn deliver_wechat(&self, j: &Job, kind: &str) -> Result<()> {
        if kind == "posture_report" {
            return self.prepare_posture_report(j).await;
        }
        let client = self.wechat()?;
        let to = destination(j)?;
        let token = self
            .store
            .wechat_context(&to)?
            .context("微信会话上下文缺失，请重新给机器人发一条消息")?;
        match kind {
            "text" => {
                let parts = split_text(&crate::wechat::plain_text(&j.result), 4000);
                if let Some(part) = parts.get(j.sent) {
                    client.send_text(&to, &token, part).await?;
                    self.store.sent(&j.id, j.sent + 1)?;
                } else {
                    self.store.status(&j.id, "done")?;
                }
            }
            "rich_reply" => self.deliver_wechat_rich(j, client, &to, &token).await?,
            "camera_media" | "file_attachment" => {
                self.deliver_wechat_media(j, client, &to, &token).await?
            }
            other => {
                tracing::warn!(kind=%other, job=%j.id, "微信不支持的消息类型，已跳过");
                self.store.status(&j.id, "done")?;
            }
        }
        Ok(())
    }
    async fn send_wechat_text_parts(
        client: &crate::wechat::Client,
        to: &str,
        token: &str,
        text: &str,
    ) -> Result<()> {
        let plain = crate::wechat::plain_text(text);
        for part in split_text(&plain, 4000) {
            client.send_text(to, token, &part).await?;
        }
        Ok(())
    }
    async fn deliver_wechat_rich(
        &self,
        j: &Job,
        client: &crate::wechat::Client,
        to: &str,
        token: &str,
    ) -> Result<()> {
        let out: crate::reply::Output = serde_json::from_str(&j.result)?;
        let Some(packet) = out.packets.get(j.sent) else {
            self.store.status(&j.id, "done")?;
            return Ok(());
        };
        match packet.kind.as_str() {
            "text" => {
                Self::send_wechat_text_parts(
                    client,
                    to,
                    token,
                    packet.content["text"].as_str().context("回复文字缺失")?,
                )
                .await?
            }
            "interactive" => {
                // 卡片在微信显示不了；首条用正文兜底，其余（翻页等）静默跳过。
                if j.sent == 0 && !out.fallback.trim().is_empty() {
                    Self::send_wechat_text_parts(client, to, token, &out.fallback).await?;
                }
            }
            "post" => {
                if let Some(uploaded) = packet.content.get("wechat") {
                    Self::send_wechat_uploaded(
                        client,
                        to,
                        token,
                        uploaded,
                        packet.content["file_name"].as_str().unwrap_or(""),
                    )
                    .await?;
                } else {
                    Self::send_wechat_text_parts(client, to, token, &post_text(&packet.content))
                        .await?;
                }
            }
            "image" | "file" => {
                if let Some(uploaded) = packet.content.get("wechat") {
                    Self::send_wechat_uploaded(
                        client,
                        to,
                        token,
                        uploaded,
                        packet.content["file_name"].as_str().unwrap_or(""),
                    )
                    .await?;
                } else {
                    client
                        .send_text(to, token, "附件暂时无法在微信显示。")
                        .await?;
                }
            }
            "media" => {
                client
                    .send_text(to, token, "视频暂时无法在微信显示。")
                    .await?
            }
            other => anyhow::bail!("未知富消息类型：{other}"),
        }
        self.store.sent(&j.id, j.sent + 1)?;
        Ok(())
    }
    async fn deliver_wechat_media(
        &self,
        j: &Job,
        client: &crate::wechat::Client,
        to: &str,
        token: &str,
    ) -> Result<()> {
        let payload: Value = serde_json::from_str(&j.result)?;
        let note = payload["note"].as_str().unwrap_or("").trim();
        if j.sent == 0 && !note.is_empty() {
            Self::send_wechat_text_parts(client, to, token, note).await?;
            return self.store.sent(&j.id, 1);
        }
        let uploaded = payload.get("wechat").context("附件缺少微信上传信息")?;
        Self::send_wechat_uploaded(
            client,
            to,
            token,
            uploaded,
            payload["file_name"].as_str().unwrap_or(""),
        )
        .await?;
        self.store.status(&j.id, "done")
    }
    async fn send_wechat_uploaded(
        client: &crate::wechat::Client,
        to: &str,
        token: &str,
        uploaded: &Value,
        file_name: &str,
    ) -> Result<()> {
        let uploaded: crate::wechat::Uploaded = serde_json::from_value(uploaded.clone())?;
        if uploaded.media_type == crate::wechat::MEDIA_FILE {
            client.send_file(to, token, &uploaded, file_name).await
        } else {
            client.send_image(to, token, &uploaded).await
        }
    }
    /// 微信登录失效在微信里看不到，只能到飞书提醒。
    pub async fn notify_wechat_expired(&self) -> Result<()> {
        let chat = self
            .store
            .latest_feishu_chat(&self.cfg.allowed)?
            .context("没有可用的飞书私聊")?;
        self.feishu
            .reply(
                &chat,
                "微信登录已失效，机器人已停止接收微信消息。请在开发机运行 mr-li wechat-login 重新扫码，更新 .env 的 WECHAT_BOT_TOKEN / WECHAT_BASE_URL 后重启桥接。",
                &uuid::Uuid::new_v4().to_string(),
                false,
            )
            .await
    }

    async fn deliver(&self) -> Result<()> {
        // One durable result per tick; failed sends remain in the outbox for retry.
        if let Some(j) = self.store.jobs("replying")?.first() {
            let kind = self.store.output_kind(&j.id)?;
            if crate::wechat::is_wechat(j) {
                if let Err(e) = self.deliver_wechat(j, &kind).await {
                    if crate::wechat::is_expired(&e) {
                        tracing::error!(error=%e, "微信登录已失效，待发消息将在重新登录后重试");
                    }
                    self.store.retry_delivery(&j.id)?;
                    return Err(e);
                }
                return Ok(());
            }
            if kind == "rich_reply" {
                return self.deliver_rich_reply(j).await;
            }
            if kind == "ha_page_update" {
                if !self.store.newer_ha_page(j)? {
                    let card: Value = serde_json::from_str(&j.result)?;
                    if let Err(error) = self.feishu.update_card(&j.message_id, &card).await {
                        self.store.retry_delivery(&j.id)?;
                        return Err(error);
                    }
                }
                return self.store.status(&j.id, "done");
            }
            if kind == "download_panel_update" {
                let card: Value = serde_json::from_str(&j.result)?;
                if let Err(error) = self.feishu.update_card(&j.message_id, &card).await {
                    self.store.retry_delivery(&j.id)?;
                    return Err(error);
                }
                return self.store.status(&j.id, "done");
            }
            if kind == "posture_report" {
                if let Err(e) = self.prepare_posture_report(j).await {
                    self.store.retry_delivery(&j.id)?;
                    return Err(e);
                }
                return Ok(());
            }
            if kind == "camera_media" || kind == "file_attachment" {
                let mut payload: Value = serde_json::from_str(&j.result)?;
                if j.sent == 0 {
                    // Older queued posture results stored the photo and note separately.
                    if kind == "camera_media"
                        && payload["msg_type"] == "image"
                        && let Some(note) = payload["note"].as_str()
                        && let Some(key) = payload["content"]["image_key"].as_str()
                    {
                        payload = image_message(key, Some(note));
                    }
                    let uuid = uuid::Uuid::new_v5(
                        &uuid::Uuid::NAMESPACE_OID,
                        format!(
                            "result:{}:{}",
                            j.id,
                            if kind == "file_attachment" {
                                "file"
                            } else {
                                "camera"
                            }
                        )
                        .as_bytes(),
                    )
                    .to_string();
                    if let Err(e) = self
                        .feishu
                        .reply_camera_media(&destination(j)?, &payload, &uuid, false)
                        .await
                    {
                        if user_command(j)
                            && e.downcast_ref::<crate::feishu::MessageRejected>().is_some()
                        {
                            let note = payload
                                .pointer("/content/zh_cn/content")
                                .and_then(Value::as_array)
                                .into_iter()
                                .flatten()
                                .filter_map(|row| row.pointer("/0/text").and_then(Value::as_str))
                                .collect::<Vec<_>>()
                                .join("\n");
                            return self
                                .store
                                .finish(&j.id, &format!("飞书未能发送媒体结果。{note}"));
                        }
                        self.store.retry_delivery(&j.id)?;
                        return Err(e);
                    }
                    self.store.sent(&j.id, 1)?;
                }
                if j.sent == 1
                    && let Some(note) = payload["note"].as_str()
                {
                    let uuid = uuid::Uuid::new_v5(
                        &uuid::Uuid::NAMESPACE_OID,
                        format!("result:{}:posture-note", j.id).as_bytes(),
                    )
                    .to_string();
                    if let Err(e) = self
                        .feishu
                        .reply(&destination(j)?, note, &uuid, false)
                        .await
                    {
                        self.store.retry_delivery(&j.id)?;
                        return Err(e);
                    }
                    self.store.sent(&j.id, 2)?;
                }
                self.store.status(&j.id, "done")?;
                return Ok(());
            }
            if kind == "form_card_update" {
                let payload: Value = serde_json::from_str(&j.result)?;
                let card = self
                    .store
                    .form_card(payload["token"].as_str().context("卡片标识缺失")?)?
                    .context("卡片已失效")?
                    .state["card"]
                    .clone();
                if let Err(e) = self.feishu.update_card(&j.message_id, &card).await {
                    self.store.retry_delivery(&j.id)?;
                    return Err(e);
                }
                self.store.status(&j.id, "done")?;
                return Ok(());
            }
            if kind == "agent_card" || kind == "agent_card_update" {
                let mut payload: Value = serde_json::from_str(&j.result)?;
                let current = self.selected_agent(&j.key)?;
                let token = if kind == "agent_card" {
                    payload["token"].as_str()
                } else {
                    payload["body"]["elements"][1]["behaviors"][0]["value"]["token"].as_str()
                }
                .context("卡片标识缺失")?
                .to_owned();
                let card = crate::agent::picker(current, &token, kind == "agent_card_update");
                let result = if kind == "agent_card" {
                    payload["card"] = card;
                    let uuid = uuid::Uuid::new_v5(
                        &uuid::Uuid::NAMESPACE_OID,
                        format!("result:{}:agent-card", j.id).as_bytes(),
                    )
                    .to_string();
                    match self
                        .feishu
                        .reply_card(&destination(j)?, &payload["card"], &uuid, false)
                        .await
                    {
                        Ok(message) => self.store.attach_agent_card(&token, &message),
                        Err(e) => Err(e),
                    }
                } else {
                    self.feishu.update_card(&j.message_id, &card).await
                };
                if let Err(e) = result {
                    self.store.retry_delivery(&j.id)?;
                    return Err(e);
                }
                self.store.status(&j.id, "done")?;
                return Ok(());
            }
            if kind == "model_card" || kind == "model_card_update" {
                if j.sent > 0 {
                    return self.store.status(&j.id, "done");
                }
                let mut payload: Value = serde_json::from_str(&j.result)?;
                let card = if kind == "model_card" {
                    &payload["card"]
                } else {
                    &payload
                };
                let unified = card["body"]["elements"][1]["behaviors"][0]["value"]["action"]
                    == "select_runtime";
                let current = if unified {
                    self.selected_choice(&j.key)?
                } else {
                    self.selected_model(&j.key)?
                };
                if kind == "model_card" {
                    payload["card"] = models::refresh_selection(&payload["card"], &current)?;
                } else {
                    payload = models::refresh_selection(&payload, &current)?;
                }
                let uuid = uuid::Uuid::new_v5(
                    &uuid::Uuid::NAMESPACE_OID,
                    format!("result:{}:card", j.id).as_bytes(),
                )
                .to_string();
                let result = if kind == "model_card" {
                    match self
                        .feishu
                        .reply_card(&destination(j)?, &payload["card"], &uuid, false)
                        .await
                    {
                        Ok(message) => self.store.attach_model_card(
                            payload["token"].as_str().context("卡片标识缺失")?,
                            &message,
                        ),
                        Err(e) => Err(e),
                    }
                } else {
                    self.feishu.update_card(&j.message_id, &payload).await
                };
                if let Err(e) = result {
                    if kind == "model_card"
                        && user_command(j)
                        && e.downcast_ref::<crate::feishu::MessageRejected>().is_some()
                    {
                        return self
                            .store
                            .finish(&j.id, "飞书未能显示模型选择卡片。请稍后用 /model 重试。");
                    }
                    self.store.retry_delivery(&j.id)?;
                    return Err(e);
                }
                self.store.sent(&j.id, 1)?;
                self.store.status(&j.id, "done")?;
                return Ok(());
            }
            if kind == "text"
                && j.sent == 0
                && user_command(j)
                && self.prepare_command_reply(j).await?
            {
                return Ok(());
            }
            if let Some((i, part)) = chunks(&j.result).iter().enumerate().nth(j.sent) {
                let uuid = uuid::Uuid::new_v5(
                    &uuid::Uuid::NAMESPACE_OID,
                    format!("result:{}:{i}", j.id).as_bytes(),
                );
                if let Err(e) = self
                    .feishu
                    .reply(&destination(j)?, part, &uuid.to_string(), false)
                    .await
                {
                    self.store.retry_delivery(&j.id)?;
                    return Err(e);
                }
                self.store.sent(&j.id, i + 1)?;
                return Ok(());
            }
            self.store.status(&j.id, "done")?;
        }
        Ok(())
    }
    async fn finish_stopped_task(
        &self,
        key: &str,
        active: &mut Option<(Job, JoinHandle<Result<()>>)>,
    ) -> Result<()> {
        if active
            .as_ref()
            .is_some_and(|(job, _)| self.same_state_key(&job.key, key))
        {
            let (job, handle) = active.take().unwrap();
            // Called only after /stop has confirmed backend termination. Before a
            // session ID exists no model prompt has been sent; dropping creation
            // also drops its supervised process and cancels a pending login.
            handle.abort();
            let _ = handle.await;
            self.store.finish(&job.id, "任务已由 /stop 停止。")?;
        }
        Ok(())
    }
    pub async fn run(self: Arc<Self>) -> Result<()> {
        self.recover().await?;
        let mut active: Option<(Job, JoinHandle<Result<()>>)> = None;
        let mut camera_active: Option<(Job, JoinHandle<Result<()>>)> = None;
        let mut speech_active: Option<(Job, JoinHandle<Result<()>>)> = None;
        let mut file_active: Option<(Job, JoinHandle<Result<()>>)> = None;
        let mut seen = HashSet::new();
        let mut tick = tokio::time::interval(Duration::from_secs(2));
        let mut count = 0u64;
        loop {
            tick.tick().await;
            count += 1;
            std::fs::write(
                self.cfg.data_dir.join("heartbeat"),
                format!(
                    "{}",
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)?
                        .as_secs()
                ),
            )?;
            if active.as_ref().is_some_and(|(_, h)| h.is_finished()) {
                let (j, h) = active.take().unwrap();
                let result = h.await.context("任务执行器异常退出").and_then(|r| r);
                if let Err(e) = result {
                    // Keep the job running in SQLite. Recovery must confirm abort before any new task.
                    if e.downcast_ref::<crate::opencode::AbortUnconfirmed>()
                        .is_some()
                    {
                        return Err(e);
                    }
                    tracing::error!(error=%e,"任务失败");
                    self.store.finish_failure(
                        &j.id,
                        &format!("任务失败：{e}。可用 /status 查看会话。"),
                    )?;
                }
                seen.clear();
            }
            if let Some((job, _)) = &camera_active
                && job.id.starts_with("posture-sample:")
                && !self.store.posture_enabled(&job.key)?
            {
                let (j, h) = camera_active.take().unwrap();
                h.abort();
                let _ = h.await;
                self.store.status(&j.id, "done")?;
            }
            if camera_active.as_ref().is_some_and(|(_, h)| h.is_finished()) {
                let (j, h) = camera_active.take().unwrap();
                if let Err(e) = h.await.context("摄像头执行器异常退出").and_then(|r| r) {
                    tracing::warn!(error=%e, "摄像头任务失败");
                    if j.id.starts_with("posture-sample:") {
                        self.record_posture(
                            &j,
                            &format!("本次采样失败：{e}，无法判断坐姿。"),
                            crate::posture::Assessment::Unknown,
                        )
                        .await?;
                    } else {
                        self.store.finish(&j.id, &format!("摄像头操作失败：{e}"))?;
                    }
                }
            }
            if speech_active.as_ref().is_some_and(|(_, h)| h.is_finished()) {
                let (j, h) = speech_active.take().unwrap();
                if let Err(e) = h.await.context("语音执行器异常退出").and_then(|r| r) {
                    self.store.finish(&j.id, &format!("播报失败：{e}"))?;
                }
            }
            if file_active.as_ref().is_some_and(|(_, h)| h.is_finished()) {
                let (j, h) = file_active.take().unwrap();
                if let Err(e) = h.await.context("文件执行器异常退出").and_then(|r| r) {
                    self.store.finish(&j.id, &format!("文件发送失败：{e}"))?;
                }
            }
            self.store.queue_due_posture_reports()?;
            self.store.queue_due_posture()?;
            self.store.queue_due_reminder(crate::reminders::now())?;
            let queued = self.store.jobs("queued")?;
            if camera_active.is_none()
                && let Some(j) = queued.iter().find(|j| camera::is_capture(&j.text))
            {
                self.store.status(&j.id, "running")?;
                let b = self.clone();
                let job = j.clone();
                camera_active = Some((
                    j.clone(),
                    tokio::spawn(async move { b.capture_camera(&job).await }),
                ));
            }
            if speech_active.is_none()
                && let Some(j) = queued
                    .iter()
                    .find(|j| speech::text(&j.text).is_some() || crate::voice::is_question(j))
            {
                self.store.status(&j.id, "running")?;
                let b = self.clone();
                let job = j.clone();
                speech_active = Some((
                    j.clone(),
                    tokio::spawn(async move { b.speak_job(&job).await }),
                ));
            }
            if file_active.is_none()
                && let Some(j) = queued.iter().find(|j| crate::files::is_send(&j.text))
            {
                self.store.status(&j.id, "running")?;
                let b = self.clone();
                let job = j.clone();
                file_active = Some((
                    j.clone(),
                    tokio::spawn(async move { b.send_file(&job).await }),
                ));
            }
            // Commands stay responsive while the sole model task waits for an approval.
            for j in queued
                .iter()
                .filter(|j| {
                    is_command(j)
                        && !camera::is_capture(&j.text)
                        && speech::text(&j.text).is_none()
                        && !crate::voice::is_question(j)
                        && !crate::files::is_send(&j.text)
                })
                .take(1)
            {
                if j.text.trim() == "/stop"
                    && file_active.as_ref().is_some_and(|(f, _)| f.key == j.key)
                {
                    let (f, h) = file_active.take().unwrap();
                    h.abort();
                    let _ = h.await;
                    self.store.finish(&f.id, "文件上传已停止。")?;
                }
                if (speech::is_stop(&j.text) || j.text.trim() == "/stop")
                    && speech_active.as_ref().is_some_and(|(s, _)| s.key == j.key)
                {
                    let (s, h) = speech_active.take().unwrap();
                    h.abort();
                    let _ = h.await;
                    self.store.finish(&s.id, "语音播报已停止。")?;
                }
                if (j.text.trim() == "/posture stop" || j.text.trim() == "/stop")
                    && camera_active.as_ref().is_some_and(|(c, _)| {
                        c.id.starts_with("posture-sample:")
                            && models::scope(&c.key).ok() == models::scope(&j.key).ok()
                    })
                {
                    let (c, h) = camera_active.take().unwrap();
                    h.abort();
                    let _ = h.await;
                    self.store.status(&c.id, "done")?;
                }
                if j.text.split_whitespace().next() == Some("/stop")
                    && camera_active.as_ref().is_some_and(|(c, _)| c.key == j.key)
                {
                    let (c, h) = camera_active.take().unwrap();
                    h.abort();
                    let _ = h.await;
                    self.store.finish(&c.id, "摄像头任务已停止。")?;
                }
                self.store.status(&j.id, "running")?;
                match self
                    .handle_command(j, active.as_ref().map(|(j, _)| j))
                    .await
                {
                    Ok(()) if j.text.trim() == "/stop" => {
                        self.finish_stopped_task(&j.key, &mut active).await?
                    }
                    Ok(()) => {}
                    Err(e) => self.store.finish(&j.id, &format!("操作失败：{e}"))?,
                }
            }
            if active.is_none() {
                // Reload: /stop may have cancelled queued work in this tick.
                if let Some(j) = self
                    .store
                    .jobs("queued")?
                    .into_iter()
                    .find(|j| !is_command(j))
                {
                    self.store.status(&j.id, "running")?;
                    let b = self.clone();
                    let job = j.clone();
                    active = Some((j, tokio::spawn(async move { b.execute(&job).await })));
                }
            }
            if let Some((j, _)) = &active
                && let Err(e) = self.notify_pending(j, &mut seen).await
            {
                tracing::warn!(error=%e,"待处理请求同步失败");
            }
            if count.is_multiple_of(5)
                && let Err(e) = self.close_resolved_forms().await
            {
                tracing::warn!(error=%e,"提问卡片状态同步失败，将重试");
            }
            if let Err(e) = self.deliver().await {
                tracing::warn!(error=%e,"飞书结果暂未送达，将重试");
            }
            if let Err(e) = self.clear_completed_reactions().await {
                tracing::warn!(error=%e,"处理表情清理失败");
            }
            if count.is_multiple_of(1800) {
                self.store.prune()?;
            }
        }
    }
}
#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn file_upload_and_durable_native_delivery_survive_retry_and_restart()
    -> anyhow::Result<()> {
        attachment_delivery(false).await
    }
    #[tokio::test]
    async fn image_upload_and_durable_native_delivery_survive_retry_and_restart()
    -> anyhow::Result<()> {
        attachment_delivery(true).await
    }
    async fn attachment_delivery(image: bool) -> anyhow::Result<()> {
        use super::*;
        use axum::{Json, Router, extract::Multipart, routing::post};
        use std::sync::Mutex;
        let data: &'static [u8] = if image {
            b"\x89PNG\r\n\x1a\ntest image"
        } else {
            b"%PDF-1.4 test report"
        };
        let kind = if image { "image" } else { "file" };
        let name = if image {
            "图片 终稿.jpg"
        } else {
            "中文报告 终稿.pdf"
        };
        let uploads = Arc::new(Mutex::new(0));
        let sends = Arc::new(Mutex::new(Vec::<Value>::new()));
        let count = uploads.clone();
        let sent = sends.clone();
        let app = Router::new()
            .route(
                "/open-apis/auth/v3/tenant_access_token/internal",
                post(|| async {
                    Json(json!({"code":0,"tenant_access_token":"test-file-token","expire":7200}))
                }),
            )
            .route(
                if image { "/open-apis/im/v1/images" } else { "/open-apis/im/v1/files" },
                post(move |mut multipart: Multipart| {
                    let count = count.clone();
                    async move {
                        let mut fields = std::collections::HashMap::new();
                        while let Some(field) = multipart.next_field().await.unwrap() {
                            if field.name() == Some("image") {
                                assert_eq!(field.file_name(), Some(name));
                                assert_eq!(field.content_type(), Some("image/png"));
                            }
                            fields.insert(
                                field.name().unwrap().to_owned(),
                                field.bytes().await.unwrap().to_vec(),
                            );
                        }
                        if image {
                            assert_eq!(fields["image_type"], b"message");
                            assert_eq!(fields["image"], data);
                        } else {
                            assert_eq!(fields["file_type"], b"stream");
                            assert_eq!(fields["file_name"], name.as_bytes());
                            assert_eq!(fields["file"], data);
                        }
                        *count.lock().unwrap() += 1;
                        Json(json!({"code":0,"data":{"file_key":"file_report","image_key":"img_report"}}))
                    }
                }),
            )
            .route(
                "/open-apis/im/v1/messages",
                post(move |Json(body): Json<Value>| {
                    let sent = sent.clone();
                    async move {
                        assert_eq!(body["receive_id"], "oc_chat");
                        assert_eq!(body["msg_type"], kind);
                        assert_eq!(
                            serde_json::from_str::<Value>(body["content"].as_str().unwrap())
                                .unwrap(),
                            if image { json!({"image_key":"img_report"}) } else { json!({"file_key":"file_report"}) }
                        );
                        let mut sent = sent.lock().unwrap();
                        sent.push(body);
                        if sent.len() == 1 {
                            (
                                axum::http::StatusCode::SERVICE_UNAVAILABLE,
                                Json(json!({"code":1})),
                            )
                        } else {
                            (
                                axum::http::StatusCode::OK,
                                Json(json!({"code":0,"data":{"message_id":"om_file"}})),
                            )
                        }
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let dir =
            std::env::temp_dir().join(format!("mr-li-file-delivery-{}", uuid::Uuid::new_v4()));
        let mut cfg = Config::fixture();
        cfg.workspace = dir.join("workspace");
        cfg.data_dir = dir.join("data");
        cfg.feishu_base_url = format!("http://{address}");
        std::fs::create_dir_all(&cfg.workspace)?;
        std::fs::create_dir_all(&cfg.data_dir)?;
        std::fs::write(cfg.workspace.join("report.pdf"), data)?;
        let cfg = Arc::new(cfg);
        let db = cfg.data_dir.join("jobs.sqlite3");
        let store = Arc::new(Store::open(&db)?);
        let b = Bridge {
            cfg: cfg.clone(),
            store: store.clone(),
            agents: Arc::new(AgentHub::new(cfg.clone())?),
            feishu: Arc::new(Feishu::new(cfg.clone())?),
            tablet: None,
        };
        let j = Job {
            id: "builtin:file-test".into(),
            key: json!([cfg.workspace, "ou_owner", "oc_chat", "root"]).to_string(),
            message_id: "om_source".into(),
            text: if image {
                crate::files::image_command("report.pdf", Some(name))?
            } else {
                crate::files::command("report.pdf", Some(name))?
            },
            result: String::new(),
            sent: 0,
        };
        store.insert(&j)?;
        store.status(&j.id, "running")?;
        b.send_file(&j).await?;
        assert_eq!(*uploads.lock().unwrap(), 1);
        assert_eq!(
            std::fs::read_dir(cfg.data_dir.join("outgoing-files"))?.count(),
            0
        );
        assert!(
            commands::task(&store.command_task(&j.key, &j.id)?.unwrap())
                .contains("已上传，等待发送")
        );
        assert!(b.deliver().await.is_err());
        std::fs::remove_file(cfg.workspace.join("report.pdf"))?;
        drop(b);
        drop(store);
        let store = Arc::new(Store::open(&db)?);
        let b = Bridge {
            cfg: cfg.clone(),
            store: store.clone(),
            agents: Arc::new(AgentHub::new(cfg.clone())?),
            feishu: Arc::new(Feishu::new(cfg.clone())?),
            tablet: None,
        };
        b.recover().await?;
        tokio::time::sleep(Duration::from_secs(6)).await;
        b.deliver().await?;
        let done = store.command_task(&j.key, &j.id)?.unwrap();
        assert_eq!(done["status"], "done");
        assert!(commands::task(&done).contains("已发送"));
        assert_eq!(*uploads.lock().unwrap(), 1);
        assert_eq!(sends.lock().unwrap().len(), 2);
        {
            let packets = sends.lock().unwrap();
            assert_eq!(packets[0]["uuid"], packets[1]["uuid"]);
        }
        server.abort();
        drop(b);
        drop(store);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }
    #[tokio::test]
    async fn slash_replies_use_one_wire_message_for_each_presentation() -> Result<()> {
        use axum::{
            Json, Router,
            body::Bytes,
            extract::{Path as RoutePath, State},
            routing::{patch, post},
        };
        use std::sync::Mutex;
        type Delivered = Arc<Mutex<Vec<(String, String, Value)>>>;
        let delivered: Delivered = Default::default();
        let app = Router::new()
            .route(
                "/open-apis/auth/v3/tenant_access_token/internal",
                post(|| async {
                    Json(json!({"code":0,"tenant_access_token":"fake","expire":3600}))
                }),
            )
            .route(
                "/open-apis/im/v1/files",
                post(|body: Bytes| async move {
                    assert!(String::from_utf8_lossy(&body).contains("长结果结尾"));
                    Json(json!({"code":0,"data":{"file_key":"fake-file"}}))
                }),
            )
            .route(
                "/open-apis/im/v1/messages/{message}/reactions",
                post(|| async { Json(json!({"code":0,"data":{"reaction_id":"reaction"}})) }),
            )
            .route(
                "/open-apis/im/v1/messages/{message}/reply",
                post(
                    |RoutePath(message): RoutePath<String>,
                     State(delivered): State<Delivered>,
                     Json(body): Json<Value>| async move {
                        let kind = body["msg_type"].as_str().unwrap();
                        if message == "om_fallback" && kind == "interactive" {
                            return Json(json!({"code":230099}));
                        }
                        let content =
                            serde_json::from_str(body["content"].as_str().unwrap()).unwrap();
                        delivered
                            .lock()
                            .unwrap()
                            .push((message, kind.into(), content));
                        Json(json!({"code":0,"data":{"message_id":"om_reply"}}))
                    },
                ),
            )
            .route(
                "/open-apis/im/v1/messages/{message}",
                patch(
                    |RoutePath(message): RoutePath<String>,
                     State(delivered): State<Delivered>,
                     Json(body): Json<Value>| async move {
                        let content =
                            serde_json::from_str(body["content"].as_str().unwrap()).unwrap();
                        delivered
                            .lock()
                            .unwrap()
                            .push((message, "update".into(), content));
                        Json(json!({"code":0}))
                    },
                ),
            )
            .with_state(delivered.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let (ha, ha_server) = crate::home_assistant::tests::device_server().await;
        let mut cfg = Config::fixture();
        cfg.feishu_base_url = format!("http://{}", listener.local_addr()?);
        cfg.home_assistant = Some(ha);
        let cfg = Arc::new(cfg);
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let store = Arc::new(Store::open(std::path::Path::new(":memory:"))?);
        let bridge = Bridge {
            cfg: cfg.clone(),
            store: store.clone(),
            tablet: None,
            feishu: Arc::new(Feishu::new(cfg.clone())?),
            agents: Arc::new(AgentHub::new(cfg.clone())?),
        };
        let long = format!("{}长结果结尾", "结果行\n".repeat(5000));
        for (id, text, result, expected) in [
            ("om_help", "/help", None, "interactive"),
            ("om_status", "/status", None, "interactive"),
            ("om_tablet", "/tablet", None, "text"),
            ("om_channel", "/channel", None, "text"),
            ("om_devices", "/ha devices", None, "interactive"),
            ("om_native", "/ha devices demo_0", None, "interactive"),
            (
                "om_commands",
                "/ha commands light.living",
                None,
                "interactive",
            ),
            (
                "om_control",
                "/ha control light.living light.turn_on",
                None,
                "interactive",
            ),
            ("om_short", "/new", Some("下条消息将创建新会话。"), "text"),
            ("om_long", "/proxy list", Some(long.as_str()), "file"),
            (
                "om_fallback",
                "/skills",
                Some("可用技能\n".repeat(900).as_str()),
                "text",
            ),
            ("om_posture", "/posture", None, "post"),
            ("om_video", "/video 1", None, "media"),
        ] {
            let job = Job {
                id: id.into(),
                key: json!([cfg.workspace, "ou_owner", "oc_chat", ""]).to_string(),
                message_id: id.into(),
                text: text.into(),
                result: String::new(),
                sent: 0,
            };
            store.insert(&job)?;
            match id {
                "om_posture" => store.finish_output(
                    &job.id,
                    "camera_media",
                    &json!({
                        "msg_type":"image","content":{"image_key":"img_pose"},"note":"坐姿检测结果"
                    }),
                )?,
                "om_video" => store.finish_output(
                    &job.id,
                    "camera_media",
                    &json!({
                        "msg_type":"media","content":{"file_key":"video","image_key":"cover"}
                    }),
                )?,
                _ => match result {
                    Some(result) => store.finish(&job.id, result)?,
                    None => bridge.handle_command(&job, None).await?,
                },
            }
            for _ in 0..5 {
                bridge.deliver().await?;
            }
            assert!(store.jobs("replying")?.is_empty(), "{text}");
            let messages = delivered.lock().unwrap();
            let replies: Vec<_> = messages.iter().filter(|msg| msg.0 == id).collect();
            assert_eq!(replies.len(), 1, "{text}");
            let (_, kind, body) = replies[0];
            assert_eq!(kind, expected, "{text}");
            match id {
                "om_help" => assert_eq!(body["body"]["elements"].as_array().unwrap().len(), 5),
                "om_tablet" | "om_channel" => {
                    assert_eq!(body["text"], "作业平板：尚未启用连接功能")
                }
                "om_devices" => {
                    let table = &body["body"]["elements"][1];
                    assert_eq!(table["tag"], "table");
                    assert_eq!(table["page_size"], 5);
                    assert_eq!(table["rows"].as_array().unwrap().len(), 5);
                    assert_eq!(table["columns"].as_array().unwrap().len(), 3);
                    assert!(!body.to_string().contains("xxxx"));
                    assert!(!body.to_string().contains("--page"));
                }
                "om_native" => {
                    let elements = body["body"]["elements"].as_array().unwrap();
                    assert_eq!(elements.len(), 2);
                    assert_eq!(elements[1]["page_size"], 5);
                    assert_eq!(elements[1]["rows"].as_array().unwrap().len(), 10);
                }
                "om_fallback" => {
                    let text = body["text"].as_str().unwrap();
                    assert!(text.len() <= 6000);
                    assert!(text.contains("仅显示开头"));
                }
                "om_posture" => assert!(body.to_string().contains("坐姿检测结果")),
                _ => {}
            }
        }
        let card = delivered
            .lock()
            .unwrap()
            .iter()
            .find(|m| m.0 == "om_devices")
            .unwrap()
            .2
            .clone();
        let button = |card: &Value| {
            card.pointer("/body/elements/2/columns/0/elements/0/behaviors/0/value")
                .unwrap()
                .clone()
        };
        let callback = |id: &str, action: Value| {
            json!({
                "header":{"event_type":"card.action.trigger","event_id":id},
                "event":{"operator":{"open_id":"ou_owner"},"context":{"open_chat_id":"oc_chat","open_message_id":"om_reply"},
                         "action":{"tag":"button","value":action}}
            })
        };
        let mut event = callback("turn_page", button(&card));
        assert_eq!(event["event"]["action"]["value"]["page"], 2);
        event["event"]["operator"]["open_id"] = json!("ou_stranger");
        assert!(crate::reply::parse_action(&event, &cfg, &store).is_err());
        event["event"]["operator"]["open_id"] = json!("ou_owner");
        let job = crate::reply::parse_action(&event, &cfg, &store)?.unwrap();
        assert!(store.insert(&job)?);
        assert!(!store.insert(&job)?);
        let before = delivered.lock().unwrap().len();
        bridge.handle_command(&job, None).await?;
        bridge.deliver().await?;
        let page_two = {
            let sent = delivered.lock().unwrap();
            assert_eq!(sent.len(), before + 1);
            assert_eq!(sent[before].0, "om_reply");
            assert_eq!(sent[before].1, "update");
            assert!(sent[before].2.to_string().contains("第 2/8 页"));
            sent[before].2.clone()
        };
        assert_ne!(
            page_two["body"]["elements"][1]["rows"],
            card["body"]["elements"][1]["rows"]
        );
        let event = callback("return_page", button(&page_two));
        assert_eq!(event["event"]["action"]["value"]["page"], 1);
        let job = crate::reply::parse_action(&event, &cfg, &store)?.unwrap();
        store.insert(&job)?;
        bridge.handle_command(&job, None).await?;
        bridge.deliver().await?;
        {
            let sent = delivered.lock().unwrap();
            assert_eq!(sent.len(), before + 2);
            assert_eq!(sent[before + 1], ("om_reply".into(), "update".into(), card));
        }
        server.abort();
        ha_server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn slash_and_speech_reactions_last_until_result_delivery() -> Result<()> {
        use axum::{
            Json, Router,
            extract::{Path as RoutePath, State},
            routing::{delete, post},
        };
        use std::{os::unix::fs::PermissionsExt, sync::Mutex};
        let events = Arc::new(Mutex::new(Vec::<String>::new()));
        let app = Router::new()
            .route(
                "/open-apis/auth/v3/tenant_access_token/internal",
                post(|| async {
                    Json(json!({"code":0,"tenant_access_token":"fake","expire":3600}))
                }),
            )
            .route(
                "/open-apis/im/v1/messages/{message}/reactions",
                post(
                    |RoutePath(message): RoutePath<String>,
                     State(events): State<Arc<Mutex<Vec<String>>>>,
                     Json(body): Json<Value>| async move {
                        assert!(body["reaction_type"]["emoji_type"].is_string());
                        events.lock().unwrap().push(format!("add:{message}"));
                        Json(json!({"code":0,"data":{"reaction_id":"reaction"}}))
                    },
                ),
            )
            .route(
                "/open-apis/im/v1/messages/{message}/reactions/{reaction}",
                delete(
                    |RoutePath((message, _)): RoutePath<(String, String)>,
                     State(events): State<Arc<Mutex<Vec<String>>>>| async move {
                        events.lock().unwrap().push(format!("remove:{message}"));
                        Json(json!({"code":0}))
                    },
                ),
            )
            .with_state(events.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let dir =
            std::env::temp_dir().join(format!("mr-li-slash-reaction-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir)?;
        let mut cfg = Config::fixture();
        cfg.feishu_base_url = format!("http://{}", listener.local_addr()?);
        cfg.speech_program = dir.join("speech").to_string_lossy().into();
        std::fs::write(&cfg.speech_program, "#!/bin/sh\ncat >/dev/null\n")?;
        std::fs::set_permissions(&cfg.speech_program, std::fs::Permissions::from_mode(0o700))?;
        let cfg = Arc::new(cfg);
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let store = Arc::new(Store::open(std::path::Path::new(":memory:"))?);
        let b = Bridge {
            cfg: cfg.clone(),
            store: store.clone(),
            tablet: None,
            feishu: Arc::new(Feishu::new(cfg.clone())?),
            agents: Arc::new(AgentHub::new(cfg.clone())?),
        };
        let mut jobs = Vec::new();
        for (id, text) in [("slash", "/help"), ("speech", "/speak 测试文案")] {
            let j = Job {
                id: id.into(),
                key: json!([cfg.workspace, "ou_owner", "oc_chat", ""]).to_string(),
                message_id: format!("om_{id}"),
                text: text.into(),
                result: String::new(),
                sent: 0,
            };
            store.insert(&j)?;
            store.status(&j.id, "running")?;
            if id == "speech" {
                b.speak_job(&j).await?;
            } else {
                b.handle_command(&j, None).await?;
            }
            jobs.push(j);
        }
        assert_eq!(
            *events.lock().unwrap(),
            vec!["add:om_slash", "add:om_speech"]
        );
        // Completion alone is insufficient: failed delivery must retain the reaction.
        b.clear_completed_reactions().await?;
        assert_eq!(events.lock().unwrap().len(), 2);
        for j in jobs {
            store.status(&j.id, "done")?;
            b.clear_completed_reactions().await?;
        }
        assert_eq!(
            *events.lock().unwrap(),
            vec![
                "add:om_slash",
                "add:om_speech",
                "remove:om_slash",
                "remove:om_speech"
            ]
        );
        server.abort();
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }
    #[tokio::test]
    async fn voice_uses_current_agent_shared_session_and_skips_feishu_input_and_output()
    -> anyhow::Result<()> {
        use super::*;
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("mr-li-voice-bridge-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir)?;
        let cli = dir.join("fake-agent");
        std::fs::write(&cli, include_str!("../scripts/fixtures/fake-agent.py"))?;
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o700))?;
        let mut cfg = Config::fixture();
        cfg.workspace = dir.clone();
        cfg.data_dir = dir.clone();
        cfg.kilo_bin = cli.to_string_lossy().into();
        // Any accidental Feishu resource fetch/reaction/delivery fails this test.
        cfg.feishu_base_url = "http://127.0.0.1:1".into();
        let cfg = Arc::new(cfg);
        let store = Arc::new(Store::open(std::path::Path::new(":memory:"))?);
        let b = Bridge {
            cfg: cfg.clone(),
            store: store.clone(),
            tablet: None,
            feishu: Arc::new(Feishu::new(cfg.clone())?),
            agents: Arc::new(AgentHub::new(cfg.clone())?),
        };
        let mut j = Job {
            id: "voice:first".into(),
            key: json!([cfg.workspace, "ou_owner", "oc_chat", ""]).to_string(),
            message_id: "om_latest".into(),
            text: "你好，查一下任务".into(),
            result: String::new(),
            sent: 0,
        };
        store.insert(&j)?;
        store.save_incoming(
            &j.id,
            &json!({"message_type":"image","content":"{\"image_key\":\"stale_image\"}"}),
        )?;
        // Simulate a setting changed after transcription but before execution.
        let scope = models::scope(&j.key)?;
        store.switch_agent_and_finish(&j.id, &scope, "kilo", &json!({}))?;
        crate::memory::command(&store, &j.key, r#"save ["测试偏好","只喝无糖茶"]"#)?;
        store.status(&j.id, "running")?;
        b.execute(&j).await?;
        let session = store.agent_session(&j.key, "kilo")?.unwrap();
        assert!(session.starts_with("agent_kilo_"));
        assert_eq!(
            store.command_task(&j.key, &j.id)?.unwrap()["result"],
            "hello world"
        );
        assert!(store.jobs("replying")?.is_empty());
        b.deliver().await?;
        j.id = "voice:followup".into();
        j.text = "再解释一下".into();
        store.insert(&j)?;
        store.status(&j.id, "running")?;
        b.execute(&j).await?;
        assert_eq!(store.agent_session(&j.key, "kilo")?.unwrap(), session);
        let calls: Vec<Value> = std::fs::read_to_string(dir.join("calls.jsonl"))?
            .lines()
            .map(serde_json::from_str)
            .collect::<std::result::Result<_, _>>()?;
        assert_eq!(
            calls
                .iter()
                .filter(|c| c["method"] == "session/new")
                .count(),
            1
        );
        let prompts: Vec<_> = calls
            .iter()
            .filter(|c| c["method"] == "session/prompt")
            .collect();
        assert_eq!(prompts.len(), 2);
        for prompt in &prompts {
            let text = prompt["params"]["prompt"][0]["text"].as_str().unwrap();
            assert!(text.contains(r#"{"测试偏好":"只喝无糖茶"}"#));
        }
        assert!(
            prompts[0]["params"]["prompt"][0]["text"]
                .as_str()
                .unwrap()
                .contains("[语音输入]")
        );
        b.agents.abort(&session).await?;
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }
    #[tokio::test]
    async fn rich_outbox_binds_cards_and_falls_back_only_after_explicit_rejection()
    -> anyhow::Result<()> {
        use super::*;
        use axum::{Json, Router, extract::State, http::StatusCode, routing::post};
        use std::sync::Mutex;
        struct Mock {
            mode: &'static str,
            messages: Mutex<Vec<Value>>,
        }
        for mode in ["success", "rejected", "http_failure"] {
            let mock = Arc::new(Mock {
                mode,
                messages: Mutex::new(Vec::new()),
            });
            let app = Router::new()
                .route(
                    "/open-apis/auth/v3/tenant_access_token/internal",
                    post(|| async {
                        Json(json!({"code":0,"tenant_access_token":"fake","expire":3600}))
                    }),
                )
                .route(
                    "/open-apis/im/v1/messages",
                    post(
                        |State(m): State<Arc<Mock>>, Json(body): Json<Value>| async move {
                            m.messages.lock().unwrap().push(body.clone());
                            if body["msg_type"] == "interactive" && m.mode == "http_failure" {
                                return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"code":1})));
                            }
                            if body["msg_type"] == "interactive" && m.mode == "rejected" {
                                return (StatusCode::OK, Json(json!({"code":230099})));
                            }
                            (
                                StatusCode::OK,
                                Json(json!({"code":0,"data":{"message_id":"om_sent_card"}})),
                            )
                        },
                    ),
                )
                .with_state(mock.clone());
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let mut cfg = Config::fixture();
            cfg.feishu_base_url = format!("http://{}", listener.local_addr()?);
            let cfg = Arc::new(cfg);
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let store = Arc::new(Store::open(std::path::Path::new(":memory:"))?);
            let b = Bridge {
                cfg: cfg.clone(),
                store: store.clone(),
                feishu: Arc::new(Feishu::new(cfg.clone())?),
                agents: Arc::new(AgentHub::new(cfg.clone())?),
                tablet: None,
            };
            let j = Job {
                id: format!("rich-{mode}"),
                key: json!([cfg.workspace, "ou_owner", "oc_chat", "root"]).to_string(),
                message_id: "om_original".into(),
                text: "问问题".into(),
                result: String::new(),
                sent: 0,
            };
            store.insert(&j)?;
            crate::reply::finish(&store,&j,&json!({"feishu_reply":1,"layout":"card","text":"要提醒宝宝吗？","actions":[{"id":"yes","label":"提醒","prompt":"请提醒宝宝写作业。"}]}).to_string())?;
            let pending = store.jobs("replying")?.remove(0);
            let output: crate::reply::Output = serde_json::from_str(&pending.result)?;
            let token = &output.packets[0].token;
            let sent = b.deliver_rich_reply(&pending).await;
            if mode == "success" {
                sent?;
                assert_eq!(
                    store.reply_card(token, "")?.unwrap().message_id,
                    "om_sent_card"
                );
                b.deliver_rich_reply(&store.jobs("replying")?.remove(0))
                    .await?;
                assert_eq!(
                    store.command_task(&j.key, &j.id)?.unwrap()["status"],
                    "done"
                );
                assert_eq!(mock.messages.lock().unwrap().len(), 1);
            } else if mode == "rejected" {
                sent?;
                assert!(store.reply_card(token, "")?.is_none());
                let pending = store.jobs("replying")?.remove(0);
                b.deliver_rich_reply(&pending).await?;
                let calls = mock.messages.lock().unwrap();
                assert_eq!(calls.len(), 2);
                assert_eq!(calls[1]["msg_type"], "text");
                assert_ne!(calls[0]["uuid"], calls[1]["uuid"]);
                let text: Value = serde_json::from_str(calls[1]["content"].as_str().unwrap())?;
                assert_eq!(text["text"], "要提醒宝宝吗？");
            } else {
                assert!(sent.is_err());
                let pending = store.command_task(&j.key, &j.id)?.unwrap();
                let out: crate::reply::Output =
                    serde_json::from_str(pending["result"].as_str().unwrap())?;
                assert_eq!(out.packets[0].kind, "interactive");
                assert_eq!(mock.messages.lock().unwrap().len(), 1);
            }
            server.abort();
            let _ = server.await;
        }
        Ok(())
    }

    #[tokio::test]
    async fn stop_cancels_initial_agent_creation_before_a_session_exists() -> anyhow::Result<()> {
        use super::*;
        let cfg = Arc::new(Config::fixture());
        let store = Arc::new(Store::open(std::path::Path::new(":memory:"))?);
        let b = Bridge {
            cfg: cfg.clone(),
            store: store.clone(),
            feishu: Arc::new(Feishu::new(cfg.clone())?),
            agents: Arc::new(AgentHub::new(cfg.clone())?),
            tablet: None,
        };
        let key = json!([cfg.workspace, "ou_owner", "oc_chat", "root"]).to_string();
        let job = Job {
            id: "starting".into(),
            key: key.clone(),
            message_id: "om_job".into(),
            text: "hello".into(),
            result: String::new(),
            sent: 0,
        };
        store.insert(&job)?;
        store.status(&job.id, "running")?;
        let mut active = Some((
            job.clone(),
            tokio::spawn(std::future::pending::<Result<()>>()),
        ));
        b.finish_stopped_task("other-owner", &mut active).await?;
        assert!(active.is_some());
        let stop = Job {
            id: "stop".into(),
            text: "/stop".into(),
            ..job.clone()
        };
        b.command(&stop, Some(&job)).await?;
        b.finish_stopped_task(&key, &mut active).await?;
        assert!(active.is_none());
        assert!(store.jobs("running")?.is_empty());
        assert!(
            store
                .jobs("replying")?
                .iter()
                .any(|j| j.id == job.id && j.result.contains("停止"))
        );
        Ok(())
    }

    #[tokio::test]
    async fn unified_picker_rejects_models_that_are_no_longer_free_without_switching() -> Result<()>
    {
        use axum::{Json, Router, routing::get};
        let app = Router::new().route("/api/model", get(|| async { Json(json!([
            {"providerID":"opencode","id":"formerly-free","cost":[{"input":1,"output":2,"cache":{"read":0,"write":0}}]}
        ])) }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let mut cfg = Config::fixture();
        cfg.opencode_url = format!("http://{}", listener.local_addr()?);
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let cfg = Arc::new(cfg);
        let store = Arc::new(Store::open(std::path::Path::new(":memory:"))?);
        let b = Bridge {
            cfg: cfg.clone(),
            store: store.clone(),
            feishu: Arc::new(Feishu::new(cfg.clone())?),
            agents: Arc::new(AgentHub::new(cfg.clone())?),
            tablet: None,
        };
        let key = json!([cfg.workspace, "ou_owner", "oc_chat", "root"]).to_string();
        let scope = models::scope(&key)?;
        store.switch_runtime_and_finish(
            "job",
            &scope,
            Kind::Kilo,
            "kilo/kilo-auto/free",
            &json!({}),
        )?;
        let options = [models::FreeModel {
            id: "opencode:opencode/formerly-free".into(),
            name: "Formerly Free".into(),
        }];
        let card = models::runtime_picker(&options, &options[0].id, "retired", false);
        store.register_runtime_card("retired", &key, &card)?;
        store.attach_model_card("retired", "om_retired")?;
        let j = Job {
            id: "card:retired".into(),
            key: key.clone(),
            message_id: "om_retired".into(),
            text: "/_runtime-select retired opencode:opencode/formerly-free".into(),
            result: String::new(),
            sent: 0,
        };
        let error = b.handle_command(&j, None).await.unwrap_err();
        assert!(error.to_string().contains("已下线"));
        assert_eq!(b.selected_agent(&key)?, Kind::Kilo);
        assert!(store.model(&scope)?.is_none());
        server.abort();
        Ok(())
    }
    #[tokio::test]
    async fn unified_picker_switches_agent_and_model_atomically_and_preserves_sessions()
    -> Result<()> {
        let cfg = Arc::new(Config::fixture());
        let store = Arc::new(Store::open(std::path::Path::new(":memory:"))?);
        let b = Bridge {
            cfg: cfg.clone(),
            store: store.clone(),
            feishu: Arc::new(Feishu::new(cfg.clone())?),
            agents: Arc::new(AgentHub::new(cfg.clone())?),
            tablet: None,
        };
        let key = json!([cfg.workspace, "ou_owner", "oc_chat", "root"]).to_string();
        let scope = models::scope(&key)?;
        let card = models::runtime_picker(
            &models::runtime_models(None, None),
            "opencode:auto",
            "unified",
            false,
        );
        store.register_runtime_card("unified", &key, &card)?;
        store.attach_model_card("unified", "om_unified")?;
        store.set_session(&key, "ses_open")?;
        store.set_agent_session(&key, "kilo", "agent_kilo_saved")?;
        let j = Job {
            id: "card:unified".into(),
            key: key.clone(),
            message_id: "om_unified".into(),
            text: "/_runtime-select unified kilo:kilo/kilo-auto/free".into(),
            result: String::new(),
            sent: 0,
        };
        store.insert(&j)?;
        assert!(b.handle_command(&j, Some(&j)).await.is_err());
        assert_eq!(b.selected_agent(&key)?, Kind::OpenCode);
        assert!(
            store
                .model(&models::model_scope(&scope, Kind::Kilo))?
                .is_none()
        );
        b.handle_command(&j, None).await?;
        assert_eq!(b.selected_agent(&key)?, Kind::Kilo);
        assert_eq!(b.selected_model(&key)?, "kilo/kilo-auto/free");
        assert_eq!(b.session(&key)?.as_deref(), Some("agent_kilo_saved"));
        assert_eq!(store.output_kind(&j.id)?, "model_card_update");
        let back = Job {
            text: "/_runtime-select unified opencode:auto".into(),
            ..j.clone()
        };
        b.handle_command(&back, None).await?;
        assert_eq!(b.selected_agent(&key)?, Kind::OpenCode);
        assert_eq!(b.session(&key)?.as_deref(), Some("ses_open"));
        assert_eq!(store.model(&scope)?.as_deref(), Some("auto"));
        assert_eq!(
            store
                .model(&models::model_scope(&scope, Kind::Kilo))?
                .as_deref(),
            Some("kilo/kilo-auto/free")
        );
        let bad = Job {
            text: "/_runtime-select unified kilo:paid".into(),
            ..j.clone()
        };
        assert!(b.handle_command(&bad, None).await.is_err());
        assert_eq!(b.selected_agent(&key)?, Kind::OpenCode);
        let forged = Job {
            message_id: "om_forwarded".into(),
            ..j
        };
        assert!(b.handle_command(&forged, None).await.is_err());
        Ok(())
    }
    #[tokio::test]
    async fn agent_card_switches_only_when_chat_is_idle_and_restores_each_session()
    -> anyhow::Result<()> {
        use super::*;
        let cfg = Arc::new(Config::fixture());
        let store = Arc::new(Store::open(std::path::Path::new(":memory:"))?);
        let b = Bridge {
            cfg: cfg.clone(),
            store: store.clone(),
            feishu: Arc::new(Feishu::new(cfg.clone())?),
            agents: Arc::new(AgentHub::new(cfg.clone())?),
            tablet: None,
        };
        let key = json!([cfg.workspace, "ou_owner", "oc_chat", "root"]).to_string();
        let j = Job {
            id: "command".into(),
            key: key.clone(),
            message_id: "om_source".into(),
            text: "/agent".into(),
            result: String::new(),
            sent: 0,
        };
        // Cards issued before the unified picker remain valid after upgrade.
        let token = "legacy-agent";
        store.register_agent_card(token, &key)?;
        store.attach_agent_card(token, "om_agent")?;
        let switch = Job {
            id: "card:choose".into(),
            key: key.clone(),
            message_id: "om_agent".into(),
            text: format!("/_agent-select {token} antigravity"),
            result: String::new(),
            sent: 0,
        };
        store.insert(&switch)?;
        assert!(b.handle_command(&switch, Some(&j)).await.is_err());
        assert_eq!(b.selected_agent(&key)?, Kind::OpenCode);
        store.set_session(&key, "ses_original")?;
        b.handle_command(&switch, None).await?;
        assert_eq!(b.selected_agent(&key)?, Kind::Antigravity);
        assert!(b.session(&key)?.is_none());
        store.set_agent_session(&key, "antigravity", "agent_antigravity_test")?;
        assert_eq!(b.session(&key)?.as_deref(), Some("agent_antigravity_test"));
        let back = Job {
            text: format!("/_agent-select {token} opencode"),
            ..switch.clone()
        };
        b.handle_command(&back, None).await?;
        assert_eq!(b.session(&key)?.as_deref(), Some("ses_original"));
        Ok(())
    }

    use super::*;
    #[tokio::test]
    async fn reminder_survives_restart_and_retries_delivery_to_original_chat() -> Result<()> {
        use axum::{Json, Router, extract::Query, routing::post};
        use std::{collections::HashMap, sync::Mutex};

        let calls = Arc::new(Mutex::new(Vec::new()));
        let requests = calls.clone();
        let app = Router::new()
            .route(
                "/open-apis/auth/v3/tenant_access_token/internal",
                post(|| async {
                    Json(json!({"code":0,"tenant_access_token":"test","expire":3600}))
                }),
            )
            .route(
                "/open-apis/im/v1/messages",
                post(
                    move |Query(query): Query<HashMap<String, String>>, Json(body): Json<Value>| {
                        let requests = requests.clone();
                        async move {
                            assert_eq!(query["receive_id_type"], "chat_id");
                            assert_eq!(body["receive_id"], "oc_original");
                            let mut requests = requests.lock().unwrap();
                            requests.push(body);
                            Json(json!({"code": if requests.len()==1 {999} else {0}}))
                        }
                    },
                ),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let mut cfg = Config::fixture();
        cfg.feishu_base_url = format!("http://{}", listener.local_addr()?);
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let dir = std::env::temp_dir().join(format!("mr-li-reminder-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir)?;
        let path = dir.join("state.db");
        let cfg = Arc::new(cfg);
        let mut bridge = Bridge {
            cfg: cfg.clone(),
            store: Arc::new(Store::open(&path)?),
            feishu: Arc::new(Feishu::new(cfg.clone())?),
            agents: Arc::new(AgentHub::new(cfg)?),
            tablet: None,
        };
        let due = crate::reminders::now() + 60;
        let timestamp = chrono::DateTime::from_timestamp(due, 0)
            .unwrap()
            .to_rfc3339();
        let mut job = Job {
            id: "reminder-add".into(),
            key: json!(["workspace", "owner", "oc_original", ""]).to_string(),
            message_id: "om_original".into(),
            text: format!("/reminder add {timestamp} 交房租"),
            result: String::new(),
            sent: 0,
        };
        assert!(bridge.command(&job, None).await?.contains("已创建提醒"));
        let scope = models::scope(&job.key)?;
        let id = bridge.store.list_reminders(&scope)?[0].id.clone();
        let mut other = Job {
            key: json!(["workspace", "other", "oc_original", ""]).to_string(),
            text: format!("/reminder del {id}"),
            ..job.clone()
        };
        assert!(bridge.command(&other, None).await.is_err());
        other.text = "/reminder list".into();
        assert!(!bridge.command(&other, None).await?.contains("交房租"));

        bridge.store.queue_due_reminder(due - 1)?;
        assert!(bridge.store.jobs("replying")?.is_empty());
        bridge.store = Arc::new(Store::open(&path)?);
        bridge.store.queue_due_reminder(due)?;
        bridge.store.queue_due_reminder(due + 1)?;
        assert_eq!(bridge.store.jobs("replying")?.len(), 1);
        assert!(bridge.deliver().await.is_err());
        bridge.store = Arc::new(Store::open(&path)?);
        job.text = "/reminder list".into();
        assert!(bridge.command(&job, None).await?.contains("待送达"));
        rusqlite::Connection::open(&path)?.execute("UPDATE delivery_retry SET due=0", [])?;
        bridge.deliver().await?;
        bridge.deliver().await?;
        assert!(bridge.command(&job, None).await?.contains("已送达"));
        {
            let calls = calls.lock().unwrap();
            assert_eq!(calls.len(), 2);
            assert_eq!(calls[0]["uuid"], calls[1]["uuid"]);
            assert_eq!(
                serde_json::from_str::<Value>(calls[1]["content"].as_str().unwrap())?["text"],
                "提醒：交房租"
            );
        }
        job.text = format!("/reminder del {id}");
        bridge.command(&job, None).await?;
        assert!(bridge.store.list_reminders(&scope)?.is_empty());

        job.id = "reminder-to-cancel".into();
        job.text = format!("/reminder add {timestamp} 取消这条");
        bridge.command(&job, None).await?;
        let id = &bridge.store.list_reminders(&scope)?[0].id;
        bridge.store.queue_due_reminder(due)?;
        job.text = format!("/reminder del {id}");
        bridge.command(&job, None).await?;
        bridge.store.queue_due_reminder(due + 1)?;
        assert!(bridge.store.jobs("replying")?.is_empty());
        drop(bridge);
        std::fs::remove_dir_all(dir)?;
        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn slash_commands_use_workspace_metadata_and_cancel_only_owned_speech() -> Result<()> {
        use axum::{Json, Router, extract::Query, routing::get};
        use std::collections::HashMap;
        let app=Router::new()
            .route("/api/skill",get(|Query(query):Query<HashMap<String,String>>|async move{
                assert!(query.contains_key("location[directory]"));
                Json(json!({"data":[{"name":"weather","description":"查询天气","content":"private-content"}]}))
            }))
            .route("/api/mcp",get(|Query(query):Query<HashMap<String,String>>|async move{
                assert!(query.contains_key("location[directory]"));
                Json(json!({"data":[{"name":"homework","status":{"status":"connected"}}]}))
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let mut cfg = Config::fixture();
        cfg.opencode_url = format!("http://{}", listener.local_addr()?);
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let cfg = Arc::new(cfg);
        let store = Arc::new(Store::open(std::path::Path::new(":memory:"))?);
        let b = Bridge {
            cfg: cfg.clone(),
            store: store.clone(),
            feishu: Arc::new(Feishu::new(cfg.clone())?),
            agents: Arc::new(AgentHub::new(cfg)?),
            tablet: None,
        };
        let key = json!(["workspace", "owner", "chat", "topic"]).to_string();
        let mut job = Job {
            id: "command".into(),
            key: key.clone(),
            message_id: "om_command".into(),
            text: "/skills".into(),
            result: String::new(),
            sent: 0,
        };
        let skills = b.command(&job, None).await?;
        assert!(skills.contains("weather"));
        assert!(!skills.contains("private-content"));
        job.text = "/mcp".into();
        assert!(b.command(&job, None).await?.contains("connected"));
        job.text = "/cron list".into();
        let cron = b.command(&job, None).await?;
        assert!(cron.contains("坐姿监测"));
        assert!(cron.contains("早间新闻播报（ID：news，每天北京时间 07:10 准备，08:15 播放"));
        job.text = r#"/memory save ["名字","小李"]"#.into();
        b.command(&job, None).await?;
        job.text = "/memory".into();
        assert!(b.command(&job, None).await?.contains("名字：小李"));
        job.text = "/channel".into();
        assert_eq!(b.command(&job, None).await?, "作业平板：尚未启用连接功能");
        for (id, k) in [
            ("own-speech", key.as_str()),
            ("foreign-speech", "other-conversation"),
        ] {
            store.insert(&Job {
                id: id.into(),
                key: k.into(),
                message_id: "om_test".into(),
                text: "/speak 你好".into(),
                result: String::new(),
                sent: 0,
            })?;
        }
        job.text = "/tasks".into();
        let tasks = b.command(&job, None).await?;
        assert!(tasks.contains("own-speech"));
        assert!(!tasks.contains("foreign-speech"));
        job.text = "/task status foreign-speech".into();
        assert!(b.command(&job, None).await.is_err());
        job.text = "/speak   stop".into();
        b.command(&job, None).await?;
        assert_eq!(
            store.command_task(&key, "own-speech")?.unwrap()["status"],
            "replying"
        );
        assert_eq!(
            store
                .command_task("other-conversation", "foreign-speech")?
                .unwrap()["status"],
            "queued"
        );
        server.abort();
        Ok(())
    }
    #[tokio::test]
    async fn notices_can_be_managed_across_topics_but_not_users_or_chats() -> Result<()> {
        let mut cfg = Config::fixture();
        cfg.data_dir =
            std::env::temp_dir().join(format!("mr-li-notify-command-{}", uuid::Uuid::new_v4()));
        let cfg = Arc::new(cfg);
        let tablet = crate::tablet::Gateway::open(cfg.clone())?;
        let first_key = json!(["workspace", "parent", "chat", "topic-one"]).to_string();
        let owner = models::scope(&first_key)?;
        let id = tablet.notices.publish(
            &owner,
            "source",
            "tablet",
            "明天带练习册",
            crate::posture::now_epoch() as i64,
        )?;
        let b = Bridge {
            cfg: cfg.clone(),
            store: Arc::new(Store::open(std::path::Path::new(":memory:"))?),
            agents: Arc::new(AgentHub::new(cfg.clone())?),
            feishu: Arc::new(Feishu::new(cfg.clone())?),
            tablet: Some(tablet.clone()),
        };
        let mut j = Job {
            id: "query".into(),
            key: json!(["workspace", "parent", "chat", "topic-two"]).to_string(),
            message_id: "om_query".into(),
            text: "/notify list".into(),
            result: String::new(),
            sent: 0,
        };
        assert!(b.command(&j, None).await?.contains("明天带练习册"));
        j.text = "/baby list".into();
        assert!(b.command(&j, None).await?.contains("明天带练习册"));
        j.key = json!(["workspace", "other-parent", "chat", "topic-two"]).to_string();
        assert!(!b.command(&j, None).await?.contains("明天带练习册"));
        j.text = format!("/baby cancel {id}");
        assert!(b.command(&j, None).await.is_err());
        j.key = json!(["workspace", "parent", "other-chat", "topic-two"]).to_string();
        assert!(b.command(&j, None).await.is_err());
        j.key = first_key;
        b.command(&j, None).await?;
        assert!(
            tablet
                .notices
                .pending(crate::posture::now_epoch() as i64)?
                .is_empty()
        );
        j.text = "/baby".into();
        assert!(b.command(&j, None).await?.contains("/baby <内容>"));
        let db =
            rusqlite::Connection::open(cfg.data_dir.join("tablet/teacher-devices-v1.sqlite3"))?;
        db.execute(
            "INSERT INTO devices VALUES ('tablet','学习平板','test-token')",
            [],
        )?;
        j.id = "baby-message".into();
        j.text = "/baby 宝宝，休息一下\n记得喝水！".into();
        let reply = b.command(&j, None).await?;
        assert!(reply.contains("等待平板确认送达"));
        assert!(reply.contains("/baby list"));
        // Retrying the same incoming message must not publish twice.
        assert_eq!(b.command(&j, None).await?, reply);
        let pending = tablet.notices.pending(crate::posture::now_epoch() as i64)?;
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0]["device"], "tablet");
        assert_eq!(pending[0]["body"], "宝宝，休息一下\n记得喝水！");
        drop(db);
        drop(b);
        drop(tablet);
        std::fs::remove_dir_all(&cfg.data_dir)?;
        Ok(())
    }
    #[test]
    fn report_post_contains_summary_and_three_distinct_labeled_images() {
        let message = report_message(
            "十分钟坐姿汇总\n20:10 · 未触发提醒",
            &[
                ("坐姿检测图".into(), "img_pose".into()),
                ("平板照片".into(), "img_photo".into()),
                ("平板当前屏幕截图".into(), "img_screen".into()),
            ],
        );
        assert_eq!(message["msg_type"], "post");
        let rows = message["content"]["zh_cn"]["content"].as_array().unwrap();
        assert_eq!(rows.len(), 8);
        assert_eq!(rows[3][0]["image_key"], "img_pose");
        assert_eq!(rows[4][0]["text"], "平板照片");
        assert_eq!(rows[5][0]["image_key"], "img_photo");
        assert_eq!(rows[6][0]["text"], "平板当前屏幕截图");
        assert_eq!(rows[7][0]["image_key"], "img_screen");
        assert!(message["note"].is_null());
    }
    #[tokio::test]
    async fn report_upload_retry_preserves_images_and_sends_one_post() -> Result<()> {
        use axum::{
            Json, Router,
            body::Bytes,
            extract::{Query, State},
            http::StatusCode,
            routing::post,
        };
        use std::{
            collections::HashMap,
            sync::{
                Mutex,
                atomic::{AtomicUsize, Ordering},
            },
        };
        #[derive(Default)]
        struct Mock {
            uploads: AtomicUsize,
            messages: Mutex<Vec<Value>>,
        }
        let mock = Arc::new(Mock::default());
        let app = Router::new()
            .route(
                "/open-apis/auth/v3/tenant_access_token/internal",
                post(|| async {
                    Json(json!({"code":0,"tenant_access_token":"test-token","expire":3600}))
                }),
            )
            .route(
                "/open-apis/im/v1/images",
                post(|State(mock): State<Arc<Mock>>, body: Bytes| async move {
                    assert!(!body.is_empty());
                    let n = mock.uploads.fetch_add(1, Ordering::SeqCst) + 1;
                    if n == 2 {
                        (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"code":1})))
                    } else {
                        (
                            StatusCode::OK,
                            Json(json!({"code":0,"data":{"image_key":format!("img_{n}")}})),
                        )
                    }
                }),
            )
            .route(
                "/open-apis/im/v1/messages",
                post(
                    |State(mock): State<Arc<Mock>>,
                     Query(query): Query<HashMap<String, String>>,
                     Json(body): Json<Value>| async move {
                        assert_eq!(query["receive_id_type"], "chat_id");
                        assert_eq!(body["receive_id"], "oc_report");
                        assert_eq!(body["msg_type"], "post");
                        mock.messages.lock().unwrap().push(body);
                        Json(json!({"code":0,"data":{"message_id":"om_report"}}))
                    },
                ),
            )
            .with_state(mock.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let mut cfg = Config::fixture();
        cfg.feishu_base_url = format!("http://{}", listener.local_addr()?);
        cfg.data_dir = std::env::temp_dir().join(format!("mr-li-report-{}", uuid::Uuid::new_v4()));
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let cfg = Arc::new(cfg);
        let tablet = crate::tablet::Gateway::open(cfg.clone())?;
        let store = Arc::new(Store::open(std::path::Path::new(":memory:"))?);
        let b = Bridge {
            cfg: cfg.clone(),
            tablet: Some(tablet),
            store: store.clone(),
            feishu: Arc::new(Feishu::new(cfg.clone())?),
            agents: Arc::new(AgentHub::new(cfg.clone())?),
        };
        let j = Job {
            id: "posture-report:test".into(),
            key: json!(["workspace", "owner", "oc_report", "thread"]).to_string(),
            message_id: "om_source".into(),
            text: "/posture report".into(),
            result: String::new(),
            sent: 0,
        };
        let pose = crate::posture::report_frame_path(&cfg, &j.key, &j.id)?;
        std::fs::create_dir_all(pose.parent().unwrap())?;
        std::fs::write(&pose, b"pose image")?;
        let media = cfg.data_dir.join("tablet/media/test-tablet");
        std::fs::create_dir_all(&media)?;
        let photo = media.join(format!("{}.jpg", uuid::Uuid::new_v4()));
        let screenshot = media.join(format!("{}.jpg", uuid::Uuid::new_v4()));
        std::fs::write(&photo, b"tablet photo")?;
        std::fs::write(&screenshot, b"tablet screen")?;
        store.insert(&j)?;
        store.finish_output(&j.id,"posture_report",&json!({"note":"十分钟汇总","tablet_done":true,"assets":[
            {"kind":"posture","path":pose,"label":"坐姿检测图"},
            {"kind":"tablet","path":photo,"device":"test-tablet","label":"平板照片"},
            {"kind":"tablet","path":screenshot,"device":"test-tablet","label":"平板当前屏幕截图"}
        ]}))?;
        b.prepare_posture_report(&store.jobs("replying")?[0])
            .await?;
        assert!(
            b.prepare_posture_report(&store.jobs("replying")?[0])
                .await
                .is_err()
        );
        let staged: Value = serde_json::from_str(&store.jobs("replying")?[0].result)?;
        assert_eq!(staged["assets"][0]["image_key"], "img_1");
        for _ in 0..3 {
            b.prepare_posture_report(&store.jobs("replying")?[0])
                .await?;
        }
        assert_eq!(store.output_kind(&j.id)?, "camera_media");
        assert_eq!(mock.uploads.load(Ordering::SeqCst), 4);
        assert!(!pose.exists());
        assert!(photo.exists() && screenshot.exists());
        b.deliver().await?;
        b.deliver().await?;
        assert_eq!(mock.messages.lock().unwrap().len(), 1);
        let content: Value = serde_json::from_str(
            mock.messages.lock().unwrap()[0]["content"]
                .as_str()
                .unwrap(),
        )?;
        let rows = content["zh_cn"]["content"].as_array().unwrap();
        let keys: Vec<_> = rows
            .iter()
            .filter_map(|row| row[0]["image_key"].as_str())
            .collect();
        assert_eq!(keys, vec!["img_1", "img_3", "img_4"]);
        server.abort();
        std::fs::remove_dir_all(&cfg.data_dir)?;
        Ok(())
    }
    #[tokio::test]
    async fn form_card_round_trip_rejects_invalid_and_stale_clicks() -> Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let form = json!({"id":"frm_test","sessionID":"ses_owner","title":"搜索设置","fields":[{"key":"choice","type":"string","required":true,"custom":false,"options":[{"label":"允许","value":"allow"},{"label":"禁用","value":"disable"}]}]});
        let server_form = form.clone();
        let server = tokio::spawn(async move {
            for i in 0..4 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut bytes = vec![];
                let mut buf = [0u8; 4096];
                let end = loop {
                    let n = socket.read(&mut buf).await.unwrap();
                    assert!(n > 0);
                    bytes.extend_from_slice(&buf[..n]);
                    if let Some(i) = bytes.windows(4).position(|b| b == b"\r\n\r\n") {
                        break i + 4;
                    }
                };
                let headers = String::from_utf8_lossy(&bytes[..end]);
                let route = headers.lines().next().unwrap().to_owned();
                let len = headers
                    .lines()
                    .find_map(|l| {
                        l.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .map(|s| s.trim().parse::<usize>().unwrap())
                    })
                    .unwrap_or(0);
                while bytes.len() < end + len {
                    let n = socket.read(&mut buf).await.unwrap();
                    assert!(n > 0);
                    bytes.extend_from_slice(&buf[..n]);
                }
                let body = if i == 3 {
                    assert!(route.starts_with("POST /api/session/ses_owner/form/frm_test/reply "));
                    assert_eq!(
                        serde_json::from_slice::<Value>(&bytes[end..end + len]).unwrap(),
                        json!({"answer":{"choice":"allow"}})
                    );
                    String::new()
                } else {
                    assert!(route.starts_with("GET /api/session/ses_owner/form "));
                    json!({"data":[server_form]}).to_string()
                };
                socket
                    .write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
            }
        });
        let mut cfg = Config::fixture();
        cfg.opencode_url = format!("http://{address}");
        let cfg = Arc::new(cfg);
        let store = Arc::new(Store::open(std::path::Path::new(":memory:"))?);
        store.set_session(r#"["/tmp","ou_owner","oc_chat",""]"#, "ses_owner")?;
        store.save_form_card(
            "token",
            r#"["/tmp","ou_owner","oc_chat",""]"#,
            "ses_owner",
            &json!({"form":form,"index":0,"answers":{},"revision":0}),
        )?;
        store.attach_form_card("token", "om_card")?;
        let b = Bridge {
            tablet: None,
            agents: Arc::new(AgentHub::new(cfg.clone())?),
            feishu: Arc::new(Feishu::new(cfg.clone())?),
            cfg,
            store,
        };
        for (i, revision, operation, input) in [
            (0, 0, "next", json!({"answer":"wrong"})),
            (1, 1, "next", json!({"answer":"allow"})),
            (2, 1, "next", json!({"answer":"disable"})),
            (3, 2, "submit", json!({})),
        ] {
            let job = Job {
                id: format!("card:{i}"),
                key: r#"["/tmp","ou_owner","oc_chat",""]"#.into(),
                message_id: "om_card".into(),
                text: format!(
                    "/_form {}",
                    json!({"token":"token","revision":revision,"operation":operation,"input":input})
                ),
                result: String::new(),
                sent: 0,
            };
            b.store.insert(&job)?;
            b.handle_form(&job).await?;
        }
        let state = b.store.form_card("token")?.unwrap().state;
        assert_eq!(state["done"], true);
        assert_eq!(state["answers"], json!({"choice":"allow"}));
        assert!(b.store.open_form_tokens()?.is_empty());
        server.await?;
        Ok(())
    }
    #[tokio::test]
    async fn approval_cannot_cross_session_boundary() -> Result<()> {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let address = listener.local_addr()?;
        let server = std::thread::spawn(move || {
            for payload in [
                json!([{"id":"per_foreign","sessionID":"ses_foreign"}]),
                json!([]),
            ] {
                let (mut socket, _) = listener.accept().unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let mut buf = [0u8; 8192];
                let n = socket.read(&mut buf).unwrap();
                assert!(std::str::from_utf8(&buf[..n]).unwrap().starts_with("GET "));
                let body = payload.to_string();
                write!(socket,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",body.len(),body).unwrap();
            }
        });
        let mut cfg = Config::fixture();
        cfg.opencode_url = format!("http://{address}");
        let cfg = Arc::new(cfg);
        let store = Arc::new(Store::open(std::path::Path::new(":memory:"))?);
        store.set_session(r#"["/tmp","ou_owner","oc_chat",""]"#, "ses_owner")?;
        let b = Bridge {
            tablet: None,
            agents: Arc::new(AgentHub::new(cfg.clone())?),
            feishu: Arc::new(Feishu::new(cfg.clone())?),
            cfg,
            store,
        };
        let j = Job {
            id: "om_cmd".into(),
            key: r#"["/tmp","ou_owner","oc_chat",""]"#.into(),
            message_id: "om_cmd".into(),
            text: "/approve per_foreign".into(),
            result: String::new(),
            sent: 0,
        };
        assert!(
            b.command(&j, None)
                .await
                .unwrap_err()
                .to_string()
                .contains("不属于")
        );
        server.join().unwrap();
        Ok(())
    }
    #[test]
    fn group_delivery_ignores_source_thread_but_private_replies_stay_private() -> Result<()> {
        let mut j = Job {
            id: "job".into(),
            message_id: "om_origin".into(),
            key: String::new(),
            text: String::new(),
            result: String::new(),
            sent: 0,
        };
        for root in ["om_first", "om_other", "om_saved_yesterday"] {
            j.key = json!(["workspace", "owner", "oc_group", root]).to_string();
            assert_eq!(destination(&j)?, "oc_group");
        }
        j.key = json!(["workspace", "owner", "oc_private", ""]).to_string();
        assert_eq!(destination(&j)?, "om_origin");
        j.key = json!(["workspace", "owner"]).to_string();
        assert!(destination(&j).is_err());
        Ok(())
    }
    #[test]
    fn utf8_chunks_are_bounded_and_lossless() {
        let s = "你好🦀\n\"".repeat(4000);
        let parts = chunks(&s);
        assert!(parts.iter().all(|p| p.len() <= 6000));
        assert_eq!(parts.concat(), s);
    }
    #[test]
    fn wechat_destination_always_targets_user_even_for_reminders() -> Result<()> {
        let mut j = Job {
            id: "wechat:42".into(),
            message_id: "wx_owner".into(),
            key: json!(["workspace", "wx_owner", "wechat", ""]).to_string(),
            text: "hi".into(),
            result: String::new(),
            sent: 0,
        };
        assert_eq!(destination(&j)?, "wx_owner");
        j.id = "reminder:r1".into();
        j.message_id = String::new();
        assert_eq!(destination(&j)?, "wx_owner");
        Ok(())
    }
    #[test]
    fn post_text_extracts_title_and_lines_for_wechat() {
        let post = json!({
            "zh_cn": {
                "title": "**日报**",
                "content": [
                    [{"tag": "text", "text": "第一行"}, {"tag": "img", "image_key": "img_1"}],
                    [{"tag": "text", "text": "- 第二行"}]
                ]
            }
        });
        assert_eq!(post_text(&post), "日报\n第一行\n• 第二行");
    }
    #[tokio::test]
    async fn wechat_delivery_sends_multi_packet_rich_reply_camera_media_and_reminders() -> Result<()>
    {
        use axum::{Json, Router, routing::post};
        use std::sync::Mutex;

        let sent = Arc::new(Mutex::new(Vec::<Value>::new()));
        let sent_s = sent.clone();
        let app = Router::new().route(
            "/ilink/bot/sendmessage",
            post(move |Json(body): Json<Value>| {
                let sent = sent_s.clone();
                async move {
                    sent.lock().unwrap().push(body);
                    Json(json!({"ret": 0}))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let base = format!("http://{addr}");

        let mut cfg = Config::fixture();
        cfg.wechat = Some(crate::config::WechatSettings {
            allowed: vec!["wx_owner".into()],
            client: crate::wechat::Client::new_for_test(&base, &format!("{base}/c2c"), "tok")?,
        });
        let cfg = Arc::new(cfg);
        let store = Arc::new(Store::open(std::path::Path::new(":memory:"))?);
        store.save_wechat_context("wx_owner", "ctx_1")?;
        let b = Bridge {
            tablet: None,
            agents: Arc::new(AgentHub::new(cfg.clone())?),
            feishu: Arc::new(Feishu::new(cfg.clone())?),
            cfg: cfg.clone(),
            store: store.clone(),
        };
        let key = crate::wechat::job_key(&cfg, "wx_owner");

        // 1. Multi-packet rich_reply: text + image + file must all be delivered before "done".
        let img = crate::wechat::Uploaded {
            file_key: "fk1".into(),
            download_param: "dp1".into(),
            aes_key_hex: "00112233445566778899aabbccddeeff".into(),
            file_size: 10,
            ciphertext_size: 16,
            media_type: crate::wechat::MEDIA_IMAGE,
        };
        let file = crate::wechat::Uploaded {
            file_key: "fk2".into(),
            download_param: "dp2".into(),
            aes_key_hex: "ffeeddccbbaa99887766554433221100".into(),
            file_size: 20,
            ciphertext_size: 32,
            media_type: crate::wechat::MEDIA_FILE,
        };
        let rich_job = Job {
            id: "wechat:rich1".into(),
            key: key.clone(),
            message_id: "wx_owner".into(),
            text: "报告".into(),
            result: String::new(),
            sent: 0,
        };
        store.insert(&rich_job)?;
        store.finish_output(
            &rich_job.id,
            "rich_reply",
            &serde_json::to_value(crate::reply::Output {
                packets: vec![
                    crate::reply::Packet {
                        kind: "text".into(),
                        content: json!({"text": "**汇总**"}),
                        token: String::new(),
                    },
                    crate::reply::Packet {
                        kind: "image".into(),
                        content: json!({"wechat": img}),
                        token: String::new(),
                    },
                    crate::reply::Packet {
                        kind: "file".into(),
                        content: json!({"wechat": file, "file_name": "report.pdf"}),
                        token: String::new(),
                    },
                ],
                fallback: "汇总".into(),
            })?,
        )?;
        for _ in 0..4 {
            b.deliver().await?;
        }
        assert!(store.jobs("replying")?.is_empty());
        {
            let msgs = sent.lock().unwrap();
            assert_eq!(msgs.len(), 3);
            assert_eq!(msgs[0]["msg"]["item_list"][0]["text_item"]["text"], "汇总");
            assert_eq!(msgs[1]["msg"]["item_list"][0]["type"], 2);
            assert_eq!(msgs[2]["msg"]["item_list"][0]["type"], 4);
            assert_eq!(
                msgs[2]["msg"]["item_list"][0]["file_item"]["file_name"],
                "report.pdf"
            );
        }

        // 2. Reminder job delivers to wx_owner (values[1]), not "wechat" (values[2]).
        let reminder = Job {
            id: "reminder:r1".into(),
            key,
            message_id: String::new(),
            text: "喝水".into(),
            result: String::new(),
            sent: 0,
        };
        store.insert(&reminder)?;
        store.finish(&reminder.id, "提醒：喝水")?;
        for _ in 0..2 {
            b.deliver().await?;
        }
        assert!(store.jobs("replying")?.is_empty());
        {
            let msgs = sent.lock().unwrap();
            assert_eq!(msgs.len(), 4);
            assert_eq!(msgs[3]["msg"]["to_user_id"], "wx_owner");
            assert_eq!(
                msgs[3]["msg"]["item_list"][0]["text_item"]["text"],
                "提醒：喝水"
            );
        }

        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn wechat_shares_feishu_p2p_session_agent_model_and_memory() -> Result<()> {
        let cfg = Arc::new(Config::fixture());
        let store = Arc::new(Store::open(std::path::Path::new(":memory:"))?);
        let b = Bridge {
            cfg: cfg.clone(),
            store: store.clone(),
            feishu: Arc::new(Feishu::new(cfg.clone())?),
            agents: Arc::new(AgentHub::new(cfg.clone())?),
            tablet: None,
        };
        let feishu_key = json!([
            cfg.workspace.to_string_lossy(),
            cfg.allowed[0],
            "oc_p2p_main",
            ""
        ])
        .to_string();
        let wechat_key = crate::wechat::job_key(&cfg, "wx_owner");

        // 尚未有飞书私聊记录时，微信回退到独立 key
        assert_eq!(b.state_key(&wechat_key)?, wechat_key);

        // 存在飞书私聊记录后，微信共享飞书的 Agent、模型、Session 与长期记忆
        let feishu_job = Job {
            id: "om_feishu_1".into(),
            key: feishu_key.clone(),
            message_id: "om_feishu_1".into(),
            text: "你好".into(),
            result: String::new(),
            sent: 0,
        };
        store.insert(&feishu_job)?;
        store.finish(&feishu_job.id, "你好")?;
        store.status(&feishu_job.id, "done")?;

        let feishu_scope = models::scope(&feishu_key)?;
        store.switch_agent_and_finish(
            &feishu_job.id,
            &feishu_scope,
            Kind::OpenRouter.id(),
            &json!({}),
        )?;
        store.status(&feishu_job.id, "done")?;
        store.set_agent_session(
            &feishu_key,
            Kind::OpenRouter.id(),
            "agent_openrouter_shared",
        )?;
        crate::memory::command(&store, &feishu_key, r#"save ["偏好","爱看科幻片"]"#)?;

        assert_eq!(b.state_key(&wechat_key)?, feishu_key);
        assert_eq!(b.selected_agent(&wechat_key)?, Kind::OpenRouter);
        assert_eq!(b.selected_model(&wechat_key)?, "openrouter/free");
        assert_eq!(
            b.session(&wechat_key)?.as_deref(),
            Some("agent_openrouter_shared")
        );

        let wechat_mem_job = Job {
            id: "wechat:mem1".into(),
            key: wechat_key.clone(),
            message_id: "wx_owner".into(),
            text: "/memory".into(),
            result: String::new(),
            sent: 0,
        };
        let mem_out = b.command(&wechat_mem_job, None).await?;
        assert!(mem_out.contains("爱看科幻片"), "{mem_out}");

        // 投递目标仍保持微信，不会误发到飞书
        assert!(crate::wechat::is_wechat(&wechat_mem_job));
        assert_eq!(destination(&wechat_mem_job)?, "wx_owner");
        Ok(())
    }
}
