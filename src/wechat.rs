//! 微信 iLink Bot 通道：扫码登录拿 bot_token，长轮询收消息，发文字/图片/文件。
//! 协议与 xiaoli（Go）的 `internal/agent/channel/wechat` 保持一致。
use crate::{
    config::Config,
    store::{Job, Store},
};
use anyhow::{Context, Result, bail};
use base64::Engine;
use md5::Digest;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

pub const DEFAULT_BASE_URL: &str = "https://ilinkai.weixin.qq.com";
const DEFAULT_CDN_BASE_URL: &str = "https://novac2c.cdn.weixin.qq.com/c2c";
const BOT_TYPE: &str = "3";
const CHANNEL_VERSION: &str = "2.4.6";
const BOT_AGENT: &str = "OpenClaw";
const ILINK_APP_ID: &str = "bot";
const ILINK_CLIENT_VERSION: &str = "132102";
/// `ret == -14`：登录态失效，需要重新扫码。
pub const SESSION_EXPIRED: i64 = -14;
const MSG_USER: i64 = 1;
const MSG_BOT: i64 = 2;
const ITEM_TEXT: i64 = 1;
const ITEM_IMAGE: i64 = 2;
const ITEM_FILE: i64 = 4;
pub const MEDIA_IMAGE: i64 = 1;
pub const MEDIA_FILE: i64 = 3;
const MAX_IMAGE_BYTES: usize = 3 * 1024 * 1024;

/// 会话 key 第三段：`[workspace, 微信用户ID, "wechat", ""]`。
pub const CHAT: &str = "wechat";
/// 微信没有卡片，让 Agent 直接给纯文本；投递时 `plain_text` 再兜底剥一遍。
pub const INSTRUCTIONS: &str = "[微信输入] 本次消息来自微信，回复也通过微信发送。微信只支持纯文字和图片：直接用自然中文纯文本回答，可以自然分段或用短横线列表；不要使用 Markdown 标题、粗体、代码块、表格，不要输出 feishu_reply 结构化 JSON 或交互卡片。需要展示代码时直接贴代码文字。";

pub fn key_is_wechat(key: &str) -> bool {
    serde_json::from_str::<Vec<String>>(key)
        .ok()
        .is_some_and(|v| v.len() == 4 && v[2] == CHAT)
}
pub fn is_wechat(j: &Job) -> bool {
    key_is_wechat(&j.key)
}
pub fn job_key(cfg: &Config, user: &str) -> String {
    json!([cfg.workspace.to_string_lossy(), user, CHAT, ""]).to_string()
}

#[derive(Debug)]
pub struct Rejected {
    pub ret: i64,
    pub message: String,
}
impl std::fmt::Display for Rejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}
impl std::error::Error for Rejected {}
fn check(v: &Value, what: &str) -> Result<()> {
    let ret = v["ret"].as_i64().unwrap_or(0);
    if ret != 0 {
        bail!(Rejected {
            ret,
            message: format!(
                "微信{what}失败 ret={ret} {}",
                v["errmsg"].as_str().unwrap_or("")
            ),
        });
    }
    Ok(())
}
pub fn is_expired(e: &anyhow::Error) -> bool {
    e.downcast_ref::<Rejected>()
        .is_some_and(|r| r.ret == SESSION_EXPIRED)
}

fn base_info() -> Value {
    json!({"channel_version": CHANNEL_VERSION, "bot_agent": BOT_AGENT})
}
fn client_id() -> String {
    format!("mr-li-wechat-{}", hex(&rand::random::<[u8; 12]>()))
}
fn generate_uin() -> String {
    base64::engine::general_purpose::STANDARD.encode(rand::random::<u32>().to_string())
}
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[derive(Clone)]
pub struct Client {
    http: reqwest::Client,
    pub base_url: String,
    cdn_base_url: String,
    token: String,
}
impl Client {
    pub fn new(base_url: &str, token: &str) -> Result<Self> {
        let base_url = if base_url.trim().is_empty() {
            DEFAULT_BASE_URL
        } else {
            base_url.trim()
        };
        let u = reqwest::Url::parse(base_url)?;
        anyhow::ensure!(u.scheme() == "https", "WECHAT_BASE_URL 必须是 https 地址");
        Self::build(base_url, DEFAULT_CDN_BASE_URL, token)
    }
    #[cfg(test)]
    pub fn new_for_test(base_url: &str, cdn_base_url: &str, token: &str) -> Result<Self> {
        Self::build(base_url, cdn_base_url, token)
    }
    fn build(base_url: &str, cdn_base_url: &str, token: &str) -> Result<Self> {
        Ok(Self {
            // 长轮询单次最长 45 秒，由调用方用 tokio 超时控制；这里只放宽整体超时。
            http: reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(10))
                .timeout(Duration::from_secs(60))
                .build()?,
            base_url: base_url.trim_end_matches('/').to_string(),
            cdn_base_url: cdn_base_url.trim_end_matches('/').to_string(),
            token: token.trim().to_string(),
        })
    }
    fn authorized(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        let req = req
            .header("AuthorizationType", "ilink_bot_token")
            .header("X-WECHAT-UIN", generate_uin())
            .header("iLink-App-Id", ILINK_APP_ID)
            .header("iLink-App-ClientVersion", ILINK_CLIENT_VERSION);
        if self.token.is_empty() {
            req
        } else {
            req.bearer_auth(&self.token)
        }
    }
    pub async fn get(&self, path: &str) -> Result<Value> {
        let resp = self
            .authorized(self.http.get(format!("{}{}", self.base_url, path)))
            .send()
            .await?;
        let status = resp.status();
        let body = resp.text().await?;
        anyhow::ensure!(
            status.is_success(),
            "微信 HTTP {status}: {}",
            truncate(&body)
        );
        Ok(serde_json::from_str(&body)?)
    }
    pub async fn post(&self, path: &str, body: &Value) -> Result<Value> {
        let resp = self
            .authorized(self.http.post(format!("{}{}", self.base_url, path)))
            .json(body)
            .send()
            .await?;
        let status = resp.status();
        let text = resp.text().await?;
        anyhow::ensure!(
            status.is_success(),
            "微信 HTTP {status}: {}",
            truncate(&text)
        );
        Ok(serde_json::from_str(&text)?)
    }
    fn message(to: &str, context_token: &str, item: Value) -> Value {
        json!({
            "to_user_id": to,
            "client_id": client_id(),
            "message_type": MSG_BOT,
            "message_state": 2,
            "context_token": context_token,
            "item_list": [item],
        })
    }
    pub async fn get_updates(&self, buf: &str) -> Result<(String, Vec<Value>)> {
        let v = self
            .post(
                "/ilink/bot/getupdates",
                &json!({"get_updates_buf": buf, "base_info": base_info()}),
            )
            .await?;
        check(&v, "拉取消息")?;
        let next = v["get_updates_buf"].as_str().unwrap_or("").to_string();
        let msgs = v["msgs"].as_array().cloned().unwrap_or_default();
        Ok((next, msgs))
    }
    pub async fn send_text(&self, to: &str, context_token: &str, text: &str) -> Result<()> {
        let v = self
            .post(
                "/ilink/bot/sendmessage",
                &json!({"msg": Self::message(to, context_token, json!({"type": ITEM_TEXT, "text_item": {"text": text}})), "base_info": base_info()}),
            )
            .await?;
        check(&v, "发送消息")
    }
    pub async fn send_typing(&self, to: &str, context_token: &str) -> Result<()> {
        let v = self
            .post(
                "/ilink/bot/getconfig",
                &json!({"ilink_user_id": to, "context_token": context_token, "base_info": base_info()}),
            )
            .await?;
        check(&v, "获取输入状态")?;
        let ticket = v["typing_ticket"]
            .as_str()
            .context("微信 getconfig 缺少 typing_ticket")?;
        let v = self
            .post(
                "/ilink/bot/sendtyping",
                &json!({"ilink_user_id": to, "typing_ticket": ticket, "status": 1, "base_info": base_info()}),
            )
            .await?;
        check(&v, "发送输入状态")
    }
    pub async fn send_image(
        &self,
        to: &str,
        context_token: &str,
        uploaded: &Uploaded,
    ) -> Result<()> {
        let item = json!({"type": ITEM_IMAGE, "image_item": {"media": media(uploaded), "mid_size": uploaded.ciphertext_size}});
        self.send_item(to, context_token, item).await
    }
    pub async fn send_file(
        &self,
        to: &str,
        context_token: &str,
        uploaded: &Uploaded,
        file_name: &str,
    ) -> Result<()> {
        let item = json!({"type": ITEM_FILE, "file_item": {"media": media(uploaded), "file_name": file_name, "len": uploaded.file_size.to_string()}});
        self.send_item(to, context_token, item).await
    }
    async fn send_item(&self, to: &str, context_token: &str, item: Value) -> Result<()> {
        let v = self
            .post(
                "/ilink/bot/sendmessage",
                &json!({"msg": Self::message(to, context_token, item), "base_info": base_info()}),
            )
            .await?;
        check(&v, "发送附件")
    }
    /// 下载并解密用户发来的图片，返回 (mime, bytes)。
    pub async fn download_image(&self, image: &Value) -> Result<(String, Vec<u8>)> {
        let media = &image["media"];
        let (key, decrypt) = image_aes_key(image)?;
        let reference = media["encrypt_query_param"].as_str().unwrap_or("").trim();
        let full_url = media["full_url"].as_str().unwrap_or("").trim();
        anyhow::ensure!(
            !reference.is_empty() || !full_url.is_empty(),
            "微信图片缺少媒体地址"
        );
        let (endpoint, bot_auth) = if !full_url.is_empty() {
            (full_url.to_string(), false)
        } else if reference.starts_with("http://") || reference.starts_with("https://") {
            (reference.to_string(), false)
        } else if reference.starts_with('/') {
            (format!("{}{}", self.base_url, reference), true)
        } else {
            (
                reqwest::Url::parse_with_params(
                    &format!("{}/download", self.cdn_base_url),
                    &[("encrypted_query_param", reference)],
                )?
                .to_string(),
                false,
            )
        };
        let mut req = self.http.get(&endpoint);
        if bot_auth {
            req = self.authorized(req);
        }
        let resp = req.send().await?;
        let status = resp.status();
        let mut bytes = Vec::new();
        let mut stream = resp.bytes_stream();
        use futures_util::StreamExt;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            anyhow::ensure!(
                bytes.len() + chunk.len() <= MAX_IMAGE_BYTES,
                "微信图片超过 3MB"
            );
            bytes.extend_from_slice(&chunk);
        }
        anyhow::ensure!(status.is_success(), "微信图片 HTTP {status}");
        if decrypt {
            bytes = decrypt_ecb(&bytes, &key)?;
        }
        let mime = crate::feishu::image_mime(&bytes).context("微信返回的资源不是支持的图片")?;
        Ok((mime.to_string(), bytes))
    }
    /// 加密并上传到微信 CDN，拿到发送时需要的引用。
    pub async fn upload_media(&self, path: &Path, to: &str, media_type: i64) -> Result<Uploaded> {
        let plain = tokio::fs::read(path)
            .await
            .with_context(|| format!("读取附件 {}", path.display()))?;
        let file_key = hex(&rand::random::<[u8; 16]>());
        let aes_key = rand::random::<[u8; 16]>();
        let aes_key_hex = hex(&aes_key);
        let raw_md5 = hex(&md5::Md5::digest(&plain));
        let encrypted = encrypt_ecb(&plain, &aes_key);
        let ciphertext_size = encrypted.len() as u64;
        let v = self
            .post(
                "/ilink/bot/getuploadurl",
                &json!({
                    "filekey": file_key, "media_type": media_type, "to_user_id": to,
                    "rawsize": plain.len(), "rawfilemd5": raw_md5, "filesize": encrypted.len(),
                    "no_need_thumb": true, "aeskey": aes_key_hex, "base_info": base_info()}),
            )
            .await?;
        check(&v, "获取上传地址")?;
        let upload_url = v["upload_full_url"].as_str().unwrap_or("").trim();
        let upload_param = v["upload_param"].as_str().unwrap_or("").trim();
        anyhow::ensure!(
            !upload_url.is_empty() || !upload_param.is_empty(),
            "微信 getuploadurl 缺少上传地址"
        );
        let endpoint = if upload_url.is_empty() {
            reqwest::Url::parse_with_params(
                &format!("{}/upload", self.cdn_base_url),
                &[
                    ("encrypted_query_param", upload_param.to_string()),
                    ("filekey", file_key.clone()),
                ],
            )?
            .to_string()
        } else {
            upload_url.to_string()
        };
        let resp = self
            .http
            .post(&endpoint)
            .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
            .body(encrypted)
            .send()
            .await?;
        let status = resp.status();
        let download_param = resp
            .headers()
            .get("X-Encrypted-Param")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let body = resp.text().await.unwrap_or_default();
        anyhow::ensure!(
            status == reqwest::StatusCode::OK,
            "微信 CDN 上传 HTTP {status}: {}",
            truncate(&body)
        );
        anyhow::ensure!(
            !download_param.is_empty(),
            "微信 CDN 上传缺少 x-encrypted-param"
        );
        Ok(Uploaded {
            file_key,
            download_param,
            aes_key_hex,
            file_size: plain.len() as u64,
            ciphertext_size,
            media_type,
        })
    }
}

fn truncate(s: &str) -> String {
    s.chars().take(300).collect()
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Uploaded {
    pub file_key: String,
    pub download_param: String,
    pub aes_key_hex: String,
    pub file_size: u64,
    pub ciphertext_size: u64,
    pub media_type: i64,
}
fn media(u: &Uploaded) -> Value {
    // 微信客户端期望的是十六进制密钥文本的 base64，不是 16 字节原始密钥的 base64。
    json!({
        "encrypt_query_param": u.download_param,
        "aes_key": base64::engine::general_purpose::STANDARD.encode(u.aes_key_hex.as_bytes()),
        "encrypt_type": 1,
    })
}

fn image_aes_key(image: &Value) -> Result<(Vec<u8>, bool)> {
    if let Some(k) = image["aeskey"].as_str().filter(|s| !s.trim().is_empty()) {
        let key = parse_hex(k.trim()).context("微信图片 aeskey 不是十六进制")?;
        anyhow::ensure!(
            key.len() == 16,
            "微信图片 aeskey 长度 {}，应为 16",
            key.len()
        );
        return Ok((key, true));
    }
    let encoded = image["media"]["aes_key"]
        .as_str()
        .or_else(|| image["aes_key"].as_str())
        .unwrap_or("")
        .trim();
    if encoded.is_empty() {
        return Ok((Vec::new(), false));
    }
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .context("微信图片 aes_key 不是 base64")?;
    if decoded.len() == 16 {
        return Ok((decoded, true));
    }
    if decoded.len() == 32
        && let Ok(key) = parse_hex(std::str::from_utf8(&decoded)?)
        && key.len() == 16
    {
        return Ok((key, true));
    }
    bail!(
        "微信图片 aes_key 解码长度 {}，应为 16 字节或 32 个十六进制字符",
        decoded.len()
    )
}
fn parse_hex(s: &str) -> Result<Vec<u8>> {
    anyhow::ensure!(
        s.len().is_multiple_of(2) && s.bytes().all(|b| b.is_ascii_hexdigit()),
        "无效十六进制"
    );
    Ok((0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect())
}

fn encrypt_ecb(plain: &[u8], key: &[u8]) -> Vec<u8> {
    use aes::cipher::{BlockEncrypt, KeyInit};
    let cipher = aes::Aes128::new_from_slice(key).expect("16 字节密钥");
    let padding = 16 - plain.len() % 16;
    let mut buf = plain.to_vec();
    buf.extend(std::iter::repeat_n(padding as u8, padding));
    for block in buf.as_chunks_mut::<16>().0 {
        cipher.encrypt_block(aes::cipher::generic_array::GenericArray::from_mut_slice(
            block,
        ));
    }
    buf
}
fn decrypt_ecb(ciphertext: &[u8], key: &[u8]) -> Result<Vec<u8>> {
    use aes::cipher::{BlockDecrypt, KeyInit};
    anyhow::ensure!(key.len() == 16, "微信密钥长度 {}，应为 16", key.len());
    anyhow::ensure!(
        !ciphertext.is_empty() && ciphertext.len().is_multiple_of(16),
        "微信密文长度 {} 不是 16 的倍数",
        ciphertext.len()
    );
    let cipher = aes::Aes128::new_from_slice(key)?;
    let mut buf = ciphertext.to_vec();
    for block in buf.as_chunks_mut::<16>().0 {
        cipher.decrypt_block(aes::cipher::generic_array::GenericArray::from_mut_slice(
            block,
        ));
    }
    let padding = *buf.last().unwrap() as usize;
    anyhow::ensure!(
        (1..=16).contains(&padding) && padding <= buf.len(),
        "微信密文填充无效"
    );
    anyhow::ensure!(
        buf[buf.len() - padding..]
            .iter()
            .all(|b| *b as usize == padding),
        "微信密文填充无效"
    );
    buf.truncate(buf.len() - padding);
    Ok(buf)
}

/// 扫码登录：返回 (bot_token, base_url)。两者都要写进 .env，签发 token 的 host 可能不是默认地址。
pub async fn login(
    mut on_qr: impl FnMut(&str),
    mut on_status: impl FnMut(&str),
) -> Result<(String, String)> {
    let c = Client::new(DEFAULT_BASE_URL, "")?;
    for _ in 0..3 {
        let v = c
            .get(&format!("/ilink/bot/get_bot_qrcode?bot_type={BOT_TYPE}"))
            .await?;
        check(&v, "获取二维码")?;
        let qr = v["qrcode"].as_str().context("微信二维码响应缺少 qrcode")?;
        if let Some(content) = v["qrcode_img_content"].as_str() {
            on_qr(content);
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(480);
        loop {
            tokio::time::sleep(Duration::from_secs(2)).await;
            if tokio::time::Instant::now() >= deadline {
                break;
            }
            let Ok(v) = c
                .get(&format!("/ilink/bot/get_qrcode_status?qrcode={qr}"))
                .await
            else {
                continue;
            };
            let status = v["status"].as_str().unwrap_or("");
            on_status(status);
            match status {
                "confirmed" => {
                    let token = v["bot_token"]
                        .as_str()
                        .context("微信登录响应缺少 bot_token")?;
                    let base = v["baseurl"]
                        .as_str()
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or(DEFAULT_BASE_URL);
                    return Ok((token.to_string(), base.to_string()));
                }
                "expired" => break,
                _ => {}
            }
        }
    }
    bail!("微信登录失败：二维码连续 3 次过期，请重新运行")
}

pub fn qr_unicode(content: &str) -> Result<String> {
    let code = qrcode::QrCode::new(content.as_bytes())?;
    Ok(code
        .render::<qrcode::render::unicode::Dense1x2>()
        .quiet_zone(true)
        .build())
}

/// `mr-li wechat-login`：终端打印二维码，扫码后输出要写进 .env 的两项。
pub async fn login_command() -> Result<()> {
    println!("正在获取二维码，请用微信扫码登录...");
    let (token, base_url) = login(
        |content| {
            match qr_unicode(content) {
                Ok(qr) => println!("{qr}"),
                Err(e) => eprintln!("二维码渲染失败：{e}"),
            }
            println!("扫码内容：{content}");
        },
        |status| match status {
            "scaned" => println!("已扫码，请在手机上确认"),
            "confirmed" => println!("登录成功"),
            "expired" => println!("二维码已过期，正在重新获取"),
            _ => {}
        },
    )
    .await?;
    println!(
        "\n请把下面两行加入部署机的 .env（Mac mini 为 ~/Services/mr-li/.env），再重启桥接：\n\nWECHAT_BOT_TOKEN={token}\nWECHAT_BASE_URL={base_url}\n\n白名单：先用微信给机器人发一条消息，桥接日志会打印你的用户 ID，把它填到 WECHAT_ALLOWED_USER_IDS。"
    );
    Ok(())
}

/// 消息正文：第一条文字 + 所有图片。文件/语音暂不接入。
pub fn content(msg: &Value) -> (String, Vec<Value>) {
    let mut text = String::new();
    let mut images = Vec::new();
    for item in msg["item_list"].as_array().into_iter().flatten() {
        match item["type"].as_i64() {
            Some(ITEM_TEXT) => {
                if text.is_empty() {
                    text = item["text_item"]["text"].as_str().unwrap_or("").to_string();
                }
            }
            Some(ITEM_IMAGE) => images.push(item["image_item"].clone()),
            _ => {}
        }
    }
    (text, images)
}

/// 长轮询主循环。登录态失效时返回带 `Rejected { ret: -14 }` 的错误，由调用方退避并提醒。
pub async fn run(cfg: Arc<Config>, store: Arc<Store>) -> Result<()> {
    let settings = cfg.wechat.as_ref().context("微信未启用")?;
    tracing::info!(base_url=%settings.client.base_url, "微信长轮询已启动");
    let mut buf = String::new();
    loop {
        let polled =
            tokio::time::timeout(Duration::from_secs(50), settings.client.get_updates(&buf)).await;
        let (next, msgs) = match polled {
            Err(_) => continue,
            Ok(Err(e)) if is_expired(&e) => return Err(e),
            Ok(Err(e)) => {
                tracing::warn!(error=%e, "微信拉取失败，5 秒后重试");
                tokio::time::sleep(Duration::from_secs(5)).await;
                continue;
            }
            Ok(Ok(v)) => v,
        };
        if !next.is_empty() {
            buf = next;
        }
        for msg in msgs {
            if msg["message_type"].as_i64() != Some(MSG_USER) {
                continue;
            }
            if let Err(e) = handle(&cfg, &store, &settings.client, &msg).await {
                tracing::warn!(error=%e, "微信消息处理失败");
            }
        }
    }
}

async fn handle(cfg: &Config, store: &Store, client: &Client, msg: &Value) -> Result<()> {
    let from = msg["from_user_id"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_string();
    let to = msg["to_user_id"].as_str().unwrap_or("").trim().to_string();
    let context_token = msg["context_token"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_string();
    anyhow::ensure!(
        !from.is_empty() && !to.is_empty() && !context_token.is_empty(),
        "微信消息缺少 from/to/context_token"
    );
    store.save_wechat_context(&from, &context_token)?;
    let (text, images) = content(msg);
    let items = msg["item_list"].as_array().map(Vec::len).unwrap_or(0);
    tracing::info!(from=%from, text=%text, "微信消息");
    let settings = cfg.wechat.as_ref().context("微信未启用")?;
    if !settings.allowed.contains(&from) {
        tracing::warn!(from=%from, "微信用户不在 WECHAT_ALLOWED_USER_IDS 白名单");
        let _ = client
            .send_text(
                &from,
                &context_token,
                &format!("这个微信账号还没有授权。请把下面的用户 ID 加到 WECHAT_ALLOWED_USER_IDS 后重试。\n你的 ID：{from}"),
            )
            .await;
        return Ok(());
    }
    let mut job_text = text.trim().to_string();
    if job_text.is_empty() {
        if images.is_empty() {
            if items > 0 {
                let _ = client
                    .send_text(&from, &context_token, "微信端暂时只支持文字和图片。")
                    .await;
            }
            return Ok(());
        }
        job_text = "请查看这张图片。".into();
    }
    anyhow::ensure!(job_text.len() <= 64 * 1024, "文本过长");
    let id = msg["message_id"]
        .as_i64()
        .context("微信消息缺少 message_id")?;
    let job = Job {
        id: format!("wechat:{id}"),
        key: job_key(cfg, &from),
        message_id: from.clone(),
        text: job_text,
        result: String::new(),
        sent: 0,
    };
    // 图片在入队前落盘：队列串行执行，等轮到时 CDN 链接可能已失效。
    let mut cached = msg.clone();
    cached["wechat_images"] = json!([]);
    for (i, image) in images.iter().enumerate() {
        let downloaded = match client.download_image(image).await {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!(error=%e, "微信图片下载失败");
                if text.trim().is_empty() {
                    let _ = client
                        .send_text(&from, &context_token, "我现在还无法读取这张微信图片。")
                        .await;
                    return Ok(());
                }
                continue;
            }
        };
        let path = store_image(cfg, id, i, &downloaded)?;
        cached["wechat_images"]
            .as_array_mut()
            .context("wechat_images 不是数组")?
            .push(json!({"path": path.to_string_lossy(), "mime": downloaded.0}));
    }
    store.save_incoming(&job.id, &cached)?;
    store.insert(&job)?;
    Ok(())
}

fn store_image(
    cfg: &Config,
    id: i64,
    index: usize,
    (mime, bytes): &(String, Vec<u8>),
) -> Result<PathBuf> {
    let dir = cfg.data_dir.join("wechat");
    std::fs::create_dir_all(&dir)?;
    let ext = mime.split('/').next_back().unwrap_or("jpeg");
    let path = dir.join(format!("{id}-{index}.{ext}"));
    std::fs::write(&path, bytes)?;
    Ok(path)
}

/// 读取入队时落盘的图片，转成 Agent 使用的 data URL；读完即删。
pub async fn incoming_images(store: &Store, job: &Job) -> Result<Vec<Value>> {
    let Some(cached) = store.incoming(&job.id)? else {
        return Ok(vec![]);
    };
    let mut files = Vec::new();
    for image in cached["wechat_images"].as_array().into_iter().flatten() {
        let path = PathBuf::from(image["path"].as_str().context("微信图片路径缺失")?);
        let mime = image["mime"].as_str().unwrap_or("image/jpeg");
        let bytes = match tokio::fs::read(&path).await {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        };
        anyhow::ensure!(files.len() < 8, "单次最多接收 8 张图片");
        files.push(json!({
            "uri": format!("data:{mime};base64,{}", base64::engine::general_purpose::STANDARD.encode(bytes)),
            "mime": mime,
        }));
        let _ = std::fs::remove_file(&path);
    }
    Ok(files)
}

/// 微信只显示纯文本：去掉 Markdown 标记但保留内容。
pub fn plain_text(markdown: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut in_fence = false;
    for raw in markdown.lines() {
        let line = raw.trim_end();
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            out.push(line.to_owned());
            continue;
        }
        if is_rule(trimmed) {
            continue;
        }
        if trimmed.is_empty() {
            if out.last().is_some_and(|l| !l.is_empty()) {
                out.push(String::new());
            }
            continue;
        }
        let s = trimmed.strip_prefix("> ").unwrap_or(trimmed);
        let s = s.trim_start_matches('#').trim_start();
        let s = replace_links(s)
            .replace("**", "")
            .replace("__", "")
            .replace('`', "");
        let s = if s.starts_with('|') {
            let row = table_row(&s);
            if row.is_empty() {
                continue;
            }
            row
        } else {
            list_marker(&s)
        };
        out.push(s);
    }
    let mut result = String::new();
    let mut blanks = 0;
    for line in out {
        if line.is_empty() {
            blanks += 1;
            if blanks >= 2 {
                continue;
            }
        } else {
            blanks = 0;
        }
        if !result.is_empty() {
            result.push('\n');
        }
        result.push_str(&line);
    }
    result.trim().to_owned()
}
fn is_rule(s: &str) -> bool {
    let t: String = s.chars().filter(|c| !c.is_whitespace()).collect();
    t.len() >= 3
        && (t.chars().all(|c| c == '-')
            || t.chars().all(|c| c == '*')
            || t.chars().all(|c| c == '_'))
}
fn replace_links(s: &str) -> String {
    let mut out = String::new();
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let is_image = b[i] == b'!' && i + 1 < b.len() && b[i + 1] == b'[';
        let bracket = if is_image { i + 1 } else { i };
        if b[bracket] == b'['
            && let Some(close) = s[bracket..].find("](")
            && let Some(end) = s[bracket + close + 2..].find(')')
        {
            let text = &s[bracket + 1..bracket + close];
            let url = &s[bracket + close + 2..bracket + close + 2 + end];
            if is_image || text.is_empty() || text == url {
                out.push_str(url);
            } else {
                out.push_str(&format!("{text}（{url}）"));
            }
            i = bracket + close + 2 + end + 1;
            continue;
        }
        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}
fn table_row(s: &str) -> String {
    let inner = s.trim_matches('|');
    let cells: Vec<String> = inner.split('|').map(|c| c.trim().to_string()).collect();
    if cells
        .iter()
        .all(|c| c.is_empty() || c.chars().all(|ch| ch == '-' || ch == ':'))
    {
        return String::new();
    }
    cells.join(" · ")
}
fn list_marker(s: &str) -> String {
    for marker in ["- ", "* ", "+ "] {
        if let Some(rest) = s.strip_prefix(marker) {
            return format!("• {rest}");
        }
    }
    s.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> Arc<Config> {
        let mut c = Config::fixture();
        c.wechat = Some(crate::config::WechatSettings {
            allowed: vec!["wx_owner".into()],
            client: Client::new(DEFAULT_BASE_URL, "test-token").unwrap(),
        });
        Arc::new(c)
    }

    #[test]
    fn plain_text_strips_markdown_but_keeps_content() {
        let md = "# 标题\n\n这是 **重点** 和 `code`，看 [链接](https://a.b/c)。\n- 第一项\n- 第二项\n\n| a | b |\n|---|---|\n| 1 | 2 |\n\n> 引用\n```rust\nfn main() {}\n```\n---\n![图](https://x/y.png)";
        assert_eq!(
            plain_text(md),
            "标题\n\n这是 重点 和 code，看 链接（https://a.b/c）。\n• 第一项\n• 第二项\n\na · b\n1 · 2\n\n引用\nfn main() {}\nhttps://x/y.png"
        );
        assert_eq!(plain_text(" plain \n\n\n\n text "), "plain\n\ntext");
        assert_eq!(
            plain_text("__init__ 和 snake_case_name"),
            "init 和 snake_case_name"
        );
    }

    #[test]
    fn keys_mark_wechat_jobs() {
        let cfg = cfg();
        let key = job_key(&cfg, "wx_owner");
        assert!(key_is_wechat(&key));
        assert!(!key_is_wechat(r#"["ws","ou_owner","oc_chat",""]"#));
        let job = Job {
            id: "wechat:1".into(),
            key: key.clone(),
            message_id: "wx_owner".into(),
            text: "hi".into(),
            result: String::new(),
            sent: 0,
        };
        assert!(is_wechat(&job));
    }

    #[test]
    fn content_extracts_first_text_and_images() {
        let msg = json!({"message_type": 1, "item_list": [
            {"type": 1, "text_item": {"text": "hello"}},
            {"type": 1, "text_item": {"text": "second"}},
            {"type": 2, "image_item": {"media": {"encrypt_query_param": "x"}}},
            {"type": 4, "file_item": {"file_name": "a.pdf"}}
        ]});
        let (text, images) = content(&msg);
        assert_eq!(text, "hello");
        assert_eq!(images.len(), 1);
        assert_eq!(images[0]["media"]["encrypt_query_param"], "x");
    }

    #[test]
    fn aes_ecb_roundtrip_and_pkcs7() {
        let key = [7u8; 16];
        for len in [0usize, 1, 15, 16, 17, 100] {
            let plain: Vec<u8> = (0..len).map(|i| i as u8).collect();
            let enc = encrypt_ecb(&plain, &key);
            assert_eq!(enc.len() % 16, 0);
            assert!(enc.len() > len);
            assert_eq!(decrypt_ecb(&enc, &key).unwrap(), plain);
        }
        let mut bad = encrypt_ecb(b"abc", &key);
        *bad.last_mut().unwrap() = 0;
        assert!(decrypt_ecb(&bad, &key).is_err());
        assert!(decrypt_ecb(&[0u8; 15], &key).is_err());
    }

    #[test]
    fn image_key_accepts_hex_and_base64_forms() {
        let key = [1u8, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
        let hex = hex(&key);
        let (k, d) = image_aes_key(&json!({"aeskey": hex})).unwrap();
        assert!(d);
        assert_eq!(k, key);
        let b64 = base64::engine::general_purpose::STANDARD.encode(key);
        let (k, d) = image_aes_key(&json!({"media": {"aes_key": b64}})).unwrap();
        assert!(d);
        assert_eq!(k, key);
        let b64_hex = base64::engine::general_purpose::STANDARD.encode(hex.as_bytes());
        let (k, _) = image_aes_key(&json!({"media": {"aes_key": b64_hex}})).unwrap();
        assert_eq!(k, key);
        assert_eq!(
            image_aes_key(&json!({})).unwrap(),
            (Vec::<u8>::new(), false)
        );
        assert!(image_aes_key(&json!({"aeskey": "zz"})).is_err());
    }

    #[test]
    fn send_text_body_shape() {
        let v = Client::message(
            "u1",
            "ctx",
            json!({"type": ITEM_TEXT, "text_item": {"text": "hi"}}),
        );
        assert_eq!(v["to_user_id"], "u1");
        assert_eq!(v["message_type"], 2);
        assert_eq!(v["message_state"], 2);
        assert_eq!(v["context_token"], "ctx");
        assert!(v["from_user_id"].is_null());
        assert!(
            v["client_id"]
                .as_str()
                .unwrap()
                .starts_with("mr-li-wechat-")
        );
    }

    #[test]
    fn media_encodes_hex_key_as_base64_text() {
        let u = Uploaded {
            file_key: "fk".into(),
            download_param: "dp".into(),
            aes_key_hex: "00112233445566778899aabbccddeeff".into(),
            file_size: 10,
            ciphertext_size: 16,
            media_type: MEDIA_IMAGE,
        };
        let m = media(&u);
        assert_eq!(m["encrypt_query_param"], "dp");
        assert_eq!(m["encrypt_type"], 1);
        assert_eq!(
            m["aes_key"],
            base64::engine::general_purpose::STANDARD.encode(u.aes_key_hex.as_bytes())
        );
    }

    #[tokio::test]
    async fn incoming_images_reads_cached_files_and_deletes_them() -> Result<()> {
        let store = Store::open(std::path::Path::new(":memory:"))?;
        let dir = std::env::temp_dir().join(format!("mr-li-wechat-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir)?;
        let mut png = std::fs::File::create(dir.join("1-0.png"))?;
        std::io::Write::write_all(
            &mut png,
            &[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0],
        )?;
        drop(png);
        let job = Job {
            id: "wechat:1".into(),
            key: job_key(&cfg(), "wx_owner"),
            message_id: "wx_owner".into(),
            text: String::new(),
            result: String::new(),
            sent: 0,
        };
        store.save_incoming(
            &job.id,
            &json!({"wechat_images": [{"path": dir.join("1-0.png").to_string_lossy(), "mime": "image/png"}]}),
        )?;
        let files = incoming_images(&store, &job).await?;
        assert_eq!(files.len(), 1);
        assert!(
            files[0]["uri"]
                .as_str()
                .unwrap()
                .starts_with("data:image/png;base64,")
        );
        assert!(!dir.join("1-0.png").exists());
        assert!(incoming_images(&store, &job).await?.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn store_keeps_latest_wechat_context_and_finds_feishu_chat() -> Result<()> {
        let store = Store::open(std::path::Path::new(":memory:"))?;
        assert_eq!(store.wechat_context("wx")?, None);
        store.save_wechat_context("wx", "t1")?;
        store.save_wechat_context("wx", "t2")?;
        assert_eq!(store.wechat_context("wx")?, Some("t2".into()));
        let mut cfg = Config::fixture();
        cfg.workspace = std::env::temp_dir();
        let cfg = Arc::new(cfg);
        let mut group = Job {
            id: "om_g".into(),
            key: json!([
                cfg.workspace.to_string_lossy(),
                "ou_owner",
                "oc_group",
                "om_root"
            ])
            .to_string(),
            message_id: "om_g".into(),
            text: "x".into(),
            result: String::new(),
            sent: 0,
        };
        store.insert(&group)?;
        store.status(&group.id, "done")?;
        assert_eq!(store.latest_feishu_chat(&cfg.allowed)?, None);
        group.id = "om_p".into();
        group.key = json!([cfg.workspace.to_string_lossy(), "ou_owner", "oc_p2p", ""]).to_string();
        group.message_id = "om_p".into();
        store.insert(&group)?;
        store.status(&group.id, "done")?;
        assert_eq!(
            store.latest_feishu_chat(&cfg.allowed)?,
            Some("oc_p2p".into())
        );
        assert_eq!(store.latest_feishu_chat(&["ou_other".into()])?, None);
        Ok(())
    }

    #[test]
    fn qr_renders_unicode() {
        let qr = qr_unicode("https://example.com/login").unwrap();
        // Dense1x2 packs two vertical modules per line.
        assert!(qr.lines().count() >= 11);
        assert!(qr.lines().next().unwrap().chars().count() >= 21);
    }

    #[test]
    fn client_requires_https_and_trims_url_and_token() {
        assert!(Client::new("http://ilinkai.weixin.qq.com", "tok").is_err());
        let c = Client::new("https://ilinkai.weixin.qq.com/", "  tok  ").unwrap();
        assert_eq!(c.base_url, "https://ilinkai.weixin.qq.com");
        assert_eq!(c.token, "tok");
    }

    #[test]
    fn rejected_session_expired_is_detected() {
        let expired = check(&json!({"ret": -14, "errmsg": "expired"}), "测试").unwrap_err();
        assert!(is_expired(&expired));
        let other = check(&json!({"ret": -1, "errmsg": "boom"}), "测试").unwrap_err();
        assert!(!is_expired(&other));
        assert!(check(&json!({"ret": 0}), "测试").is_ok());
    }

    #[tokio::test]
    async fn client_upload_download_and_handle_work_against_mock_server() -> Result<()> {
        use axum::{
            Json, Router,
            body::Bytes,
            extract::State,
            http::{HeaderMap, StatusCode},
            response::IntoResponse,
            routing::{get, post},
        };
        use std::sync::Mutex;

        let sent = Arc::new(Mutex::new(Vec::<Value>::new()));
        let uploaded_cipher = Arc::new(Mutex::new(Vec::<u8>::new()));
        let uploaded_key = Arc::new(Mutex::new(String::new()));
        let png: Vec<u8> = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 1, 2, 3, 4];
        let relative_png = png.clone();
        let relative_key = [9u8; 16];
        let relative_cipher = encrypt_ecb(&relative_png, &relative_key);

        let sent_s = sent.clone();
        let cipher_s = uploaded_cipher.clone();
        let key_s = uploaded_key.clone();
        let rel_cipher_s = relative_cipher.clone();

        let app = Router::new()
            .route(
                "/ilink/bot/sendmessage",
                post({
                    let sent = sent_s.clone();
                    move |Json(body): Json<Value>| {
                        let sent = sent.clone();
                        async move {
                            sent.lock().unwrap().push(body);
                            Json(json!({"ret": 0}))
                        }
                    }
                }),
            )
            .route(
                "/ilink/bot/getuploadurl",
                post({
                    let key_s = key_s.clone();
                    move |Json(body): Json<Value>| {
                        let key_s = key_s.clone();
                        async move {
                            *key_s.lock().unwrap() =
                                body["aeskey"].as_str().unwrap_or("").to_string();
                            Json(json!({"ret": 0, "upload_param": "up_param"}))
                        }
                    }
                }),
            )
            .route(
                "/c2c/upload",
                post({
                    let cipher_s = cipher_s.clone();
                    move |body: Bytes| {
                        let cipher_s = cipher_s.clone();
                        async move {
                            *cipher_s.lock().unwrap() = body.to_vec();
                            let mut headers = HeaderMap::new();
                            headers.insert("X-Encrypted-Param", "dl_param".parse().unwrap());
                            (StatusCode::OK, headers, "ok")
                        }
                    }
                }),
            )
            .route(
                "/c2c/download",
                get({
                    let cipher_s = cipher_s.clone();
                    move || {
                        let cipher_s = cipher_s.clone();
                        async move { cipher_s.lock().unwrap().clone() }
                    }
                }),
            )
            .route(
                "/media/relative",
                get({
                    move |headers: HeaderMap, State(cipher): State<Vec<u8>>| async move {
                        assert_eq!(
                            headers.get("authorization").and_then(|v| v.to_str().ok()),
                            Some("Bearer test-token")
                        );
                        cipher.into_response()
                    }
                }),
            )
            .with_state(rel_cipher_s);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let base = format!("http://{addr}");
        let client = Client::new_for_test(&base, &format!("{base}/c2c"), "test-token")?;

        // 1. Upload PNG and download it back from CDN (AES-128-ECB roundtrip).
        let dir = std::env::temp_dir().join(format!("mr-li-wechat-rt-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir)?;
        let img_path = dir.join("sample.png");
        std::fs::write(&img_path, &png)?;
        let up = client
            .upload_media(&img_path, "wx_owner", MEDIA_IMAGE)
            .await?;
        assert_eq!(up.download_param, "dl_param");
        assert_eq!(up.aes_key_hex, *uploaded_key.lock().unwrap());
        let (mime, decrypted) = client.download_image(&json!({"media": media(&up)})).await?;
        assert_eq!(mime, "image/png");
        assert_eq!(decrypted, png);

        // 2. Download via relative `/media/relative` path preserves leading slash & auth header.
        let (mime2, decrypted2) = client
            .download_image(&json!({
                "aeskey": hex(&relative_key),
                "media": {"encrypt_query_param": "/media/relative"}
            }))
            .await?;
        assert_eq!(mime2, "image/png");
        assert_eq!(decrypted2, png);

        // 3. handle() rejects stranger and enqueues allowed user.
        let mut c = Config::fixture();
        c.data_dir = dir.clone();
        c.wechat = Some(crate::config::WechatSettings {
            allowed: vec!["wx_owner".into()],
            client: client.clone(),
        });
        let store = Store::open(std::path::Path::new(":memory:"))?;
        handle(
            &c,
            &store,
            &client,
            &json!({
                "message_id": 100,
                "message_type": 1,
                "from_user_id": "wx_stranger",
                "to_user_id": "bot",
                "context_token": "ctx_s",
                "item_list": [{"type": 1, "text_item": {"text": "hi"}}]
            }),
        )
        .await?;
        assert!(store.jobs("queued")?.is_empty());
        assert_eq!(sent.lock().unwrap().len(), 1);
        assert!(
            sent.lock().unwrap()[0]["msg"]["item_list"][0]["text_item"]["text"]
                .as_str()
                .unwrap()
                .contains("wx_stranger")
        );

        handle(
            &c,
            &store,
            &client,
            &json!({
                "message_id": 101,
                "message_type": 1,
                "from_user_id": "wx_owner",
                "to_user_id": "bot",
                "context_token": "ctx_o",
                "item_list": [{"type": 1, "text_item": {"text": "你好"}}]
            }),
        )
        .await?;
        let queued = store.jobs("queued")?;
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].id, "wechat:101");
        assert_eq!(queued[0].text, "你好");
        assert_eq!(store.wechat_context("wx_owner")?, Some("ctx_o".into()));

        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
