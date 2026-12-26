//! Incremental Tantivy index for independently stored image metadata.
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use crate::images::ImageHit;
use crate::index::SearchIndex;
use crate::normalize::{compound_parts, for_index, for_query, query_surfaces};
use crate::spam;
use crate::store::Store;
use anyhow::Result;
use rusqlite::{Connection, params};
use tantivy::collector::TopDocs;
use tantivy::query::{BooleanQuery, BoostQuery, Occur, PhraseQuery, Query, TermQuery};
use tantivy::schema::{
    IndexRecordOption, STORED, STRING, Schema, TextFieldIndexing, TextOptions, Value,
};
use tantivy::{Index, TantivyDocument, Term, doc};

const INDEX_DIR: &str = "images/index-v2";

struct Fields {
    key: tantivy::schema::Field,
    image_url: tantivy::schema::Field,
    page_url: tantivy::schema::Field,
    alt: tantivy::schema::Field,
    title: tantivy::schema::Field,
    width: tantivy::schema::Field,
    height: tantivy::schema::Field,
    last_seen: tantivy::schema::Field,
}

fn schema() -> (Schema, Fields) {
    let mut b = Schema::builder();
    let text = TextOptions::default().set_indexing_options(
        TextFieldIndexing::default()
            .set_tokenizer("default")
            .set_index_option(IndexRecordOption::WithFreqs),
    );
    let f = Fields {
        key: b.add_text_field("key", STRING | STORED),
        image_url: b.add_text_field("image_url", STRING | STORED),
        page_url: b.add_text_field("page_url", text.clone() | STORED),
        alt: b.add_text_field("alt", text.clone() | STORED),
        title: b.add_text_field("title", text | STORED),
        width: b.add_u64_field("width", STORED),
        height: b.add_u64_field("height", STORED),
        last_seen: b.add_i64_field("last_seen", STORED),
    };
    (b.build(), f)
}

fn open_image_index(data: &Path) -> Result<(Index, tantivy::IndexReader, Fields)> {
    let (_schema, fields) = schema();
    let index = Index::open(tantivy::directory::MmapDirectory::open(
        data.join(INDEX_DIR),
    )?)?;
    let reader = index.reader()?;
    Ok((index, reader, fields))
}

fn original_page_url(key: &str) -> &str {
    key.split_once('\n')
        .map(|(_, page_url)| page_url)
        .unwrap_or_default()
}

fn connect(data: &Path) -> Result<Connection> {
    // images::open owns schema creation and backwards-compatible migrations.
    // Do not repeat table introspection or journal-mode changes on each poll.
    let c = crate::images::open(data)?;
    c.busy_timeout(std::time::Duration::from_secs(10))?;
    Ok(c)
}

fn index(data: &Path) -> Result<(Index, tantivy::IndexReader, Fields)> {
    let path = data.join(INDEX_DIR);
    std::fs::create_dir_all(&path)?;
    let (schema, fields) = schema();
    let index = Index::open_or_create(tantivy::directory::MmapDirectory::open(path)?, schema)?;
    let reader = index.reader()?;
    Ok((index, reader, fields))
}

fn sync(index: &Index, fields: &Fields, c: &Connection) -> Result<usize> {
    let mut writer = index.writer(32_000_000)?;
    let mut indexed = 0;
    loop {
        let mut stmt = c.prepare(
            "SELECT image_url,page_url,alt,title,width,height,last_seen FROM images WHERE index_dirty=1 ORDER BY last_seen LIMIT 1000",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, Option<u32>>(4)?,
                r.get::<_, Option<u32>>(5)?,
                r.get::<_, i64>(6)?,
            ))
        })?;
        let mut batch = Vec::new();
        for row in rows {
            batch.push(row?);
        }
        drop(stmt);
        if batch.is_empty() {
            break;
        }
        for (image_url, page_url, alt, title, width, height, last_seen) in &batch {
            let key = format!("{image_url}\n{page_url}");
            writer.delete_term(Term::from_field_text(fields.key, &key));
            let mut d = doc!(
                fields.key => key.as_str(), fields.image_url => image_url.as_str(),
                fields.page_url => for_index(page_url), fields.alt => for_index(alt),
                fields.title => for_index(title), fields.last_seen => *last_seen
            );
            if let Some(v) = width {
                d.add_u64(fields.width, *v as u64);
            }
            if let Some(v) = height {
                d.add_u64(fields.height, *v as u64);
            }
            writer.add_document(d)?;
        }
        writer.commit()?;
        let tx = c.unchecked_transaction()?;
        for (image_url, page_url, alt, title, width, height, last_seen) in &batch {
            tx.execute(
                "UPDATE images SET index_dirty=0 WHERE image_url=?1 AND page_url=?2 AND alt=?3 AND title=?4 AND width IS ?5 AND height IS ?6 AND last_seen=?7",
                params![image_url, page_url, alt, title, width, height, last_seen],
            )?;
        }
        tx.commit()?;
        indexed += batch.len();
    }
    writer.wait_merging_threads()?;
    Ok(indexed)
}

static IMAGE_INDEX_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
static VIDEO_INDEX_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Prepare both media indexes before the HTTP listener starts.
#[derive(Debug)]
pub struct MediaReadiness {
    pub images: u64,
    pub videos: u64,
    pub pending_images: u64,
    pub pending_videos: u64,
}

/// Verify the independent media database and both committed Tantivy indexes.
/// This is intentionally read-only apart from SQLite's normal WAL checkpointing.
pub fn check_ready(data: &Path) -> Result<MediaReadiness> {
    let db_path = crate::images::db_path(data);
    anyhow::ensure!(db_path.is_file(), "media SQLite database is missing");
    let image_meta = data.join(INDEX_DIR).join("meta.json");
    let video_meta = data.join("images/video-index-v2/meta.json");
    anyhow::ensure!(image_meta.is_file(), "image Tantivy index is missing");
    anyhow::ensure!(video_meta.is_file(), "video Tantivy index is missing");

    let c = connect(data)?;
    let integrity: String = c.query_row("PRAGMA quick_check(1)", [], |row| row.get(0))?;
    anyhow::ensure!(integrity == "ok", "media SQLite quick_check failed");

    let pending_images: i64 = c.query_row(
        "SELECT COUNT(*) FROM images WHERE index_dirty=1",
        [],
        |row| row.get(0),
    )?;
    let pending_videos: i64 = c.query_row(
        "SELECT COUNT(*) FROM videos WHERE index_dirty=1",
        [],
        |row| row.get(0),
    )?;

    let (_, image_reader, _) = open_image_index(data)?;
    let (_, video_reader, _) = open_video_index(data)?;
    let image_docs = image_reader.searcher().num_docs();
    let video_docs = video_reader.searcher().num_docs();

    Ok(MediaReadiness {
        images: image_docs,
        videos: video_docs,
        pending_images: pending_images.max(0) as u64,
        pending_videos: pending_videos.max(0) as u64,
    })
}

pub fn initialize(data: &Path) -> Result<()> {
    let c = connect(data)?;
    if !data.join(INDEX_DIR).join("meta.json").exists() {
        c.execute("UPDATE images SET index_dirty=1", [])?;
    }
    if !data
        .join("images/video-index-v2")
        .join("meta.json")
        .exists()
    {
        c.execute("UPDATE videos SET index_dirty=1", [])?;
    }
    let _ = index(data)?;
    let _ = video_index(data)?;
    Ok(())
}

fn process_images(data: &Path) -> Result<usize> {
    let _guard = IMAGE_INDEX_LOCK
        .lock()
        .map_err(|_| anyhow::anyhow!("image index lock poisoned"))?;
    let c = connect(data)?;
    let dirty: bool = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM images WHERE index_dirty=1)",
        [],
        |r| r.get(0),
    )?;
    if !dirty {
        return Ok(0);
    }
    // Opening a Tantivy reader maps index segments. Avoid doing that on every
    // idle poll when there is no queued media work.
    let (index, _reader, fields) = index(data)?;
    sync(&index, &fields, &c)
}

fn process_videos(data: &Path) -> Result<usize> {
    let _guard = VIDEO_INDEX_LOCK
        .lock()
        .map_err(|_| anyhow::anyhow!("video index lock poisoned"))?;
    let c = connect(data)?;
    let dirty: bool = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM videos WHERE index_dirty=1)",
        [],
        |r| r.get(0),
    )?;
    if !dirty {
        return Ok(0);
    }
    let (index, _reader, fields) = video_index(data)?;
    sync_videos(&index, &fields, &c)
}

fn cleanup_legacy_indexes(data: &Path) -> Result<()> {
    let c = connect(data)?;
    let pending: bool = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM images WHERE index_dirty=1)
             OR EXISTS(SELECT 1 FROM videos WHERE index_dirty=1)",
        [],
        |row| row.get(0),
    )?;
    let image_v2_ready = data.join(INDEX_DIR).join("meta.json").is_file();
    let video_v2_ready = data.join("images/video-index-v2/meta.json").is_file();
    if !pending && image_v2_ready && video_v2_ready {
        for old in ["images/index-v1", "images/video-index-v1"] {
            let path = data.join(old);
            if path.exists() {
                std::fs::remove_dir_all(path)?;
            }
        }
    }
    Ok(())
}

/// Apply queued SQLite-to-Tantivy media updates outside the HTTP request path.
pub fn process_pending(data: &Path) -> Result<(usize, usize)> {
    let images = process_images(data)?;
    let videos = process_videos(data)?;
    cleanup_legacy_indexes(data)?;
    Ok((images, videos))
}

/// Start a retrying worker; searches keep reading the latest committed index.
pub fn start_worker(search_data: PathBuf) -> Result<tokio::task::JoinHandle<()>> {
    let data = std::env::var("PAIDA_IMAGES_DATA_DIR")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| crate::images::default_data_root(&search_data));
    initialize(&data)?;
    Ok(tokio::spawn(async move {
        loop {
            let path = data.clone();
            match tokio::task::spawn_blocking(move || process_pending(&path)).await {
                Ok(Ok((images, videos))) if images > 0 || videos > 0 => {
                    eprintln!("media index worker indexed {images} images and {videos} videos");
                }
                Ok(Ok(_)) => {}
                Ok(Err(error)) => eprintln!("media index worker paused; retrying: {error:#}"),
                Err(error) => eprintln!("media index worker task failed; retrying: {error}"),
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }))
}

struct VideoFields {
    key: tantivy::schema::Field,
    video_url: tantivy::schema::Field,
    page_url: tantivy::schema::Field,
    title: tantivy::schema::Field,
    description: tantivy::schema::Field,
    thumbnail_url: tantivy::schema::Field,
    duration: tantivy::schema::Field,
    last_seen: tantivy::schema::Field,
}

fn open_video_index(data: &Path) -> Result<(Index, tantivy::IndexReader, VideoFields)> {
    let (_schema, fields) = video_schema();
    let index = Index::open(tantivy::directory::MmapDirectory::open(
        data.join("images/video-index-v2"),
    )?)?;
    let reader = index.reader()?;
    Ok((index, reader, fields))
}

fn video_schema() -> (Schema, VideoFields) {
    let mut b = Schema::builder();
    let text = TextOptions::default().set_indexing_options(
        TextFieldIndexing::default()
            .set_tokenizer("default")
            .set_index_option(IndexRecordOption::WithFreqs),
    );
    let fields = VideoFields {
        key: b.add_text_field("key", STRING | STORED),
        video_url: b.add_text_field("video_url", STRING | STORED),
        page_url: b.add_text_field("page_url", text.clone() | STORED),
        title: b.add_text_field("title", text.clone() | STORED),
        description: b.add_text_field("description", text | STORED),
        thumbnail_url: b.add_text_field("thumbnail_url", STRING | STORED),
        duration: b.add_text_field("duration", STRING | STORED),
        last_seen: b.add_i64_field("last_seen", STORED),
    };
    (b.build(), fields)
}

fn video_index(data: &Path) -> Result<(Index, tantivy::IndexReader, VideoFields)> {
    let path = data.join("images/video-index-v2");
    std::fs::create_dir_all(&path)?;
    let (schema, fields) = video_schema();
    let index = Index::open_or_create(tantivy::directory::MmapDirectory::open(path)?, schema)?;
    let reader = index.reader()?;
    Ok((index, reader, fields))
}

pub struct MediaSearchIndexes {
    _image_index: Index,
    image_reader: tantivy::IndexReader,
    image_fields: Fields,
    _video_index: Index,
    video_reader: tantivy::IndexReader,
    video_fields: VideoFields,
    reload_lock: Mutex<()>,
}

impl MediaSearchIndexes {
    fn reload_images(&self) -> Result<()> {
        let _guard = self
            .reload_lock
            .lock()
            .map_err(|_| anyhow::anyhow!("media index reload lock poisoned"))?;
        self.image_reader.reload()?;
        Ok(())
    }

    fn reload_videos(&self) -> Result<()> {
        let _guard = self
            .reload_lock
            .lock()
            .map_err(|_| anyhow::anyhow!("media index reload lock poisoned"))?;
        self.video_reader.reload()?;
        Ok(())
    }
}

/// Open media readers once for the lifetime of the HTTP service. Search paths
/// reload the corresponding reader so commits from the media worker become
/// visible without reopening Tantivy and its mmap directory on every request.
pub fn open_search_indexes(data: &Path) -> Result<MediaSearchIndexes> {
    let (image_index, image_reader, image_fields) = open_image_index(data)?;
    let (video_index, video_reader, video_fields) = open_video_index(data)?;
    Ok(MediaSearchIndexes {
        _image_index: image_index,
        image_reader,
        image_fields,
        _video_index: video_index,
        video_reader,
        video_fields,
        reload_lock: Mutex::new(()),
    })
}

fn sync_videos(index: &Index, fields: &VideoFields, c: &Connection) -> Result<usize> {
    let mut writer = index.writer(32_000_000)?;
    let mut indexed = 0;
    loop {
        let mut stmt = c.prepare(
            "SELECT video_url,page_url,title,description,thumbnail_url,duration,last_seen
             FROM videos WHERE index_dirty=1 ORDER BY last_seen LIMIT 1000",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, i64>(6)?,
            ))
        })?;
        let mut batch = Vec::new();
        for row in rows {
            batch.push(row?);
        }
        drop(stmt);
        if batch.is_empty() {
            break;
        }
        for (url, page, title, description, thumbnail, duration, seen) in &batch {
            let key = format!("{url}\n{page}");
            writer.delete_term(Term::from_field_text(fields.key, &key));
            writer.add_document(doc!(
                fields.key => key.as_str(),
                fields.video_url => url.as_str(),
                fields.page_url => for_index(page),
                fields.title => for_index(title),
                fields.description => for_index(description),
                fields.thumbnail_url => thumbnail.as_str(),
                fields.duration => duration.as_str(),
                fields.last_seen => *seen
            ))?;
        }
        writer.commit()?;
        let tx = c.unchecked_transaction()?;
        for (url, page, title, description, thumbnail, duration, last_seen) in &batch {
            tx.execute(
                "UPDATE videos SET index_dirty=0
                 WHERE video_url=?1 AND page_url=?2 AND title=?3 AND description=?4
                   AND thumbnail_url=?5 AND duration=?6 AND last_seen=?7",
                params![
                    url,
                    page,
                    title,
                    description,
                    thumbnail,
                    duration,
                    last_seen
                ],
            )?;
        }
        tx.commit()?;
        indexed += batch.len();
    }
    writer.wait_merging_threads()?;
    Ok(indexed)
}

const MEDIA_PAGE_SIZE: usize = 10;
const MEDIA_PER_HOST: usize = 2;

fn media_authority(links: i64) -> f32 {
    (1.0 + 0.15 * (links.max(0) as f32).ln_1p()).min(1.6)
}

fn media_partial_minimum(terms: usize) -> usize {
    if terms <= 1 {
        0
    } else {
        terms.div_ceil(2).min(terms - 1)
    }
}

fn media_query(
    fields: &[(tantivy::schema::Field, f32)],
    terms: &[String],
    parts: &HashMap<String, Vec<String>>,
    surfaces: &HashMap<String, Vec<String>>,
    occur: Occur,
    minimum: usize,
) -> BooleanQuery {
    let mut clauses = Vec::new();
    for term in terms {
        let mut alternatives: Vec<(Occur, Box<dyn Query>)> = Vec::new();
        for (field, boost) in fields {
            let q = TermQuery::new(
                Term::from_field_text(*field, term),
                IndexRecordOption::WithFreqs,
            );
            alternatives.push((
                Occur::Should,
                Box::new(BoostQuery::new(Box::new(q), *boost)),
            ));
            for form in surfaces.get(term).into_iter().flatten() {
                let q = TermQuery::new(
                    Term::from_field_text(*field, form),
                    IndexRecordOption::WithFreqs,
                );
                alternatives.push((
                    Occur::Should,
                    Box::new(BoostQuery::new(Box::new(q), *boost * 1.35)),
                ));
            }
            if let Some(words) = parts.get(term) {
                let phrase = PhraseQuery::new(
                    words
                        .iter()
                        .map(|w| Term::from_field_text(*field, w))
                        .collect(),
                );
                alternatives.push((
                    Occur::Should,
                    Box::new(BoostQuery::new(Box::new(phrase), *boost)),
                ));
            }
        }
        clauses.push((
            occur,
            Box::new(BooleanQuery::new(alternatives)) as Box<dyn Query>,
        ));
    }
    if minimum > 0 {
        BooleanQuery::with_minimum_required_clauses(clauses, minimum)
    } else {
        BooleanQuery::new(clauses)
    }
}

fn media_phrase_bonus(
    title: tantivy::schema::Field,
    terms: &[String],
    boost: f32,
) -> (Occur, Box<dyn Query>) {
    let phrase = PhraseQuery::new(
        terms
            .iter()
            .map(|t| Term::from_field_text(title, t))
            .collect(),
    );
    (
        Occur::Should,
        Box::new(BoostQuery::new(Box::new(phrase), boost)),
    )
}

fn diverse_media_page<T>(ranked: Vec<(String, T)>, page: usize, size: usize) -> Vec<T> {
    let mut waiting: VecDeque<(String, T)> = ranked.into();
    let mut current = Vec::new();
    for _ in 0..=page {
        let mut shown: HashMap<String, usize> = HashMap::new();
        let mut over = VecDeque::new();
        current.clear();
        while current.len() < size {
            let Some((host, item)) = waiting.pop_front() else {
                break;
            };
            let count = shown.entry(host.clone()).or_default();
            if *count < MEDIA_PER_HOST {
                *count += 1;
                current.push(item);
            } else {
                over.push_back((host, item));
            }
        }
        while current.len() < size {
            let Some((_, item)) = over.pop_front() else {
                break;
            };
            current.push(item);
        }
        over.append(&mut waiting);
        waiting = over;
    }
    current
}

fn media_rank_factor(signal: Option<&crate::store::SearchRankSignals>, host: &str) -> f32 {
    signal.map(|s| s.rank_factor).unwrap_or_else(
        || {
            if spam::is_spam_host(host) { 0.1 } else { 1.0 }
        },
    )
}

fn candidate_limit(page: usize) -> usize {
    page.saturating_add(1)
        .saturating_mul(MEDIA_PAGE_SIZE)
        .saturating_mul(10)
        .saturating_add(50)
        .min(10_000)
}

fn decorative_image(image_url: &str, width: Option<u32>, height: Option<u32>) -> bool {
    let path = url::Url::parse(image_url)
        .map(|url| url.path().to_ascii_lowercase())
        .unwrap_or_default();
    [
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
    ]
    .iter()
    .any(|token| path.contains(token))
        || matches!((width, height), (Some(w), Some(h)) if w < 96 || h < 72 || w.saturating_mul(h) < 10_000)
}

fn open_media_search_db(data: &Path) -> Result<Connection> {
    let connection = Connection::open(crate::images::db_path(data))?;
    // The media index worker writes metadata while searches read it. Use a
    // bounded wait for transient SQLite locks and make the query connection
    // explicitly read-only.
    connection.busy_timeout(Duration::from_secs(10))?;
    connection.pragma_update(None, "query_only", true)?;
    Ok(connection)
}

pub fn search_images(
    data: &Path,
    search_data: &Path,
    raw: &str,
    page: usize,
) -> Result<Vec<ImageHit>> {
    let page_index = SearchIndex::open(search_data)?;
    let media_indexes = open_search_indexes(data)?;
    search_images_with_indexes(data, search_data, &media_indexes, &page_index, raw, page)
}

pub fn search_images_with_index(
    data: &Path,
    search_data: &Path,
    page_index: &SearchIndex,
    raw: &str,
    page: usize,
) -> Result<Vec<ImageHit>> {
    let media_indexes = open_search_indexes(data)?;
    search_images_with_indexes(data, search_data, &media_indexes, page_index, raw, page)
}

pub fn search_images_with_indexes(
    data: &Path,
    search_data: &Path,
    media_indexes: &MediaSearchIndexes,
    page_index: &SearchIndex,
    raw: &str,
    page: usize,
) -> Result<Vec<ImageHit>> {
    if raw.trim().is_empty() {
        return Ok(Vec::new());
    }
    media_indexes.reload_images()?;
    let reader = &media_indexes.image_reader;
    let f = &media_indexes.image_fields;
    let mut terms = for_query(raw);
    terms.truncate(16);
    if terms.is_empty() {
        return Ok(Vec::new());
    }
    let parts = compound_parts(raw);
    let surfaces = query_surfaces(raw);
    let fields = [(f.alt, 3.0), (f.title, 2.5), (f.page_url, 0.45)];
    let searcher = reader.searcher();
    let limit = candidate_limit(page);
    let mut found: Vec<(u8, f32, tantivy::DocAddress)> = Vec::new();
    let full_base = media_query(&fields, &terms, &parts, &surfaces, Occur::Must, 0);
    let mut full_clauses: Vec<(Occur, Box<dyn Query>)> = vec![(Occur::Must, Box::new(full_base))];
    if terms.len() > 1 {
        full_clauses.push(media_phrase_bonus(f.title, &terms, 4.0));
        full_clauses.push(media_phrase_bonus(f.alt, &terms, 2.5));
    }
    let full = BooleanQuery::new(full_clauses);
    found.extend(
        searcher
            .search(&full, &TopDocs::with_limit(limit).order_by_score())?
            .into_iter()
            .map(|(score, addr)| (0, score, addr)),
    );
    if terms.len() > 1 {
        let partial = media_query(
            &fields,
            &terms,
            &parts,
            &surfaces,
            Occur::Should,
            media_partial_minimum(terms.len()),
        );
        found.extend(
            searcher
                .search(&partial, &TopDocs::with_limit(limit).order_by_score())?
                .into_iter()
                .map(|(score, addr)| (1, score, addr)),
        );
    }

    let mut seen_docs = HashSet::new();
    let mut candidates = Vec::new();
    for (tier, score, addr) in found {
        if !seen_docs.insert(addr) {
            continue;
        }
        let d: TantivyDocument = searcher.doc(addr)?;
        let val = |field| {
            d.get_first(field)
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string()
        };
        let num = |field| {
            d.get_first(field)
                .and_then(|v| v.as_u64())
                .map(|v| v as u32)
        };
        let key = val(f.key);
        let page_url = original_page_url(&key).to_owned();
        let host = url::Url::parse(&page_url)
            .ok()
            .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
            .unwrap_or_default();
        if host.is_empty() {
            continue;
        }
        candidates.push((
            tier,
            score,
            host,
            val(f.image_url),
            page_url,
            val(f.alt),
            val(f.title),
            num(f.width),
            num(f.height),
            d.get_first(f.last_seen)
                .and_then(|v| v.as_i64())
                .unwrap_or(0),
            false,
        ));
    }

    let store = Store::open_search(search_data)?;
    let page_hits = page_index.search(&store, raw, 0, 500)?;
    let page_urls: Vec<String> = page_hits.iter().map(|hit| hit.url.clone()).collect();
    let mut page_context = HashMap::new();
    for hit in &page_hits {
        page_context.insert(
            hit.url.clone(),
            (hit.score, hit.title.clone(), hit.host.clone()),
        );
    }
    let mut known_assets: HashSet<String> = candidates.iter().map(|c| c.3.clone()).collect();
    if !page_urls.is_empty() {
        let marks = vec!["?"; page_urls.len()].join(",");
        let sql = format!(
            "SELECT image_url,page_url,alt,title,width,height,last_seen
             FROM images WHERE page_url IN ({marks})"
        );
        let media_db = open_media_search_db(data)?;
        let mut stmt = media_db.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(page_urls.iter()), |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<u32>>(4)?,
                row.get::<_, Option<u32>>(5)?,
                row.get::<_, i64>(6)?,
            ))
        })?;
        for row in rows {
            let (image_url, page_url, alt, title, width, height, last_seen) = row?;
            if decorative_image(&image_url, width, height)
                || !known_assets.insert(image_url.clone())
            {
                continue;
            }
            let Some((page_score, page_title, host)) = page_context.get(&page_url) else {
                continue;
            };
            let title = if title.trim().is_empty() {
                page_title.clone()
            } else {
                title
            };
            candidates.push((
                0,
                *page_score,
                host.clone(),
                image_url,
                page_url,
                alt,
                title,
                width,
                height,
                last_seen,
                true,
            ));
        }
    }
    let lookup: Vec<(String, String)> = candidates
        .iter()
        .filter(|candidate| !candidate.10)
        .map(|c| (c.4.clone(), c.2.clone()))
        .collect();
    let signals = store.search_rank_signals(&lookup, spam::asks_about_it(&terms))?;
    let mut seen_assets = HashSet::new();
    let mut ranked = Vec::new();
    for (
        tier,
        mut score,
        host,
        image_url,
        page_url,
        alt,
        title,
        width,
        height,
        last_seen,
        page_ranked,
    ) in candidates
    {
        if decorative_image(&image_url, width, height) || !seen_assets.insert(image_url.clone()) {
            continue;
        }
        let site = host.strip_prefix("www.").unwrap_or(&host).to_string();
        if !page_ranked {
            let signal = signals.get(&page_url);
            score *= media_rank_factor(signal, &host);
            if let Some(s) = signal {
                score *= media_authority(s.inbound_sites);
            }
        }
        let dimension_factor = match (width, height) {
            (Some(w), Some(h)) if w >= 320 && h >= 180 => 1.15,
            (Some(_), Some(_)) => 1.0,
            _ => 0.85,
        };
        score *= dimension_factor;
        let age_days = (crate::store::now().saturating_sub(last_seen).max(0) / 86_400) as f32;
        score *= 1.0 + 0.03 / (1.0 + age_days / 30.0);
        ranked.push((
            tier, site, score, image_url, page_url, alt, title, width, height, last_seen,
        ));
    }
    ranked.sort_by(|a, b| a.0.cmp(&b.0).then(b.2.total_cmp(&a.2)));
    let ranked = ranked
        .into_iter()
        .map(
            |(_, site, _, image_url, page_url, alt, title, width, height, last_seen)| {
                (
                    site,
                    ImageHit {
                        image_url,
                        page_url,
                        alt,
                        title,
                        width,
                        height,
                        last_seen,
                    },
                )
            },
        )
        .collect();
    Ok(diverse_media_page(ranked, page, MEDIA_PAGE_SIZE))
}

pub fn search_videos(
    data: &Path,
    search_data: &Path,
    raw: &str,
    page: usize,
) -> Result<Vec<crate::images::VideoHit>> {
    let page_index = SearchIndex::open(search_data)?;
    let media_indexes = open_search_indexes(data)?;
    search_videos_with_indexes(data, search_data, &media_indexes, &page_index, raw, page)
}

pub fn search_videos_with_index(
    data: &Path,
    search_data: &Path,
    page_index: &SearchIndex,
    raw: &str,
    page: usize,
) -> Result<Vec<crate::images::VideoHit>> {
    let media_indexes = open_search_indexes(data)?;
    search_videos_with_indexes(data, search_data, &media_indexes, page_index, raw, page)
}

pub fn search_videos_with_indexes(
    data: &Path,
    search_data: &Path,
    media_indexes: &MediaSearchIndexes,
    page_index: &SearchIndex,
    raw: &str,
    page: usize,
) -> Result<Vec<crate::images::VideoHit>> {
    if raw.trim().is_empty() {
        return Ok(Vec::new());
    }
    media_indexes.reload_videos()?;
    let reader = &media_indexes.video_reader;
    let f = &media_indexes.video_fields;
    let mut terms = for_query(raw);
    terms.truncate(16);
    if terms.is_empty() {
        return Ok(Vec::new());
    }
    let parts = compound_parts(raw);
    let surfaces = query_surfaces(raw);
    let fields = [(f.title, 3.5), (f.description, 2.0), (f.page_url, 0.4)];
    let searcher = reader.searcher();
    let limit = candidate_limit(page);
    let mut found: Vec<(u8, f32, tantivy::DocAddress)> = Vec::new();
    let base = media_query(&fields, &terms, &parts, &surfaces, Occur::Must, 0);
    let mut clauses: Vec<(Occur, Box<dyn Query>)> = vec![(Occur::Must, Box::new(base))];
    if terms.len() > 1 {
        clauses.push(media_phrase_bonus(f.title, &terms, 5.0));
        clauses.push(media_phrase_bonus(f.description, &terms, 2.0));
    }
    let full = BooleanQuery::new(clauses);
    found.extend(
        searcher
            .search(&full, &TopDocs::with_limit(limit).order_by_score())?
            .into_iter()
            .map(|(score, addr)| (0, score, addr)),
    );
    if terms.len() > 1 {
        let partial = media_query(
            &fields,
            &terms,
            &parts,
            &surfaces,
            Occur::Should,
            media_partial_minimum(terms.len()),
        );
        found.extend(
            searcher
                .search(&partial, &TopDocs::with_limit(limit).order_by_score())?
                .into_iter()
                .map(|(score, addr)| (1, score, addr)),
        );
    }

    let mut seen_docs = HashSet::new();
    let mut candidates = Vec::new();
    for (tier, score, addr) in found {
        if !seen_docs.insert(addr) {
            continue;
        }
        let d: TantivyDocument = searcher.doc(addr)?;
        let val = |field| {
            d.get_first(field)
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string()
        };
        let key = val(f.key);
        let page_url = original_page_url(&key).to_owned();
        let host = url::Url::parse(&page_url)
            .ok()
            .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
            .unwrap_or_default();
        if host.is_empty() {
            continue;
        }
        let video_url = val(f.video_url);
        if !crate::images::is_video_media_url(&video_url) {
            continue;
        }
        candidates.push((
            tier,
            score,
            host,
            video_url,
            page_url,
            val(f.title),
            val(f.description),
            val(f.thumbnail_url),
            val(f.duration),
            d.get_first(f.last_seen)
                .and_then(|v| v.as_i64())
                .unwrap_or(0),
            false,
        ));
    }

    let store = Store::open_search(search_data)?;
    let page_hits = page_index.search(&store, raw, 0, 500)?;
    let page_urls: Vec<String> = page_hits.iter().map(|hit| hit.url.clone()).collect();
    let mut page_context = HashMap::new();
    for hit in &page_hits {
        page_context.insert(
            hit.url.clone(),
            (
                hit.score,
                hit.title.clone(),
                hit.snippet.clone(),
                hit.host.clone(),
            ),
        );
    }
    let mut known_assets: HashSet<String> = candidates.iter().map(|c| c.3.clone()).collect();
    let mut media_page_urls = page_urls.clone();
    let mut page_url_set: HashSet<String> = media_page_urls.iter().cloned().collect();
    for candidate in &candidates {
        if page_url_set.insert(candidate.4.clone()) {
            media_page_urls.push(candidate.4.clone());
        }
    }
    let media_db = open_media_search_db(data)?;
    let mut page_thumbnails: HashMap<String, (u64, String)> = HashMap::new();
    if !media_page_urls.is_empty() {
        let marks = vec!["?"; media_page_urls.len()].join(",");
        let sql = format!(
            "SELECT image_url,page_url,width,height FROM images WHERE page_url IN ({marks})"
        );
        let mut stmt = media_db.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(media_page_urls.iter()), |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<u32>>(2)?,
                row.get::<_, Option<u32>>(3)?,
            ))
        })?;
        for row in rows {
            let (image_url, page_url, width, height) = row?;
            if decorative_image(&image_url, width, height) {
                continue;
            }
            let area = width
                .zip(height)
                .map(|(w, h)| u64::from(w) * u64::from(h))
                .unwrap_or(1);
            let replace = page_thumbnails
                .get(&page_url)
                .is_none_or(|(best, _)| area > *best);
            if replace {
                page_thumbnails.insert(page_url, (area, image_url));
            }
        }
    }
    if !page_urls.is_empty() {
        let marks = vec!["?"; page_urls.len()].join(",");
        let sql = format!(
            "SELECT video_url,page_url,title,description,thumbnail_url,duration,last_seen
             FROM videos WHERE page_url IN ({marks})"
        );
        let mut stmt = media_db.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(page_urls.iter()), |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, i64>(6)?,
            ))
        })?;
        for row in rows {
            let (video_url, page_url, title, description, thumbnail, duration, last_seen) = row?;
            if !crate::images::is_video_media_url(&video_url)
                || !known_assets.insert(video_url.clone())
            {
                continue;
            }
            let Some((page_score, page_title, page_snippet, host)) = page_context.get(&page_url)
            else {
                continue;
            };
            let title = if title.trim().is_empty() {
                page_title.clone()
            } else {
                title
            };
            let description = if description.trim().is_empty() {
                page_snippet.clone()
            } else {
                description
            };
            let thumbnail = if thumbnail.trim().is_empty() {
                page_thumbnails
                    .get(&page_url)
                    .map(|(_, image_url)| image_url.clone())
                    .unwrap_or_default()
            } else {
                thumbnail
            };
            candidates.push((
                0,
                *page_score,
                host.clone(),
                video_url,
                page_url,
                title,
                description,
                thumbnail,
                duration,
                last_seen,
                true,
            ));
        }
    }
    let lookup: Vec<(String, String)> = candidates
        .iter()
        .filter(|candidate| !candidate.10)
        .map(|c| (c.4.clone(), c.2.clone()))
        .collect();
    let signals = store.search_rank_signals(&lookup, spam::asks_about_it(&terms))?;
    let mut seen_assets = HashSet::new();
    let mut seen_titles: HashMap<(String, String), String> = HashMap::new();
    let mut ranked = Vec::new();
    for (
        tier,
        mut score,
        host,
        video_url,
        page_url,
        title,
        description,
        thumbnail,
        duration,
        last_seen,
        page_ranked,
    ) in candidates
    {
        if !crate::images::is_video_media_url(&video_url) || !seen_assets.insert(video_url.clone())
        {
            continue;
        }
        let site = host.strip_prefix("www.").unwrap_or(&host).to_string();
        if !page_ranked {
            let signal = signals.get(&page_url);
            score *= media_rank_factor(signal, &host);
            if let Some(s) = signal {
                score *= media_authority(s.inbound_sites);
            }
        }
        let title_key = if !title.trim().is_empty() {
            title.trim()
        } else {
            description.trim()
        };
        if !title_key.is_empty() {
            let key = (site.clone(), title_key.to_lowercase());
            match seen_titles.get(&key) {
                Some(first_page) if first_page != &page_url => continue,
                None => {
                    seen_titles.insert(key, page_url.clone());
                }
                _ => {}
            }
        }
        let thumbnail = if thumbnail.trim().is_empty() {
            page_thumbnails
                .get(&page_url)
                .map(|(_, image_url)| image_url.clone())
                .unwrap_or_default()
        } else {
            thumbnail
        };
        if thumbnail.trim().is_empty() {
            score *= 0.8;
        }
        let age_days = (crate::store::now().saturating_sub(last_seen).max(0) / 86_400) as f32;
        score *= 1.0 + 0.03 / (1.0 + age_days / 30.0);
        ranked.push((
            tier,
            site,
            score,
            video_url,
            page_url,
            title,
            description,
            thumbnail,
            duration,
            last_seen,
        ));
    }
    ranked.sort_by(|a, b| a.0.cmp(&b.0).then(b.2.total_cmp(&a.2)));
    let ranked = ranked
        .into_iter()
        .map(
            |(
                _,
                site,
                _,
                video_url,
                page_url,
                title,
                description,
                thumbnail_url,
                duration,
                last_seen,
            )| {
                (
                    site,
                    crate::images::VideoHit {
                        video_url,
                        page_url,
                        title,
                        description,
                        thumbnail_url,
                        duration,
                        last_seen,
                    },
                )
            },
        )
        .collect();
    Ok(diverse_media_page(ranked, page, MEDIA_PAGE_SIZE))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn media_search_connection_waits_for_locks_and_is_read_only() {
        let data = std::env::temp_dir().join(format!(
            "paida-media-search-connection-{}-{}",
            std::process::id(),
            crate::store::now()
        ));
        let _ = fs::remove_dir_all(&data);
        crate::images::ensure_initialized(&data).unwrap();

        let connection = open_media_search_db(&data).unwrap();
        let busy_timeout: i64 = connection
            .query_row("PRAGMA busy_timeout", [], |row| row.get(0))
            .unwrap();
        let query_only: i64 = connection
            .query_row("PRAGMA query_only", [], |row| row.get(0))
            .unwrap();
        assert_eq!(busy_timeout, 10_000);
        assert_eq!(query_only, 1);
        assert!(connection.execute("DELETE FROM images", []).is_err());

        drop(connection);
        fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn idle_dirty_checks_use_partial_indexes_instead_of_scanning_media_tables() {
        let data = std::env::temp_dir().join(format!(
            "paida-media-dirty-plan-{}-{}",
            std::process::id(),
            crate::store::now()
        ));
        let _ = fs::remove_dir_all(&data);
        crate::images::ensure_initialized(&data).unwrap();
        let db = Connection::open(data.join("images/images.db")).unwrap();

        for sql in [
            "EXPLAIN QUERY PLAN SELECT EXISTS(SELECT 1 FROM images WHERE index_dirty=1)",
            "EXPLAIN QUERY PLAN SELECT EXISTS(SELECT 1 FROM videos WHERE index_dirty=1)",
            "EXPLAIN QUERY PLAN SELECT image_url FROM images WHERE index_dirty=1 ORDER BY last_seen LIMIT 1000",
            "EXPLAIN QUERY PLAN SELECT video_url FROM videos WHERE index_dirty=1 ORDER BY last_seen LIMIT 1000",
        ] {
            let mut stmt = db.prepare(sql).unwrap();
            let details = stmt
                .query_map([], |row| row.get::<_, String>(3))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap()
                .join(" ");
            assert!(
                details.contains("dirty_queue"),
                "expected partial dirty-queue index for {sql}, got: {details}"
            );
        }

        drop(db);
        fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn image_and_video_pagination_returns_the_next_page() {
        let data = std::env::temp_dir().join(format!(
            "paida-media-pagination-{}-{}",
            std::process::id(),
            crate::store::now()
        ));
        let _ = fs::remove_dir_all(&data);
        crate::images::ensure_initialized(&data).unwrap();
        let db = Connection::open(data.join("images/images.db")).unwrap();

        for n in 0..12 {
            db.execute(
                "INSERT INTO images(image_url,page_url,alt,title,last_seen)
                 VALUES(?1,?2,?3,?3,?4)",
                params![
                    format!("https://cdn.example.ir/pagination-{n}.jpg"),
                    format!("https://example.ir/pagination/{n}"),
                    format!("pagination image {n}"),
                    100 + n
                ],
            )
            .unwrap();
            db.execute(
                "INSERT INTO videos(video_url,page_url,title,description,last_seen)
                 VALUES(?1,?2,?3,?3,?4)",
                params![
                    format!("https://cdn.example.ir/pagination-{n}.mp4"),
                    format!("https://example.ir/video/{n}"),
                    format!("pagination video {n}"),
                    100 + n
                ],
            )
            .unwrap();
        }
        drop(db);

        process_pending(&data).unwrap();
        let search_data = data.join("search");
        let store = crate::store::Store::open(&search_data).unwrap();
        let images_first = search_images(&data, &search_data, "pagination", 0).unwrap();
        let images_second = search_images(&data, &search_data, "pagination", 1).unwrap();
        assert_eq!(images_first.len(), 10);
        assert_eq!(images_second.len(), 2);
        let image_urls: std::collections::BTreeSet<_> = images_first
            .iter()
            .chain(images_second.iter())
            .map(|hit| hit.image_url.as_str())
            .collect();
        assert_eq!(image_urls.len(), 12);

        let videos_first = search_videos(&data, &search_data, "pagination", 0).unwrap();
        let videos_second = search_videos(&data, &search_data, "pagination", 1).unwrap();
        assert_eq!(videos_first.len(), 10);
        assert_eq!(videos_second.len(), 2);
        let video_urls: std::collections::BTreeSet<_> = videos_first
            .iter()
            .chain(videos_second.iter())
            .map(|hit| hit.video_url.as_str())
            .collect();
        assert_eq!(video_urls.len(), 12);

        drop(store);
        fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn image_and_video_indexes_apply_new_and_changed_records_incrementally() {
        let data = std::env::temp_dir().join(format!(
            "paida-media-index-{}-{}",
            std::process::id(),
            crate::store::now()
        ));
        let _ = fs::remove_dir_all(&data);
        crate::images::ensure_initialized(&data).unwrap();
        let db_path = data.join("images/images.db");
        let db = Connection::open(&db_path).unwrap();
        db.execute(
            "INSERT INTO images(image_url,page_url,alt,title,last_seen)
             VALUES('https://cdn.example.ir/book.jpg','https://example.ir/book?chapter=1&lang=fa','book cover','Book',100)",
            [],
        ).unwrap();
        db.execute(
            "INSERT INTO videos(video_url,page_url,title,description,last_seen)
             VALUES('https://cdn.example.ir/lesson.mp4','https://example.ir/lesson?course=rust','video lessons','book tutorial',100)",
            [],
        ).unwrap();
        drop(db);

        initialize(&data).unwrap();
        process_pending(&data).unwrap();
        let search_data = data.join("search");
        let store = crate::store::Store::open(&search_data).unwrap();
        let first_images = search_images(&data, &search_data, "book", 0).unwrap();
        let first_videos = search_videos(&data, &search_data, "lessons", 0).unwrap();
        assert_eq!(first_images.len(), 1);
        assert_eq!(first_videos.len(), 1);
        assert_eq!(
            first_images[0].page_url,
            "https://example.ir/book?chapter=1&lang=fa"
        );
        assert_eq!(
            first_videos[0].page_url,
            "https://example.ir/lesson?course=rust"
        );

        let db = Connection::open(&db_path).unwrap();
        db.execute(
            "UPDATE images SET alt='book atlas', title='Atlas', index_dirty=1
             WHERE image_url='https://cdn.example.ir/book.jpg'",
            [],
        )
        .unwrap();
        db.execute(
            "UPDATE videos SET title='updated lessons', index_dirty=1
             WHERE video_url='https://cdn.example.ir/lesson.mp4'",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO images(image_url,page_url,alt,title,last_seen)
             VALUES('https://cdn.example.ir/guide.jpg','https://example.ir/guide','book guide','Guide',101)",
            [],
        ).unwrap();
        db.execute(
            "INSERT INTO videos(video_url,page_url,title,description,last_seen)
             VALUES('https://cdn.example.ir/lesson-2.mp4','https://example.ir/lesson-2','advanced lessons','book tutorial',101)",
            [],
        ).unwrap();
        drop(db);

        let pending: (i64, i64) = {
            let c = Connection::open(&db_path).unwrap();
            (
                c.query_row("SELECT COUNT(*) FROM images WHERE index_dirty=1", [], |r| {
                    r.get(0)
                })
                .unwrap(),
                c.query_row("SELECT COUNT(*) FROM videos WHERE index_dirty=1", [], |r| {
                    r.get(0)
                })
                .unwrap(),
            )
        };
        assert_eq!(pending, (2, 2));
        assert!(
            search_images(&data, &search_data, "atlas", 0)
                .unwrap()
                .is_empty()
        );
        assert!(
            search_videos(&data, &search_data, "updated", 0)
                .unwrap()
                .is_empty()
        );
        process_pending(&data).unwrap();
        assert_eq!(
            search_images(&data, &search_data, "book", 0).unwrap().len(),
            2
        );
        assert_eq!(
            search_videos(&data, &search_data, "lessons", 0)
                .unwrap()
                .len(),
            2
        );
        assert_eq!(
            search_images(&data, &search_data, "atlas", 0)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            search_videos(&data, &search_data, "updated", 0)
                .unwrap()
                .len(),
            1
        );

        // A missing Tantivy directory must be reconstructed from SQLite metadata.
        fs::remove_dir_all(data.join("images/index-v2")).unwrap();
        fs::remove_dir_all(data.join("images/video-index-v2")).unwrap();
        fs::create_dir_all(data.join("images/index-v1")).unwrap();
        fs::create_dir_all(data.join("images/video-index-v1")).unwrap();
        fs::write(data.join("images/index-v1/legacy"), b"old image index").unwrap();
        fs::write(
            data.join("images/video-index-v1/legacy"),
            b"old video index",
        )
        .unwrap();
        initialize(&data).unwrap();
        assert!(
            search_images(&data, &search_data, "book", 0)
                .unwrap()
                .is_empty()
        );
        assert!(
            search_videos(&data, &search_data, "lessons", 0)
                .unwrap()
                .is_empty()
        );
        process_pending(&data).unwrap();
        assert_eq!(
            search_images(&data, &search_data, "book", 0).unwrap().len(),
            2
        );
        assert_eq!(
            search_videos(&data, &search_data, "lessons", 0)
                .unwrap()
                .len(),
            2
        );
        assert!(!data.join("images/index-v1").exists());
        assert!(!data.join("images/video-index-v1").exists());
        drop(store);
        fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn media_results_use_main_page_index_when_asset_metadata_is_missing() {
        let data = std::env::temp_dir().join(format!(
            "paida-media-page-context-{}-{}",
            std::process::id(),
            crate::store::now()
        ));
        let _ = fs::remove_dir_all(&data);
        let search_data = data.join("search");
        let store = Store::open(&search_data).unwrap();
        let page_url = "https://example.ir/guide/book";
        store.add_seed("example.ir", page_url).unwrap();
        store
            .save_page(
                &crate::store::Doc {
                    url: page_url.into(),
                    title: "راهنمای خرید کتاب".into(),
                    description: "راهنمای جامع انتخاب کتاب".into(),
                    text: "این صفحه درباره راهنمای خرید کتاب و معرفی کتاب‌های آموزشی است. "
                        .repeat(20),
                    published: None,
                    outbound_links: 0,
                    ext_links: None,
                    text_chars: 1000,
                },
                200,
            )
            .unwrap();
        let page_index = SearchIndex::open(&search_data).unwrap();
        page_index.update(&store).unwrap();
        drop(page_index);
        drop(store);

        crate::images::ensure_initialized(&data).unwrap();
        let db = Connection::open(data.join("images/images.db")).unwrap();
        db.execute(
            "INSERT INTO images(image_url,page_url,alt,title,width,height,last_seen)
             VALUES('https://cdn.example.ir/book-cover.jpg',?1,'','',640,480,?2)",
            params![page_url, crate::store::now()],
        )
        .unwrap();
        db.execute(
            "INSERT INTO videos(video_url,page_url,title,description,thumbnail_url,duration,last_seen)
             VALUES('https://cdn.example.ir/book-intro.mp4',?1,'','','','',?2)",
            params![page_url, crate::store::now()],
        ).unwrap();
        drop(db);

        initialize(&data).unwrap();
        process_pending(&data).unwrap();
        let images = search_images(&data, &search_data, "کتاب", 0).unwrap();
        let videos = search_videos(&data, &search_data, "کتاب", 0).unwrap();
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].title, "راهنمای خرید کتاب");
        assert_eq!(videos.len(), 1);
        assert_eq!(videos[0].title, "راهنمای خرید کتاب");
        assert_eq!(
            videos[0].thumbnail_url,
            "https://cdn.example.ir/book-cover.jpg"
        );
        assert!(videos[0].description.contains("کتاب"));
        fs::remove_dir_all(&data).unwrap();
    }
}
