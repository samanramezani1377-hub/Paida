//! Load test on synthetic pages: the real store, indexer, scheduler and search.
//! Words are made up, so this measures speed and size, not result quality.

use std::path::Path;
use std::time::Instant;

use anyhow::{Result, ensure};

use crate::index::SearchIndex;
use crate::store::{Doc, Store};

const HOSTS: usize = 1000;
const VOCABULARY: u64 = 50_000;
const WORDS_PER_PAGE: usize = 400;
/// Queued but unfetched URLs per page, as a real crawl queue has many more.
const PENDING_PER_PAGE: usize = 5;

/// Small deterministic generator, so runs are comparable.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    /// A word with a skewed frequency: low ranks are far more common.
    fn word(&mut self) -> String {
        let r = (self.next() % 1_000_000) as f64 / 1_000_000.0;
        let mut rank = (r * r * r * VOCABULARY as f64) as u64;
        const LETTERS: [char; 16] = [
            'ا', 'ب', 'پ', 'ت', 'ج', 'د', 'ر', 'س', 'ش', 'ک', 'گ', 'ل', 'م', 'ن', 'و', 'ی',
        ];
        let mut word = String::new();
        for _ in 0..4 {
            word.push(LETTERS[(rank % 16) as usize]);
            rank /= 16;
        }
        word
    }

    fn text(&mut self, words: usize) -> String {
        (0..words)
            .map(|_| self.word())
            .collect::<Vec<_>>()
            .join(" ")
    }
}

fn tree_size(path: &Path) -> std::io::Result<u64> {
    let mut total = 0;
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        total += if entry.file_type()?.is_dir() {
            tree_size(&entry.path())?
        } else {
            entry.metadata()?.len()
        };
    }
    Ok(total)
}

pub struct Report {
    pub pages: usize,
    pub insert_secs: f64,
    pub index_secs: f64,
    pub schedule_ms: f64,
    pub query_p50_ms: f64,
    pub query_p95_ms: f64,
    pub deep_page_ms: f64,
    pub disk_bytes: u64,
}

pub fn run(data: &Path, pages: usize, queries: usize) -> Result<Report> {
    let store = Store::open(data)?;
    ensure!(
        store.stats()?.known_urls == 0,
        "the load test needs an empty data directory"
    );
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);

    let started = Instant::now();
    for h in 0..HOSTS.min(pages.max(1)) {
        let host = format!("site{h}.ir");
        store.add_seed(&host, &format!("https://{host}/"))?;
    }
    store.begin()?;
    for i in 0..pages {
        let host = format!("site{}.ir", i % HOSTS);
        let url = format!("https://{host}/p/{i}");
        store.enqueue(&url, &host, 1)?;
        let doc = Doc {
            url,
            title: rng.text(8),
            description: String::new(),
            text: rng.text(WORDS_PER_PAGE),
            published: None,
            outbound_links: 0,
            ext_links: None,
            text_chars: 0,
        };
        store.save_page(&doc, 200)?;
        for p in 0..PENDING_PER_PAGE {
            store.enqueue(&format!("https://{host}/q/{i}/{p}"), &host, 2)?;
        }
        if i % 5000 == 4999 {
            store.commit()?;
            store.begin()?;
        }
    }
    store.commit()?;
    let insert_secs = started.elapsed().as_secs_f64();

    let started = Instant::now();
    let index = SearchIndex::open(data)?;
    index.update(&store)?;
    let index_secs = started.elapsed().as_secs_f64();

    let started = Instant::now();
    store.due(10, usize::MAX)?;
    let schedule_ms = started.elapsed().as_secs_f64() * 1000.0;

    let mut times = Vec::new();
    for q in 0..queries.max(1) {
        let query = rng.text(1 + q % 3);
        let started = Instant::now();
        index.search(&store, &query, 0, 10)?;
        times.push(started.elapsed().as_secs_f64() * 1000.0);
    }
    times.sort_by(f64::total_cmp);
    let started = Instant::now();
    index.search(&store, &rng.text(1), 50, 10)?;
    let deep_page_ms = started.elapsed().as_secs_f64() * 1000.0;

    Ok(Report {
        pages,
        insert_secs,
        index_secs,
        schedule_ms,
        query_p50_ms: times[times.len() / 2],
        query_p95_ms: times[times.len() * 95 / 100],
        deep_page_ms,
        disk_bytes: tree_size(data)?,
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn small_run_completes() {
        let dir = std::env::temp_dir().join(format!("paida-bench-{}", std::process::id()));
        let report = super::run(&dir, 200, 20).unwrap();
        assert_eq!(report.pages, 200);
        assert!(report.disk_bytes > 0);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
