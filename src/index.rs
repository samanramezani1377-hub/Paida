//! Tantivy index over pre-normalised text.

use std::path::Path;

use anyhow::Result;
use serde::Serialize;
use tantivy::collector::TopDocs;
use tantivy::query::{BooleanQuery, BoostQuery, Occur, Query, TermQuery};
use tantivy::schema::{
    Field, IndexRecordOption, STORED, STRING, Schema, TextFieldIndexing, TextOptions, Value,
};
use tantivy::{Index, TantivyDocument, Term, doc};

use crate::normalize::{for_index, for_query};
use crate::store::Store;

struct Fields {
    url: Field,
    title: Field,
    description: Field,
    body: Field,
}

pub struct SearchIndex {
    index: Index,
    reader: tantivy::IndexReader,
    f: Fields,
}

#[derive(Debug, Serialize)]
pub struct Hit {
    pub url: String,
    pub host: String,
    pub title: String,
    pub snippet: String,
    pub availability: String,
    pub checked_at: Option<i64>,
    pub score: f32,
}

fn schema() -> (Schema, Fields) {
    let mut b = Schema::builder();
    // "default" lowercases and splits; our ZWNJ forms are already resolved.
    let text = TextOptions::default().set_indexing_options(
        TextFieldIndexing::default()
            .set_tokenizer("default")
            .set_index_option(IndexRecordOption::WithFreqsAndPositions),
    );
    let fields = Fields {
        url: b.add_text_field("url", STRING | STORED),
        title: b.add_text_field("title", text.clone()),
        description: b.add_text_field("description", text.clone()),
        body: b.add_text_field("body", text),
    };
    (b.build(), fields)
}

/// Window of the original text around the first matching word.
pub fn snippet(text: &str, terms: &[String]) -> String {
    let words: Vec<&str> = text.split_whitespace().collect();
    let hit = words
        .iter()
        .position(|w| for_query(w).iter().any(|n| terms.contains(n)))
        .unwrap_or(0);
    let start = hit.saturating_sub(10);
    let end = (start + 30).min(words.len());
    words[start..end].join(" ")
}

impl SearchIndex {
    pub fn open(dir: &Path) -> Result<Self> {
        let path = dir.join("index");
        std::fs::create_dir_all(&path)?;
        let (schema, f) = schema();
        let index = Index::open_or_create(tantivy::directory::MmapDirectory::open(path)?, schema)?;
        let reader = index.reader()?;
        Ok(Self { index, reader, f })
    }

    /// Applies pending changes from the store. Safe to repeat after a crash.
    pub fn update(&self, store: &Store) -> Result<usize> {
        let mut writer: tantivy::IndexWriter = self.index.writer(50_000_000)?;
        let mut total = 0;
        loop {
            let batch = store.dirty(500)?;
            if batch.is_empty() {
                break;
            }
            for (url, doc) in &batch {
                writer.delete_term(Term::from_field_text(self.f.url, url));
                if let Some(d) = doc {
                    writer.add_document(doc!(
                        self.f.url => d.url.as_str(),
                        self.f.title => for_index(&d.title),
                        self.f.description => for_index(&d.description),
                        self.f.body => for_index(&d.text),
                    ))?;
                }
            }
            writer.commit()?;
            let urls: Vec<String> = batch.into_iter().map(|(u, _)| u).collect();
            store.mark_clean(&urls)?;
            total += urls.len();
        }
        writer.wait_merging_threads()?;
        self.reader.reload()?;
        Ok(total)
    }

    /// Rebuilds from stored text, e.g. after changing the normaliser.
    pub fn rebuild(&self, store: &Store) -> Result<usize> {
        let mut writer: tantivy::IndexWriter = self.index.writer(50_000_000)?;
        writer.delete_all_documents()?;
        writer.commit()?;
        drop(writer);
        store.mark_all_dirty()?;
        self.update(store)
    }

    fn query(&self, terms: &[String], each: Occur) -> BooleanQuery {
        let clauses = terms.iter().map(|term| {
            let fields = [
                (self.f.title, 3.0),
                (self.f.description, 1.5),
                (self.f.body, 1.0),
            ];
            let any_field: Vec<(Occur, Box<dyn Query>)> = fields
                .into_iter()
                .map(|(field, boost)| {
                    let q = TermQuery::new(
                        Term::from_field_text(field, term),
                        IndexRecordOption::WithFreqs,
                    );
                    let boosted: Box<dyn Query> = Box::new(BoostQuery::new(Box::new(q), boost));
                    (Occur::Should, boosted)
                })
                .collect();
            let q: Box<dyn Query> = Box::new(BooleanQuery::new(any_field));
            (each, q)
        });
        BooleanQuery::new(clauses.collect())
    }

    /// All words must match; if nothing does, any word may.
    pub fn search(&self, store: &Store, raw: &str, page: usize, size: usize) -> Result<Vec<Hit>> {
        let mut terms = for_query(raw);
        terms.truncate(16);
        if terms.is_empty() || size == 0 {
            return Ok(Vec::new());
        }
        let searcher = self.reader.searcher();
        let mut query = self.query(&terms, Occur::Must);
        if searcher.search(&query, &tantivy::collector::Count)? == 0 {
            query = self.query(&terms, Occur::Should);
        }
        let collector = TopDocs::with_limit(size)
            .and_offset(page.saturating_mul(size))
            .order_by_score();
        let mut hits = Vec::new();
        for (score, address) in searcher.search(&query, &collector)? {
            let found: TantivyDocument = searcher.doc(address)?;
            let Some(url) = found.get_first(self.f.url).and_then(|v| v.as_str()) else {
                continue;
            };
            let Some(d) = store.doc(url)? else { continue };
            let host = url::Url::parse(url)
                .ok()
                .and_then(|u| u.host_str().map(str::to_string))
                .unwrap_or_default();
            let (availability, checked_at) = store.availability(&host)?;
            let snippet = if d.description.is_empty() {
                snippet(&d.text, &terms)
            } else {
                d.description
            };
            hits.push(Hit {
                url: d.url,
                host,
                title: d.title,
                snippet,
                availability,
                checked_at,
                score,
            });
        }
        Ok(hits)
    }
}
