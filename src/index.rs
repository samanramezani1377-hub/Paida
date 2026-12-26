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
use crate::normalize::{NORMALIZER_VERSION, compound_parts, for_index, for_query, query_surfaces};
use crate::spam;
use crate::store::{Store, now};

struct Fields {
    url: Field,
    title: Field,
    description: Field,
    body: Field,
    anchor: Field,
    domain: Field,
    domain_exact: Field,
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
        anchor: b.add_text_field("anchor", text.clone()),
        domain: b.add_text_field("domain", text),
        domain_exact: b.add_text_field("domain_exact", STRING),
    };
    (b.build(), fields)
}

/// Bump INDEX_SCHEMA_VERSION and INDEX_DIR together when the Tantivy schema
/// changes. The rebuild checkpoint also includes NORMALIZER_VERSION.
const INDEX_SCHEMA_VERSION: &str = "3";
pub const INDEX_DIR: &str = "index3";
// v0.1.3 wrote an empty marker after completing this exact index generation.
// Keep this explicit: a future schema/normalizer bump must not adopt old markers.
const LEGACY_EMPTY_MARKER_VERSION: &str = "index-schema-3-normalizer-2";
fn reindex_version() -> String {
    format!("index-schema-{INDEX_SCHEMA_VERSION}-normalizer-{NORMALIZER_VERSION}")
}
const OLD_INDEX_DIRS: [&str; 2] = ["index", "index2"];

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

/// Number of distinct query terms present in a piece of text.
fn matched_terms(text: &str, terms: &[String]) -> usize {
    let mut matched = HashSet::new();
    for word in text.split_whitespace() {
        for term in for_query(word) {
            if terms.contains(&term) {
                matched.insert(term);
            }
        }
    }
    matched.len()
}

/// A compact excerpt around the window that contains the most query terms.
pub fn snippet(text: &str, terms: &[String]) -> String {
    let words: Vec<&str> = text.split_whitespace().collect();
    if words.len() <= 30 {
        return words.join(" ");
    }
    let positions: HashMap<&str, usize> = terms
        .iter()
        .enumerate()
        .map(|(i, term)| (term.as_str(), i))
        .collect();
    let word_terms: Vec<Vec<usize>> = words
        .iter()
        .map(|word| {
            for_query(word)
                .iter()
                .filter_map(|term| positions.get(term.as_str()).copied())
                .collect()
        })
        .collect();
    let mut counts = vec![0_usize; terms.len()];
    let mut score = 0;
    for indices in word_terms.iter().take(30) {
        for &index in indices {
            if counts[index] == 0 {
                score += 1;
            }
            counts[index] += 1;
        }
    }
    let mut best_start = 0;
    let mut best_score = score;
    for start in 1..=words.len() - 30 {
        for &index in &word_terms[start - 1] {
            counts[index] -= 1;
            if counts[index] == 0 {
                score -= 1;
            }
        }
        for &index in &word_terms[start + 29] {
            if counts[index] == 0 {
                score += 1;
            }
            counts[index] += 1;
        }
        if score > best_score {
            best_score = score;
            best_start = start;
        }
    }
    let end = best_start + 30;
    let excerpt = words[best_start..end].join(" ");
    match (best_start > 0, end < words.len()) {
        (true, true) => format!("… {excerpt} …"),
        (true, false) => format!("… {excerpt}"),
        (false, true) => format!("{excerpt} …"),
        (false, false) => excerpt,
    }
}

/// Prefer the description only when it actually answers the query better than
/// the page text. Otherwise show the matching passage from the body.
fn best_snippet(description: &str, body: &str, terms: &[String]) -> String {
    let description_score = matched_terms(description, terms);
    let body_score = matched_terms(body, terms);
    if description_score > 0 && description_score >= body_score {
        snippet(description, terms)
    } else if body_score > 0 {
        snippet(body, terms)
    } else if !description.trim().is_empty() {
        snippet(description, &[])
    } else {
        snippet(body, &[])
    }
}

/// A query that consists only of a hostname, optionally with scheme or www.
fn exact_domain(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() || raw.chars().any(char::is_whitespace) {
        return None;
    }
    let candidate = if raw.contains("://") {
        raw.to_string()
    } else {
        format!("https://{raw}")
    };
    let parsed = url::Url::parse(&candidate).ok()?;
    if parsed.path() != "/"
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return None;
    }
    let host = parsed.host_str()?;
    Some(
        host.strip_prefix("www.")
            .unwrap_or(host)
            .to_ascii_lowercase(),
    )
}

/// A partial query must match at least half the words, but always fewer than
/// all of them so it remains a genuine fallback tier.
fn partial_minimum(terms: usize) -> usize {
    if terms <= 1 {
        0
    } else {
        terms.div_ceil(2).min(terms - 1)
    }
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

    /// Opens the index, rebuilding only when its on-disk generation is not
    /// compatible. An interrupted rebuild resumes from its stored checkpoint.
    pub fn open_current(dir: &Path, store: &Store) -> Result<Self> {
        let index_path = dir.join(INDEX_DIR);
        // v0.1.3 used an empty marker for a completed index3 build. Its schema
        // and normalizer are exactly the generation named below. Remember that
        // the Tantivy metadata existed before open_or_create can create a new one.
        let has_legacy_index = index_path.join("meta.json").is_file();
        let index = Self::open(dir)?;
        let mark = dir.join(format!("{INDEX_DIR}.built"));
        let version = reindex_version();
        let marker = std::fs::read_to_string(&mark).ok();
        let is_current = marker
            .as_deref()
            .is_some_and(|stored| stored.trim() == version);
        let is_compatible_legacy = version == LEGACY_EMPTY_MARKER_VERSION
            && has_legacy_index
            && marker
                .as_deref()
                .is_some_and(|stored| stored.trim().is_empty());

        if is_compatible_legacy {
            // Adopt the already-built index without marking every stored page
            // dirty or forcing a corpus-wide rebuild during service startup.
            std::fs::write(&mark, &version)?;
        } else if !is_current {
            index.rebuild(store)?;
            std::fs::write(&mark, &version)?;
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
                    let domain = url::Url::parse(&d.url)
                        .ok()
                        .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
                        .unwrap_or_default();
                    let canonical_domain = domain.strip_prefix("www.").unwrap_or(&domain);
                    document.add_text(self.f.domain, for_index(&domain));
                    document.add_text(self.f.domain_exact, canonical_domain);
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

    /// Rebuilds documents from stored text without clearing the existing index.
    ///
    /// Progress is persisted in SQLite. Retrying the same normalizer version
    /// keeps already completed batches clean and continues with the remaining
    /// rows. A new normalizer version starts a fresh pass.
    pub fn rebuild(&self, store: &Store) -> Result<usize> {
        let version = reindex_version();
        if !store.begin_reindex(&version)? {
            return Ok(0);
        }
        let total = self.update(store)?;
        if !store.finish_reindex(&version)? {
            anyhow::bail!("reindex did not finish: dirty pages remain");
        }
        Ok(total)
    }

    fn query(
        &self,
        terms: &[String],
        parts: &HashMap<String, Vec<String>>,
        surfaces: &HashMap<String, Vec<String>>,
        each: Occur,
        minimum_should_match: usize,
    ) -> BooleanQuery {
        let clauses = terms.iter().map(|term| {
            let fields = [
                (self.f.title, 3.0),
                (self.f.description, 1.5),
                (self.f.body, 1.0),
                (self.f.anchor, 2.0),
                (self.f.domain, 1.5),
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
            // The stem finds other forms; the form as written counts again, so
            // pages that use it rank higher.
            for form in surfaces.get(term).into_iter().flatten() {
                for (field, boost) in fields {
                    let q = Box::new(TermQuery::new(
                        Term::from_field_text(field, form),
                        IndexRecordOption::WithFreqs,
                    ));
                    any_field.push((Occur::Should, Box::new(BoostQuery::new(q, boost * 1.5))));
                }
            }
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
        let clauses: Vec<_> = clauses.collect();
        if minimum_should_match > 0 {
            BooleanQuery::with_minimum_required_clauses(clauses, minimum_should_match)
        } else {
            BooleanQuery::new(clauses)
        }
    }

    /// Every word must match, with a bonus for the exact phrase.
    fn full_query(
        &self,
        terms: &[String],
        parts: &HashMap<String, Vec<String>>,
        surfaces: &HashMap<String, Vec<String>>,
    ) -> BooleanQuery {
        let all: Box<dyn Query> = Box::new(self.query(terms, parts, surfaces, Occur::Must, 0));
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

    /// An exact hostname is a navigational match in its own right. Keeping
    /// this separate also lets Unicode hostnames match their punycode index.
    fn domain_query(&self, domain: &str) -> BooleanQuery {
        let exact = TermQuery::new(
            Term::from_field_text(self.f.domain_exact, domain),
            IndexRecordOption::Basic,
        );
        BooleanQuery::new(vec![(
            Occur::Must,
            Box::new(BoostQuery::new(Box::new(exact), 12.0)),
        )])
    }

    /// Pages with every word come first; if they do not fill the requested
    /// page, pages with only some of the words follow.
    pub fn search(&self, store: &Store, raw: &str, page: usize, size: usize) -> Result<Vec<Hit>> {
        self.search_inner(store, raw, page, size, false)
    }

    /// News search retrieves a much wider ranked candidate pool, filters news
    /// in SQLite before unpacking page text, and applies publication freshness.
    pub fn search_news(
        &self,
        store: &Store,
        raw: &str,
        page: usize,
        size: usize,
    ) -> Result<Vec<Hit>> {
        self.search_inner(store, raw, page, size, true)
    }

    fn search_inner(
        &self,
        store: &Store,
        raw: &str,
        page: usize,
        size: usize,
        news_only: bool,
    ) -> Result<Vec<Hit>> {
        let mut terms = for_query(raw);
        terms.truncate(16);
        let parts = compound_parts(raw);
        let surfaces = query_surfaces(raw);
        let exact_domain = exact_domain(raw);
        if terms.is_empty() || size == 0 {
            return Ok(Vec::new());
        }
        let search_started = std::time::Instant::now();
        let query_started = std::time::Instant::now();
        let searcher = self.reader.searcher();
        // Enough candidates to survive duplicate removal and the per-site limit.
        let wanted = page.saturating_add(1).saturating_mul(size);
        // News pages are sparse in the general web index. Keep this candidate
        // cap independent of the ten results shown, without unpacking all hits.
        let limit = if news_only {
            15_050
        } else {
            wanted.saturating_mul(10).saturating_add(50)
        };
        let collect = |query: &BooleanQuery| {
            searcher.search(query, &TopDocs::with_limit(limit).order_by_score())
        };
        // Tier 0 holds every word, tier 1 only some of them.
        let mut found: Vec<(u8, f32, tantivy::DocAddress)> = Vec::new();
        // Exact hostname matches are inserted first so their navigational
        // boost is retained when the same document also matches all terms.
        if let Some(domain) = exact_domain.as_deref() {
            found.extend(
                collect(&self.domain_query(domain))?
                    .into_iter()
                    .map(|(score, address)| (0, score, address)),
            );
        }
        let full = collect(&self.full_query(&terms, &parts, &surfaces))?;
        // Only skip the fallback when the full-match pool already contains
        // enough distinct sites to fill every result slot. Raw document count
        // alone is unsafe: one large site can dominate the top of the index.
        let needs_partial = if terms.len() <= 1 {
            false
        } else if full.len() < limit {
            true
        } else {
            let mut sites = HashSet::with_capacity(wanted);
            for (_, address) in &full {
                let document: TantivyDocument = searcher.doc(*address)?;
                let Some(url) = document.get_first(self.f.url).and_then(|v| v.as_str()) else {
                    continue;
                };
                if let Some(host) = url::Url::parse(url)
                    .ok()
                    .and_then(|u| u.host_str().map(str::to_string))
                {
                    sites.insert(host.strip_prefix("www.").unwrap_or(&host).to_string());
                    if sites.len() >= wanted {
                        break;
                    }
                }
            }
            sites.len() < wanted
        };
        found.extend(
            full.into_iter()
                .map(|(score, address)| (0, score, address)),
        );
        if terms.len() > 1 && needs_partial {
            let partial = collect(&self.query(
                &terms,
                &parts,
                &surfaces,
                Occur::Should,
                partial_minimum(terms.len()),
            ))?;
            found.extend(
                partial
                    .into_iter()
                    .map(|(score, address)| (1, score, address)),
            );
        }
        let query_ms = query_started.elapsed().as_millis();
        let candidate_started = std::time::Instant::now();
        let sensitive = fresh::is_time_sensitive(&terms);
        let today = now() / 86_400;
        let about_subject = spam::asks_about_it(&terms);
        let mut seen = HashSet::new();
        let mut candidates = Vec::new();
        for (tier, score, address) in found {
            if !seen.insert(address) {
                continue;
            }
            let document: TantivyDocument = searcher.doc(address)?;
            let Some(url) = document.get_first(self.f.url).and_then(|v| v.as_str()) else {
                continue;
            };
            let host = url::Url::parse(url)
                .ok()
                .and_then(|u| u.host_str().map(str::to_string))
                .unwrap_or_default();
            candidates.push((tier, score, host, url.to_string()));
        }
        if news_only {
            let urls: Vec<String> = candidates
                .iter()
                .map(|(_, _, _, url)| url.clone())
                .collect();
            let news = store.news_pages(&urls)?;
            candidates.retain(|(_, _, _, url)| news.contains_key(url));
        }
        let candidate_ms = candidate_started.elapsed().as_millis();
        let ranking_started = std::time::Instant::now();
        let lookup: Vec<(String, String)> = candidates
            .iter()
            .map(|(_, _, host, url)| (url.clone(), host.clone()))
            .collect();
        let signals = store.search_rank_signals(&lookup, about_subject)?;
        let mut titles = HashSet::new();
        let mut ranked = Vec::new();
        for (tier, mut score, host, url) in candidates {
            let Some(signal) = signals.get(&url) else {
                continue;
            };
            let site = host.strip_prefix("www.").unwrap_or(&host).to_string();
            // Same title on the same site is almost always the same listing.
            let key = signal.title.trim().to_string();
            if !key.is_empty() && !titles.insert((site.clone(), key)) {
                continue;
            }
            if sensitive || news_only {
                score *= fresh::factor(&signal.title, signal.published, today);
            }
            if self.use_links {
                score *= authority(signal.inbound_sites);
            }
            score *= signal.rank_factor;
            ranked.push((tier, site, (score, host, url)));
        }
        let ranking_ms = ranking_started.elapsed().as_millis();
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
            let snippet = best_snippet(&d.description, &d.text, &terms);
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
        eprintln!(
            "search_profile candidates={} results={} query_ms={} candidate_ms={} ranking_ms={} total_ms={}",
            seen.len(),
            hits.len(),
            query_ms,
            candidate_ms,
            ranking_ms,
            search_started.elapsed().as_millis()
        );
        Ok(hits)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        INDEX_DIR, SearchIndex, authority, diverse_page, partial_minimum, reindex_version, snippet,
    };
    use crate::store::{Doc, Store};
    use std::fs;

    #[test]
    fn open_current_adopts_v013_empty_marker_without_rebuilding_the_corpus() {
        let dir = std::env::temp_dir().join(format!("paida-index-marker-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let store = Store::open(&dir).unwrap();
        let first = Doc {
            url: "https://marker.ir/first".into(),
            title: "صفحهٔ از قبل ایندکس‌شده".into(),
            description: String::new(),
            text: "محتوای قدیمی برای آزمون سازگاری ایندکس".into(),
            published: None,
            outbound_links: 0,
            ext_links: None,
            text_chars: 40,
        };
        store.add_seed("marker.ir", &first.url).unwrap();
        store.save_page(&first, 200).unwrap();

        // Build the existing index as v0.1.3 did, then leave its empty marker.
        let legacy = SearchIndex::open(&dir).unwrap();
        legacy.update(&store).unwrap();
        drop(legacy);
        let marker = dir.join(format!("{INDEX_DIR}.built"));
        fs::write(&marker, "").unwrap();

        // A newly changed page must remain incremental work; adopting the
        // legacy marker must not set every existing row dirty again.
        let second = Doc {
            url: "https://marker.ir/second".into(),
            title: "صفحهٔ تازه".into(),
            description: String::new(),
            text: "این صفحه باید فقط با به‌روزرسانی افزایشی وارد ایندکس شود".into(),
            published: None,
            outbound_links: 0,
            ext_links: None,
            text_chars: 55,
        };
        store.add_seed("marker.ir", &second.url).unwrap();
        store.save_page(&second, 200).unwrap();

        let index = SearchIndex::open_current(&dir, &store).unwrap();
        assert_eq!(fs::read_to_string(&marker).unwrap(), reindex_version());
        let dirty = store.dirty(10).unwrap();
        assert_eq!(dirty.len(), 1);
        assert_eq!(dirty[0].0, second.url);
        assert_eq!(index.search(&store, "قدیمی", 0, 10).unwrap().len(), 1);

        index.update(&store).unwrap();
        assert_eq!(index.search(&store, "تازه", 0, 10).unwrap().len(), 1);

        drop(index);
        drop(store);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn partial_queries_require_a_meaningful_fraction_of_terms() {
        assert_eq!(partial_minimum(2), 1);
        assert_eq!(partial_minimum(3), 2);
        assert_eq!(partial_minimum(4), 2);
        assert_eq!(partial_minimum(5), 3);
        assert_eq!(partial_minimum(16), 8);
    }

    #[test]
    fn snippet_selects_the_window_with_the_most_matching_terms() {
        let text = "واژه‌های نامرتبط در ابتدای متن قرار دارند و این بخش فقط مقدمه است. سپس درباره کتاب و شیراز توضیح مفصل و کاربردی ارائه می‌شود. ادامه متن نیز اطلاعات دیگری دارد که برای عبارت جست‌وجو مهم نیست.";
        let terms = vec!["کتاب".to_string(), "شیراز".to_string()];
        let excerpt = snippet(text, &terms);
        assert!(excerpt.contains("کتاب"));
        assert!(excerpt.contains("شیراز"));
    }

    #[test]
    fn news_search_filters_candidates_and_keeps_web_search_unchanged() {
        let dir = std::env::temp_dir().join(format!("paida-news-search-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let store = Store::open(&dir).unwrap();

        for (host, path, title, is_news) in [
            ("news-source.ir", "news", "گزارش اخبار آموزش در ایران", true),
            ("guide-source.ir", "guide", "راهنمای آموزش در ایران", false),
        ] {
            let url = format!("https://{host}/{path}");
            let doc = Doc {
                url: url.clone(),
                title: title.into(),
                description: String::new(),
                text: "آموزش و اطلاعات کاربردی برای بررسی جست‌وجوی خبری".repeat(4),
                published: Some(1_700_000_000),
                outbound_links: 0,
                ext_links: None,
                text_chars: 180,
            };
            store.enqueue(&url, host, 1).unwrap();
            store.save_page(&doc, 200).unwrap();
            store.mark_news(&url, is_news).unwrap();
        }

        let index = SearchIndex::open_current(&dir, &store).unwrap();
        index.update(&store).unwrap();
        let web = index.search(&store, "آموزش", 0, 10).unwrap();
        let news = index.search_news(&store, "آموزش", 0, 10).unwrap();
        assert_eq!(web.len(), 2);
        assert_eq!(news.len(), 1);
        assert_eq!(news[0].host, "news-source.ir");

        drop(index);
        drop(store);
        fs::remove_dir_all(dir).unwrap();
    }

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
