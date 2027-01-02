use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use crate::config::Config;
use crate::download::{ProxyMode, format_bytes, resolve_proxy};

pub const SEARCH_HELP: &str = "/search <关键词>  聚合搜索 torrentGalaxy 与 TheRarBg 的种子磁力链接（去重按做种数排序，任一站点可用即返回）\n\
     /search preview <编号>  查看最近搜索结果的画质截图与编码参数（别名：/search 截图 <编号>）\n\
     别名：/torrents <关键词>；也可在 /download 中使用：/download search <关键词>、/download preview <编号>";

const DEFAULT_BASE_URL: &str = "https://torrentgalaxy.net";
const DEFAULT_THERARBG_BASE_URL: &str = "https://therarbg.to";
const SOURCE_TORRENTGALAXY: &str = "torrentGalaxy";
const SOURCE_THERARBG: &str = "TheRarBg";
const SOURCE_BOTH: &str = "torrentGalaxy + TheRarBg";
const THUMB_BASE_URL: &str = "https://i.rar.pics";
const DEFAULT_LIMIT: usize = 8;
const MAX_LIMIT: usize = 10;
const FETCH_PER_SOURCE: usize = 15;
const MAX_SCREENSHOTS: usize = 4;
const MAX_QUERY_CHARS: usize = 150;
const MAX_IMAGE_BYTES: usize = 9 * 1024 * 1024;
const MAX_FEISHU_IMAGE_WIDTH: u32 = 1280;
const GLOBAL_CACHE_KEY: &str = "";

static SEARCH_CACHE: OnceLock<Mutex<HashMap<String, Vec<TorrentHit>>>> = OnceLock::new();

fn search_cache() -> &'static Mutex<HashMap<String, Vec<TorrentHit>>> {
    SEARCH_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn cache_results(session_key: &str, hits: &[TorrentHit]) {
    if hits.is_empty() {
        return;
    }
    let mut map = search_cache().lock().unwrap();
    if !session_key.is_empty() {
        map.insert(session_key.to_owned(), hits.to_vec());
    }
    map.insert(GLOBAL_CACHE_KEY.to_owned(), hits.to_vec());
}

/// 识别纯编号参数（如 `1`、`#1`），返回 1-based 序号。
pub fn parse_index(token: &str) -> Option<usize> {
    let trimmed = token.trim().strip_prefix('#').unwrap_or(token.trim());
    if trimmed.is_empty() || !trimmed.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let n: usize = trimmed.parse().ok()?;
    (1..=100).contains(&n).then_some(n)
}

/// 解析 `/search preview <编号>` 或 `/search 截图 <编号>` 参数，返回 1-based 序号。
pub fn parse_preview_arg(args: &str) -> Option<usize> {
    let mut parts = args.split_whitespace();
    let sub = parts.next()?;
    if !matches!(
        sub.to_ascii_lowercase().as_str(),
        "preview" | "screen" | "screens" | "screenshot" | "screenshots" | "截图" | "画质" | "预览"
    ) {
        return None;
    }
    let idx_token = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    parse_index(idx_token)
}

pub fn resolve_cached_index(session_key: &str, index: usize) -> Result<TorrentHit> {
    let map = search_cache().lock().unwrap();
    let hits = if !session_key.is_empty() {
        map.get(session_key).or_else(|| map.get(GLOBAL_CACHE_KEY))
    } else {
        map.get(GLOBAL_CACHE_KEY)
    };
    let Some(hits) = hits.filter(|h| !h.is_empty()) else {
        bail!("当前没有最近的种子搜索记录，请先用 /search <关键词> 搜索后再按编号下载");
    };
    if index == 0 || index > hits.len() {
        bail!(
            "编号 {index} 超出最近搜索结果范围（共 {} 条，请输入 1–{}）",
            hits.len(),
            hits.len()
        );
    }
    Ok(hits[index - 1].clone())
}

pub fn lookup_cached_by_magnet(session_key: &str, magnet: &str) -> Option<TorrentHit> {
    let map = search_cache().lock().unwrap();
    let find_in = |hits: &Vec<TorrentHit>| hits.iter().find(|h| h.magnet == magnet).cloned();
    if !session_key.is_empty()
        && let Some(hit) = map.get(session_key).and_then(find_in)
    {
        return Some(hit);
    }
    map.get(GLOBAL_CACHE_KEY).and_then(find_in)
}
const MAGNET_TRACKERS: [&str; 4] = [
    "udp://tracker.opentrackr.org:1337/announce",
    "udp://open.stealth.si:80/announce",
    "http://tracker2.dler.org:80/announce",
    "udp://open.demonii.com:1337/announce",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TorrentHit {
    #[serde(default)]
    pub pk: String,
    pub title: String,
    pub infohash: String,
    pub size: u64,
    pub seeders: u64,
    pub leechers: u64,
    pub category: String,
    #[serde(default)]
    pub thumbnail: String,
    pub magnet: String,
    #[serde(default)]
    pub source: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchOutcome {
    pub hits: Vec<TorrentHit>,
    pub total: u64,
    pub succeeded_sources: Vec<String>,
    pub failed_sources: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TorrentDetail {
    pub pk: String,
    pub title: String,
    pub size: u64,
    pub seeders: u64,
    pub leechers: u64,
    pub category: String,
    pub descr: String,
    pub quality_lines: Vec<String>,
    pub screenshots: Vec<String>,
    pub thumbnail: String,
    pub files_count: usize,
    pub magnet: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TorrentSearchCardSpec {
    pub query: String,
    pub total: usize,
    pub hits: Vec<TorrentHit>,
    #[serde(default)]
    pub started: HashMap<String, String>,
    #[serde(default)]
    pub notice: String,
    #[serde(default)]
    pub sources: Vec<String>,
}

fn encode_component(text: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::new();
    for b in text.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(*b, b'-' | b'.' | b'_' | b'~') {
            out.push(*b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    out
}

fn magnet_url(infohash: &str, title: &str) -> String {
    let short_title: String = title.chars().take(60).collect();
    let mut s = format!(
        "magnet:?xt=urn:btih:{infohash}&dn={}",
        encode_component(&short_title)
    );
    for tr in MAGNET_TRACKERS {
        s.push_str("&tr=");
        s.push_str(&encode_component(tr));
    }
    s
}

fn number_field(v: &Value, key: &str) -> u64 {
    v.get(key)
        .and_then(|x| x.as_u64().or_else(|| x.as_str()?.parse().ok()))
        .unwrap_or(0)
}

pub fn parse_results(v: &Value, limit: usize) -> Vec<TorrentHit> {
    let Some(rows) = v["results"].as_array() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for r in rows {
        let infohash = r["h"].as_str().unwrap_or("").trim().to_ascii_uppercase();
        let title = r["n"].as_str().unwrap_or("").trim().to_owned();
        if infohash.len() != 40
            || !infohash.chars().all(|c| c.is_ascii_hexdigit())
            || title.is_empty()
        {
            continue;
        }
        let magnet = magnet_url(&infohash, &title);
        let pk = r["pk"].as_str().unwrap_or("").trim().to_owned();
        let thumbnail = normalize_image_url(r["t"].as_str().unwrap_or(""));
        out.push(TorrentHit {
            pk,
            title,
            infohash,
            size: number_field(r, "s"),
            seeders: number_field(r, "se"),
            leechers: number_field(r, "le"),
            category: r["c"].as_str().unwrap_or("").to_owned(),
            thumbnail,
            magnet,
            source: SOURCE_TORRENTGALAXY.to_owned(),
        });
        if out.len() >= limit.clamp(1, 50) {
            break;
        }
    }
    out
}

pub fn is_imdb_id(query: &str) -> bool {
    let q = query.trim();
    let Some(rest) = q.strip_prefix("tt").or_else(|| q.strip_prefix("TT")) else {
        return false;
    };
    (7..=9).contains(&rest.len()) && rest.bytes().all(|b| b.is_ascii_digit())
}

pub fn parse_therarbg_results(v: &Value, limit: usize) -> Vec<TorrentHit> {
    let Some(rows) = v["results"].as_array() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for r in rows {
        if r["verifile"]
            .as_str()
            .is_some_and(|s| s.eq_ignore_ascii_case("failed"))
        {
            continue;
        }
        let infohash = r["infoHash"]
            .as_str()
            .or_else(|| r["h"].as_str())
            .unwrap_or("")
            .trim()
            .to_ascii_uppercase();
        let title = r["name"]
            .as_str()
            .or_else(|| r["n"].as_str())
            .unwrap_or("")
            .trim()
            .to_owned();
        if infohash.len() != 40
            || !infohash.chars().all(|c| c.is_ascii_hexdigit())
            || title.is_empty()
        {
            continue;
        }
        let magnet = magnet_url(&infohash, &title);
        let pk = r["id"]
            .as_str()
            .or_else(|| r["pk"].as_str())
            .unwrap_or("")
            .trim()
            .to_owned();
        let thumbnail = normalize_image_url(
            r["thumbnail"]
                .as_str()
                .or_else(|| r["t"].as_str())
                .unwrap_or(""),
        );
        let size = number_field(r, "size").max(number_field(r, "s"));
        let seeders = number_field(r, "seeders").max(number_field(r, "se"));
        let leechers = number_field(r, "leechers").max(number_field(r, "le"));
        let category = r["category"]
            .as_str()
            .or_else(|| r["c"].as_str())
            .unwrap_or("")
            .to_owned();
        out.push(TorrentHit {
            pk,
            title,
            infohash,
            size,
            seeders,
            leechers,
            category,
            thumbnail,
            magnet,
            source: SOURCE_THERARBG.to_owned(),
        });
        if out.len() >= limit.clamp(1, 50) {
            break;
        }
    }
    out
}

pub async fn search_therarbg_with(
    client: &reqwest::Client,
    base_url: &str,
    api_key: Option<&str>,
    query: &str,
    limit: usize,
) -> Result<(Vec<TorrentHit>, u64)> {
    let trimmed = query.trim();
    ensure!(!trimmed.is_empty(), "搜索关键词不能为空");
    let fetch_limit = limit.clamp(1, 50);
    let url = format!("{}/api/v1/search/", base_url.trim_end_matches('/'));
    let limit_str = fetch_limit.to_string();
    let mut params: Vec<(&str, String)> = Vec::with_capacity(4);
    if is_imdb_id(trimmed) {
        params.push(("imdb", trimmed.to_ascii_lowercase()));
    } else {
        params.push(("q", trimmed.to_owned()));
    }
    params.push(("sort", "seeders".to_owned()));
    params.push(("clean", "1".to_owned()));
    params.push(("limit", limit_str));

    let mut req = client
        .get(&url)
        .query(&params)
        .header(
            reqwest::header::USER_AGENT,
            "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36",
        )
        .header(reqwest::header::ACCEPT, "application/json");
    if let Some(key) = api_key.map(str::trim).filter(|s| !s.is_empty()) {
        req = req.header("X-Api-Key", key);
    }
    let resp = req
        .send()
        .await
        .context("请求 TheRarBg 失败或超时（外网搜索需要本地 Clash 代理可用）")?
        .error_for_status()
        .context("TheRarBg 返回 HTTP 错误状态")?;
    let bytes = resp.bytes().await.context("读取 TheRarBg 响应失败")?;
    let v: Value = serde_json::from_slice(&bytes).with_context(|| {
        let head: String = String::from_utf8_lossy(&bytes).chars().take(80).collect();
        format!("TheRarBg 未返回有效 JSON：{head}")
    })?;
    let total = number_field(&v, "total").max(v["count"].as_u64().unwrap_or(0));
    Ok((parse_therarbg_results(&v, fetch_limit), total))
}

fn merge_source_label(existing: &str, incoming: &str) -> String {
    let e = existing.trim();
    let i = incoming.trim();
    if e.is_empty() {
        return i.to_owned();
    }
    if i.is_empty() || e == i || e == SOURCE_BOTH {
        return e.to_owned();
    }
    if (e.contains(SOURCE_TORRENTGALAXY) && i.contains(SOURCE_THERARBG))
        || (e.contains(SOURCE_THERARBG) && i.contains(SOURCE_TORRENTGALAXY))
    {
        return SOURCE_BOTH.to_owned();
    }
    format!("{e} + {i}")
}

/// 聚合 torrentGalaxy 与 TheRarBg 的搜索结果：
/// - 弱依赖：任一站点成功即视为成功，仅两个站点都失败时才返回错误；
/// - 按 infohash 去重并合并元数据（取更高做种/下载数）；
/// - 统一按做种数降序、下载数降序、体积降序排序，截取前 `limit` 条。
pub fn aggregate_results(
    tg_res: Result<(Vec<TorrentHit>, u64)>,
    trb_res: Result<(Vec<TorrentHit>, u64)>,
    limit: usize,
) -> Result<SearchOutcome> {
    let mut succeeded_sources = Vec::new();
    let mut failed_sources = Vec::new();
    let mut total_sum: u64 = 0;
    let mut by_hash: HashMap<String, TorrentHit> = HashMap::new();

    let mut ingest = |source: &str, res: Result<(Vec<TorrentHit>, u64)>| -> Option<anyhow::Error> {
        match res {
            Ok((hits, total)) => {
                succeeded_sources.push(source.to_owned());
                total_sum = total_sum.saturating_add(total);
                for mut hit in hits {
                    if hit.source.is_empty() {
                        hit.source = source.to_owned();
                    }
                    let key = hit.infohash.trim().to_ascii_uppercase();
                    if key.len() != 40 {
                        continue;
                    }
                    hit.infohash = key.clone();
                    match by_hash.get_mut(&key) {
                        Some(existing) => {
                            let incoming_better_title = (hit.seeders > existing.seeders
                                && !hit.title.is_empty())
                                || existing.title.is_empty();
                            if incoming_better_title {
                                existing.title = hit.title;
                                existing.magnet = hit.magnet;
                            }
                            existing.seeders = existing.seeders.max(hit.seeders);
                            existing.leechers = existing.leechers.max(hit.leechers);
                            existing.size = existing.size.max(hit.size);
                            if existing.category.is_empty() && !hit.category.is_empty() {
                                existing.category = hit.category;
                            }
                            if existing.thumbnail.is_empty() && !hit.thumbnail.is_empty() {
                                existing.thumbnail = hit.thumbnail;
                            }
                            if (hit.source == SOURCE_THERARBG && !hit.pk.is_empty())
                                || (existing.pk.is_empty() && !hit.pk.is_empty())
                            {
                                existing.pk = hit.pk;
                            }
                            existing.source = merge_source_label(&existing.source, &hit.source);
                        }
                        None => {
                            by_hash.insert(key, hit);
                        }
                    }
                }
                None
            }
            Err(err) => {
                failed_sources.push(source.to_owned());
                Some(err)
            }
        }
    };

    let tg_err = ingest(SOURCE_TORRENTGALAXY, tg_res);
    let trb_err = ingest(SOURCE_THERARBG, trb_res);

    if succeeded_sources.is_empty() {
        let tg_msg = tg_err
            .map(|e| format!("{e:#}"))
            .unwrap_or_else(|| "未知错误".into());
        let trb_msg = trb_err
            .map(|e| format!("{e:#}"))
            .unwrap_or_else(|| "未知错误".into());
        bail!(
            "种子搜索失败（{SOURCE_TORRENTGALAXY} 与 {SOURCE_THERARBG} 均不可用）：{SOURCE_TORRENTGALAXY}：{tg_msg}；{SOURCE_THERARBG}：{trb_msg}"
        );
    }

    if let Some(err) = tg_err {
        tracing::warn!(error = %err, "torrentGalaxy 搜索失败，已自动降级为单站结果");
    }
    if let Some(err) = trb_err {
        tracing::warn!(error = %err, "TheRarBg 搜索失败，已自动降级为单站结果");
    }

    let mut hits: Vec<TorrentHit> = by_hash.into_values().collect();
    hits.sort_by(|a, b| {
        b.seeders
            .cmp(&a.seeders)
            .then_with(|| b.leechers.cmp(&a.leechers))
            .then_with(|| b.size.cmp(&a.size))
            .then_with(|| a.title.cmp(&b.title))
    });
    let total = total_sum.max(hits.len() as u64);
    hits.truncate(limit.clamp(1, MAX_LIMIT));

    Ok(SearchOutcome {
        hits,
        total,
        succeeded_sources,
        failed_sources,
    })
}

#[cfg(test)]
pub async fn search_both_with(
    tg_client: &reqwest::Client,
    tg_base: &str,
    trb_client: &reqwest::Client,
    trb_base: &str,
    trb_api_key: Option<&str>,
    query: &str,
    limit: usize,
) -> Result<SearchOutcome> {
    let fetch_limit = limit.clamp(1, MAX_LIMIT).max(FETCH_PER_SOURCE);
    let (tg_res, trb_res) = tokio::join!(
        search_with(tg_client, tg_base, query, fetch_limit),
        search_therarbg_with(trb_client, trb_base, trb_api_key, query, fetch_limit),
    );
    aggregate_results(tg_res, trb_res, limit)
}

pub async fn search_with(
    client: &reqwest::Client,
    base_url: &str,
    query: &str,
    limit: usize,
) -> Result<(Vec<TorrentHit>, u64)> {
    let kw = encode_component(query.trim());
    ensure!(!kw.is_empty(), "搜索关键词不能为空");
    let url = format!(
        "{}/get-posts/order:-se:keywords:{kw}/",
        base_url.trim_end_matches('/')
    );
    let resp = client
        .get(&url)
        .query(&[("format", "json")])
        .header(
            reqwest::header::USER_AGENT,
            "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36",
        )
        .header(reqwest::header::COOKIE, "tgok=1; tgx_filter_confirm=1")
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await
        .context("请求 torrentGalaxy 失败或超时（外网搜索需要本地 Clash 代理可用）")?
        .error_for_status()
        .context("torrentGalaxy 返回 HTTP 错误状态")?;
    let bytes = resp.bytes().await.context("读取 torrentGalaxy 响应失败")?;
    let v: Value = serde_json::from_slice(&bytes).with_context(|| {
        let head: String = String::from_utf8_lossy(&bytes).chars().take(80).collect();
        format!("torrentGalaxy 未返回有效 JSON（可能触发网站验证）：{head}")
    })?;
    let total = number_field(&v, "total").max(v["count"].as_u64().unwrap_or(0));
    Ok((parse_results(&v, limit), total))
}

pub fn normalize_image_url(raw: &str) -> String {
    let s = raw.trim();
    if s.is_empty() || s.ends_with("/np.jpg") || s == "/np.jpg" {
        return String::new();
    }
    if s.starts_with("https://") || s.starts_with("http://") {
        return s.to_owned();
    }
    if s.starts_with('/') {
        return format!("{THUMB_BASE_URL}{s}");
    }
    String::new()
}

/// 从 torrentGalaxy 详情 `descr`（Verifile / MediaInfo）提取关键画质与音轨摘要行。
pub fn extract_quality_lines(descr: &str) -> Vec<String> {
    let mut out = Vec::new();
    for raw_line in descr.lines() {
        let line = raw_line.trim();
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim();
        if val.is_empty() {
            continue;
        }
        let label = match key {
            "Resolution" => Some("分辨率"),
            "Codec" => Some("编码"),
            "Bit Depth" => Some("位深"),
            "HDR" => Some("HDR"),
            "Frame Rate" => Some("帧率"),
            "Bitrate" => Some("码率"),
            "Duration" => Some("时长"),
            "Subtitles" => Some("字幕"),
            _ if key.starts_with("Track ") => Some("音轨"),
            _ => None,
        };
        if let Some(lbl) = label {
            let entry = format!("{lbl}：{val}");
            if !out.contains(&entry) {
                out.push(entry);
            }
            if out.len() >= 8 {
                break;
            }
        }
    }
    out
}

pub fn parse_detail(v: &Value, fallback: &TorrentHit) -> TorrentDetail {
    let mut screenshots = Vec::new();
    if let Some(arr) = v["images"].as_array() {
        for item in arr {
            if let Some(raw) = item.as_str() {
                let u = normalize_image_url(raw);
                if !u.is_empty() && !screenshots.contains(&u) {
                    screenshots.push(u);
                }
                if screenshots.len() >= MAX_SCREENSHOTS {
                    break;
                }
            }
        }
    }
    let descr = v["descr"].as_str().unwrap_or("").trim().to_owned();
    let quality_lines = extract_quality_lines(&descr);
    let thumbnail = {
        let t = normalize_image_url(v["thumbnail"].as_str().unwrap_or(""));
        if !t.is_empty() {
            t
        } else {
            fallback.thumbnail.clone()
        }
    };
    let files_count = v["files"].as_array().map(Vec::len).unwrap_or(0);
    let title = v["name"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| fallback.title.clone());
    let size = number_field(v, "size").max(fallback.size);
    let seeders = number_field(v, "seeders").max(fallback.seeders);
    let leechers = number_field(v, "leechers").max(fallback.leechers);
    let category = v["category_str"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| fallback.category.clone());
    let pk = v["eid"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| fallback.pk.clone());
    TorrentDetail {
        pk,
        title,
        size,
        seeders,
        leechers,
        category,
        descr,
        quality_lines,
        screenshots,
        thumbnail,
        files_count,
        magnet: fallback.magnet.clone(),
    }
}

pub async fn fetch_detail_with(
    client: &reqwest::Client,
    base_url: &str,
    hit: &TorrentHit,
) -> Result<TorrentDetail> {
    fetch_detail_with_key(client, base_url, None, hit).await
}

async fn fetch_detail_with_key(
    client: &reqwest::Client,
    base_url: &str,
    api_key: Option<&str>,
    hit: &TorrentHit,
) -> Result<TorrentDetail> {
    let pk = hit.pk.trim();
    ensure!(
        !pk.is_empty()
            && pk
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
        "该搜索结果缺少详情 ID，无法拉取画质截图"
    );
    let url = format!("{}/post-detail/{pk}/x/", base_url.trim_end_matches('/'));
    let mut req = client
        .get(&url)
        .query(&[("format", "json")])
        .header(
            reqwest::header::USER_AGENT,
            "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36",
        )
        .header(reqwest::header::COOKIE, "tgok=1; tgx_filter_confirm=1")
        .header(reqwest::header::ACCEPT, "application/json");
    if let Some(key) = api_key.map(str::trim).filter(|s| !s.is_empty()) {
        req = req.header("X-Api-Key", key);
    }
    let resp = req
        .send()
        .await
        .context("请求种子详情页失败或超时")?
        .error_for_status()
        .context("种子详情页返回 HTTP 错误状态")?;
    let bytes = resp.bytes().await.context("读取种子详情响应失败")?;
    let v: Value = serde_json::from_slice(&bytes).context("解析种子详情 JSON 失败")?;
    Ok(parse_detail(&v, hit))
}

async fn build_http_client(
    cfg: &Config,
    target_url: &str,
    timeout_secs: u64,
) -> Result<reqwest::Client> {
    let (proxy_url, _) = resolve_proxy(ProxyMode::Auto, target_url, &cfg.download_proxy).await?;
    let mut builder = reqwest::Client::builder()
        .timeout(Duration::from_secs(timeout_secs))
        .redirect(reqwest::redirect::Policy::limited(5));
    if let Some(p) = proxy_url {
        builder = builder.proxy(reqwest::Proxy::all(p)?);
    }
    Ok(builder.build()?)
}

fn torrentgalaxy_base_url() -> String {
    std::env::var("MR_LI_TORRENTGALAXY_BASE_URL")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_BASE_URL.to_owned())
}

fn therarbg_base_url() -> String {
    std::env::var("MR_LI_THERARBG_BASE_URL")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_THERARBG_BASE_URL.to_owned())
}

fn therarbg_api_key() -> Option<String> {
    std::env::var("MR_LI_THERARBG_API_KEY")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

pub async fn fetch_detail(cfg: &Config, hit: &TorrentHit) -> Result<TorrentDetail> {
    let candidates: Vec<(String, bool)> = if hit.source == SOURCE_THERARBG {
        vec![(therarbg_base_url(), true)]
    } else if hit.source.contains(SOURCE_THERARBG) {
        vec![
            (therarbg_base_url(), true),
            (torrentgalaxy_base_url(), false),
        ]
    } else {
        vec![(torrentgalaxy_base_url(), false)]
    };
    let mut last_err = None;
    for (base, is_trb) in candidates {
        let client = match build_http_client(cfg, &base, 20).await {
            Ok(c) => c,
            Err(e) => {
                last_err = Some(e);
                continue;
            }
        };
        let res = if is_trb {
            fetch_detail_with_key(&client, &base, therarbg_api_key().as_deref(), hit).await
        } else {
            fetch_detail_with(&client, &base, hit).await
        };
        match res {
            Ok(detail) => return Ok(detail),
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("拉取种子详情失败")))
}

/// 下载并规范化单张截图（宽 > 1280px 时按比例缩放为 JPEG，确保满足飞书 ≤1500×3000px 与 <10MB 限制）。
pub fn prepare_screenshot_bytes(raw: &[u8]) -> Result<(Vec<u8>, &'static str)> {
    ensure!(
        !raw.is_empty() && raw.len() <= MAX_IMAGE_BYTES,
        "截图文件为空或超出大小限制"
    );
    let img = image::load_from_memory(raw).context("无法解码截图图片")?;
    let (w, h) = (img.width(), img.height());
    if w <= MAX_FEISHU_IMAGE_WIDTH && h <= 2400 && raw.len() <= 4 * 1024 * 1024 {
        let ext = if raw.starts_with(b"\x89PNG\r\n\x1a\n") {
            "png"
        } else if raw.starts_with(b"RIFF") && raw.len() >= 12 && &raw[8..12] == b"WEBP" {
            "webp"
        } else {
            "jpg"
        };
        return Ok((raw.to_vec(), ext));
    }
    let resized = img.resize(
        MAX_FEISHU_IMAGE_WIDTH,
        2400,
        image::imageops::FilterType::Triangle,
    );
    let mut buf = std::io::Cursor::new(Vec::new());
    resized
        .to_rgb8()
        .write_to(&mut buf, image::ImageFormat::Jpeg)
        .context("编码 JPEG 截图失败")?;
    Ok((buf.into_inner(), "jpg"))
}

pub async fn download_screenshot_bytes(
    cfg: &Config,
    image_url: &str,
) -> Result<(Vec<u8>, &'static str)> {
    let client = build_http_client(cfg, image_url, 15).await?;
    let resp = client
        .get(image_url)
        .header(
            reqwest::header::USER_AGENT,
            "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36",
        )
        .send()
        .await
        .context("拉取画质截图失败")?
        .error_for_status()
        .context("画质截图返回 HTTP 错误")?;
    let bytes = resp.bytes().await.context("读取画质截图响应失败")?;
    tokio::task::spawn_blocking(move || prepare_screenshot_bytes(&bytes)).await?
}

pub fn format_detail_text(
    detail: &TorrentDetail,
    uploaded_count: usize,
    is_cover_fallback: bool,
) -> String {
    let cat = category_label(&detail.category);
    let mut lines = vec![format!(
        "🎬 {}\n{} · 做种 {} / 下载 {}{}",
        detail.title,
        format_bytes(detail.size),
        detail.seeders,
        detail.leechers,
        if cat.is_empty() {
            String::new()
        } else {
            format!(" · {cat}")
        }
    )];
    if detail.files_count > 0 {
        lines.push(format!("文件数：{} 个", detail.files_count));
    }
    if !detail.quality_lines.is_empty() {
        lines.push(format!("画质参数：{}", detail.quality_lines.join(" · ")));
    }
    if uploaded_count > 0 {
        if is_cover_fallback {
            lines.push("截图状态：该种子未提供实拍画质截图，已展示封面图。".into());
        } else {
            lines.push(format!(
                "画质截图：已附 {uploaded_count} 张视频实拍截图（点击图片可放大查看）。"
            ));
        }
    } else if !detail.screenshots.is_empty() {
        lines.push(format!("画质截图链接（{} 张）：", detail.screenshots.len()));
        for (i, u) in detail.screenshots.iter().enumerate() {
            lines.push(format!("  {}. {u}", i + 1));
        }
    } else {
        lines.push("画质截图：该种子详情页未提供画质截图。".into());
    }
    lines.join("\n")
}

pub async fn search(cfg: &Config, query: &str, limit: usize) -> Result<SearchOutcome> {
    let fetch_limit = limit.clamp(1, MAX_LIMIT).max(FETCH_PER_SOURCE);
    let tg_base = torrentgalaxy_base_url();
    let trb_base = therarbg_base_url();
    let trb_key = therarbg_api_key();

    let tg_fut = async {
        let client = build_http_client(cfg, &tg_base, 20).await?;
        search_with(&client, &tg_base, query, fetch_limit).await
    };
    let trb_fut = async {
        let client = build_http_client(cfg, &trb_base, 20).await?;
        search_therarbg_with(&client, &trb_base, trb_key.as_deref(), query, fetch_limit).await
    };

    let (tg_res, trb_res) = tokio::join!(tg_fut, trb_fut);
    aggregate_results(tg_res, trb_res, limit)
}

fn category_label(cat: &str) -> &str {
    match cat {
        "Movies" => "电影",
        "TV" => "剧集",
        "Music" => "音乐",
        "Games" => "游戏",
        "Apps" => "软件",
        "Anime" => "动漫",
        "Books" => "书籍",
        "Documentaries" => "纪录",
        other => other,
    }
}

fn source_badge(source: &str) -> &str {
    let s = source.trim();
    if s == SOURCE_BOTH || (s.contains(SOURCE_TORRENTGALAXY) && s.contains(SOURCE_THERARBG)) {
        "双站"
    } else {
        s
    }
}

fn degraded_notice(succeeded: &[String], failed: &[String]) -> String {
    if failed.is_empty() {
        return String::new();
    }
    let ok = if succeeded.is_empty() {
        "可用站点".to_owned()
    } else {
        succeeded.join(" + ")
    };
    format!(
        "⚠️ {} 暂不可用，本次已自动降级展示 {} 结果",
        failed.join("、"),
        ok
    )
}

#[cfg(test)]
pub fn format_results(query: &str, hits: &[TorrentHit], total: usize) -> String {
    format_results_detailed(query, hits, total, &[], "")
}

pub fn format_search_outcome(query: &str, outcome: &SearchOutcome) -> String {
    let notice = degraded_notice(&outcome.succeeded_sources, &outcome.failed_sources);
    format_results_detailed(
        query,
        &outcome.hits,
        outcome.total as usize,
        &outcome.succeeded_sources,
        &notice,
    )
}

pub fn format_results_for_spec(spec: &TorrentSearchCardSpec) -> String {
    format_results_detailed(
        &spec.query,
        &spec.hits,
        spec.total,
        &spec.sources,
        &spec.notice,
    )
}

fn format_results_detailed(
    query: &str,
    hits: &[TorrentHit],
    total: usize,
    sources: &[String],
    notice: &str,
) -> String {
    let source_text = if sources.is_empty() {
        format!("{SOURCE_TORRENTGALAXY} / {SOURCE_THERARBG}")
    } else {
        sources.join(" + ")
    };
    if hits.is_empty() {
        let mut msg = format!(
            "{source_text} 没有找到「{query}」相关的种子。可以试试英文名、IMDb 编号（如 tt0133093）或缩短关键词。"
        );
        if !notice.is_empty() {
            msg.push('\n');
            msg.push_str(notice);
        }
        return msg;
    }
    let mut lines = vec![format!(
        "{source_text} 搜索「{query}」：共 {total} 条，按做种数排序前 {} 个",
        hits.len()
    )];
    if !notice.is_empty() {
        lines.push(notice.to_owned());
    }
    for (i, h) in hits.iter().enumerate() {
        let cat = category_label(&h.category);
        let src = source_badge(&h.source);
        let mut meta = format!(
            "{} · 做种 {} / 下载 {}",
            format_bytes(h.size),
            h.seeders,
            h.leechers
        );
        if !cat.is_empty() {
            meta.push_str(&format!(" · {cat}"));
        }
        if !src.is_empty() {
            meta.push_str(&format!(" · {src}"));
        }
        lines.push(format!(
            "\n{}. {}\n   {}\n   {}",
            i + 1,
            h.title,
            meta,
            h.magnet
        ));
    }
    lines.push(
        "\n回复 /download <编号>（如 /download 1）或直接说「下载第 1 个」即可开始下载，也可直接发送磁力链接。".to_owned(),
    );
    lines.join("\n")
}

fn card_md_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '<' => out.push_str("&lt;"),
            '\\' | '`' | '*' | '_' | '[' | ']' | '~' | '>' | '#' | '$' | '|' => {
                out.push('\\');
                out.push(c);
            }
            _ => out.push(c),
        }
    }
    out
}

pub fn render_feishu_card(token: &str, spec: &TorrentSearchCardSpec) -> Value {
    let has_started = !spec.started.is_empty();
    let template_color = if has_started { "green" } else { "blue" };
    let source_text = if spec.sources.is_empty() {
        format!("{SOURCE_TORRENTGALAXY} + {SOURCE_THERARBG}")
    } else {
        spec.sources.join(" + ")
    };
    let mut summary = format!(
        "{} 搜索「{}」：共 {} 条，按做种数排序前 {} 个 · 点击右侧按钮直接开始下载",
        card_md_escape(&source_text),
        card_md_escape(&spec.query),
        spec.total,
        spec.hits.len()
    );
    if !spec.notice.is_empty() {
        summary.push_str(&format!("\n> {}", card_md_escape(&spec.notice)));
    }

    let has_preview = spec.hits.iter().any(|h| !h.pk.is_empty());
    let op_weight = if has_preview { 2 } else { 1 };
    let title_weight = if has_preview { 3 } else { 4 };
    let mut elements = vec![
        json!({
            "tag": "column_set",
            "flex_mode": "none",
            "background_style": format!("{template_color}-50"),
            "columns": [{
                "tag": "column",
                "width": "weighted",
                "weight": 1,
                "elements": [{"tag": "markdown", "content": summary}]
            }]
        }),
        json!({
            "tag": "column_set",
            "flex_mode": "none",
            "background_style": "grey-100",
            "horizontal_spacing": "small",
            "columns": [
                {"tag": "column", "width": "weighted", "weight": title_weight, "vertical_align": "center", "elements": [{"tag": "markdown", "content": "**资源名称**"}]},
                {"tag": "column", "width": "weighted", "weight": 1, "vertical_align": "center", "elements": [{"tag": "markdown", "content": "**大小**"}]},
                {"tag": "column", "width": "weighted", "weight": 1, "vertical_align": "center", "elements": [{"tag": "markdown", "content": "**做种**"}]},
                {"tag": "column", "width": "weighted", "weight": op_weight, "vertical_align": "center", "elements": [{"tag": "markdown", "content": "**操作**"}]}
            ]
        }),
    ];

    for (i, hit) in spec.hits.iter().enumerate() {
        let index = i + 1;
        let idx_key = index.to_string();
        let cat = category_label(&hit.category);
        let src = source_badge(&hit.source);
        let mut title_cell = format!("**{index}.** {}", card_md_escape(&hit.title));
        if !cat.is_empty() {
            title_cell.push_str(&format!(" · {}", card_md_escape(cat)));
        }
        if !src.is_empty() {
            title_cell.push_str(&format!(" · {}", card_md_escape(src)));
        }
        let dl_btn = if spec.started.contains_key(&idx_key) {
            json!({
                "tag": "button",
                "text": {"tag": "plain_text", "content": "✅ 已开始"},
                "type": "default",
                "size": "small",
                "width": "fill",
                "disabled": true
            })
        } else {
            json!({
                "tag": "button",
                "text": {"tag": "plain_text", "content": "⬇️ 下载"},
                "type": "primary",
                "size": "small",
                "width": "fill",
                "behaviors": [{
                    "type": "callback",
                    "value": {
                        "action": "torrent_search",
                        "token": token,
                        "op": "download",
                        "index": index
                    }
                }]
            })
        };
        let op_col = if !hit.pk.is_empty() {
            let preview_btn = json!({
                "tag": "button",
                "text": {"tag": "plain_text", "content": "🖼 截图"},
                "type": "default",
                "size": "small",
                "width": "fill",
                "behaviors": [{
                    "type": "callback",
                    "value": {
                        "action": "torrent_search",
                        "token": token,
                        "op": "preview",
                        "index": index
                    }
                }]
            });
            json!({
                "tag": "column",
                "width": "weighted",
                "weight": op_weight,
                "vertical_align": "center",
                "direction": "horizontal",
                "horizontal_spacing": "small",
                "elements": [preview_btn, dl_btn]
            })
        } else {
            json!({
                "tag": "column",
                "width": "weighted",
                "weight": op_weight,
                "vertical_align": "center",
                "elements": [dl_btn]
            })
        };
        let mut row = json!({
            "tag": "column_set",
            "flex_mode": "none",
            "horizontal_spacing": "small",
            "columns": [
                {"tag": "column", "width": "weighted", "weight": title_weight, "vertical_align": "center", "elements": [{"tag": "markdown", "content": title_cell}]},
                {"tag": "column", "width": "weighted", "weight": 1, "vertical_align": "center", "elements": [{"tag": "markdown", "content": format_bytes(hit.size)}]},
                {"tag": "column", "width": "weighted", "weight": 1, "vertical_align": "center", "elements": [{"tag": "markdown", "content": format!("{}/{}", hit.seeders, hit.leechers)}]},
                op_col
            ]
        });
        if i % 2 == 1 {
            row["background_style"] = json!("grey-50");
        }
        elements.push(row);
    }

    elements.push(json!({
        "tag": "column_set",
        "flex_mode": "none",
        "columns": [{
            "tag": "column",
            "width": "weighted",
            "weight": 1,
            "elements": [{
                "tag": "button",
                "text": {"tag": "plain_text", "content": "📋 查看下载中心"},
                "type": "default",
                "size": "small",
                "width": "fill",
                "behaviors": [{
                    "type": "callback",
                    "value": {
                        "action": "torrent_search",
                        "token": token,
                        "op": "panel"
                    }
                }]
            }]
        }]
    }));

    let short_query: String = spec.query.chars().take(40).collect();
    json!({
        "schema": "2.0",
        "config": {
            "update_multi": true,
            "enable_forward": false,
            "width_mode": "fill"
        },
        "header": {
            "title": {"tag": "plain_text", "content": format!("🔍 种子搜索 · {short_query}")},
            "template": template_color,
            "icon": {"tag": "standard_icon", "token": "notice_colorful"}
        },
        "body": {
            "vertical_spacing": "small",
            "elements": elements
        }
    })
}

#[allow(clippy::too_many_arguments)]
pub fn render_feishu_preview_card(
    token: &str,
    detail: &TorrentDetail,
    index: usize,
    started_id: Option<&str>,
    img_keys: &[String],
    is_cover_fallback: bool,
    show_back_btn: bool,
    notice: &str,
) -> Value {
    let is_started = started_id.is_some();
    let template_color = if is_started { "green" } else { "blue" };
    let cat = category_label(&detail.category);
    let mut meta = format!(
        "**{}**\n{} · 做种 {} / 下载 {}",
        card_md_escape(&detail.title),
        format_bytes(detail.size),
        detail.seeders,
        detail.leechers
    );
    if !cat.is_empty() {
        meta.push_str(&format!(" · {}", card_md_escape(cat)));
    }
    if detail.files_count > 0 {
        meta.push_str(&format!(" · 共 {} 个文件", detail.files_count));
    }
    if !notice.is_empty() {
        meta.push_str(&format!("\n> {}", card_md_escape(notice)));
    } else if let Some(tid) = started_id {
        meta.push_str(&format!("\n> ✅ 已开始后台下载（任务 ID：`{tid}`）"));
    }

    let mut elements = vec![json!({
        "tag": "column_set",
        "flex_mode": "none",
        "background_style": format!("{template_color}-50"),
        "columns": [{
            "tag": "column",
            "width": "weighted",
            "weight": 1,
            "elements": [{"tag": "markdown", "content": meta}]
        }]
    })];

    if !detail.quality_lines.is_empty() {
        let qtext = detail
            .quality_lines
            .iter()
            .map(|l| format!("• {}", card_md_escape(l)))
            .collect::<Vec<_>>()
            .join("\n");
        elements.push(json!({
            "tag": "markdown",
            "content": format!("**画质与编码参数（实测）**\n{qtext}")
        }));
    }

    if img_keys.len() >= 2 {
        let caption = if is_cover_fallback {
            "封面图（该种子详情页未提供实拍画质截图）"
        } else {
            "视频实拍画质截图（点击任意截图可放大查看细节）"
        };
        elements.push(json!({"tag": "markdown", "content": format!("**{caption}**")}));
        let img_list: Vec<Value> = img_keys
            .iter()
            .take(MAX_SCREENSHOTS)
            .map(|k| json!({"img_key": k}))
            .collect();
        elements.push(json!({
            "tag": "img_combination",
            "combination_mode": if img_list.len() == 2 { "double" } else { "bisect" },
            "corner_radius": "6px",
            "img_list": img_list
        }));
    } else if let Some(key) = img_keys.first() {
        let alt = if is_cover_fallback {
            "封面图（非视频画质截图）"
        } else {
            "视频画质截图"
        };
        elements.push(json!({
            "tag": "img",
            "img_key": key,
            "alt": {"tag": "plain_text", "content": alt},
            "scale_type": "fit_horizontal",
            "preview": true
        }));
    } else {
        let tip = if detail.screenshots.is_empty() {
            "该种子详情页未提供视频画质截图。"
        } else {
            "画质截图拉取或上传飞书失败（请检查代理与图片权限），可稍后重试。"
        };
        elements.push(json!({"tag": "markdown", "content": format!("ℹ️ {tip}")}));
    }

    let dl_btn = if is_started {
        json!({
            "tag": "button",
            "text": {"tag": "plain_text", "content": "✅ 已开始下载"},
            "type": "default",
            "size": "small",
            "width": "fill",
            "disabled": true
        })
    } else {
        json!({
            "tag": "button",
            "text": {"tag": "plain_text", "content": "⬇️ 立即下载"},
            "type": "primary_filled",
            "size": "small",
            "width": "fill",
            "behaviors": [{
                "type": "callback",
                "value": {
                    "action": "torrent_search",
                    "token": token,
                    "op": "download",
                    "index": index
                }
            }]
        })
    };

    let mut footer_cols = vec![json!({
        "tag": "column",
        "width": "weighted",
        "weight": 1,
        "elements": [dl_btn]
    })];
    if show_back_btn {
        footer_cols.push(json!({
            "tag": "column",
            "width": "weighted",
            "weight": 1,
            "elements": [{
                "tag": "button",
                "text": {"tag": "plain_text", "content": "⬅️ 返回搜索列表"},
                "type": "default",
                "size": "small",
                "width": "fill",
                "behaviors": [{
                    "type": "callback",
                    "value": {
                        "action": "torrent_search",
                        "token": token,
                        "op": "back"
                    }
                }]
            }]
        }));
    }
    footer_cols.push(json!({
        "tag": "column",
        "width": "weighted",
        "weight": 1,
        "elements": [{
            "tag": "button",
            "text": {"tag": "plain_text", "content": "📋 下载中心"},
            "type": "default",
            "size": "small",
            "width": "fill",
            "behaviors": [{
                "type": "callback",
                "value": {
                    "action": "torrent_search",
                    "token": token,
                    "op": "panel"
                }
            }]
        }]
    }));
    elements.push(json!({
        "tag": "column_set",
        "flex_mode": "none",
        "columns": footer_cols
    }));

    let short_title: String = detail.title.chars().take(36).collect();
    json!({
        "schema": "2.0",
        "config": {
            "update_multi": true,
            "enable_forward": false,
            "width_mode": "fill"
        },
        "header": {
            "title": {"tag": "plain_text", "content": format!("🎬 画质预览 · {short_title}")},
            "template": template_color,
            "icon": {"tag": "standard_icon", "token": "notice_colorful"}
        },
        "body": {
            "vertical_spacing": "small",
            "elements": elements
        }
    })
}

pub fn feishu_preview_output(
    token: &str,
    detail: &TorrentDetail,
    index: usize,
    img_keys: &[String],
    is_cover_fallback: bool,
) -> crate::reply::Output {
    crate::reply::Output {
        fallback: format_detail_text(detail, img_keys.len(), is_cover_fallback),
        packets: vec![crate::reply::Packet {
            kind: "interactive".into(),
            content: render_feishu_preview_card(
                token,
                detail,
                index,
                None,
                img_keys,
                is_cover_fallback,
                false,
                "",
            ),
            token: token.to_owned(),
        }],
    }
}

pub fn feishu_search_output(token: &str, spec: &TorrentSearchCardSpec) -> crate::reply::Output {
    crate::reply::Output {
        fallback: format_results_for_spec(spec),
        packets: vec![crate::reply::Packet {
            kind: "interactive".into(),
            content: render_feishu_card(token, spec),
            token: token.to_owned(),
        }],
    }
}

pub async fn search_for_card(
    cfg: &Config,
    session_key: &str,
    args: &str,
) -> Result<TorrentSearchCardSpec> {
    let query = args.trim();
    ensure!(
        !query.is_empty() && query.chars().count() <= MAX_QUERY_CHARS,
        "搜索关键词无效或过长（最多 {MAX_QUERY_CHARS} 个字符）"
    );
    let outcome = search(cfg, query, DEFAULT_LIMIT).await?;
    cache_results(session_key, &outcome.hits);
    let notice = degraded_notice(&outcome.succeeded_sources, &outcome.failed_sources);
    Ok(TorrentSearchCardSpec {
        query: query.to_owned(),
        total: outcome.total as usize,
        hits: outcome.hits,
        started: HashMap::new(),
        notice,
        sources: outcome.succeeded_sources,
    })
}

pub async fn command_for(cfg: &Config, session_key: &str, args: &str) -> Result<String> {
    let query = args.trim();
    if query.is_empty() || matches!(query, "help" | "-h" | "--help") {
        return Ok(SEARCH_HELP.to_owned());
    }
    if let Some(idx) = parse_preview_arg(query) {
        let hit = resolve_cached_index(session_key, idx)?;
        let detail = fetch_detail(cfg, &hit).await?;
        return Ok(format_detail_text(&detail, 0, false));
    }
    ensure!(
        query.chars().count() <= MAX_QUERY_CHARS,
        "搜索关键词过长（最多 {MAX_QUERY_CHARS} 个字符）"
    );
    let outcome = search(cfg, query, DEFAULT_LIMIT).await?;
    cache_results(session_key, &outcome.hits);
    Ok(format_search_outcome(query, &outcome))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, extract::Request, response::IntoResponse, routing::any};
    use serde_json::json;

    #[test]
    fn caches_and_resolves_indexed_search_hits() {
        assert_eq!(parse_index("1"), Some(1));
        assert_eq!(parse_index("#2"), Some(2));
        assert_eq!(parse_index("0"), None);
        assert_eq!(parse_index("magnet:?xt=urn:btih:abc"), None);

        let key = "test-session-torrent-index";
        let hits = vec![
            TorrentHit {
                pk: "pk1".into(),
                title: "Top Gun Maverick 1080p".into(),
                infohash: "74C36821BF9766649EA51D082ED330B99047F5B6".into(),
                size: 3_000_000_000,
                seeders: 42,
                leechers: 3,
                category: "Movies".into(),
                thumbnail: String::new(),
                magnet: "magnet:?xt=urn:btih:74C36821BF9766649EA51D082ED330B99047F5B6".into(),
                source: SOURCE_TORRENTGALAXY.into(),
            },
            TorrentHit {
                pk: "pk2".into(),
                title: "Top Gun Maverick 720p".into(),
                infohash: "604461F80B48E0C2957ECA9DBDC4EAFCF48BE6C0".into(),
                size: 1_500_000_000,
                seeders: 18,
                leechers: 1,
                category: "Movies".into(),
                thumbnail: String::new(),
                magnet: "magnet:?xt=urn:btih:604461F80B48E0C2957ECA9DBDC4EAFCF48BE6C0".into(),
                source: SOURCE_THERARBG.into(),
            },
        ];
        cache_results(key, &hits);
        let first = resolve_cached_index(key, 1).unwrap();
        assert_eq!(first.title, "Top Gun Maverick 1080p");
        let second = resolve_cached_index(key, 2).unwrap();
        assert_eq!(second.title, "Top Gun Maverick 720p");
        assert!(resolve_cached_index(key, 3).is_err());
    }

    #[test]
    fn parses_hits_and_builds_clean_magnets() {
        let v = json!({
            "total": 1250,
            "count": 50,
            "results": [
                {"n": "Pirates 2017 1080p BluRay", "h": "f3c8e42c2bff578cde0d224a1f2fb3db93428fDB", "s": 2684354560u64, "se": 80, "le": 5, "c": "Movies"},
                {"n": "bad hash", "h": "xyz", "s": 1},
                {"n": "Another Item", "h": "604461F80B48E0C2957ECA9DBDC4EAFCF48BE6C0", "s": "10981508680", "se": "441", "le": 12, "c": "Movies"}
            ]
        });
        let hits = parse_results(&v, 8);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].seeders, 80);
        assert_eq!(hits[1].size, 10981508680);
        assert!(hits[0].magnet.starts_with(
            "magnet:?xt=urn:btih:F3C8E42C2BFF578CDE0D224A1F2FB3DB93428FDB&dn=Pirates%202017%201080p%20BluRay"
        ));
        assert!(!hits[0].magnet.contains(' '));

        let text = format_results("Pirates", &hits, 1250);
        assert!(text.contains("共 1250 条"));
        assert!(text.contains("做种 80 / 下载 5 · 电影"));
        assert!(format_results("none", &[], 0).contains("没有找到"));
    }

    #[tokio::test]
    async fn queries_json_endpoint_with_cookies_and_encoded_query() {
        let app = Router::new().fallback(any(|req: Request| async move {
            assert_eq!(
                req.uri().path(),
                "/get-posts/order:-se:keywords:Pirates%20Caribbean/"
            );
            assert_eq!(req.uri().query(), Some("format=json"));
            let cookie = req
                .headers()
                .get("cookie")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            assert!(cookie.contains("tgok=1") && cookie.contains("tgx_filter_confirm=1"));
            axum::Json(json!({
                "total": 3,
                "count": 1,
                "results": [{"n":"Pirates Caribbean","h":"8208A7E76F668A59E891BC91EA08CDD5387244C3","s":1048576,"se":22,"le":3,"c":"Movies"}]
            }))
            .into_response()
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let (hits, total) = search_with(&client, &format!("http://{addr}"), "Pirates Caribbean", 8)
            .await
            .unwrap();
        assert_eq!(total, 3);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].seeders, 22);

        server.abort();
    }

    #[test]
    fn renders_interactive_search_card_with_download_buttons_and_started_state() {
        let mut spec = TorrentSearchCardSpec {
            query: "WandaVision".into(),
            total: 42,
            hits: vec![
                TorrentHit {
                    pk: "74a727".into(),
                    title: "WandaVision S01 1080p".into(),
                    infohash: "74C36821BF9766649EA51D082ED330B99047F5B6".into(),
                    size: 12_000_000_000,
                    seeders: 85,
                    leechers: 6,
                    category: "TV".into(),
                    thumbnail: String::new(),
                    magnet: "magnet:?xt=urn:btih:74C36821BF9766649EA51D082ED330B99047F5B6".into(),
                    source: SOURCE_BOTH.into(),
                },
                TorrentHit {
                    pk: "7d6941".into(),
                    title: "WandaVision S01 2160p".into(),
                    infohash: "604461F80B48E0C2957ECA9DBDC4EAFCF48BE6C0".into(),
                    size: 28_000_000_000,
                    seeders: 42,
                    leechers: 3,
                    category: "TV".into(),
                    thumbnail: String::new(),
                    magnet: "magnet:?xt=urn:btih:604461F80B48E0C2957ECA9DBDC4EAFCF48BE6C0".into(),
                    source: SOURCE_THERARBG.into(),
                },
            ],
            started: HashMap::new(),
            notice: String::new(),
            sources: vec![SOURCE_TORRENTGALAXY.into(), SOURCE_THERARBG.into()],
        };

        let out = feishu_search_output("tok-1", &spec);
        let card = &out.packets[0].content;
        assert_eq!(card["schema"], "2.0");
        assert_eq!(card["config"]["width_mode"], "fill");
        assert_eq!(card["header"]["template"], "blue");
        let els = card["body"]["elements"].as_array().unwrap();
        // summary + header + 2 rows + footer
        assert_eq!(els.len(), 5);
        assert_eq!(
            els[2]["columns"][3]["elements"][0]["behaviors"][0]["value"],
            json!({"action": "torrent_search", "token": "tok-1", "op": "preview", "index": 1})
        );
        assert_eq!(
            els[2]["columns"][3]["elements"][1]["behaviors"][0]["value"],
            json!({"action": "torrent_search", "token": "tok-1", "op": "download", "index": 1})
        );
        assert_eq!(
            els[4]["columns"][0]["elements"][0]["behaviors"][0]["value"],
            json!({"action": "torrent_search", "token": "tok-1", "op": "panel"})
        );

        spec.started.insert("1".into(), "dl-abcd1234".into());
        spec.notice = "✅ 已开始后台下载：WandaVision S01 1080p".into();
        let updated = render_feishu_card("tok-1", &spec);
        assert_eq!(updated["header"]["template"], "green");
        let els = updated["body"]["elements"].as_array().unwrap();
        assert_eq!(els[2]["columns"][3]["elements"][1]["disabled"], true);
        assert_eq!(
            els[2]["columns"][3]["elements"][1]["text"]["content"],
            "✅ 已开始"
        );
        assert!(
            els[3]["columns"][3]["elements"][1]
                .get("disabled")
                .is_none()
        );
    }

    #[tokio::test]
    async fn parses_and_fetches_detail_screenshots_and_renders_preview_card() {
        assert_eq!(parse_preview_arg("preview 1"), Some(1));
        assert_eq!(parse_preview_arg("截图 #2"), Some(2));
        assert_eq!(parse_preview_arg("画质 3"), Some(3));
        assert_eq!(parse_preview_arg("WandaVision"), None);
        assert_eq!(
            normalize_image_url("/006/abc.jpg"),
            "https://i.rar.pics/006/abc.jpg"
        );
        assert_eq!(normalize_image_url("/np.jpg"), "");

        let app = Router::new().fallback(any(|req: Request| async move {
            assert_eq!(req.uri().path(), "/post-detail/74a727/x/");
            assert_eq!(req.uri().query(), Some("format=json"));
            axum::Json(json!({
                "eid": "74a727",
                "name": "WandaVision S01 1080p BluRay",
                "category_str": "TV",
                "size": 8181912698u64,
                "seeders": 350,
                "leechers": 89,
                "thumbnail": "/006/fe21b2.jpg",
                "descr": "  Video:\n    Resolution  : 1920x1080\n    Codec       : HEVC (Main 10)\n    HDR         : SDR\n  Audio:\n    Track 1     : E-AC-3 / 7.1\nSubtitles     : ENG (1 track)",
                "files": [{"name": "E01.mkv"}, {"name": "E02.mkv"}],
                "images": [
                    "https://image.therarbg.to/a.jpg",
                    "https://image.therarbg.to/b.jpg",
                    "https://image.therarbg.to/c.jpg"
                ]
            }))
            .into_response()
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let hit = TorrentHit {
            pk: "74a727".into(),
            title: "WandaVision S01 1080p BluRay".into(),
            infohash: "F3725B9B28B615A461B3047648F2C833FB29B2B5".into(),
            size: 8181912698,
            seeders: 350,
            leechers: 89,
            category: "TV".into(),
            thumbnail: String::new(),
            magnet: "magnet:?xt=urn:btih:F3725B9B28B615A461B3047648F2C833FB29B2B5".into(),
            source: SOURCE_THERARBG.into(),
        };
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let detail = fetch_detail_with(&client, &format!("http://{addr}"), &hit)
            .await
            .unwrap();
        assert_eq!(detail.screenshots.len(), 3);
        assert_eq!(detail.files_count, 2);
        assert!(detail.quality_lines.iter().any(|l| l.contains("1920x1080")));
        assert!(detail.quality_lines.iter().any(|l| l.contains("HEVC")));

        let card = render_feishu_preview_card(
            "tok-p",
            &detail,
            1,
            None,
            &["img_1".into(), "img_2".into(), "img_3".into()],
            false,
            true,
            "",
        );
        let els = card["body"]["elements"].as_array().unwrap();
        let combo = els
            .iter()
            .find(|e| e["tag"] == "img_combination")
            .expect("missing img_combination");
        assert_eq!(combo["combination_mode"], "bisect");
        assert_eq!(combo["img_list"].as_array().unwrap().len(), 3);
        assert!(card.to_string().contains("\"op\":\"back\""));

        // Oversized screenshot downscales cleanly to JPEG <= 1280px wide
        let big = image::RgbImage::new(1920, 1080);
        let mut raw_png = std::io::Cursor::new(Vec::new());
        big.write_to(&mut raw_png, image::ImageFormat::Png).unwrap();
        let (prepared, ext) = prepare_screenshot_bytes(&raw_png.into_inner()).unwrap();
        assert_eq!(ext, "jpg");
        let decoded = image::load_from_memory(&prepared).unwrap();
        assert_eq!(decoded.width(), 1280);
        assert_eq!(decoded.height(), 720);

        server.abort();
    }

    #[test]
    fn parses_therarbg_api_and_filters_failed_verifile() {
        assert!(is_imdb_id("tt15239678"));
        assert!(is_imdb_id("TT0133093"));
        assert!(!is_imdb_id("tt123"));
        assert!(!is_imdb_id("dune part two"));

        let v = json!({
            "total": 218,
            "results": [
                {
                    "id": "8a732c",
                    "name": "Dune Part Two (2024) [1080p] [BluRay]",
                    "infoHash": "c2f364ba7f59b22a1845b16fd8a1fc1783568f8b",
                    "category": "Movies",
                    "size": 3282284885u64,
                    "seeders": 7573,
                    "leechers": 1942,
                    "verifile": "verified"
                },
                {
                    "id": "bad001",
                    "name": "Dune Fake Malware",
                    "infoHash": "1111111111111111111111111111111111111111",
                    "category": "Movies",
                    "size": 1000,
                    "seeders": 9999,
                    "leechers": 1,
                    "verifile": "failed"
                }
            ]
        });
        let hits = parse_therarbg_results(&v, 10);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].pk, "8a732c");
        assert_eq!(hits[0].infohash, "C2F364BA7F59B22A1845B16FD8A1FC1783568F8B");
        assert_eq!(hits[0].seeders, 7573);
        assert_eq!(hits[0].source, SOURCE_THERARBG);
    }

    #[tokio::test]
    async fn queries_therarbg_api_for_keyword_and_imdb_with_optional_key() {
        let app = Router::new().fallback(any(|req: Request| async move {
            assert_eq!(req.uri().path(), "/api/v1/search/");
            let q = req.uri().query().unwrap_or("");
            assert!(q.contains("sort=seeders"));
            assert!(q.contains("clean=1"));
            let has_key = req.headers().get("x-api-key").and_then(|v| v.to_str().ok())
                == Some("trb_test_key");
            if q.contains("imdb=tt15239678") {
                assert!(has_key);
                axum::Json(json!({
                    "total": 2,
                    "results": [{
                        "id": "8a732c",
                        "name": "Dune Part Two 1080p",
                        "infoHash": "c2f364ba7f59b22a1845b16fd8a1fc1783568f8b",
                        "category": "Movies",
                        "size": 3282284885u64,
                        "seeders": 7573,
                        "leechers": 1942
                    }]
                }))
                .into_response()
            } else {
                assert!(q.contains("q=dune+part+two") || q.contains("q=dune%20part%20two"));
                axum::Json(json!({
                    "total": 1,
                    "results": [{
                        "id": "77c7e2",
                        "name": "Dune Part Two 2160p",
                        "infoHash": "2770fe270845674966e184be60ed1be0fe494f3a",
                        "category": "Movies",
                        "size": 5000000000u64,
                        "seeders": 3138,
                        "leechers": 500
                    }]
                }))
                .into_response()
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let (hits_kw, total_kw) = search_therarbg_with(
            &client,
            &format!("http://{addr}"),
            None,
            "dune part two",
            10,
        )
        .await
        .unwrap();
        assert_eq!(total_kw, 1);
        assert_eq!(hits_kw[0].pk, "77c7e2");

        let (hits_imdb, total_imdb) = search_therarbg_with(
            &client,
            &format!("http://{addr}"),
            Some("trb_test_key"),
            "tt15239678",
            10,
        )
        .await
        .unwrap();
        assert_eq!(total_imdb, 2);
        assert_eq!(hits_imdb[0].pk, "8a732c");

        server.abort();
    }

    #[tokio::test]
    async fn aggregates_both_sources_with_dedup_sorting_and_weak_dependency() {
        let tg_ok_app = Router::new().fallback(any(|| async move {
            axum::Json(json!({
                "total": 10,
                "results": [
                    {"pk": "tg_shared", "n": "Dune Shared", "h": "c2f364ba7f59b22a1845b16fd8a1fc1783568f8b", "s": 3000000000u64, "se": 500, "le": 20, "c": "Movies"},
                    {"pk": "tg_only", "n": "Dune TGx Only", "h": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "s": 2000000000u64, "se": 800, "le": 10, "c": "Movies"}
                ]
            }))
        }));
        let trb_ok_app = Router::new().fallback(any(|| async move {
            axum::Json(json!({
                "total": 20,
                "results": [
                    {"id": "trb_shared", "name": "Dune Shared Better Title", "infoHash": "C2F364BA7F59B22A1845B16FD8A1FC1783568F8B", "size": 3000000000u64, "seeders": 1200, "leechers": 50, "category": "Movies"},
                    {"id": "trb_only", "name": "Dune TRB Only", "infoHash": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", "size": 4000000000u64, "seeders": 600, "leechers": 30, "category": "Movies"}
                ]
            }))
        }));
        let err_app = Router::new().fallback(any(|| async move {
            (axum::http::StatusCode::SERVICE_UNAVAILABLE, "down")
        }));

        let l_tg = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let a_tg = l_tg.local_addr().unwrap();
        let s_tg = tokio::spawn(async move { axum::serve(l_tg, tg_ok_app).await.unwrap() });

        let l_trb = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let a_trb = l_trb.local_addr().unwrap();
        let s_trb = tokio::spawn(async move { axum::serve(l_trb, trb_ok_app).await.unwrap() });

        let l_err = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let a_err = l_err.local_addr().unwrap();
        let s_err = tokio::spawn(async move { axum::serve(l_err, err_app).await.unwrap() });

        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        // 1. Both succeed -> deduplicated, merged, sorted by seeders desc
        let both = search_both_with(
            &client,
            &format!("http://{a_tg}"),
            &client,
            &format!("http://{a_trb}"),
            None,
            "dune",
            8,
        )
        .await
        .unwrap();
        assert_eq!(
            both.succeeded_sources,
            vec![SOURCE_TORRENTGALAXY, SOURCE_THERARBG]
        );
        assert!(both.failed_sources.is_empty());
        assert_eq!(both.total, 30);
        assert_eq!(both.hits.len(), 3);
        assert_eq!(both.hits[0].seeders, 1200);
        assert_eq!(both.hits[0].pk, "trb_shared");
        assert_eq!(both.hits[0].source, SOURCE_BOTH);
        assert_eq!(both.hits[1].title, "Dune TGx Only");
        assert_eq!(both.hits[1].source, SOURCE_TORRENTGALAXY);
        assert_eq!(both.hits[2].title, "Dune TRB Only");
        assert_eq!(both.hits[2].source, SOURCE_THERARBG);
        let text = format_search_outcome("dune", &both);
        assert!(text.contains("torrentGalaxy + TheRarBg"));
        assert!(text.contains("双站"));

        // 2. Weak dependency: TGx fails, TheRarBg succeeds -> succeeds with degraded notice
        let only_trb = search_both_with(
            &client,
            &format!("http://{a_err}"),
            &client,
            &format!("http://{a_trb}"),
            None,
            "dune",
            8,
        )
        .await
        .unwrap();
        assert_eq!(only_trb.succeeded_sources, vec![SOURCE_THERARBG]);
        assert_eq!(only_trb.failed_sources, vec![SOURCE_TORRENTGALAXY]);
        assert_eq!(only_trb.hits.len(), 2);
        let trb_text = format_search_outcome("dune", &only_trb);
        assert!(trb_text.contains("torrentGalaxy 暂不可用"));

        // 3. Weak dependency: TheRarBg fails, TGx succeeds -> succeeds with degraded notice
        let only_tg = search_both_with(
            &client,
            &format!("http://{a_tg}"),
            &client,
            &format!("http://{a_err}"),
            None,
            "dune",
            8,
        )
        .await
        .unwrap();
        assert_eq!(only_tg.succeeded_sources, vec![SOURCE_TORRENTGALAXY]);
        assert_eq!(only_tg.failed_sources, vec![SOURCE_THERARBG]);
        assert_eq!(only_tg.hits.len(), 2);
        let tg_text = format_search_outcome("dune", &only_tg);
        assert!(tg_text.contains("TheRarBg 暂不可用"));

        // 4. Weak dependency: both fail -> returns error mentioning both sources
        let err = search_both_with(
            &client,
            &format!("http://{a_err}"),
            &client,
            &format!("http://{a_err}"),
            None,
            "dune",
            8,
        )
        .await
        .unwrap_err();
        let err_msg = format!("{err:#}");
        assert!(err_msg.contains(SOURCE_TORRENTGALAXY));
        assert!(err_msg.contains(SOURCE_THERARBG));

        s_tg.abort();
        s_trb.abort();
        s_err.abort();
    }
}
