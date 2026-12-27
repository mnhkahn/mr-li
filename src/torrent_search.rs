use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use crate::config::Config;
use crate::download::{ProxyMode, format_bytes, resolve_proxy};

pub const SEARCH_HELP: &str = "/search <关键词>  在 torrentGalaxy 搜索种子磁力链接（按做种数排序）\n\
     别名：/torrents <关键词>；也可在 /download 中使用：/download search <关键词>";

const DEFAULT_BASE_URL: &str = "https://torrentgalaxy.net";
const DEFAULT_LIMIT: usize = 8;
const MAX_LIMIT: usize = 10;
const MAX_QUERY_CHARS: usize = 150;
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TorrentHit {
    pub title: String,
    pub infohash: String,
    pub size: u64,
    pub seeders: u64,
    pub leechers: u64,
    pub category: String,
    pub magnet: String,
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
        out.push(TorrentHit {
            title,
            infohash,
            size: number_field(r, "s"),
            seeders: number_field(r, "se"),
            leechers: number_field(r, "le"),
            category: r["c"].as_str().unwrap_or("").to_owned(),
            magnet,
        });
        if out.len() >= limit.clamp(1, MAX_LIMIT) {
            break;
        }
    }
    out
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

pub async fn search(cfg: &Config, query: &str, limit: usize) -> Result<(Vec<TorrentHit>, u64)> {
    let base = std::env::var("MR_LI_TORRENTGALAXY_BASE_URL")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_BASE_URL.to_owned());
    let (proxy_url, _) = resolve_proxy(ProxyMode::Auto, &base, &cfg.download_proxy).await?;
    let mut builder = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::limited(5));
    if let Some(p) = proxy_url {
        builder = builder.proxy(reqwest::Proxy::all(p)?);
    }
    let client = builder.build()?;
    search_with(&client, &base, query, limit).await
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

pub fn format_results(query: &str, hits: &[TorrentHit], total: usize) -> String {
    if hits.is_empty() {
        return format!(
            "torrentGalaxy 没有找到「{query}」相关的种子。可以试试英文名、IMDb 编号（如 tt0133093）或缩短关键词。"
        );
    }
    let mut lines = vec![format!(
        "torrentGalaxy 搜索「{query}」：共 {total} 条，按做种数排序前 {} 个",
        hits.len()
    )];
    for (i, h) in hits.iter().enumerate() {
        let cat = category_label(&h.category);
        let meta = if cat.is_empty() {
            format!(
                "{} · 做种 {} / 下载 {}",
                format_bytes(h.size),
                h.seeders,
                h.leechers
            )
        } else {
            format!(
                "{} · 做种 {} / 下载 {} · {cat}",
                format_bytes(h.size),
                h.seeders,
                h.leechers
            )
        };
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

pub async fn command_for(cfg: &Config, session_key: &str, args: &str) -> Result<String> {
    let query = args.trim();
    if query.is_empty() || matches!(query, "help" | "-h" | "--help") {
        return Ok(SEARCH_HELP.to_owned());
    }
    ensure!(
        query.chars().count() <= MAX_QUERY_CHARS,
        "搜索关键词过长（最多 {MAX_QUERY_CHARS} 个字符）"
    );
    let (hits, total) = search(cfg, query, DEFAULT_LIMIT).await?;
    cache_results(session_key, &hits);
    Ok(format_results(query, &hits, total as usize))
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
                title: "Top Gun Maverick 1080p".into(),
                infohash: "74C36821BF9766649EA51D082ED330B99047F5B6".into(),
                size: 3_000_000_000,
                seeders: 42,
                leechers: 3,
                category: "Movies".into(),
                magnet: "magnet:?xt=urn:btih:74C36821BF9766649EA51D082ED330B99047F5B6".into(),
            },
            TorrentHit {
                title: "Top Gun Maverick 720p".into(),
                infohash: "604461F80B48E0C2957ECA9DBDC4EAFCF48BE6C0".into(),
                size: 1_500_000_000,
                seeders: 18,
                leechers: 1,
                category: "Movies".into(),
                magnet: "magnet:?xt=urn:btih:604461F80B48E0C2957ECA9DBDC4EAFCF48BE6C0".into(),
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
}
