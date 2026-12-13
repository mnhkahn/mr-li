//! Resolve album requests to Apple Music streaming or the local library.
use super::{SearchResponse, local, playlist::Queue, storefront_code};
use anyhow::{Context, Result, bail, ensure};
use reqwest::Client;
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::Duration,
};

pub struct AlbumPlan {
    pub stream: Option<(String, String)>,
    pub local: Option<Queue>,
}

pub async fn plan(
    query: &str,
    root: &Path,
    files: Vec<PathBuf>,
    storefront: &str,
) -> Result<AlbumPlan> {
    let query = query.trim();
    let (artist, title, newest) = parse_album_request(query);
    if newest && artist.is_empty() {
        bail!("请说明歌手名，例如：播放周杰伦最新的专辑");
    }

    let region = storefront_code(storefront)?;
    let client = Client::builder().timeout(Duration::from_secs(8)).build()?;
    let (term, limit) = if newest {
        (artist.clone(), "25")
    } else if artist.is_empty() {
        (query.replace('/', " ").trim().to_owned(), "1")
    } else {
        (format!("{artist} {title}"), "1")
    };
    let albums_found: SearchResponse<CatalogAlbum> = client
        .get("https://itunes.apple.com/search")
        .query(&[
            ("term", term.as_str()),
            ("country", region.as_str()),
            ("media", "music"),
            ("entity", "album"),
            ("limit", limit),
        ])
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .context("Apple 专辑搜索失败")?
        .json()
        .await
        .context("无法读取 Apple 专辑搜索结果")?;
    let mut catalog = albums_found.results;
    if newest {
        catalog.sort_by(|a, b| b.release_date.cmp(&a.release_date));
    }
    let picked = catalog
        .iter()
        .position(|album| matches_artist(album, &artist))
        .and_then(|index| catalog.get(index))
        .or_else(|| catalog.first())
        .with_context(|| format!("Apple 搜索没有找到「{query}」的专辑"))?;
    let album_id = picked.collection_id;
    let album_title = picked.collection_name.clone();
    let track_results: SearchResponse<CatalogItem> = client
        .get("https://itunes.apple.com/lookup")
        .query(&[
            ("id", album_id.to_string().as_str()),
            ("country", region.as_str()),
            ("entity", "song"),
        ])
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .context("Apple 专辑曲目查询失败")?
        .json()
        .await
        .context("无法读取 Apple 专辑曲目")?;
    let (tracks, stream_url) = catalog_tracks(album_id, track_results.results);
    let stream = stream_url.map(|url| (url, album_title.clone()));

    let mut library = index(root, files);
    let choices = match_tracks(&library, &tracks);
    let local = match choices.as_slice() {
        [key] => {
            let key = (*key).clone();
            Some(queue(&mut library, root, &key, &album_title))
        }
        _ => None,
    };
    ensure!(
        stream.is_some() || local.is_some(),
        "Apple 找到了「{}」，但拿不到可播放的曲目，本地资料库也没有匹配的专辑文件。",
        album_title
    );
    Ok(AlbumPlan { stream, local })
}

fn matches_artist(album: &CatalogAlbum, artist: &str) -> bool {
    let key = normalize(artist);
    !key.is_empty()
        && album
            .artist_name
            .as_deref()
            .map(|name| {
                let name = normalize(name);
                name.contains(&key) || key.contains(&name)
            })
            .unwrap_or(false)
}

fn split_artist_title(query: &str) -> (String, String) {
    if let Some((artist, title)) = query.split_once('/') {
        return (artist.trim().to_owned(), title.trim().to_owned());
    }
    let query = query.replace('/', " ");
    if let Some((artist, title)) = query.split_once("的专辑") {
        return (artist.trim().to_owned(), title.to_owned());
    }
    if let Some((artist, title)) = query.split_once('的') {
        return (artist.trim().to_owned(), title.to_owned());
    }
    (String::new(), query.trim().to_owned())
}

fn clean_title(title: &str) -> String {
    let mut title = title
        .trim()
        .trim_matches(['《', '》', '「', '」', '“', '”'])
        .trim();
    for keyword in [
        "最新的专辑",
        "最新专辑",
        "的新专辑",
        "的专辑",
        "最新",
        "新专辑",
        "专辑",
    ] {
        if let Some(rest) = title.strip_suffix(keyword) {
            title = rest;
            break;
        }
        if let Some(rest) = title.strip_prefix(keyword) {
            title = rest;
            break;
        }
    }
    title.trim().to_owned()
}

fn parse_album_request(query: &str) -> (String, String, bool) {
    let (mut artist, title) = split_artist_title(query);
    let title = clean_title(&title);
    let newest =
        title.is_empty() || matches!(title.as_str(), "新" | "新专辑") || title.contains("最新");
    if newest {
        for suffix in ["最新的", "最新", "的新"] {
            if let Some(rest) = artist.strip_suffix(suffix) {
                artist = rest.trim().to_owned();
            }
        }
    }
    (artist, title, newest)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CatalogAlbum {
    collection_id: u64,
    collection_name: String,
    artist_name: Option<String>,
    release_date: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CatalogItem {
    kind: Option<String>,
    collection_id: Option<u64>,
    disc_number: Option<u32>,
    track_number: Option<u32>,
    track_name: Option<String>,
    track_view_url: Option<String>,
}

fn catalog_tracks(
    id: u64,
    items: Vec<CatalogItem>,
) -> (BTreeMap<(u32, u32), String>, Option<String>) {
    let mut tracks = BTreeMap::new();
    let mut first_url = None;
    for item in items {
        if item.kind.as_deref() != Some("song") || item.collection_id != Some(id) {
            continue;
        }
        let Some(name) = item.track_name else {
            continue;
        };
        if first_url.is_none()
            && let Some(url) = item.track_view_url
        {
            first_url = Some(url);
        }
        tracks.insert(
            (
                item.disc_number.unwrap_or(1),
                item.track_number.unwrap_or(0),
            ),
            normalize(&name),
        );
    }
    (tracks, first_url)
}

fn match_tracks<'a>(
    albums: &'a AlbumTracks,
    tracks: &BTreeMap<(u32, u32), String>,
) -> Vec<&'a (String, String)> {
    if tracks.is_empty() {
        return Vec::new();
    }
    let mut best = Vec::new();
    let mut best_count = 0;
    for (album, files) in albums {
        let evidence = files
            .iter()
            .filter_map(|(position, path)| {
                let name = tracks.get(position)?;
                (!name.is_empty() && normalize(&local::title(path)) == *name).then_some(position)
            })
            .collect::<std::collections::BTreeSet<_>>()
            .len();
        // Require agreement across the disc/track sequence to avoid a shared song
        // (for example on a compilation) selecting an unrelated local album.
        if evidence < tracks.len().min(3) || evidence * 2 < tracks.len() || evidence < best_count {
            continue;
        }
        if evidence > best_count {
            best.clear();
            best_count = evidence;
        }
        best.push(album);
    }
    best
}

fn index(root: &Path, files: Vec<PathBuf>) -> AlbumTracks {
    let mut albums: BTreeMap<_, Vec<_>> = BTreeMap::new();
    for path in files {
        let Some(relative) = path.strip_prefix(root).ok().and_then(Path::parent) else {
            continue;
        };
        let mut directories = relative.components();
        let (Some(artist), Some(album)) = (directories.next(), directories.next()) else {
            continue;
        };
        let key = (
            artist.as_os_str().to_string_lossy().into_owned(),
            album.as_os_str().to_string_lossy().into_owned(),
        );
        let disc = directories
            .filter_map(|part| disc_number(&part.as_os_str().to_string_lossy()))
            .next();
        let order = track_order(&path, disc);
        albums.entry(key).or_default().push((order, path));
    }
    albums
}

type AlbumTracks = BTreeMap<(String, String), Vec<((u32, u32), PathBuf)>>;

fn queue(albums: &mut AlbumTracks, root: &Path, key: &(String, String), title: &str) -> Queue {
    let mut tracks = albums.remove(key).expect("selected album exists");
    tracks.sort_unstable();
    Queue {
        name: format!("{title} · {}", key.0),
        root: root.into(),
        tracks: tracks.into_iter().map(|(_, path)| path).collect(),
    }
}

fn normalize(value: &str) -> String {
    value
        .chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

fn leading_number(value: &str) -> Option<(u32, &str)> {
    let rest = value.trim_start_matches(|c: char| c.is_ascii_digit());
    let digits = &value[..value.len() - rest.len()];
    Some((digits.parse().ok()?, rest))
}

fn disc_number(directory: &str) -> Option<u32> {
    let lower = directory.to_ascii_lowercase();
    let number = ["cd", "disc", "disk"]
        .iter()
        .find_map(|prefix| lower.strip_prefix(prefix))?;
    let (disc, rest) = leading_number(number.trim_start_matches([' ', '-', '_']))?;
    rest.trim().is_empty().then_some(disc)
}

fn track_order(path: &Path, folder_disc: Option<u32>) -> (u32, u32) {
    let name = path.file_stem().unwrap_or_default().to_string_lossy();
    let Some((first, rest)) = leading_number(&name) else {
        return (folder_disc.unwrap_or(1), u32::MAX);
    };
    if let Some((track, tail)) = rest.strip_prefix('-').and_then(leading_number)
        && tail.starts_with([' ', '.', '-', '_'])
    {
        return (first, track);
    }
    let track = if rest.is_empty() || rest.starts_with([' ', '.', '-', '_']) {
        first
    } else {
        u32::MAX
    };
    (folder_disc.unwrap_or(1), track)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn album_queue_orders_discs_and_tracks() -> Result<()> {
        let root = Path::new("/music");
        let paths = [
            "歌手甲/同名/CD 2/01 Finale.mp3",
            "歌手甲/同名/1-10 Ten.m4a",
            "歌手甲/同名/2 Opening.m4a",
        ];
        let mut albums = index(root, paths.iter().map(|path| root.join(path)).collect());
        let key = ("歌手甲".to_owned(), "同名".to_owned());
        let queue = queue(&mut albums, root, &key, "同名");
        assert_eq!(
            queue.tracks,
            [
                root.join(paths[2]),
                root.join(paths[1]),
                root.join(paths[0])
            ]
        );
        Ok(())
    }

    #[test]
    fn apple_tracks_identify_a_local_album_with_a_different_name() {
        let root = Path::new("/music");
        let files = [
            "周杰伦/Yeh, Hwei-Mei/01 以父之名.m4a",
            "周杰伦/Yeh, Hwei-Mei/02 懦夫.m4a",
            "周杰伦/Yeh, Hwei-Mei/03 晴天.m4a",
            "周杰伦/精选/03 晴天.m4a",
        ];
        let albums = index(root, files.iter().map(|path| root.join(path)).collect());
        let tracks = BTreeMap::from([
            ((1, 1), "以父之名".into()),
            ((1, 2), "懦夫".into()),
            ((1, 3), "晴天".into()),
        ]);
        assert_eq!(
            match_tracks(&albums, &tracks),
            [&("周杰伦".into(), "Yeh, Hwei-Mei".into())]
        );
    }

    #[test]
    fn newest_album_requests_reuse_the_artist_name() {
        assert_eq!(
            parse_album_request("周杰伦最新的"),
            ("周杰伦".to_owned(), String::new(), true)
        );
        assert_eq!(
            parse_album_request("周杰伦 / 太阳之子"),
            ("周杰伦".to_owned(), "太阳之子".to_owned(), false)
        );
        assert_eq!(
            parse_album_request("周杰伦的专辑十一月的肖邦"),
            ("周杰伦".to_owned(), "十一月的肖邦".to_owned(), false)
        );
        assert_eq!(
            parse_album_request("最新的专辑"),
            (String::new(), String::new(), true)
        );
    }
}
