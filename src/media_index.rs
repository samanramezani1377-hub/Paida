//! Incremental Tantivy index for independently stored image metadata.
use std::path::Path;

use anyhow::Result;
use rusqlite::{Connection, params};
use tantivy::collector::TopDocs;
use tantivy::query::QueryParser;
use tantivy::schema::{IndexRecordOption, STORED, Schema, TextFieldIndexing, TextOptions, STRING, Value};
use tantivy::{Index, TantivyDocument, Term, doc};
use crate::images::ImageHit;
use crate::normalize::{for_index, for_query};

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

fn connect(data: &Path) -> Result<Connection> {
    let path = data.join("images").join("images.db");
    std::fs::create_dir_all(path.parent().unwrap())?;
    let c = Connection::open(path)?;
    c.busy_timeout(std::time::Duration::from_secs(10))?;
    c.execute_batch("PRAGMA journal_mode=WAL;")?;
    let exists: bool = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('images') WHERE name='index_dirty')",
        [],
        |r| r.get(0),
    )?;
    if !exists {
        c.execute("ALTER TABLE images ADD COLUMN index_dirty INTEGER NOT NULL DEFAULT 1", [])?;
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

fn sync(index: &Index, fields: &Fields, c: &Connection) -> Result<()> {
    let mut writer = index.writer(32_000_000)?;
    loop {
        let mut stmt = c.prepare(
            "SELECT image_url,page_url,alt,title,width,height,last_seen
             FROM images WHERE index_dirty=1 ORDER BY last_seen LIMIT 1000"
        )?;
        let rows = stmt.query_map([], |r| Ok((
            r.get::<_,String>(0)?, r.get::<_,String>(1)?, r.get::<_,String>(2)?,
            r.get::<_,String>(3)?, r.get::<_,Option<u32>>(4)?, r.get::<_,Option<u32>>(5)?,
            r.get::<_,i64>(6)?
        )))?;
        let mut batch = Vec::new();
        for row in rows { batch.push(row?); }
        drop(stmt);
        if batch.is_empty() { break; }
        for (image_url,page_url,alt,title,width,height,last_seen) in &batch {
            let key = format!("{image_url}\n{page_url}");
            writer.delete_term(Term::from_field_text(fields.key, &key));
            let mut d = doc!(
                fields.key => key.as_str(),
                fields.image_url => image_url.as_str(),
                fields.page_url => for_index(page_url),
                fields.alt => for_index(alt),
                fields.title => for_index(title),
                fields.last_seen => *last_seen
            );
            if let Some(v)=width { d.add_u64(fields.width,*v as u64); }
            if let Some(v)=height { d.add_u64(fields.height,*v as u64); }
            writer.add_document(d)?;
        }
        writer.commit()?;
        let tx = c.unchecked_transaction()?;
        for (image_url,page_url,_,_,_,_,_) in &batch {
            tx.execute("UPDATE images SET index_dirty=0 WHERE image_url=?1 AND page_url=?2",params![image_url,page_url])?;
        }
        tx.commit()?;
    }
    writer.wait_merging_threads()?;
    Ok(())
}

pub fn search_images(data: &Path, raw: &str, page: usize) -> Result<Vec<ImageHit>> {
    if raw.trim().is_empty() { return Ok(Vec::new()); }
    let c = connect(data)?;
    let (index, reader, f) = index(data)?;
    sync(&index,&f,&c)?;
    reader.reload()?;
    let terms = for_query(raw);
    if terms.is_empty() { return Ok(Vec::new()); }
    let query_text = terms.join(" ");
    let parser = QueryParser::for_index(&index, vec![f.alt,f.title,f.page_url]);
    let query = parser.parse_query(&query_text)?;
    let searcher = reader.searcher();
    let limit = (page.saturating_add(1)).saturating_mul(10).min(510);
    let docs = searcher.search(&query,&TopDocs::with_limit(limit).order_by_score())?;
    let mut out = Vec::new();
    for (_,addr) in docs.into_iter().skip(page.saturating_mul(10)) {
        let d: TantivyDocument = searcher.doc(addr)?;
        let text = |field| d.get_first(field).and_then(|v| v.as_str()).unwrap_or("").to_string();
        let number = |field| d.get_first(field).and_then(|v| v.as_u64()).map(|v|v as u32);
        let last_seen = d.get_first(f.last_seen).and_then(|v|v.as_i64()).unwrap_or(0);
        out.push(ImageHit {
            image_url: text(f.image_url), page_url: text(f.page_url),
            alt: text(f.alt), title: text(f.title), width: number(f.width),
            height: number(f.height), last_seen
        });
    }
    Ok(out)
}
