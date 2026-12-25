//! Incremental Tantivy index for independently stored image metadata.
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::images::ImageHit;
use crate::normalize::{for_index, for_query};
use anyhow::Result;
use rusqlite::{Connection, params};
use tantivy::collector::TopDocs;
use tantivy::query::QueryParser;
use tantivy::schema::{
    IndexRecordOption, STORED, STRING, Schema, TextFieldIndexing, TextOptions, Value,
};
use tantivy::{Index, TantivyDocument, Term, doc};

const INDEX_DIR: &str = "images/index-v1";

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
    let c = crate::images::open(data)?;
    c.busy_timeout(std::time::Duration::from_secs(10))?;
    c.execute_batch("PRAGMA journal_mode=WAL;")?;
    let exists: bool = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('images') WHERE name='index_dirty')",
        [],
        |r| r.get(0),
    )?;
    if !exists {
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
    let dirty: bool = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM images WHERE index_dirty=1)",
        [],
        |r| r.get(0),
    )?;
    if !dirty {
        return Ok(0);
    }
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
        for (image_url, page_url, alt, title, width, height, _) in &batch {
            tx.execute(
                "UPDATE images SET index_dirty=0 WHERE image_url=?1 AND page_url=?2 AND alt=?3 AND title=?4 AND width IS ?5 AND height IS ?6",
                params![image_url, page_url, alt, title, width, height],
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
pub fn initialize(data: &Path) -> Result<()> {
    let c = connect(data)?;
    if !data.join(INDEX_DIR).join("meta.json").exists() {
        c.execute("UPDATE images SET index_dirty=1", [])?;
    }
    if !data
        .join("images/video-index-v1")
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
    let (index, _reader, fields) = index(data)?;
    sync(&index, &fields, &c)
}

fn process_videos(data: &Path) -> Result<usize> {
    let _guard = VIDEO_INDEX_LOCK
        .lock()
        .map_err(|_| anyhow::anyhow!("video index lock poisoned"))?;
    let c = connect(data)?;
    let (index, _reader, fields) = video_index(data)?;
    sync_videos(&index, &fields, &c)
}

/// Apply queued SQLite-to-Tantivy media updates outside the HTTP request path.
pub fn process_pending(data: &Path) -> Result<(usize, usize)> {
    Ok((process_images(data)?, process_videos(data)?))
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

pub fn search_images(data: &Path, raw: &str, page: usize) -> Result<Vec<ImageHit>> {
    if raw.trim().is_empty() {
        return Ok(Vec::new());
    }
    let (index, reader, f) = open_image_index(data)?;
    let terms = for_query(raw);
    if terms.is_empty() {
        return Ok(Vec::new());
    }
    let parser = QueryParser::for_index(&index, vec![f.alt, f.title, f.page_url]);
    let query = parser.parse_query(&terms.join(" "))?;
    let searcher = reader.searcher();
    let limit = (page.saturating_add(1)).saturating_mul(10).min(510);
    let docs = searcher.search(&query, &TopDocs::with_limit(limit).order_by_score())?;
    let mut out = Vec::new();
    for (_, addr) in docs.into_iter().skip(page.saturating_mul(10)) {
        let d: TantivyDocument = searcher.doc(addr)?;
        let text = |field| {
            d.get_first(field)
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string()
        };
        let number = |field| {
            d.get_first(field)
                .and_then(|v| v.as_u64())
                .map(|v| v as u32)
        };
        let last_seen = d
            .get_first(f.last_seen)
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        out.push(ImageHit {
            image_url: text(f.image_url),
            page_url: original_page_url(&text(f.key)).to_owned(),
            alt: text(f.alt),
            title: text(f.title),
            width: number(f.width),
            height: number(f.height),
            last_seen,
        });
    }
    Ok(out)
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
        data.join("images/video-index-v1"),
    )?)?;
    let reader = index.reader()?;
    Ok((index, reader, fields))
}

fn video_schema() -> (Schema, VideoFields) {
    let mut b = Schema::builder();
    let t = TextOptions::default().set_indexing_options(
        TextFieldIndexing::default()
            .set_tokenizer("default")
            .set_index_option(IndexRecordOption::WithFreqs),
    );
    let f = VideoFields {
        key: b.add_text_field("key", STRING | STORED),
        video_url: b.add_text_field("video_url", STRING | STORED),
        page_url: b.add_text_field("page_url", t.clone() | STORED),
        title: b.add_text_field("title", t.clone() | STORED),
        description: b.add_text_field("description", t | STORED),
        thumbnail_url: b.add_text_field("thumbnail_url", STRING | STORED),
        duration: b.add_text_field("duration", STRING | STORED),
        last_seen: b.add_i64_field("last_seen", STORED),
    };
    (b.build(), f)
}
fn video_index(data: &Path) -> Result<(Index, tantivy::IndexReader, VideoFields)> {
    let p = data.join("images/video-index-v1");
    std::fs::create_dir_all(&p)?;
    let (s, f) = video_schema();
    let i = Index::open_or_create(tantivy::directory::MmapDirectory::open(p)?, s)?;
    let r = i.reader()?;
    Ok((i, r, f))
}
fn sync_videos(i: &Index, f: &VideoFields, c: &Connection) -> Result<usize> {
    let dirty: bool = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM videos WHERE index_dirty=1)",
        [],
        |r| r.get(0),
    )?;
    if !dirty {
        return Ok(0);
    }
    let mut writer = i.writer(32_000_000)?;
    let mut indexed = 0;
    loop {
        let mut st = c.prepare(
            "SELECT video_url,page_url,title,description,thumbnail_url,duration,last_seen FROM videos WHERE index_dirty=1 ORDER BY last_seen LIMIT 1000",
        )?;
        let rows = st.query_map([], |r| {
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
        drop(st);
        if batch.is_empty() {
            break;
        }
        for (url, page, title, desc, thumb, duration, seen) in &batch {
            let key = format!("{url}\n{page}");
            writer.delete_term(Term::from_field_text(f.key, &key));
            writer.add_document(doc!(
                f.key => key.as_str(), f.video_url => url.as_str(), f.page_url => for_index(page),
                f.title => for_index(title), f.description => for_index(desc),
                f.thumbnail_url => thumb.as_str(), f.duration => duration.as_str(), f.last_seen => *seen
            ))?;
        }
        writer.commit()?;
        let tx = c.unchecked_transaction()?;
        for (url, page, title, description, thumb, duration, _) in &batch {
            tx.execute(
                "UPDATE videos SET index_dirty=0 WHERE video_url=?1 AND page_url=?2 AND title=?3 AND description=?4 AND thumbnail_url=?5 AND duration=?6",
                params![url, page, title, description, thumb, duration],
            )?;
        }
        tx.commit()?;
        indexed += batch.len();
    }
    writer.wait_merging_threads()?;
    Ok(indexed)
}
pub fn search_videos(data: &Path, raw: &str, page: usize) -> Result<Vec<crate::images::VideoHit>> {
    if raw.trim().is_empty() {
        return Ok(Vec::new());
    }
    let (index, reader, f) = open_video_index(data)?;
    let terms = for_query(raw);
    if terms.is_empty() {
        return Ok(Vec::new());
    }
    let parser = QueryParser::for_index(&index, vec![f.title, f.description, f.page_url]);
    let query = parser.parse_query(&terms.join(" "))?;
    let searcher = reader.searcher();
    let limit = (page.saturating_add(1) * 10).min(510);
    let docs = searcher.search(&query, &TopDocs::with_limit(limit).order_by_score())?;
    let mut out = Vec::new();
    for (_, addr) in docs.into_iter().skip(page.saturating_mul(10)) {
        let d: TantivyDocument = searcher.doc(addr)?;
        let val = |field| {
            d.get_first(field)
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string()
        };
        let seen = d
            .get_first(f.last_seen)
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        out.push(crate::images::VideoHit {
            video_url: val(f.video_url),
            page_url: original_page_url(&val(f.key)).to_owned(),
            title: val(f.title),
            description: val(f.description),
            thumbnail_url: val(f.thumbnail_url),
            duration: val(f.duration),
            last_seen: seen,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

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
                 VALUES(?1,?2,'pagination image','pagination image',?3)",
                params![
                    format!("https://cdn.example.ir/pagination-{n}.jpg"),
                    format!("https://example.ir/pagination/{n}"),
                    100 + n
                ],
            )
            .unwrap();
            db.execute(
                "INSERT INTO videos(video_url,page_url,title,description,last_seen)
                 VALUES(?1,?2,'pagination video','pagination video',?3)",
                params![
                    format!("https://cdn.example.ir/pagination-{n}.mp4"),
                    format!("https://example.ir/video/{n}"),
                    100 + n
                ],
            )
            .unwrap();
        }
        drop(db);

        process_pending(&data).unwrap();
        let images_first = search_images(&data, "pagination", 0).unwrap();
        let images_second = search_images(&data, "pagination", 1).unwrap();
        assert_eq!(images_first.len(), 10);
        assert_eq!(images_second.len(), 2);
        let image_urls: std::collections::BTreeSet<_> = images_first
            .iter()
            .chain(images_second.iter())
            .map(|hit| hit.image_url.as_str())
            .collect();
        assert_eq!(image_urls.len(), 12);

        let videos_first = search_videos(&data, "pagination", 0).unwrap();
        let videos_second = search_videos(&data, "pagination", 1).unwrap();
        assert_eq!(videos_first.len(), 10);
        assert_eq!(videos_second.len(), 2);
        let video_urls: std::collections::BTreeSet<_> = videos_first
            .iter()
            .chain(videos_second.iter())
            .map(|hit| hit.video_url.as_str())
            .collect();
        assert_eq!(video_urls.len(), 12);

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
        let first_images = search_images(&data, "book", 0).unwrap();
        let first_videos = search_videos(&data, "lessons", 0).unwrap();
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
        assert!(search_images(&data, "atlas", 0).unwrap().is_empty());
        assert!(search_videos(&data, "updated", 0).unwrap().is_empty());
        process_pending(&data).unwrap();
        assert_eq!(search_images(&data, "book", 0).unwrap().len(), 2);
        assert_eq!(search_videos(&data, "lessons", 0).unwrap().len(), 2);
        assert_eq!(search_images(&data, "atlas", 0).unwrap().len(), 1);
        assert_eq!(search_videos(&data, "updated", 0).unwrap().len(), 1);

        // A missing Tantivy directory must be reconstructed from SQLite metadata.
        fs::remove_dir_all(data.join("images/index-v1")).unwrap();
        fs::remove_dir_all(data.join("images/video-index-v1")).unwrap();
        initialize(&data).unwrap();
        assert!(search_images(&data, "book", 0).unwrap().is_empty());
        assert!(search_videos(&data, "lessons", 0).unwrap().is_empty());
        process_pending(&data).unwrap();
        assert_eq!(search_images(&data, "book", 0).unwrap().len(), 2);
        assert_eq!(search_videos(&data, "lessons", 0).unwrap().len(), 2);
        fs::remove_dir_all(&data).unwrap();
    }
}
