//! Tantivy index over pre-normalised text.

use std::path::Path;

use std::collections::{HashMap, HashSet, VecDeque};

use anyhow::Result;
use serde::Serialize;
use tantivy::collector::TopDocs;
use tantivy::query::{BooleanQuery, BoostQuery, Occur, PhraseQuery, Query, TermQuery};
use tantivy::schema::{
    Field, IndexRecordOption, STORED, STRING, Schema, TextFieldIndexing, TextOptions, Value,
};
use tantivy::{Index, TantivyDocument, Term, doc};

use crate::fresh;
use crate::normalize::{compound_parts, for_index, for_query};
use crate::spam;
use crate::store::{Store, now};

struct Fields {
    url: Field,
    title: Field,
    description: Field,
    body: Field,
    anchor: Field,
}

pub struct SearchIndex {
    index: Index,
    reader: tantivy::IndexReader,
    f: Fields,
    /// Whether links from other sites raise the rank. Off only to measure it.
    pub use_links: bool,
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
        body: b.add_text_field("body", text.clone()),
        anchor: b.add_text_field("anchor", text),
    };
    (b.build(), fields)
}

/// Bump the number when the schema changes: the index is then rebuilt from the
/// stored text.
pub const INDEX_DIR: &str = "index2";
const BUILT_MARK: &str = "index2.built";
const OLD_INDEX_DIRS: [&str; 1] = ["index"];

/// At most this many results from one site on a page while others are waiting.
const PER_HOST: usize = 2;

/// Score multiplier for a site that `links` other sites point to.
fn authority(links: i64) -> f32 {
    (1.0 + 0.15 * (links.max(0) as f32).ln_1p()).min(1.6)
}

/// Splits ranked `(host, item)` pairs into pages and returns page `page`. A
/// site over its share is pushed to a later page; if too few other sites are
/// left, its results fill the gap rather than leaving the page short.
fn diverse_page<T>(ranked: Vec<(String, T)>, page: usize, size: usize) -> Vec<T> {
    let mut waiting: VecDeque<(String, T)> = ranked.into();
    let mut current = Vec::new();
    for _ in 0..=page {
        let mut shown: HashMap<String, usize> = HashMap::new();
        let mut over = VecDeque::new();
        current = Vec::new();
        while current.len() < size {
            let Some((host, item)) = waiting.pop_front() else {
                break;
            };
            let count = shown.entry(host.clone()).or_default();
            if *count < PER_HOST {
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
        let path = dir.join(INDEX_DIR);
        std::fs::create_dir_all(&path)?;
        let (schema, f) = schema();
        let index = Index::open_or_create(tantivy::directory::MmapDirectory::open(path)?, schema)?;
        let reader = index.reader()?;
        Ok(Self {
            index,
            reader,
            f,
            use_links: true,
        })
    }

    /// Opens the index, first filling it if the data was collected with an
    /// older schema. An interrupted rebuild starts again the next time.
    pub fn open_current(dir: &Path, store: &Store) -> Result<Self> {
        let index = Self::open(dir)?;
        let mark = dir.join(BUILT_MARK);
        if !mark.exists() {
            index.rebuild(store)?;
            std::fs::write(mark, "")?;
            for old in OLD_INDEX_DIRS {
                let path = dir.join(old);
                if path.exists() {
                    std::fs::remove_dir_all(path)?;
                }
            }
        }
        Ok(index)
    }

    /// Applies pending changes from the store. Safe to repeat after a crash.
    pub fn update(&self, store: &Store) -> Result<usize> {
        let mut writer: tantivy::IndexWriter = self.index.writer(50_000_000)?;
        let mut total = 0;
        loop {
            let batch = store.dirty(5000)?;
            if batch.is_empty() {
                break;
            }
            for (url, doc) in &batch {
                writer.delete_term(Term::from_field_text(self.f.url, url));
                if let Some(d) = doc {
                    let mut document = doc!(
                        self.f.url => d.url.as_str(),
                        self.f.title => for_index(&d.title),
                        self.f.description => for_index(&d.description),
                        self.f.body => for_index(&d.text),
                    );
                    // Separate values, so a phrase cannot span two links.
                    for anchor in store.anchors(url)? {
                        document.add_text(self.f.anchor, for_index(&anchor));
                    }
                    writer.add_document(document)?;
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

    fn query(
        &self,
        terms: &[String],
        parts: &HashMap<String, Vec<String>>,
        each: Occur,
    ) -> BooleanQuery {
        let clauses = terms.iter().map(|term| {
            let fields = [
                (self.f.title, 3.0),
                (self.f.description, 1.5),
                (self.f.body, 1.0),
                (self.f.anchor, 2.0),
            ];
            let mut any_field: Vec<(Occur, Box<dyn Query>)> = fields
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
            // "دست‌دوم" must also find pages that write "دست دوم".
            if let Some(words) = parts.get(term) {
                for (field, boost) in fields {
                    let words = words
                        .iter()
                        .map(|w| Term::from_field_text(field, w))
                        .collect();
                    let phrase = Box::new(PhraseQuery::new(words));
                    any_field.push((Occur::Should, Box::new(BoostQuery::new(phrase, boost))));
                }
            }
            let q: Box<dyn Query> = Box::new(BooleanQuery::new(any_field));
            (each, q)
        });
        BooleanQuery::new(clauses.collect())
    }

    /// Every word must match, with a bonus for the exact phrase.
    fn full_query(&self, terms: &[String], parts: &HashMap<String, Vec<String>>) -> BooleanQuery {
        let all: Box<dyn Query> = Box::new(self.query(terms, parts, Occur::Must));
        let mut clauses = vec![(Occur::Must, all)];
        if terms.len() > 1 {
            let phrases = [
                (self.f.title, 4.0),
                (self.f.anchor, 3.0),
                (self.f.body, 2.0),
            ];
            for (field, boost) in phrases {
                let words = terms
                    .iter()
                    .map(|t| Term::from_field_text(field, t))
                    .collect();
                let phrase = Box::new(PhraseQuery::new(words));
                let boosted: Box<dyn Query> = Box::new(BoostQuery::new(phrase, boost));
                clauses.push((Occur::Should, boosted));
            }
        }
        BooleanQuery::new(clauses)
    }

    /// Pages with every word come first; if they do not fill the requested
    /// page, pages with only some of the words follow.
    pub fn search(&self, store: &Store, raw: &str, page: usize, size: usize) -> Result<Vec<Hit>> {
        let mut terms = for_query(raw);
        terms.truncate(16);
        let parts = compound_parts(raw);
        if terms.is_empty() || size == 0 {
            return Ok(Vec::new());
        }
        let searcher = self.reader.searcher();
        // Enough candidates to survive duplicate removal and the per-site limit.
        let wanted = page.saturating_add(1).saturating_mul(size);
        let limit = wanted.saturating_mul(10).saturating_add(50);
        let collect = |query: &BooleanQuery| {
            searcher.search(query, &TopDocs::with_limit(limit).order_by_score())
        };
        // Tier 0 holds every word, tier 1 only some of them.
        let mut found: Vec<(u8, f32, tantivy::DocAddress)> =
            collect(&self.full_query(&terms, &parts))?
                .into_iter()
                .map(|(score, address)| (0, score, address))
                .collect();
        // Always collected: duplicate removal can leave few of the full matches.
        if terms.len() > 1 {
            let partial = collect(&self.query(&terms, &parts, Occur::Should))?;
            found.extend(
                partial
                    .into_iter()
                    .map(|(score, address)| (1, score, address)),
            );
        }
        let sensitive = fresh::is_time_sensitive(&terms);
        let today = now() / 86_400;
        let mut seen = HashSet::new();
        let mut titles = HashSet::new();
        let demote_spam = !spam::asks_about_it(&terms);
        let mut links: HashMap<String, i64> = HashMap::new();
        let mut ranked = Vec::new();
        for (mut tier, mut score, address) in found {
            if !seen.insert(address) {
                continue;
            }
            let document: TantivyDocument = searcher.doc(address)?;
            let Some(url) = document.get_first(self.f.url).and_then(|v| v.as_str()) else {
                continue;
            };
            let Some((title, published)) = store.ranking_info(url)? else {
                continue;
            };
            let host = url::Url::parse(url)
                .ok()
                .and_then(|u| u.host_str().map(str::to_string))
                .unwrap_or_default();
            let site = host.strip_prefix("www.").unwrap_or(&host).to_string();
            // Same title on the same site is almost always the same listing.
            let key = title.trim().to_string();
            if !key.is_empty() && !titles.insert((site.clone(), key)) {
                continue;
            }
            if sensitive {
                score *= fresh::factor(&title, published, today);
            }
            let inbound = match links.get(&site) {
                Some(n) => *n,
                None => {
                    let n = store.inbound_sites(&site)?;
                    links.insert(site.clone(), n);
                    n
                }
            };
            if self.use_links {
                score *= authority(inbound);
            }
            // Below every honest match, but still findable.
            if demote_spam && spam::is_spam(&host, &title) {
                tier = 2;
            }
            ranked.push((tier, site, (score, host, url.to_string())));
        }
        // Stable, so equal scores keep the index order.
        ranked.sort_by(|a, b| a.0.cmp(&b.0).then(b.2.0.total_cmp(&a.2.0)));
        let ranked = ranked
            .into_iter()
            .map(|(_, site, item)| (site, item))
            .collect();
        let mut hits = Vec::new();
        // Text is unpacked only for the results actually shown.
        for (score, host, url) in diverse_page(ranked, page, size) {
            let Some(d) = store.doc(&url)? else { continue };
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

#[cfg(test)]
mod tests {
    use super::{authority, diverse_page};

    #[test]
    fn links_raise_rank_within_a_limit() {
        assert_eq!(authority(0), 1.0);
        assert!(authority(5) > authority(1));
        assert_eq!(authority(1_000_000), 1.6);
    }

    fn ranked(hosts: &[&str]) -> Vec<(String, usize)> {
        hosts
            .iter()
            .enumerate()
            .map(|(i, h)| (h.to_string(), i))
            .collect()
    }

    #[test]
    fn one_site_cannot_take_the_whole_page() {
        let r = ranked(&["a", "a", "a", "a", "b", "c"]);
        assert_eq!(diverse_page(r.clone(), 0, 4), [0, 1, 4, 5]);
        assert_eq!(diverse_page(r, 1, 4), [2, 3]);
    }

    #[test]
    fn a_single_site_still_fills_the_page() {
        let r = ranked(&["a", "a", "a"]);
        assert_eq!(diverse_page(r, 0, 3), [0, 1, 2]);
    }
}
