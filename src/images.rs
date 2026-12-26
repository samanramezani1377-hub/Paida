//! Independent image metadata crawler and versioned delta exchange.
//! Image binaries are never downloaded or stored; only source URLs and metadata are kept.

use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use scraper::{Html, Selector};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use texting_robots::{Robot, get_robots_url};
use url::Url;

use crate::extract::normalize_url;
use crate::fetch::{Fetcher, Response};

const SCHEMA: &str = "
PRAGMA journal_mode=WAL;
PRAGMA synchronous=NORMAL;
CREATE TABLE IF NOT EXISTS meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS pages(
 url TEXT PRIMARY KEY, host TEXT NOT NULL, depth INTEGER NOT NULL,
 state INTEGER NOT NULL DEFAULT 0, last_seen INTEGER NOT NULL DEFAULT 0,
 retry_at INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS pages_queue ON pages(state,depth);
CREATE TABLE IF NOT EXISTS images(
 image_url TEXT NOT NULL, page_url TEXT NOT NULL,
 alt TEXT NOT NULL DEFAULT '', title TEXT NOT NULL DEFAULT '',
 width INTEGER, height INTEGER, last_seen INTEGER NOT NULL,
 index_dirty INTEGER NOT NULL DEFAULT 1,
 PRIMARY KEY(image_url,page_url)
);
CREATE TABLE IF NOT EXISTS videos(
 video_url TEXT NOT NULL, page_url TEXT NOT NULL,
 title TEXT NOT NULL DEFAULT '', description TEXT NOT NULL DEFAULT '',
 thumbnail_url TEXT NOT NULL DEFAULT '', duration TEXT NOT NULL DEFAULT '',
 last_seen INTEGER NOT NULL, index_dirty INTEGER NOT NULL DEFAULT 1,
 PRIMARY KEY(video_url,page_url)
);
CREATE INDEX IF NOT EXISTS videos_page ON videos(page_url);
CREATE TABLE IF NOT EXISTS video_changes(
 id INTEGER PRIMARY KEY AUTOINCREMENT, producer TEXT NOT NULL, record_json TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS images_url ON images(image_url);
CREATE INDEX IF NOT EXISTS images_page ON images(page_url);
CREATE TABLE IF NOT EXISTS changes(
 id INTEGER PRIMARY KEY AUTOINCREMENT, producer TEXT NOT NULL,
 record_json TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS imports(
 producer TEXT NOT NULL, version INTEGER NOT NULL,
 checksum TEXT NOT NULL, imported_at INTEGER NOT NULL,
 records INTEGER NOT NULL,
 PRIMARY KEY(producer,version)
);
CREATE TABLE IF NOT EXISTS producer_state(
 producer TEXT PRIMARY KEY, last_version INTEGER NOT NULL DEFAULT 0
);
";

/// Resolve the independent media dataset root for both Search and Admin.
/// Production serves the search database through a stable symlink, so media
/// data belongs beside it, not inside a replaceable search generation.
pub fn default_data_root(search_data: &Path) -> PathBuf {
    if search_data
        .file_name()
        .is_some_and(|name| name == "search-current")
    {
        search_data.parent().unwrap_or(search_data).to_path_buf()
    } else {
        search_data.join("images-store")
    }
}

#[cfg(test)]
mod data_root_tests {
    use super::*;

    #[test]
    fn production_search_symlink_uses_shared_paida_data_root() {
        assert_eq!(
            default_data_root(Path::new("/var/lib/paida/search-current")),
            PathBuf::from("/var/lib/paida")
        );
    }

    #[test]
    fn local_search_data_keeps_an_isolated_images_store() {
        assert_eq!(
            default_data_root(Path::new("/tmp/paida-test-data")),
            PathBuf::from("/tmp/paida-test-data/images-store")
        );
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ImageRecord {
    pub image_url: String,
    pub page_url: String,
    pub alt: String,
    pub title: String,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub last_seen: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ImageManifest {
    pub dataset: String,
    pub producer: String,
    pub version: u64,
    pub parent_version: u64,
    pub format_version: u32,
    pub created_at: i64,
    pub records: usize,
    #[serde(default)]
    pub video_records: usize,
    pub checksum: String,
    pub crawl_state: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ImageBundle {
    pub manifest: ImageManifest,
    pub records: Vec<ImageRecord>,
    #[serde(default)]
    pub videos: Vec<VideoRecord>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct VideoRecord {
    pub video_url: String,
    pub page_url: String,
    pub title: String,
    pub description: String,
    pub thumbnail_url: String,
    pub duration: String,
    pub last_seen: i64,
}

fn hex_sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

pub fn db_path(data: &Path) -> PathBuf {
    data.join("images").join("images.db")
}

pub(crate) fn open(data: &Path) -> Result<Connection> {
    let dir = data.join("images");
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("creating image data directory {}", dir.display()))?;
    let db_path = dir.join("images.db");
    let c = Connection::open(&db_path)
        .with_context(|| format!("opening image metadata database {}", db_path.display()))?;
    c.busy_timeout(Duration::from_secs(10))?;
    c.execute_batch(SCHEMA)?;
    let has_retry_at: bool = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('pages') WHERE name='retry_at')",
        [],
        |r| r.get(0),
    )?;
    if !has_retry_at {
        c.execute(
            "ALTER TABLE pages ADD COLUMN retry_at INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
    }
    let has_index_dirty: bool = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('images') WHERE name='index_dirty')",
        [],
        |r| r.get(0),
    )?;
    if !has_index_dirty {
        c.execute(
            "ALTER TABLE images ADD COLUMN index_dirty INTEGER NOT NULL DEFAULT 1",
            [],
        )?;
    }
    let videos_have_index_dirty: bool = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('videos') WHERE name='index_dirty')",
        [],
        |r| r.get(0),
    )?;
    if !videos_have_index_dirty {
        c.execute(
            "ALTER TABLE videos ADD COLUMN index_dirty INTEGER NOT NULL DEFAULT 1",
            [],
        )?;
    }
    // The media worker checks for pending rows frequently. Partial indexes
    // keep the no-op path proportional to queued work instead of scanning the
    // complete media tables on every poll.
    c.execute_batch(
        "CREATE INDEX IF NOT EXISTS images_dirty_queue
             ON images(last_seen) WHERE index_dirty=1;
         CREATE INDEX IF NOT EXISTS videos_dirty_queue
             ON videos(last_seen) WHERE index_dirty=1;
         CREATE INDEX IF NOT EXISTS pages_due
             ON pages(state,retry_at,depth);",
    )?;
    Ok(c)
}

fn meta(c: &Connection, key: &str) -> Result<u64> {
    Ok(
        c.query_row("SELECT value FROM meta WHERE key=?1", [key], |r| {
            r.get::<_, String>(0)
        })
        .optional()?
        .and_then(|v| v.parse().ok())
        .unwrap_or(0),
    )
}

fn set_meta(c: &Connection, key: &str, value: u64) -> Result<()> {
    c.execute("INSERT INTO meta(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        params![key, value.to_string()])?;
    Ok(())
}

fn selector(s: &str) -> Selector {
    Selector::parse(s).expect("static selector")
}

fn dimension(v: Option<&str>) -> Option<u32> {
    v.and_then(|s| s.trim().trim_end_matches("px").parse::<u32>().ok())
        .filter(|n| *n > 0 && *n <= 100_000)
}

fn public_web_url(url: &Url) -> bool {
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || !matches!(url.port_or_known_default(), Some(80 | 443))
    {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    let host = host.to_ascii_lowercase();
    if host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.ends_with(".internal")
        || host.ends_with(".lan")
    {
        return false;
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        return crate::fetch::is_public(ip);
    }
    true
}

fn safe_http_url(base: &Url, raw: &str) -> Option<String> {
    let raw = raw.trim();
    // Media URLs are metadata, not payload containers. In particular, some
    // sites expose an entire base64-encoded SVG document as an HTTP path.
    // Keep extraction bounded and reject these pathological URLs early.
    if raw.is_empty()
        || raw.len() > 4096
        || raw.starts_with("data:")
        || raw.starts_with("javascript:")
    {
        return None;
    }
    let mut u = base.join(raw).ok()?;
    if !public_web_url(&u) {
        return None;
    }
    u = normalize_url(u);
    let normalized = u.to_string();
    (normalized.len() <= 4096).then_some(normalized)
}

fn parse_srcset(value: &str) -> Vec<&str> {
    value
        .split(',')
        .filter_map(|part| part.split_whitespace().next())
        .filter(|s| !s.is_empty())
        .collect()
}

fn extract_records(page_url: &Url, html: &str, seen: i64) -> Vec<ImageRecord> {
    let doc = Html::parse_document(html);
    let page_title = doc
        .select(&selector("title"))
        .next()
        .map(|n| {
            n.text()
                .collect::<String>()
                .trim()
                .chars()
                .take(500)
                .collect::<String>()
        })
        .unwrap_or_default();
    let mut out = Vec::new();
    let mut unique = std::collections::BTreeSet::new();
    let mut add =
        |raw: &str, alt: String, title: String, width: Option<u32>, height: Option<u32>| {
            if let Some(image_url) = safe_http_url(page_url, raw)
                && !is_decorative_image_url(&image_url, width, height)
                && unique.insert(image_url.clone())
            {
                out.push(ImageRecord {
                    image_url,
                    page_url: page_url.to_string(),
                    alt,
                    title,
                    width,
                    height,
                    last_seen: seen,
                });
            }
        };
    for img in doc.select(&selector(
        "img[src], img[data-src], img[data-original], img[srcset]",
    )) {
        let v = img.value();
        let alt: String = v
            .attr("alt")
            .unwrap_or("")
            .trim()
            .chars()
            .take(500)
            .collect();
        let title: String = v
            .attr("title")
            .unwrap_or(&page_title)
            .trim()
            .chars()
            .take(500)
            .collect();
        let width = dimension(v.attr("width"));
        let height = dimension(v.attr("height"));
        if let Some(src) = v
            .attr("src")
            .or_else(|| v.attr("data-src"))
            .or_else(|| v.attr("data-original"))
        {
            add(src, alt.clone(), title.clone(), width, height);
        }
        if let Some(srcset) = v.attr("srcset")
            && let Some(src) = parse_srcset(srcset).last()
        {
            add(src, alt, title, width, height);
        }
    }
    for meta in doc.select(&selector(
        "meta[property='og:image'][content], meta[name='twitter:image'][content]",
    )) {
        if let Some(src) = meta.value().attr("content") {
            add(src, String::new(), page_title.clone(), None, None);
        }
    }
    out
}

pub(crate) fn is_video_media_url(raw: &str) -> bool {
    let parsed = Url::parse(raw).ok();
    let path = parsed
        .as_ref()
        .map(|url| url.path().to_ascii_lowercase())
        .unwrap_or_else(|| {
            raw.split(['?', '#'])
                .next()
                .unwrap_or(raw)
                .to_ascii_lowercase()
        });
    let filename = path.rsplit('/').next().unwrap_or("");
    let extension = filename.rsplit_once('.').map(|(_, ext)| ext).unwrap_or("");
    match extension {
        "mp4" | "webm" | "m4v" | "mov" | "ogv" | "m3u8" | "mpd" | "flv" => true,
        "mp3" | "m4a" | "aac" | "wav" | "opus" | "flac" | "ogg" | "html" | "htm" | "webp" => false,
        _ => {
            let Some(url) = parsed else { return false };
            let host = url.host_str().unwrap_or("").to_ascii_lowercase();
            let provider = [
                "youtube.com",
                "youtu.be",
                "aparat.com",
                "vimeo.com",
                "dailymotion.com",
                "namasha.com",
                "telewebion.com",
            ]
            .iter()
            .any(|domain| host == *domain || host.ends_with(&format!(".{domain}")));
            provider && path.len() > 1
        }
    }
}

fn is_decorative_image_url(raw: &str, width: Option<u32>, height: Option<u32>) -> bool {
    let path = Url::parse(raw)
        .map(|url| url.path().to_ascii_lowercase())
        .unwrap_or_default();
    let decorative = [
        "logo",
        "favicon",
        "avatar",
        "badge",
        "trustseal",
        "enamad",
        "pixel",
        "spacer",
        "placeholder",
        "loading",
        "sprite",
    ];
    decorative.iter().any(|token| path.contains(token))
        || matches!((width, height), (Some(w), Some(h)) if w < 96 || h < 72 || w.saturating_mul(h) < 10_000)
}

fn extract_video_records(page_url: &Url, html: &str, seen: i64) -> Vec<VideoRecord> {
    let doc = Html::parse_document(html);
    let mut out = Vec::new();
    let mut unique = std::collections::BTreeSet::new();
    let page_title = doc
        .select(&selector("title"))
        .next()
        .map(|n| n.text().collect::<String>().trim().to_string())
        .unwrap_or_default();
    let page_desc = doc
        .select(&selector(
            "meta[name='description'][content],meta[property='og:description'][content]",
        ))
        .next()
        .and_then(|n| n.value().attr("content"))
        .unwrap_or("")
        .trim()
        .to_string();
    let page_thumb = doc
        .select(&selector(
            "meta[property='og:image'][content],meta[name='twitter:image'][content]",
        ))
        .next()
        .and_then(|n| n.value().attr("content"))
        .unwrap_or("")
        .to_string();
    let mut add =
        |raw: &str, title: String, description: String, thumb: String, duration: String| {
            if !is_video_media_url(raw) {
                return;
            }
            if page_url.path() == "/"
                && title.trim() == page_title.trim()
                && description.trim() == page_desc.trim()
            {
                return;
            }
            if let Some(video_url) = safe_http_url(page_url, raw) {
                let thumbnail_source = if thumb.is_empty() {
                    page_thumb.as_str()
                } else {
                    thumb.as_str()
                };
                let thumbnail_url = if thumbnail_source.is_empty() {
                    String::new()
                } else {
                    safe_http_url(page_url, thumbnail_source).unwrap_or_default()
                };
                if unique.insert(video_url.clone()) {
                    out.push(VideoRecord {
                        video_url,
                        page_url: page_url.to_string(),
                        title: title.chars().take(500).collect(),
                        description: description.chars().take(2000).collect(),
                        thumbnail_url,
                        duration: duration.chars().take(64).collect(),
                        last_seen: seen,
                    });
                }
            }
        };
    for node in doc.select(&selector("video[src],video source[src]")) {
        if let Some(raw) = node.value().attr("src") {
            add(
                raw,
                node.value()
                    .attr("title")
                    .or_else(|| node.value().attr("aria-label"))
                    .unwrap_or(&page_title)
                    .to_string(),
                page_desc.clone(),
                String::new(),
                String::new(),
            );
        }
    }
    for node in doc.select(&selector("iframe[src]")) {
        if let Some(raw) = node.value().attr("src") {
            let host = page_url
                .join(raw)
                .ok()
                .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
                .unwrap_or_default();
            if [
                "youtube.com",
                "youtu.be",
                "aparat.com",
                "vimeo.com",
                "dailymotion.com",
                "namasha.com",
                "telewebion.com",
            ]
            .iter()
            .any(|d| host == *d || host.ends_with(&format!(".{d}")))
            {
                add(
                    raw,
                    node.value()
                        .attr("title")
                        .unwrap_or(&page_title)
                        .to_string(),
                    page_desc.clone(),
                    String::new(),
                    String::new(),
                );
            }
        }
    }
    for node in doc.select(&selector("meta[property='og:video'][content],meta[property='og:video:url'][content],meta[name='twitter:player:stream'][content]")){if let Some(raw)=node.value().attr("content"){add(raw,page_title.clone(),page_desc.clone(),String::new(),String::new());}}
    for script in doc.select(&selector("script[type='application/ld+json']")) {
        let raw = script.text().collect::<String>();
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw) else {
            continue;
        };
        fn collect(v: &serde_json::Value, out: &mut Vec<(String, String, String, String, String)>) {
            match v {
                serde_json::Value::Array(a) => {
                    for x in a {
                        collect(x, out)
                    }
                }
                serde_json::Value::Object(m) => {
                    let yes = m.get("@type").is_some_and(|t| {
                        t.as_str()
                            .is_some_and(|s| s.eq_ignore_ascii_case("VideoObject"))
                            || t.as_array().is_some_and(|a| {
                                a.iter().any(|x| {
                                    x.as_str()
                                        .is_some_and(|s| s.eq_ignore_ascii_case("VideoObject"))
                                })
                            })
                    });
                    if yes {
                        let get =
                            |k: &str| m.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
                        let thumb = m
                            .get("thumbnailUrl")
                            .and_then(|x| {
                                x.as_str()
                                    .or_else(|| x.as_array().and_then(|a| a.first()?.as_str()))
                            })
                            .unwrap_or("")
                            .to_string();
                        let url = if get("contentUrl").is_empty() {
                            get("embedUrl")
                        } else {
                            get("contentUrl")
                        };
                        if !url.is_empty() {
                            out.push((
                                url,
                                get("name"),
                                get("description"),
                                thumb,
                                get("duration"),
                            ));
                        }
                    }
                    if let Some(g) = m.get("@graph") {
                        collect(g, out);
                    }
                }
                _ => {}
            }
        }
        let mut found = Vec::new();
        collect(&value, &mut found);
        for (url, title, desc, thumb, duration) in found {
            add(
                &url,
                if title.is_empty() {
                    page_title.clone()
                } else {
                    title
                },
                if desc.is_empty() {
                    page_desc.clone()
                } else {
                    desc
                },
                thumb,
                duration,
            );
        }
    }
    out
}
fn save_video_record(c: &Connection, r: &VideoRecord) -> Result<()> {
    c.execute("INSERT INTO videos(video_url,page_url,title,description,thumbnail_url,duration,last_seen) VALUES(?1,?2,?3,?4,?5,?6,?7) ON CONFLICT(video_url,page_url) DO UPDATE SET title=excluded.title,description=excluded.description,thumbnail_url=excluded.thumbnail_url,duration=excluded.duration,last_seen=excluded.last_seen,index_dirty=1",params![r.video_url,r.page_url,r.title,r.description,r.thumbnail_url,r.duration,r.last_seen])?;
    Ok(())
}
fn add_video_change(c: &Connection, producer: &str, r: &VideoRecord) -> Result<()> {
    let old:Option<String>=c.query_row("SELECT title||char(0)||description||char(0)||thumbnail_url||char(0)||duration FROM videos WHERE video_url=?1 AND page_url=?2",params![r.video_url,r.page_url],|x|x.get(0)).optional()?;
    let sig = format!(
        "{}\0{}\0{}\0{}",
        r.title, r.description, r.thumbnail_url, r.duration
    );
    if old.as_deref() == Some(sig.as_str()) {
        c.execute(
            "UPDATE videos SET last_seen=?3 WHERE video_url=?1 AND page_url=?2",
            params![r.video_url, r.page_url, r.last_seen],
        )?;
        return Ok(());
    }
    save_video_record(c, r)?;
    c.execute(
        "INSERT INTO video_changes(producer,record_json) VALUES(?1,?2)",
        params![producer, serde_json::to_string(r)?],
    )?;
    Ok(())
}
fn save_record(c: &Connection, record: &ImageRecord) -> Result<()> {
    c.execute(
        "INSERT INTO images(image_url,page_url,alt,title,width,height,last_seen) VALUES(?1,?2,?3,?4,?5,?6,?7)
         ON CONFLICT(image_url,page_url) DO UPDATE SET alt=excluded.alt,title=excluded.title,width=excluded.width,height=excluded.height,last_seen=excluded.last_seen,index_dirty=1",
        params![record.image_url, record.page_url, record.alt, record.title, record.width, record.height, record.last_seen])?;
    Ok(())
}

fn add_change(c: &Connection, producer: &str, record: &ImageRecord) -> Result<()> {
    let old: Option<String> = c.query_row(
        "SELECT alt || char(0) || title || char(0) || coalesce(width,-1) || char(0) || coalesce(height,-1) FROM images WHERE image_url=?1 AND page_url=?2",
        params![record.image_url, record.page_url], |r| r.get(0)).optional()?;
    let signature = format!(
        "{}\0{}\0{}\0{}",
        record.alt,
        record.title,
        record.width.map(|v| v as i64).unwrap_or(-1),
        record.height.map(|v| v as i64).unwrap_or(-1)
    );
    if old.as_deref() == Some(signature.as_str()) {
        c.execute(
            "UPDATE images SET last_seen=?3 WHERE image_url=?1 AND page_url=?2",
            params![record.image_url, record.page_url, record.last_seen],
        )?;
        return Ok(());
    }
    save_record(c, record)?;
    c.execute(
        "INSERT INTO changes(producer,record_json) VALUES(?1,?2)",
        params![producer, serde_json::to_string(record)?],
    )?;
    Ok(())
}

fn enqueue(c: &Connection, url: &Url, depth: u32) -> Result<()> {
    if !matches!(url.scheme(), "http" | "https") {
        return Ok(());
    }
    let host = url.host_str().unwrap_or_default();
    if host.is_empty() {
        return Ok(());
    }
    c.execute(
        "INSERT OR IGNORE INTO pages(url,host,depth) VALUES(?1,?2,?3)",
        params![url.as_str(), host, depth],
    )?;
    Ok(())
}

fn next_page(c: &Connection) -> Result<Option<(String, u32)>> {
    let row = c
        .query_row(
            "SELECT url,depth FROM pages WHERE state IN (0,1) AND retry_at<=?1 ORDER BY retry_at,depth,url LIMIT 1",
            [now()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    if let Some((url, depth)) = &row {
        c.execute("UPDATE pages SET state=2 WHERE url=?1", [url])?;
        let _ = depth;
    }
    Ok(row)
}

/// Revisit successful pages weekly and retry failed pages after one hour.
fn finish_page(c: &Connection, url: &str, success: bool) -> Result<()> {
    let seen = now();
    let retry_at = seen + if success { 7 * 24 * 3600 } else { 3600 };
    c.execute(
        "UPDATE pages SET state=1,last_seen=?2,retry_at=?3 WHERE url=?1",
        params![url, seen, retry_at],
    )?;
    Ok(())
}

fn bundle(c: &Connection, producer: &str, state: &str) -> Result<(ImageBundle, u64, u64)> {
    let last_export = meta(c, &format!("exported_change:{producer}"))?;
    let last_export_db =
        i64::try_from(last_export).context("image change cursor exceeds SQLite range")?;
    let mut stmt =
        c.prepare("SELECT id,record_json FROM changes WHERE producer=?1 AND id>?2 ORDER BY id")?;
    let rows = stmt.query_map(params![producer, last_export_db], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
    })?;
    let mut records = Vec::new();
    let mut max_id = last_export;
    for row in rows {
        let (id, json) = row?;
        max_id = max_id.max(id as u64);
        records.push(serde_json::from_str::<ImageRecord>(&json)?);
    }
    let video_cursor = meta(c, &format!("exported_video_change:{producer}"))?;
    let mut vs = c.prepare(
        "SELECT id,record_json FROM video_changes WHERE producer=?1 AND id>?2 ORDER BY id",
    )?;
    let vr = vs.query_map(params![producer, i64::try_from(video_cursor)?], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
    })?;
    let mut videos = Vec::new();
    let mut max_video_id = video_cursor;
    for row in vr {
        let (id, json) = row?;
        max_video_id = max_video_id.max(id as u64);
        videos.push(serde_json::from_str::<VideoRecord>(&json)?);
    }
    let bytes = if videos.is_empty() {
        serde_json::to_vec(&records)?
    } else {
        serde_json::to_vec(&(&records, &videos))?
    };
    let checksum = hex_sha256(&bytes);
    let parent_db = c
        .query_row(
            "SELECT last_version FROM producer_state WHERE producer=?1",
            [producer],
            |r| r.get::<_, i64>(0),
        )
        .optional()?
        .unwrap_or(0);
    let parent = u64::try_from(parent_db).context("invalid stored image producer version")?;
    let version = parent
        .checked_add(1)
        .context("image producer version overflow")?;
    let manifest = ImageManifest {
        dataset: "paida-images".into(),
        producer: producer.into(),
        version,
        parent_version: parent,
        format_version: 1,
        created_at: now(),
        records: records.len(),
        video_records: videos.len(),
        checksum,
        crawl_state: state.into(),
    };
    Ok((
        ImageBundle {
            manifest,
            records,
            videos,
        },
        max_id,
        max_video_id,
    ))
}

fn write_bundle(data: &Path, producer: &str, state: &str) -> Result<PathBuf> {
    let mut c = open(data)?;
    let (b, max_id, max_video_id) = bundle(&c, producer, state)?;
    let dir = data.join("images").join("outgoing");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{}-{:06}.json", producer, b.manifest.version));
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec(&b)?)?;
    std::fs::rename(&tmp, &path)?;
    let tx = c.transaction()?;
    set_meta(&tx, &format!("exported_change:{producer}"), max_id)?;
    set_meta(
        &tx,
        &format!("exported_video_change:{producer}"),
        max_video_id,
    )?;
    let max_id_db = i64::try_from(max_id).context("image change cursor exceeds SQLite range")?;
    tx.execute(
        "DELETE FROM changes WHERE producer=?1 AND id<=?2",
        params![producer, max_id_db],
    )?;
    tx.execute(
        "DELETE FROM video_changes WHERE producer=?1 AND id<=?2",
        params![producer, i64::try_from(max_video_id)?],
    )?;
    tx.execute(
        "INSERT INTO producer_state(producer,last_version) VALUES(?1,?2)
        ON CONFLICT(producer) DO UPDATE SET last_version=excluded.last_version",
        params![
            producer,
            i64::try_from(b.manifest.version).context("image version exceeds SQLite range")?
        ],
    )?;
    tx.commit()?;
    Ok(path)
}

async fn robots_allowed(
    fetcher: &Fetcher,
    url: &Url,
    cache: &mut std::collections::HashMap<String, Option<Vec<u8>>>,
) -> (bool, Duration) {
    let origin = format!(
        "{}://{}:{}",
        url.scheme(),
        url.host_str().unwrap_or(""),
        url.port_or_known_default().unwrap_or(0)
    );
    if !cache.contains_key(&origin) {
        let fetched = async {
            let raw = get_robots_url(url.as_str()).ok()?;
            let mut robots_url = Url::parse(&raw).ok()?;
            for _ in 0..5 {
                match fetcher.get(&robots_url).await.ok()? {
                    Response::Page { body, .. } => return Some(Some(body)),
                    Response::Redirect(next) => robots_url = next,
                    Response::Status(s) if (400..500).contains(&s) && !matches!(s, 408 | 425) => {
                        return Some(Some(Vec::new()));
                    }
                    _ => return Some(None),
                }
            }
            Some(None)
        }
        .await
        .flatten();
        cache.insert(origin.clone(), fetched);
    }
    let Some(Some(body)) = cache.get(&origin) else {
        return (false, Duration::from_secs(1));
    };
    if body.is_empty() {
        return (true, Duration::ZERO);
    }
    match Robot::new("PaidaBot", body) {
        Ok(robot) => {
            let delay = robot
                .delay
                .filter(|d| d.is_finite() && *d > 0.0)
                .map(|d| Duration::from_secs_f32(d.min(30.0)))
                .unwrap_or(Duration::ZERO);
            (robot.allowed(url.as_str()), delay)
        }
        Err(_) => (false, Duration::from_secs(1)),
    }
}

struct CrawlLock(PathBuf);

impl CrawlLock {
    fn acquire(data: &Path) -> Result<Self> {
        let dir = data.join("images");
        std::fs::create_dir_all(&dir)?;
        let path = dir.join("crawl.lock");
        for _ in 0..2 {
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(mut file) => {
                    use std::io::Write;
                    writeln!(file, "{}", std::process::id())?;
                    return Ok(Self(path));
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    let pid = std::fs::read_to_string(&path)
                        .ok()
                        .and_then(|v| v.trim().parse::<u32>().ok());
                    if pid.is_some_and(|p| Path::new(&format!("/proc/{p}")).exists()) {
                        bail!("image crawler is already running (pid {})", pid.unwrap());
                    }
                    std::fs::remove_file(&path).context("removing stale image crawler lock")?;
                }
                Err(e) => return Err(e.into()),
            }
        }
        bail!("could not acquire image crawler lock")
    }
}

impl Drop for CrawlLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

pub async fn crawl(
    data: &Path,
    seed_file: &Path,
    max_pages: usize,
    minutes: u64,
    delay_ms: u64,
    producer: &str,
) -> Result<PathBuf> {
    if producer.is_empty()
        || producer.len() > 32
        || !producer
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        bail!("invalid producer name");
    }
    let _lock = CrawlLock::acquire(data)?;
    let c = open(data)?;
    // A previous process may have been killed while holding a page claim.
    c.execute("UPDATE pages SET state=0,retry_at=0 WHERE state=2", [])?;
    for line in std::fs::read_to_string(seed_file)?.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let full = if line.contains("://") {
            line.to_string()
        } else {
            format!("https://{line}/")
        };
        if let Ok(url) = Url::parse(&full) {
            enqueue(&c, &normalize_url(url), 0)?;
        }
    }
    drop(c);
    let fetcher = Fetcher::new(false)?.limit_requests(1);
    let end = Instant::now() + Duration::from_secs(minutes.saturating_mul(60));
    let mut attempted = 0usize;
    let mut robots_cache = std::collections::HashMap::new();
    while attempted < max_pages && Instant::now() < end {
        let c = open(data)?;
        let Some((raw, depth)) = next_page(&c)? else {
            break;
        };
        drop(c);
        let mut current = Url::parse(&raw)?;
        let mut success = false;
        for _ in 0..6 {
            let (allowed, robots_delay) =
                robots_allowed(&fetcher, &current, &mut robots_cache).await;
            if !allowed {
                break;
            }
            if !robots_delay.is_zero() {
                tokio::time::sleep(robots_delay).await;
            }
            match fetcher.get(&current).await {
                Ok(Response::Redirect(next)) => current = next,
                Ok(Response::Page {
                    body,
                    charset,
                    content_type,
                    ..
                }) if content_type.contains("html") || content_type.contains("xhtml") => {
                    let html = crate::extract::decode(&body, charset.as_deref());
                    let seen = now();
                    let records = extract_records(&current, &html, seen);
                    let video_records = extract_video_records(&current, &html, seen);
                    let doc = Html::parse_document(&html);
                    let c = open(data)?;
                    for record in &records {
                        add_change(&c, producer, record)?;
                    }
                    for record in &video_records {
                        add_video_change(&c, producer, record)?;
                    }
                    if depth < 3 {
                        for a in doc.select(&selector("a[href]")) {
                            if let Some(href) = a.value().attr("href")
                                && let Some(url) = safe_http_url(&current, href)
                                && let Ok(url) = Url::parse(&url)
                            {
                                let host = url.host_str().unwrap_or("");
                                if host.ends_with(".ir") || host == current.host_str().unwrap_or("")
                                {
                                    enqueue(&c, &url, depth + 1)?;
                                }
                            }
                        }
                    }
                    finish_page(&c, &raw, true)?;
                    success = true;
                    break;
                }
                Ok(_) => break,
                Err(_) => break,
            }
        }
        if !success {
            let c = open(data)?;
            finish_page(&c, &raw, false)?;
        }
        attempted += 1;
        if delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        }
    }
    eprintln!("image crawler attempted {attempted} pages");
    write_bundle(data, producer, "complete")
}

#[derive(Clone, Debug, Serialize)]
pub struct ImportReport {
    pub status: String,
    pub producer: String,
    pub version: u64,
    pub source_checksum: String,
    pub imported_images: usize,
    pub imported_videos: usize,
    pub skipped_images: usize,
    pub skipped_videos: usize,
    pub cleared_thumbnails: usize,
}

fn valid_import_url(raw: &str) -> bool {
    if raw.is_empty() || raw.len() > 4096 {
        return false;
    }
    Url::parse(raw).is_ok_and(|url| public_web_url(&url))
}

pub fn import_bundle(data: &Path, file: &Path) -> Result<ImportReport> {
    let size = std::fs::metadata(file)
        .with_context(|| format!("reading image bundle metadata {}", file.display()))?
        .len();
    if size > 256 * 1024 * 1024 {
        bail!("image bundle exceeds 256 MiB limit");
    }
    let bytes =
        std::fs::read(file).with_context(|| format!("reading image bundle {}", file.display()))?;
    let b: ImageBundle = serde_json::from_slice(&bytes).context("invalid image bundle JSON")?;
    let expected_version = b.manifest.parent_version.checked_add(1);
    let total_records = b.records.len().checked_add(b.videos.len());
    if b.manifest.dataset != "paida-images"
        || b.manifest.format_version != 1
        || b.manifest.records != b.records.len()
        || b.manifest.video_records != b.videos.len()
        || total_records.is_none_or(|n| n > 1_000_000)
        || b.manifest.producer.is_empty()
        || b.manifest.producer.len() > 32
        || !b
            .manifest
            .producer
            .bytes()
            .all(|v| v.is_ascii_lowercase() || v.is_ascii_digit() || v == b'-')
        || expected_version != Some(b.manifest.version)
    {
        bail!("image bundle manifest is invalid");
    }

    // Verify the immutable source payload before any sanitization. The
    // manifest checksum must describe the artifact exactly as produced.
    let checksum_bytes = if b.videos.is_empty() {
        serde_json::to_vec(&b.records)?
    } else {
        serde_json::to_vec(&(&b.records, &b.videos))?
    };
    let checksum = hex_sha256(&checksum_bytes);
    if checksum != b.manifest.checksum {
        bail!("image bundle checksum mismatch");
    }

    let c = open(data)?;
    let version_db =
        i64::try_from(b.manifest.version).context("image version exceeds SQLite range")?;
    let existing: Option<String> = c
        .query_row(
            "SELECT checksum FROM imports WHERE producer=?1 AND version=?2",
            params![b.manifest.producer, version_db],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(old) = existing {
        if old == b.manifest.checksum {
            return Ok(ImportReport {
                status: "already_imported".into(),
                producer: b.manifest.producer,
                version: b.manifest.version,
                source_checksum: b.manifest.checksum,
                imported_images: 0,
                imported_videos: 0,
                skipped_images: 0,
                skipped_videos: 0,
                cleared_thumbnails: 0,
            });
        }
        bail!("version identity collision: same producer/version has a different checksum");
    }

    let mut valid_images = Vec::with_capacity(b.records.len());
    let mut skipped_images = 0usize;
    for record in &b.records {
        let metadata_valid = record.alt.len() <= 2000
            && record.title.len() <= 2000
            && record.last_seen >= 0
            && record.width.is_none_or(|v| v > 0 && v <= 100_000)
            && record.height.is_none_or(|v| v > 0 && v <= 100_000);
        if metadata_valid
            && valid_import_url(&record.image_url)
            && valid_import_url(&record.page_url)
        {
            valid_images.push(record.clone());
        } else {
            skipped_images += 1;
        }
    }

    let mut valid_videos = Vec::with_capacity(b.videos.len());
    let mut skipped_videos = 0usize;
    let mut cleared_thumbnails = 0usize;
    for record in &b.videos {
        let metadata_valid = record.title.len() <= 2000
            && record.description.len() <= 4000
            && record.duration.len() <= 64
            && record.last_seen >= 0;
        if !metadata_valid
            || !valid_import_url(&record.video_url)
            || !valid_import_url(&record.page_url)
        {
            skipped_videos += 1;
            continue;
        }
        let mut clean = record.clone();
        if !clean.thumbnail_url.is_empty() && !valid_import_url(&clean.thumbnail_url) {
            // A broken/unsafe thumbnail does not invalidate an otherwise
            // useful video record. Keep the video and omit only its thumbnail.
            clean.thumbnail_url.clear();
            cleared_thumbnails += 1;
        }
        valid_videos.push(clean);
    }

    if total_records.unwrap_or(0) > 0 && valid_images.is_empty() && valid_videos.is_empty() {
        bail!("no valid media records remain after bundle sanitization; version was not imported");
    }

    let last_db = c
        .query_row(
            "SELECT last_version FROM producer_state WHERE producer=?1",
            [&b.manifest.producer],
            |r| r.get::<_, i64>(0),
        )
        .optional()?
        .unwrap_or(0);
    let last = u64::try_from(last_db).context("invalid stored image producer version")?;
    let next = last.checked_add(1).context("image version overflow")?;
    if b.manifest.parent_version != last || b.manifest.version != next {
        bail!("version chain mismatch: expected parent {last} and next version {next}");
    }

    let records_db = i64::try_from(valid_images.len() + valid_videos.len())
        .context("media record count exceeds SQLite range")?;
    let mut c = c;
    let tx = c.transaction()?;
    for record in &valid_images {
        save_record(&tx, record)?;
    }
    for record in &valid_videos {
        save_video_record(&tx, record)?;
    }
    tx.execute(
        "INSERT INTO imports(producer,version,checksum,imported_at,records) VALUES(?1,?2,?3,?4,?5)",
        params![
            b.manifest.producer,
            version_db,
            b.manifest.checksum,
            now(),
            records_db
        ],
    )?;
    tx.execute(
        "INSERT INTO producer_state(producer,last_version) VALUES(?1,?2)
        ON CONFLICT(producer) DO UPDATE SET last_version=excluded.last_version",
        params![b.manifest.producer, version_db],
    )?;
    tx.commit()?;

    let has_skips = skipped_images > 0 || skipped_videos > 0 || cleared_thumbnails > 0;
    Ok(ImportReport {
        status: if has_skips {
            "imported_with_skips"
        } else {
            "imported"
        }
        .into(),
        producer: b.manifest.producer,
        version: b.manifest.version,
        source_checksum: b.manifest.checksum,
        imported_images: valid_images.len(),
        imported_videos: valid_videos.len(),
        skipped_images,
        skipped_videos,
        cleared_thumbnails,
    })
}
#[derive(Clone, Debug, Serialize)]
pub struct ImageHit {
    pub image_url: String,
    pub page_url: String,
    pub alt: String,
    pub title: String,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub last_seen: i64,
}

pub fn search(data: &Path, search_data: &Path, query: &str, page: usize) -> Result<Vec<ImageHit>> {
    crate::media_index::search_images(data, search_data, query, page)
}

pub fn search_with_index(
    data: &Path,
    search_data: &Path,
    page_index: &crate::index::SearchIndex,
    query: &str,
    page: usize,
) -> Result<Vec<ImageHit>> {
    crate::media_index::search_images_with_index(data, search_data, page_index, query, page)
}

pub fn search_with_indexes(
    data: &Path,
    search_data: &Path,
    media_indexes: &crate::media_index::MediaSearchIndexes,
    page_index: &crate::index::SearchIndex,
    query: &str,
    page: usize,
) -> Result<Vec<ImageHit>> {
    crate::media_index::search_images_with_indexes(
        data,
        search_data,
        media_indexes,
        page_index,
        query,
        page,
    )
}
#[derive(Clone, Debug, Serialize)]
pub struct VideoHit {
    pub video_url: String,
    pub page_url: String,
    pub title: String,
    pub description: String,
    pub thumbnail_url: String,
    pub duration: String,
    pub last_seen: i64,
}
pub fn search_videos(
    data: &Path,
    search_data: &Path,
    query: &str,
    page: usize,
) -> Result<Vec<VideoHit>> {
    crate::media_index::search_videos(data, search_data, query, page)
}

pub fn search_videos_with_index(
    data: &Path,
    search_data: &Path,
    page_index: &crate::index::SearchIndex,
    query: &str,
    page: usize,
) -> Result<Vec<VideoHit>> {
    crate::media_index::search_videos_with_index(data, search_data, page_index, query, page)
}

pub fn search_videos_with_indexes(
    data: &Path,
    search_data: &Path,
    media_indexes: &crate::media_index::MediaSearchIndexes,
    page_index: &crate::index::SearchIndex,
    query: &str,
    page: usize,
) -> Result<Vec<VideoHit>> {
    crate::media_index::search_videos_with_indexes(
        data,
        search_data,
        media_indexes,
        page_index,
        query,
        page,
    )
}
pub fn ensure_initialized(data: &Path) -> Result<()> {
    drop(open(data)?);
    Ok(())
}

#[derive(Serialize)]
pub struct LocalVersion {
    pub filename: String,
    pub producer: String,
    pub version: u64,
    pub parent_version: u64,
    pub records: usize,
    pub checksum: String,
    pub imported: bool,
}

pub fn incoming_versions(data: &Path) -> Result<Vec<LocalVersion>> {
    let dir = data.join("images").join("incoming");
    std::fs::create_dir_all(&dir)?;
    let c = open(data)?;
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|v| v.to_str()) != Some("json") {
            continue;
        }
        let Ok(metadata) = std::fs::metadata(&path) else {
            continue;
        };
        if metadata.len() > 256 * 1024 * 1024 {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let Ok(b) = serde_json::from_slice::<ImageBundle>(&bytes) else {
            continue;
        };
        let imported: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM imports WHERE producer=?1 AND version=?2 AND checksum=?3)",
            params![b.manifest.producer,i64::try_from(b.manifest.version).unwrap_or(i64::MAX),b.manifest.checksum], |r| r.get(0)).unwrap_or(false);
        out.push(LocalVersion {
            filename: path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string(),
            producer: b.manifest.producer,
            version: b.manifest.version,
            parent_version: b.manifest.parent_version,
            records: b.manifest.records + b.manifest.video_records,
            checksum: b.manifest.checksum,
            imported,
        });
    }
    out.sort_by(|a, b| a.producer.cmp(&b.producer).then(a.version.cmp(&b.version)));
    Ok(out)
}

pub fn import_incoming(data: &Path, filename: &str) -> Result<ImportReport> {
    if filename.is_empty()
        || filename.len() > 160
        || !filename
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        bail!("invalid bundle filename");
    }
    let path = data.join("images").join("incoming").join(filename);
    let root = data.join("images").join("incoming");
    if path.parent() != Some(root.as_path()) {
        bail!("invalid incoming path");
    }
    import_bundle(data, &path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versioned_import_is_idempotent_and_searchable() {
        let base = std::env::temp_dir().join(format!("paida-images-test-{}", std::process::id()));
        let source = base.join("source");
        let target = base.join("target");
        let _ = std::fs::remove_dir_all(&base);
        let c = open(&source).unwrap();
        let record = ImageRecord {
            image_url: "https://cdn.example.ir/a.jpg".into(),
            page_url: "https://example.ir/news/1".into(),
            alt: "عکس سفر".into(),
            title: "گزارش سفر".into(),
            width: Some(640),
            height: Some(480),
            last_seen: 100,
        };
        add_change(&c, "github", &record).unwrap();
        drop(c);
        let bundle_path = write_bundle(&source, "github", "complete").unwrap();
        assert_eq!(
            import_bundle(&target, &bundle_path).unwrap().status,
            "imported"
        );
        assert_eq!(
            import_bundle(&target, &bundle_path).unwrap().status,
            "already_imported"
        );
        crate::media_index::initialize(&target).unwrap();
        crate::media_index::process_pending(&target).unwrap();
        let _search_store = crate::store::Store::open(&target).unwrap();
        assert_eq!(search(&target, &target, "سفر", 0).unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn import_sanitizes_oversized_svg_data_urls_without_rejecting_bundle() {
        let base =
            std::env::temp_dir().join(format!("paida-images-sanitize-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let target = base.join("target");
        let good = ImageRecord {
            image_url: "https://cdn.example.ir/good.jpg".into(),
            page_url: "https://example.ir/news/1".into(),
            alt: "تصویر سالم".into(),
            title: "خبر".into(),
            width: Some(640),
            height: Some(480),
            last_seen: 100,
        };
        let mut bad = good.clone();
        bad.image_url = format!("https://vistaamc.ir/{}", "PCFET0NUWVBF".repeat(800));
        let records = vec![good, bad];
        let payload = serde_json::to_vec(&records).unwrap();
        let bundle = ImageBundle {
            manifest: ImageManifest {
                dataset: "paida-images".into(),
                producer: "github".into(),
                version: 1,
                parent_version: 0,
                format_version: 1,
                created_at: 100,
                records: records.len(),
                video_records: 0,
                checksum: hex_sha256(&payload),
                crawl_state: "complete".into(),
            },
            records,
            videos: Vec::new(),
        };
        let path = base.join("bundle.json");
        std::fs::create_dir_all(&base).unwrap();
        std::fs::write(&path, serde_json::to_vec(&bundle).unwrap()).unwrap();

        let report = import_bundle(&target, &path).unwrap();
        assert_eq!(report.status, "imported_with_skips");
        assert_eq!(report.imported_images, 1);
        assert_eq!(report.skipped_images, 1);
        assert_eq!(report.imported_videos, 0);
        let c = open(&target).unwrap();
        let count: i64 = c
            .query_row("SELECT COUNT(*) FROM images", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1);
        drop(c);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn extracts_image_metadata_without_fetching_assets() {
        let base = Url::parse("https://example.ir/news/1").unwrap();
        let html = r#"<img src="/a.jpg" alt="عکس خبر" width="640" height="480"><img src="data:image/png;base64,xx"><meta property="og:image" content="https://cdn.example.ir/b.jpg">"#;
        let found = extract_records(&base, html, 10);
        assert_eq!(found.len(), 2);
        assert!(
            found
                .iter()
                .any(|r| r.alt == "عکس خبر" && r.width == Some(640))
        );
    }
    #[test]
    fn srcset_selects_largest_candidate_and_rejects_unsafe_urls() {
        assert_eq!(
            parse_srcset("/a.jpg 320w, /b.jpg 640w"),
            vec!["/a.jpg", "/b.jpg"]
        );
        let base = Url::parse("https://example.ir/").unwrap();
        assert!(safe_http_url(&base, "javascript:alert(1)").is_none());
        assert!(safe_http_url(&base, "data:image/png,abc").is_none());
        assert!(
            safe_http_url(&base, &format!("https://example.ir/{}", "a".repeat(5000))).is_none()
        );
    }
}

#[cfg(test)]
mod video_tests {
    use super::*;

    #[test]
    fn media_extraction_uses_page_context_and_rejects_decorative_assets() {
        let page = Url::parse("https://example.ir/book/guide").unwrap();
        let html = r#"<title>راهنمای خرید کتاب</title>
            <img src="/book-cover.jpg" alt="جلد کتاب" width="640" height="480">
            <img src="/assets/logo.svg" width="600" height="200">
            <img src="/assets/tiny.gif" width="16" height="16">"#;
        let records = extract_records(&page, html, 123);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].title, "راهنمای خرید کتاب");
        assert_eq!(records[0].alt, "جلد کتاب");
    }

    #[test]
    fn video_extraction_rejects_audio_and_generic_homepage_media() {
        let page = Url::parse("https://example.ir/").unwrap();
        let html = r#"<title>صفحه اصلی</title>
            <meta name="description" content="معرفی عمومی سایت">
            <meta property="og:image" content="https://cdn.example.ir/home-preview.jpg">
            <video src="/podcast.mp3"></video>
            <video src="/generic-home-video.mp4"></video>
            <video src="/course-intro.mp4" title="معرفی دوره آموزشی"></video>"#;
        let records = extract_video_records(&page, html, 123);
        assert_eq!(records.len(), 1);
        assert!(records[0].video_url.ends_with("/course-intro.mp4"));
        assert_eq!(records[0].title, "معرفی دوره آموزشی");
        assert_eq!(
            records[0].thumbnail_url,
            "https://cdn.example.ir/home-preview.jpg"
        );
    }

    #[test]
    fn video_url_validation_accepts_streams_and_rejects_audio_or_documents() {
        assert!(is_video_media_url("https://cdn.example.ir/video.mp4"));
        assert!(is_video_media_url("/media/stream.m3u8"));
        assert!(is_video_media_url("https://www.youtube.com/embed/abc123"));
        assert!(!is_video_media_url("https://cdn.example.ir/audio.mp3"));
        assert!(!is_video_media_url("https://cdn.example.ir/page.html"));
        assert!(!is_video_media_url("https://cdn.example.ir/thumb.webp"));
    }
    #[test]
    fn extracts_native_and_schema_video_metadata_without_downloading_media() {
        let page = Url::parse("https://media.example.ir/watch/1").unwrap();
        let html = r#"<title>آموزش کتاب</title><meta name="description" content="توضیحات ویدیو"><video><source src="/media/lesson.mp4"></video><script type="application/ld+json">{"@type":"VideoObject","name":"آموزش کتاب","description":"شرح ویدیو","contentUrl":"https://cdn.example.ir/lesson.mp4","thumbnailUrl":"https://cdn.example.ir/thumb.jpg","duration":"PT5M"}</script>"#;
        let records = extract_video_records(&page, html, 123);
        assert_eq!(records.len(), 2);
        assert!(
            records
                .iter()
                .any(|r| r.video_url.ends_with("/lesson.mp4") && r.duration == "PT5M")
        );
        assert!(records.iter().all(|r| r.page_url == page.as_str()));
    }
}
