//! Operational state in SQLite: crawl queue plus compressed page text.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use sha2::{Digest, Sha256};

use crate::graph;
use crate::normalize::for_query;
use crate::priority::SiteStats;
use crate::simhash;
use crate::spam;

const SCHEMA: &str = "
PRAGMA journal_mode=WAL;
PRAGMA synchronous=NORMAL;
CREATE TABLE IF NOT EXISTS anchors(
  target TEXT NOT NULL, source TEXT NOT NULL, text TEXT NOT NULL,
  PRIMARY KEY(target, source));
CREATE TABLE IF NOT EXISTS anchor_observations(
  target TEXT NOT NULL, source_page TEXT NOT NULL, source TEXT NOT NULL,
  text TEXT NOT NULL, last_seen INTEGER NOT NULL,
  PRIMARY KEY(target, source_page));
CREATE TABLE IF NOT EXISTS hosts(
  host TEXT PRIMARY KEY, seed INTEGER NOT NULL DEFAULT 0,
  discovery_state INTEGER NOT NULL DEFAULT 0,
  trial_requests INTEGER NOT NULL DEFAULT 0,
  availability TEXT NOT NULL DEFAULT 'unchecked', checked_at INTEGER,
  check_detail TEXT);
CREATE TABLE IF NOT EXISTS urls(
  url TEXT PRIMARY KEY, host TEXT NOT NULL, depth INTEGER NOT NULL,
  next_fetch INTEGER NOT NULL DEFAULT 0, fetched_at INTEGER,
  status INTEGER, failures INTEGER NOT NULL DEFAULT 0, error TEXT,
  title TEXT, description TEXT, text_z BLOB, hash TEXT,
  dirty INTEGER NOT NULL DEFAULT 0, published INTEGER, news INTEGER NOT NULL DEFAULT 0,
  outbound_links INTEGER NOT NULL DEFAULT 0, text_chars INTEGER NOT NULL DEFAULT 0);
CREATE TABLE IF NOT EXISTS host_links(\n  target TEXT NOT NULL, source TEXT NOT NULL, last_seen INTEGER NOT NULL DEFAULT 0,\n  PRIMARY KEY(target, source));\nCREATE TABLE IF NOT EXISTS trusted_hosts(host TEXT PRIMARY KEY);
CREATE TABLE IF NOT EXISTS foreign_hosts(host TEXT PRIMARY KEY);
CREATE TABLE IF NOT EXISTS turns(
  site TEXT PRIMARY KEY, turn INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS sitemap_runs(
  host TEXT PRIMARY KEY, next_fetch INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS redirect_hops(
  url TEXT PRIMARY KEY, hops INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS robots(
  origin TEXT PRIMARY KEY, host TEXT NOT NULL, body BLOB NOT NULL,
  fetched_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS index_rebuild(
  id INTEGER PRIMARY KEY CHECK(id = 1), target_version TEXT, completed_version TEXT);
CREATE INDEX IF NOT EXISTS robots_host ON robots(host);
CREATE INDEX IF NOT EXISTS urls_fetched ON urls(host, hash)
  WHERE fetched_at IS NOT NULL;
CREATE INDEX IF NOT EXISTS urls_hash ON urls(hash);
CREATE INDEX IF NOT EXISTS urls_host_root ON urls(host, depth);
CREATE INDEX IF NOT EXISTS urls_dirty ON urls(dirty) WHERE dirty = 1;
CREATE INDEX IF NOT EXISTS urls_new ON urls(host, next_fetch, depth)
  WHERE fetched_at IS NULL AND failures = 0;
CREATE INDEX IF NOT EXISTS urls_revisit ON urls(host, (depth > 0), next_fetch)
  WHERE (hash IS NOT NULL OR failures > 0);
CREATE INDEX IF NOT EXISTS urls_dropped ON urls(host, next_fetch)
  WHERE fetched_at IS NOT NULL AND hash IS NULL AND failures = 0;
";

pub const REFRESH_SECS: i64 = 7 * 24 * 3600;
/// Home pages list what is new on a site, so they are read more often.
const HOME_REFRESH_SECS: i64 = 24 * 3600;
/// Places in every ten of a host's URLs kept for due revisits.
const REVISIT_IN_TEN: usize = 3;

/// Consecutive HTTP errors after which the stored copy of a page is dropped.
const DROP_AFTER: i64 = 6;

/// Longest robots.txt kept; what comes after is not read by crawlers either.
const ROBOTS_MAX_BYTES: usize = 512 * 1024;
/// Link evidence expires unless the source is observed linking again.
const LINK_ACTIVE_SECS: i64 = 180 * 24 * 60 * 60;

/// Linking sites whose anchor text is indexed for one page.
const MAX_ANCHORS: i64 = 20;
/// A trusted page must predate an untrusted near-copy by at least this much
/// before the latter is attributed as copied content.
const COPY_DATE_LEAD_SECS: i64 = 24 * 60 * 60;

/// The addresses that mean the same page for anchor text. Sites link to a home
/// page with and without `www.` and over both schemes.
fn address_variants(url: &str) -> [String; 4] {
    let same = || -> [String; 4] { std::array::from_fn(|_| url.to_string()) };
    let Some((_, rest)) = url.split_once("://") else {
        return same();
    };
    match rest.split_once('/') {
        Some((host, "")) => {
            let bare = host.strip_prefix("www.").unwrap_or(host);
            [
                format!("https://{bare}/"),
                format!("https://www.{bare}/"),
                format!("http://{bare}/"),
                format!("http://www.{bare}/"),
            ]
        }
        _ => same(),
    }
}

/// A host with and without `www.`.
fn twins(host: &str) -> [String; 2] {
    let bare = host.strip_prefix("www.").unwrap_or(host);
    [bare.to_string(), format!("www.{bare}")]
}

/// Everything worked out from the content of a page.
struct Rated {
    signals: spam::Signals,
    spam: u8,
    quality: u8,
    simhash: Option<i64>,
}

type RatedSitePage = (usize, f64, f64, Option<u64>, Option<i64>, bool);

impl Rated {
    fn new(input: &spam::Input) -> Self {
        let signals = spam::signals(input);
        Self {
            signals,
            spam: spam::score(&signals),
            quality: spam::quality(input),
            // SQLite integers are signed: the same bits are kept.
            simhash: simhash::simhash(&for_query(input.text)).map(|h| h as i64),
        }
    }
}

/// `example.ir` and `www.example.ir` are one site.
fn site_of(host: &str) -> &str {
    host.strip_prefix("www.").unwrap_or(host)
}

/// Inbound-link authority changes far less often than users search. Reuse the
/// exact computed count briefly, invalidating a site as soon as its graph or
/// trust state changes. This avoids rereading thousands of link rows per query.
const INBOUND_CACHE_TTL: Duration = Duration::from_secs(30);
static INBOUND_SITE_CACHE: OnceLock<Mutex<HashMap<String, (Instant, i64)>>> = OnceLock::new();

fn invalidate_inbound_site_cache(site: &str) {
    if let Some(cache) = INBOUND_SITE_CACHE.get()
        && let Ok(mut cache) = cache.lock()
    {
        cache.remove(site);
    }
}

fn clear_inbound_site_cache() {
    if let Some(cache) = INBOUND_SITE_CACHE.get()
        && let Ok(mut cache) = cache.lock()
    {
        cache.clear();
    }
}

fn host_of(url: &str) -> String {
    url::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .unwrap_or_default()
}

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

pub struct Store {
    db: Connection,
    data_dir: PathBuf,
    /// Hosts that got new URLs since `take_queued` was last called.
    queued: RefCell<HashSet<String>>,
}

pub struct Doc {
    pub url: String,
    pub title: String,
    pub description: String,
    pub text: String,
    /// Publication or last change date, in days since the Unix epoch.
    pub published: Option<i64>,
    pub outbound_links: usize,
    /// Links to other hosts from the content itself; `None` when unknown.
    pub ext_links: Option<usize>,
    pub text_chars: usize,
}

#[derive(Debug)]
pub struct Stats {
    pub known_urls: i64,
    pub pages: i64,
    pub compressed_text_bytes: i64,
}

pub type RankingInfo = (String, Option<i64>, usize, usize);

#[derive(Debug, Clone)]
pub struct SearchRankSignals {
    pub title: String,
    pub published: Option<i64>,
    pub inbound_sites: i64,
    pub rank_factor: f32,
}

impl Store {
    pub fn open(dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(dir)?;
        let db = Connection::open(dir.join("paida.db"))?;
        db.busy_timeout(std::time::Duration::from_secs(5))?;
        let has_anchor_observations: i64 = db.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='anchor_observations'",
            [],
            |row| row.get(0),
        )?;
        db.execute_batch(SCHEMA)?;
        db.execute_batch(
            "CREATE INDEX IF NOT EXISTS anchor_observations_source ON anchor_observations(source,source_page);\n             CREATE INDEX IF NOT EXISTS anchor_observations_target ON anchor_observations(target,last_seen);",
        )?;
        if has_anchor_observations == 0 {
            // Preserve legacy site-level anchors as long-lived observations until
            // each source page is naturally revisited by the crawler.
            db.execute(
                "INSERT OR IGNORE INTO anchor_observations(target,source_page,source,text,last_seen)\n                 SELECT target, 'legacy:' || source || ':' || target, source, text, ?1 FROM anchors",
                [now()],
            )?;
        }
        let has_link_seen: i64 = db.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('host_links') WHERE name='last_seen'",
            [],
            |row| row.get(0),
        )?;
        if has_link_seen == 0 {
            db.execute_batch(
                "ALTER TABLE host_links ADD COLUMN last_seen INTEGER NOT NULL DEFAULT 0;",
            )?;
            // Preserve the existing graph once; future observations refresh its age.
            db.execute(
                "UPDATE host_links SET last_seen=?1 WHERE last_seen=0",
                [now()],
            )?;
        }
        db.execute_batch(
            "CREATE INDEX IF NOT EXISTS host_links_target_seen ON host_links(target,last_seen);\n             CREATE INDEX IF NOT EXISTS host_links_source_seen ON host_links(source,last_seen);",
        )?;
        // Physical row deletes need a durable Tantivy tombstone. The tombstone
        // survives a process crash until SearchIndex commits the corresponding
        // delete and mark_clean acknowledges it.
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS index_tombstones(
               url TEXT PRIMARY KEY, created_at INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS index_tombstones_created
               ON index_tombstones(created_at);",
        )?;
        // Data collected before publication dates were recorded.
        let dated: i64 = db.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('urls') WHERE name = 'published'",
            [],
            |r| r.get(0),
        )?;
        if dated == 0 {
            db.execute_batch("ALTER TABLE urls ADD COLUMN published INTEGER")?;
        }
        let news_col: i64 = db.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('urls') WHERE name='news'",
            [],
            |r| r.get(0),
        )?;
        if news_col == 0 {
            // Adding a constant-default column is a metadata-only schema change.
            // Never scan the corpus here: startup must remain bounded regardless
            // of how many URLs are already stored.
            db.execute_batch("ALTER TABLE urls ADD COLUMN news INTEGER NOT NULL DEFAULT 0;")?;
        }
        // Snapshot the legacy corpus once. The resumable worker walks rowid in
        // small transactions; URLs added after this snapshot are classified by
        // the normal crawler path (mark_news), not by this one-time backfill.
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS news_backfill(
               id INTEGER PRIMARY KEY CHECK(id = 1),
               cursor_rowid INTEGER NOT NULL DEFAULT 0,
               max_rowid INTEGER NOT NULL DEFAULT 0,
               complete INTEGER NOT NULL DEFAULT 0
             );
             -- MAX(rowid) uses the rowid B-tree's right edge. Do not add
             -- COUNT(*) here: that scans the entire legacy corpus at startup.
             -- An empty corpus is marked complete by the first worker batch.
             INSERT OR IGNORE INTO news_backfill(id, cursor_rowid, max_rowid, complete)
             SELECT 1, 0, COALESCE(MAX(rowid), 0), 0
             FROM urls;",
        )?;
        let outbound: i64 = db.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('urls') WHERE name = 'outbound_links'",
            [],
            |r| r.get(0),
        )?;
        if outbound == 0 {
            db.execute_batch(
                "ALTER TABLE urls ADD COLUMN outbound_links INTEGER NOT NULL DEFAULT 0;
                              ALTER TABLE urls ADD COLUMN text_chars INTEGER NOT NULL DEFAULT 0;",
            )?;
        }
        let scored: i64 = db.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('urls') WHERE name = 'spam'",
            [],
            |r| r.get(0),
        )?;
        if scored == 0 {
            db.execute_batch("ALTER TABLE urls ADD COLUMN spam INTEGER")?;
        }
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS site_spam(
               host TEXT PRIMARY KEY, checked INTEGER NOT NULL, bad INTEGER NOT NULL);
             CREATE INDEX IF NOT EXISTS urls_unscanned ON urls(url)
               WHERE spam IS NULL AND text_z IS NOT NULL;
             CREATE INDEX IF NOT EXISTS urls_spam ON urls(host, spam) WHERE spam IS NOT NULL;",
        )?;
        let rated: i64 = db.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('urls') WHERE name = 'score_v'",
            [],
            |r| r.get(0),
        )?;
        if rated == 0 {
            db.execute_batch(
                "BEGIN IMMEDIATE;
                 ALTER TABLE urls ADD COLUMN quality INTEGER;
                 ALTER TABLE urls ADD COLUMN ext_links INTEGER;
                 ALTER TABLE urls ADD COLUMN score_v INTEGER;
                 COMMIT;",
            )?;
        }
        let signalled: i64 = db.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('urls') WHERE name = 'signals'",
            [],
            |r| r.get(0),
        )?;
        if signalled == 0 {
            db.execute_batch(
                "BEGIN IMMEDIATE;
                 ALTER TABLE urls ADD COLUMN signals BLOB;
                 ALTER TABLE urls ADD COLUMN simhash INTEGER;
                 ALTER TABLE urls ADD COLUMN sig_v INTEGER;
                 COMMIT;",
            )?;
        }
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS site_ratings(
               host TEXT PRIMARY KEY, spam REAL NOT NULL, quality REAL NOT NULL,
               pages INTEGER NOT NULL, trust REAL NOT NULL, distrust REAL NOT NULL,
               copied REAL NOT NULL);
             CREATE INDEX IF NOT EXISTS urls_score_v ON urls(COALESCE(score_v, 0))
               WHERE text_z IS NOT NULL;
             CREATE INDEX IF NOT EXISTS urls_sig_v ON urls(COALESCE(sig_v, 0))
               WHERE text_z IS NOT NULL;",
        )?;
        // Pages once dropped for having no text may have a usable title and
        // description: read them again, once.
        let version: i64 = db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version < 1 {
            db.execute_batch(
                "BEGIN IMMEDIATE;
                 UPDATE urls SET fetched_at = NULL, next_fetch = 0, error = NULL
                   WHERE error = 'no text';
                 PRAGMA user_version = 1;
                 COMMIT;",
            )?;
        }
        // Redirect targets past the depth limit used to be lost: read the
        // redirecting addresses again, once.
        if version < 2 {
            db.execute_batch(
                "BEGIN IMMEDIATE;
                 UPDATE urls SET fetched_at = NULL, next_fetch = 0, error = NULL
                   WHERE error = 'redirect';
                 PRAGMA user_version = 2;
                 COMMIT;",
            )?;
        }
        // Revisit old redirect and empty-static-page outcomes once so the
        // improved redirect and JavaScript-shell classifiers can re-evaluate them.
        if version < 3 {
            db.execute_batch(
                "BEGIN IMMEDIATE;
                 UPDATE urls SET fetched_at = NULL, next_fetch = 0, error = NULL
                   WHERE error IN ('redirect', 'no text or description');
                 PRAGMA user_version = 3;
                 COMMIT;",
            )?;
        }
        // A queue counter nothing reads any more, and two indexes no query
        // needs. All are derived from `urls`, so no data is lost; SQLite reuses
        // the freed space.
        if version < 4 {
            db.execute_batch(
                "BEGIN IMMEDIATE;
                 DROP TRIGGER IF EXISTS urls_frontier_insert;
                 DROP TRIGGER IF EXISTS urls_frontier_update;
                 DROP TABLE IF EXISTS frontier_state;
                 DROP INDEX IF EXISTS urls_due;
                 DROP INDEX IF EXISTS urls_host_due;
                 PRAGMA user_version = 4;
                 COMMIT;",
            )?;
        }
        // Text read while class names were matched by substring (from
        // 2026-12-17 19:38:46 UTC) may be missing its main content: make those
        // pages due again. What is stored stays until the new read replaces it.
        if version < 5 {
            db.execute_batch(
                "BEGIN IMMEDIATE;
                 UPDATE urls SET next_fetch = 0 WHERE fetched_at >= 1797536326;
                 PRAGMA user_version = 5;
                 COMMIT;",
            )?;
        }
        // Persist discovery status independently of fetch count. Legacy
        // seeded hosts remain established; legacy unseeded candidates enter
        // the first-look trial queue once, without rewriting URL data.
        if version < 6 {
            let discovery_state: i64 = db.query_row(
                "SELECT COUNT(*) FROM pragma_table_info('hosts') WHERE name = 'discovery_state'",
                [],
                |r| r.get(0),
            )?;
            let trial_requests: i64 = db.query_row(
                "SELECT COUNT(*) FROM pragma_table_info('hosts') WHERE name = 'trial_requests'",
                [],
                |r| r.get(0),
            )?;
            db.execute_batch("BEGIN IMMEDIATE;")?;
            if discovery_state == 0 {
                db.execute_batch(
                    "ALTER TABLE hosts ADD COLUMN discovery_state INTEGER NOT NULL DEFAULT 0;",
                )?;
            }
            if trial_requests == 0 {
                db.execute_batch(
                    "ALTER TABLE hosts ADD COLUMN trial_requests INTEGER NOT NULL DEFAULT 0;",
                )?;
            }
            db.execute_batch(
                "UPDATE hosts AS h
                 SET discovery_state = CASE
                       WHEN h.seed = 0 AND EXISTS (
                         SELECT 1 FROM hosts AS twin
                         WHERE twin.host = CASE
                           WHEN h.host LIKE 'www.%' THEN substr(h.host, 5)
                           ELSE 'www.' || h.host
                         END AND twin.seed = 1
                       ) THEN 0
                       WHEN h.seed = 0 THEN 1
                       ELSE 0
                     END,
                     trial_requests = 0;
                 PRAGMA user_version = 6;
                 COMMIT;",
            )?;
        }
        Ok(Self {
            db,
            data_dir: dir.to_path_buf(),
            queued: RefCell::default(),
        })
    }

    /// Process one bounded, restart-safe batch of the legacy news classification.
    /// Returns true once the snapshot has been fully processed.
    pub fn backfill_news_batch(dir: &Path, limit: usize) -> Result<bool> {
        let mut db = Connection::open(dir.join("paida.db"))?;
        db.busy_timeout(std::time::Duration::from_secs(2))?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (cursor, max_rowid, complete): (i64, i64, i64) = tx.query_row(
            "SELECT cursor_rowid, max_rowid, complete FROM news_backfill WHERE id = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        if complete != 0 {
            return Ok(true);
        }

        let last_rowid: Option<i64> = tx.query_row(
            "SELECT MAX(rowid) FROM (
                 SELECT rowid FROM urls
                  WHERE rowid > ?1 AND rowid <= ?2
                  ORDER BY rowid LIMIT ?3
             )",
            params![cursor, max_rowid, limit.clamp(1, 10_000) as i64],
            |r| r.get(0),
        )?;
        let Some(last_rowid) = last_rowid else {
            tx.execute("UPDATE news_backfill SET complete = 1 WHERE id = 1", [])?;
            tx.commit()?;
            return Ok(true);
        };

        // One set-based update per bounded rowid window. The transaction is
        // short; both the classification and checkpoint commit together.
        tx.execute(
            "UPDATE urls SET news = 1
              WHERE rowid > ?1 AND rowid <= ?2
                AND published IS NOT NULL AND (
                  lower(url) LIKE '%/news/%' OR lower(url) LIKE '%/akhbar/%'
                  OR lower(url) LIKE '%/khabar/%' OR lower(url) LIKE '%/press/%'
                  OR lower(url) LIKE '%/politics/%' OR lower(url) LIKE '%/sports/%'
                  OR lower(url) LIKE '%/economy/%' OR lower(url) LIKE '%/society/%'
                  OR lower(url) LIKE '%/world/%' OR lower(url) LIKE '%/technology/%'
                  OR title LIKE '%خبر%' OR title LIKE '%اخبار%' OR title LIKE '%گزارش%'
                )",
            params![cursor, last_rowid],
        )?;
        tx.execute(
            "UPDATE news_backfill SET cursor_rowid = ?1 WHERE id = 1",
            [last_rowid],
        )?;
        tx.commit()?;
        Ok(false)
    }

    /// Directory containing paida.db and the Tantivy index.
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// Opens the initialized crawl database for search-only reads.
    /// This skips schema creation and migrations on every search request.
    pub fn open_search(dir: &Path) -> Result<Self> {
        let db = Connection::open(dir.join("paida.db"))?;
        db.busy_timeout(std::time::Duration::from_secs(5))?;
        // Search opens short-lived read-only connections. A larger per-connection
        // page cache and SQLite mmap reduce repeated random reads without changing
        // query semantics or ranking. The mmap is shared by the OS page cache.
        db.execute_batch(
            "PRAGMA query_only=ON; PRAGMA cache_size=-8192; PRAGMA mmap_size=536870912;",
        )?;
        Ok(Self {
            db,
            data_dir: dir.to_path_buf(),
            queued: RefCell::default(),
        })
    }

    /// Hosts from the seed file are never dropped for their language.
    pub fn trust_host(&self, host: &str) -> Result<()> {
        for name in twins(host) {
            self.db.execute(
                "INSERT OR IGNORE INTO trusted_hosts(host) VALUES(?1)",
                [&name],
            )?;
            self.db
                .execute("DELETE FROM foreign_hosts WHERE host = ?1", [&name])?;
        }
        invalidate_inbound_site_cache(site_of(host));
        Ok(())
    }

    pub fn is_trusted(&self, host: &str) -> Result<bool> {
        let mut q = self
            .db
            .prepare_cached("SELECT 1 FROM trusted_hosts WHERE host = ?1")?;
        Ok(q.exists([host])?)
    }

    pub fn is_foreign(&self, host: &str) -> Result<bool> {
        let mut q = self
            .db
            .prepare_cached("SELECT 1 FROM foreign_hosts WHERE host = ?1")?;
        Ok(q.exists([host])?)
    }

    /// Stops crawling a site that is not in Persian. Its stored pages stay.
    pub fn reject_host(&self, host: &str) -> Result<()> {
        for name in twins(host) {
            self.db.execute(
                "INSERT OR IGNORE INTO foreign_hosts(host) VALUES(?1)",
                [&name],
            )?;
            self.db
                .execute("UPDATE hosts SET seed = 0 WHERE host = ?1", [&name])?;
        }
        Ok(())
    }

    /// A few stored pages of a host.
    pub fn sample_pages(&self, host: &str, limit: usize) -> Result<Vec<String>> {
        let mut q = self.db.prepare_cached(
            "SELECT url FROM urls WHERE host = ?1 AND text_z IS NOT NULL LIMIT ?2",
        )?;
        let rows = q.query_map(params![host, limit as i64], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Explicit seeds are established sites, not discovery trials.
    pub fn add_seed(&self, host: &str, url: &str) -> Result<()> {
        let [bare, www] = twins(host);
        self.db.execute(
            "INSERT INTO hosts(host, seed, discovery_state, trial_requests)
             VALUES(?1, 1, 0, 0)
             ON CONFLICT(host) DO UPDATE SET
               seed = 1, discovery_state = 0, trial_requests = 0",
            [host],
        )?;
        self.db.execute(
            "UPDATE hosts SET discovery_state = 0, trial_requests = 0
             WHERE host IN (?1, ?2)",
            params![&bare, &www],
        )?;
        self.enqueue(url, host, 0)
    }

    /// A host found through links, a sitemap, or a redirect enters the trial
    /// queue. An already seeded site keeps its existing classification.
    pub fn add_discovered_seed(&self, host: &str, url: &str) -> Result<()> {
        let [bare, www] = twins(host);
        let state: i64 = self.db.query_row(
            "SELECT COALESCE(MAX(discovery_state), 1)
             FROM hosts WHERE host IN (?1, ?2)",
            params![&bare, &www],
            |r| r.get(0),
        )?;
        self.db.execute(
            "INSERT INTO hosts(host, seed, discovery_state, trial_requests)
             VALUES(?1, 1, ?2, 0)
             ON CONFLICT(host) DO UPDATE SET
               seed = 1,
               discovery_state = MAX(hosts.discovery_state, excluded.discovery_state)",
            params![host, state],
        )?;
        self.enqueue(url, host, 0)
    }

    pub fn enqueue(&self, url: &str, host: &str, depth: u32) -> Result<()> {
        let exists: bool = self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM urls WHERE url = ?1)",
            [url],
            |r| r.get(0),
        )?;
        if exists {
            return Ok(());
        }
        let mut insert = self
            .db
            .prepare_cached("INSERT OR IGNORE INTO urls(url, host, depth) VALUES(?1, ?2, ?3)")?;
        if insert.execute(params![url, host, depth])? > 0 {
            self.queued.borrow_mut().insert(host.to_string());
        }
        Ok(())
    }

    pub fn take_queued(&self) -> HashSet<String> {
        self.queued.take()
    }

    /// Due URLs of one site (with and without `www.`), as (url, depth).
    pub fn due_site(&self, site: &str, limit: usize) -> Result<Vec<(String, u32)>> {
        let now = now();
        let mut rows = Vec::new();
        for host in twins(site) {
            if !self.is_seed(&host)? {
                continue;
            }
            let found = self.due_for_host(&host, now, limit, None)?;
            rows.extend(found.into_iter().enumerate());
        }
        rows.sort_by_key(|(n, (_, depth, _))| (*n, *depth));
        rows.truncate(limit);
        Ok(rows
            .into_iter()
            .map(|(_, (url, depth, _))| (url, depth))
            .collect())
    }

    /// Due URLs with an explicit revisit quota. The boolean marks URLs selected
    /// from the revisit queue, allowing actual request ratios to be measured.
    pub fn due_site_balanced(
        &self,
        site: &str,
        limit: usize,
        revisit_limit: usize,
    ) -> Result<Vec<(String, u32, bool)>> {
        let now = now();
        let mut rows = Vec::new();
        let mut revisit_left = revisit_limit;
        for host in twins(site) {
            if !self.is_seed(&host)? {
                continue;
            }
            let found = self.due_for_host(&host, now, limit, Some(revisit_left))?;
            let used = found.iter().filter(|(_, _, revisit)| *revisit).count();
            revisit_left = revisit_left.saturating_sub(used);
            rows.extend(found.into_iter().enumerate());
        }
        rows.sort_by_key(|(n, (_, depth, _))| (*n, *depth));
        rows.truncate(limit);
        Ok(rows
            .into_iter()
            .map(|(_, (url, depth, revisit))| (url, depth, revisit))
            .collect())
    }

    /// The first URL queued for a host, normally its seed.
    pub fn root_url(&self, host: &str) -> Result<Option<String>> {
        Ok(self
            .db
            .query_row(
                "SELECT url FROM urls WHERE host = ?1 ORDER BY depth, rowid LIMIT 1",
                [host],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Hosts found through links are recorded as discovery candidates.
    pub fn discover_host(&self, host: &str) -> Result<()> {
        let [bare, www] = twins(host);
        let state: i64 = self.db.query_row(
            "SELECT COALESCE(MAX(discovery_state), 1)
             FROM hosts WHERE host IN (?1, ?2)",
            params![&bare, &www],
            |r| r.get(0),
        )?;
        self.db.execute(
            "INSERT INTO hosts(host, discovery_state) VALUES(?1, ?2)
             ON CONFLICT(host) DO UPDATE SET
               discovery_state = MAX(hosts.discovery_state, excluded.discovery_state)",
            params![host, state],
        )?;
        Ok(())
    }

    pub fn is_seed(&self, host: &str) -> Result<bool> {
        Ok(self
            .db
            .query_row("SELECT seed FROM hosts WHERE host = ?1", [host], |r| {
                r.get(0)
            })
            .optional()?
            .unwrap_or(false))
    }

    /// Whether a host is still in its explicit first-look discovery state.
    pub fn is_trial_domain(&self, site: &str) -> Result<bool> {
        let [bare, www] = twins(site);
        Ok(self.db.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM hosts
                WHERE host IN (?1, ?2) AND discovery_state = 1
             )",
            params![&bare, &www],
            |r| r.get(0),
        )?)
    }

    /// Count only requests that actually started in the HTTP worker.
    pub fn record_trial_attempt(
        &self,
        site: &str,
        attempted: usize,
        trial_limit: usize,
    ) -> Result<()> {
        if attempted == 0 {
            return Ok(());
        }
        let [bare, www] = twins(site);
        self.db.execute(
            "UPDATE hosts
             SET trial_requests = MIN(?3, trial_requests + ?4),
                 discovery_state = CASE
                   WHEN MIN(?3, trial_requests + ?4) >= ?3 THEN 2
                   ELSE discovery_state
                 END
             WHERE host IN (?1, ?2) AND discovery_state = 1",
            params![&bare, &www, trial_limit as i64, attempted as i64],
        )?;
        Ok(())
    }

    /// Records that the site `source` links to `target`.
    pub fn link_hosts(&self, target: &str, source: &str) -> Result<()> {
        self.db.execute(
            "INSERT INTO host_links(target, source, last_seen) VALUES(?1, ?2, ?3)\n             ON CONFLICT(target,source) DO UPDATE SET last_seen=excluded.last_seen",
            params![target, source, now()],
        )?;
        invalidate_inbound_site_cache(site_of(target));
        Ok(())
    }

    /// Unseeded hosts with the number of sites linking to each, most linked first.
    pub fn candidates(&self) -> Result<Vec<(String, i64)>> {
        let mut q = self.db.prepare(
            "SELECT h.host, COUNT(DISTINCT CASE
                       WHEN th.host IS NOT NULL OR (sr.host IS NOT NULL AND sr.spam < ?2)
                       THEN l.source END) AS n
             FROM hosts h
             LEFT JOIN host_links l ON l.target = h.host AND l.last_seen >= ?1
             LEFT JOIN trusted_hosts th ON th.host = l.source
             LEFT JOIN site_ratings sr ON sr.host = l.source
             WHERE h.seed = 0 AND h.host NOT IN (SELECT host FROM foreign_hosts)
             GROUP BY h.host ORDER BY n DESC, h.rowid",
        )?;
        let rows = q.query_map(params![now() - LINK_ACTIVE_SECS, spam::SITE_SPAM], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn discovered_hosts(&self) -> Result<Vec<String>> {
        Ok(self.candidates()?.into_iter().map(|(h, _)| h).collect())
    }

    /// Due URLs of one host. Stored and failed pages keep a share of the
    /// places, or a long queue of new links would mean nothing is ever read
    /// again. Pages that were dropped only fill what is left over.
    fn due_for_host(
        &self,
        host: &str,
        now: i64,
        limit: usize,
        revisit_limit: Option<usize>,
    ) -> Result<Vec<(String, u32, bool)>> {
        let row =
            |r: &rusqlite::Row| -> rusqlite::Result<(String, u32)> { Ok((r.get(0)?, r.get(1)?)) };
        let mut revisit_query = self.db.prepare_cached(
            "SELECT url, depth FROM urls INDEXED BY urls_revisit
             WHERE host = ?1 AND (depth > 0) = ?2 AND next_fetch <= ?3
               AND (hash IS NOT NULL OR failures > 0)
             ORDER BY next_fetch LIMIT ?4",
        )?;
        let mut revisits = Vec::new();
        // Home pages first.
        for deeper in [false, true] {
            let left = (limit - revisits.len()) as i64;
            for found in revisit_query.query_map(params![host, deeper, now, left], row)? {
                revisits.push(found?);
            }
        }
        let mut new_query = self.db.prepare_cached(
            "SELECT url, depth FROM urls INDEXED BY urls_new
             WHERE host = ?1 AND next_fetch <= ?2 AND fetched_at IS NULL AND failures = 0
             ORDER BY next_fetch, depth, rowid LIMIT ?3",
        )?;
        let mut new = new_query
            .query_map(params![host, now, limit as i64], row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        let share = revisit_limit
            .unwrap_or_else(|| (limit * REVISIT_IN_TEN / 10).max(1))
            .min(revisits.len());
        let spare = revisits.split_off(share);
        // A due home page leads. Otherwise a new URL does, so a slow site,
        // which gets one request a turn, still grows.
        let lead = usize::from(revisits.first().is_none_or(|r| r.1 > 0)).min(new.len());
        let rest = new.split_off(lead);
        let mut out: Vec<(String, u32, bool)> = new
            .into_iter()
            .map(|(url, depth)| (url, depth, false))
            .collect();
        out.extend(revisits.into_iter().map(|(url, depth)| (url, depth, true)));
        out.extend(
            rest.into_iter()
                .take(limit.saturating_sub(out.len()))
                .map(|(url, depth)| (url, depth, false)),
        );
        out.extend(
            spare
                .into_iter()
                .take(limit.saturating_sub(out.len()))
                .map(|(url, depth)| (url, depth, true)),
        );
        out.truncate(limit);
        if out.len() < limit {
            let mut dropped = self.db.prepare_cached(
                "SELECT url, depth FROM urls INDEXED BY urls_dropped
                 WHERE host = ?1 AND next_fetch <= ?2
                   AND fetched_at IS NOT NULL AND hash IS NULL AND failures = 0
                 ORDER BY next_fetch LIMIT ?3",
            )?;
            let left = (limit - out.len()) as i64;
            for found in dropped.query_map(params![host, now, left], row)? {
                let (url, depth) = found?;
                out.push((url, depth, true));
            }
        }
        Ok(out)
    }

    /// Due URLs as (url, host, depth), at most `per_host` for each host. Reads
    /// only a few rows per host, however long the queue is.
    pub fn due(&self, per_host: usize, limit: usize) -> Result<Vec<(String, String, u32)>> {
        let now = now();
        let mut hosts = self
            .db
            .prepare_cached("SELECT host FROM hosts WHERE seed = 1")?;
        let mut rows = Vec::new();
        for host in hosts.query_map([], |r| r.get::<_, String>(0))? {
            let host = host?;
            let found = self.due_for_host(&host, now, per_host, None)?;
            for (n, (url, depth, _)) in found.into_iter().enumerate() {
                rows.push((n, depth, url, host.clone()));
            }
        }
        // Every host's first URL comes before any host's second.
        rows.sort_by_key(|r| (r.0, r.1));
        rows.truncate(limit);
        Ok(rows
            .into_iter()
            .map(|(_, depth, url, host)| (url, host, depth))
            .collect())
    }

    /// Each site's saved position in the crawl line.
    pub fn turns(&self) -> Result<HashMap<String, i64>> {
        let mut q = self.db.prepare("SELECT site, turn FROM turns")?;
        let rows = q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn save_turn(&self, site: &str, turn: i64) -> Result<()> {
        let mut q = self
            .db
            .prepare_cached("INSERT OR REPLACE INTO turns(site, turn) VALUES(?1, ?2)")?;
        q.execute(params![site, turn])?;
        Ok(())
    }

    /// What decides a site's share of the crawl (with and without `www.`).
    pub fn site_stats(&self, site: &str) -> Result<SiteStats> {
        let mut stats = SiteStats {
            inbound: self.inbound_sites(site)?,
            ..SiteStats::default()
        };
        let mut counts = self.db.prepare_cached(
            "SELECT COUNT(*), COUNT(hash) FROM urls INDEXED BY urls_fetched
             WHERE host = ?1 AND fetched_at IS NOT NULL",
        )?;
        // A sample is enough, and the queue of a host can be very long.
        let mut unread = self.db.prepare_cached(
            "SELECT COUNT(*), COALESCE(SUM(instr(url, '?') > 0), 0) FROM (
               SELECT url FROM urls INDEXED BY urls_new
               WHERE host = ?1 AND fetched_at IS NULL AND failures = 0 LIMIT 200)",
        )?;
        let (mut sampled, mut with_query) = (0_i64, 0_i64);
        for host in twins(site) {
            let (fetched, stored): (i64, i64) =
                counts.query_row([&host], |r| Ok((r.get(0)?, r.get(1)?)))?;
            stats.fetched += fetched;
            stats.stored += stored;
            let (n, q): (i64, i64) = unread.query_row([&host], |r| Ok((r.get(0)?, r.get(1)?)))?;
            sampled += n;
            with_query += q;
            stats.trusted |= self.is_trusted(&host)?;
        }
        if sampled > 0 {
            stats.query_share = with_query as f64 / sampled as f64;
        }
        Ok(stats)
    }

    /// Redirects followed to reach `url`.
    pub fn redirect_hops(&self, url: &str) -> Result<u32> {
        let mut q = self
            .db
            .prepare_cached("SELECT hops FROM redirect_hops WHERE url = ?1")?;
        Ok(q.query_row([url], |r| r.get(0)).optional()?.unwrap_or(0))
    }

    pub fn set_redirect_hops(&self, url: &str, hops: u32) -> Result<()> {
        let mut q = self
            .db
            .prepare_cached("INSERT OR REPLACE INTO redirect_hops(url, hops) VALUES(?1, ?2)")?;
        q.execute(params![url, hops])?;
        Ok(())
    }

    pub fn clear_redirect_hops(&self, url: &str) -> Result<()> {
        let mut q = self
            .db
            .prepare_cached("DELETE FROM redirect_hops WHERE url = ?1")?;
        q.execute([url])?;
        Ok(())
    }

    /// Stored pages without a title.
    pub fn untitled_pages(&self) -> Result<Vec<String>> {
        let mut q = self
            .db
            .prepare("SELECT url FROM urls WHERE title = '' AND text_z IS NOT NULL")?;
        let rows = q.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Groups many writes into one transaction.
    pub fn begin(&self) -> Result<()> {
        self.db.execute_batch("BEGIN IMMEDIATE")?;
        Ok(())
    }

    pub fn commit(&self) -> Result<()> {
        self.db.execute_batch("COMMIT")?;
        Ok(())
    }

    /// Leaves a host alone for `secs` seconds.
    pub fn postpone_host(&self, host: &str, secs: i64) -> Result<()> {
        self.db.execute(
            "UPDATE urls SET next_fetch = MAX(next_fetch, ?2) WHERE host = ?1",
            params![host, now() + secs],
        )?;
        Ok(())
    }

    /// Leaves a site (with and without `www.`) alone for `secs` seconds.
    pub fn postpone_site(&self, site: &str, secs: i64) -> Result<()> {
        for host in twins(site) {
            self.postpone_host(&host, secs)?;
        }
        Ok(())
    }

    /// Keeps the robots.txt of an origin (scheme + host + port); empty when
    /// everything is allowed.
    pub fn save_robots(&self, origin: &str, body: &[u8]) -> Result<()> {
        let Some(host) = url::Url::parse(origin)
            .ok()
            .and_then(|u| u.host_str().map(str::to_string))
        else {
            return Ok(());
        };
        let body = body[..body.len().min(ROBOTS_MAX_BYTES)].to_vec();
        let mut q = self.db.prepare_cached(
            "INSERT OR REPLACE INTO robots(origin, host, body, fetched_at)
             VALUES(?1, ?2, ?3, ?4)",
        )?;
        q.execute(params![origin, host, body, now()])?;
        Ok(())
    }

    /// Saved robots.txt files of a site, fetched after `since`.
    pub fn robots(&self, site: &str, since: i64) -> Result<Vec<(String, Vec<u8>)>> {
        let [bare, www] = twins(site);
        let mut q = self.db.prepare_cached(
            "SELECT origin, body FROM robots WHERE host IN (?1, ?2) AND fetched_at > ?3",
        )?;
        let rows = q.query_map(params![bare, www, since], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn mark_news(&self, url: &str, is_news: bool) -> Result<()> {
        if is_news {
            self.db
                .execute("UPDATE urls SET news=1 WHERE url=?1", [url])?;
        }
        Ok(())
    }
    pub fn is_news_url(&self, url: &str) -> Result<bool> {
        let mut q = self
            .db
            .prepare_cached("SELECT news FROM urls WHERE url=?1")?;
        Ok(q.query_row([url], |r| r.get::<_, i64>(0))
            .optional()?
            .unwrap_or(0)
            != 0)
    }
    /// Fetches news flags/publication dates for a result batch in bounded SQL chunks.
    pub fn news_metadata(&self, urls: &[String]) -> Result<HashMap<String, Option<i64>>> {
        let mut result = HashMap::new();
        for chunk in urls.chunks(500) {
            if chunk.is_empty() {
                continue;
            }
            let marks = vec!["?"; chunk.len()].join(",");
            let sql = format!("SELECT url,published FROM urls WHERE news=1 AND url IN ({marks})");
            let mut statement = self.db.prepare(&sql)?;
            let rows = statement.query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, Option<i64>>(1)?))
            })?;
            for row in rows {
                let (url, published) = row?;
                result.insert(url, published);
            }
        }
        Ok(result)
    }

    pub fn news_published(&self, url: &str) -> Result<Option<i64>> {
        let mut q = self
            .db
            .prepare_cached("SELECT published FROM urls WHERE url=?1 AND news=1")?;
        Ok(q.query_row([url], |r| r.get(0)).optional()?.flatten())
    }

    /// Fetch news flags and publication dates for a ranked candidate batch.
    pub fn news_pages(&self, urls: &[String]) -> Result<HashMap<String, Option<i64>>> {
        let mut result = HashMap::new();
        for chunk in urls.chunks(500) {
            if chunk.is_empty() {
                continue;
            }
            let marks = vec!["?"; chunk.len()].join(",");
            let sql = format!("SELECT url,published FROM urls WHERE news=1 AND url IN ({marks})");
            let mut stmt = self.db.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(chunk.iter()), |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Option<i64>>(1)?))
            })?;
            for row in rows {
                let (url, published) = row?;
                result.insert(url, published);
            }
        }
        Ok(result)
    }

    /// Saves a page. A copy of an already stored page is dropped.
    pub fn save_page(&self, doc: &Doc, status: u16) -> Result<()> {
        self.save(doc, status, false)
    }

    /// Saves a page that names itself as the original: its copies are dropped.
    pub fn save_canonical(&self, doc: &Doc, status: u16) -> Result<()> {
        self.save(doc, status, true)
    }

    fn save(&self, doc: &Doc, status: u16, canonical: bool) -> Result<()> {
        // Without text, the description is what tells pages apart.
        let body = if doc.text.is_empty() {
            &doc.description
        } else {
            &doc.text
        };
        let hash: String = Sha256::digest(format!("{}\n{body}", doc.title))
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let copies: Vec<String> = {
            let mut q = self.db.prepare_cached(
                "SELECT url FROM urls WHERE hash = ?1 AND url <> ?2 AND text_z IS NOT NULL",
            )?;
            let rows = q.query_map(params![hash, doc.url], |r| r.get(0))?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        if !canonical && !copies.is_empty() {
            return self.remove(&doc.url, status, "duplicate content");
        }
        for copy in copies {
            self.remove(&copy, status, "duplicate content")?;
        }
        let text_z = zstd::encode_all(doc.text.as_bytes(), 9)?;
        let host = host_of(&doc.url);
        let input = spam::Input {
            host: &host,
            title: &doc.title,
            description: &doc.description,
            text: &doc.text,
            published: doc.published.is_some(),
            links: doc.outbound_links,
            ext_links: doc.ext_links,
        };
        let rated = Rated::new(&input);
        self.db.execute(
            "UPDATE urls SET fetched_at = ?2,
               next_fetch = CASE WHEN depth = 0 THEN ?10 ELSE ?3 END, status = ?4, failures = 0,
               error = NULL, title = ?5, description = ?6, text_z = ?7,
               dirty = CASE WHEN hash IS ?8 AND description IS ?6 THEN dirty ELSE 1 END,
               hash = ?8, published = ?9, outbound_links = ?11, text_chars = ?12, spam = ?13,
               quality = ?14, ext_links = ?15, score_v = ?16, signals = ?17, simhash = ?18,
               sig_v = ?19
             WHERE url = ?1",
            params![
                doc.url,
                now(),
                now() + REFRESH_SECS,
                status,
                doc.title,
                doc.description,
                text_z,
                hash,
                doc.published,
                now() + HOME_REFRESH_SECS,
                doc.outbound_links as i64,
                doc.text_chars as i64,
                rated.spam,
                rated.quality,
                doc.ext_links.map(|n| n as i64),
                spam::VERSION,
                rated.signals,
                rated.simhash,
                spam::SIGNALS_VERSION
            ],
        )?;
        Ok(())
    }

    /// Gone, noindex, redirected or duplicate: drop the content and unindex it.
    pub fn remove(&self, url: &str, status: u16, reason: &str) -> Result<()> {
        self.db.execute(
            "UPDATE urls SET fetched_at = ?2, next_fetch = ?3, status = ?4, error = ?5,
               failures = 0, dirty = CASE WHEN hash IS NULL THEN dirty ELSE 1 END,
               title = NULL, description = NULL, text_z = NULL, hash = NULL,
               published = NULL, spam = NULL
             WHERE url = ?1",
            params![url, now(), now() + REFRESH_SECS, status, reason],
        )?;
        Ok(())
    }

    /// Temporary failure: keep the old content and back off exponentially.
    pub fn fail(&self, url: &str, error: &str) -> Result<()> {
        self.db.execute(
            "UPDATE urls SET error = ?2, failures = failures + 1,
               next_fetch = ?3 + 3600 * (1 << MIN(failures, 8))
             WHERE url = ?1",
            params![url, error, now()],
        )?;
        // A page the server keeps refusing leaves the index. Network errors do
        // not count: during a blackout the old copy is what we have.
        self.db.execute(
            "UPDATE urls SET dirty = 1, title = NULL, description = NULL, text_z = NULL,
               hash = NULL
             WHERE url = ?1 AND failures >= ?2 AND error LIKE 'HTTP %' AND hash IS NOT NULL",
            params![url, DROP_AFTER],
        )?;
        Ok(())
    }

    fn doc_from_row(r: &rusqlite::Row) -> rusqlite::Result<(String, Option<Doc>)> {
        let url: String = r.get(0)?;
        let Some(blob) = r.get::<_, Option<Vec<u8>>>(3)? else {
            return Ok((url, None));
        };
        let text = zstd::decode_all(blob.as_slice()).map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(3, rusqlite::types::Type::Blob, Box::new(e))
        })?;
        let doc = Doc {
            url: url.clone(),
            title: r.get(1)?,
            description: r.get(2)?,
            text: String::from_utf8_lossy(&text).into_owned(),
            published: r.get(4)?,
            outbound_links: r.get::<_, i64>(5)?.max(0) as usize,
            ext_links: None,
            text_chars: r.get::<_, i64>(6)?.max(0) as usize,
        };
        Ok((url, Some(doc)))
    }

    /// Changed rows; `None` means the URL must leave the index. Includes
    /// durable tombstones for rows physically removed from SQLite.
    pub fn dirty(&self, limit: usize) -> Result<Vec<(String, Option<Doc>)>> {
        let mut q = self.db.prepare(
            "SELECT url, title, description, text_z, published, outbound_links, text_chars
               FROM urls WHERE dirty = 1
             UNION ALL
             SELECT t.url, u.title, u.description, u.text_z, u.published,
                    COALESCE(u.outbound_links, 0), COALESCE(u.text_chars, 0)
               FROM index_tombstones t
               LEFT JOIN urls u ON u.url = t.url
              WHERE u.dirty IS NOT 1
             LIMIT ?1",
        )?;
        let rows = q.query_map([limit as i64], Self::doc_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Queues a URL for Tantivy replacement or deletion. Call before applying
    /// a logical Delta mutation to urls/anchors; the durable queue is consumed
    /// only after Tantivy's delete/add commit succeeds.
    pub fn record_index_tombstone(&self, url: &str) -> Result<()> {
        self.db.execute(
            "INSERT INTO index_tombstones(url, created_at) VALUES(?1, ?2)
             ON CONFLICT(url) DO UPDATE SET created_at = excluded.created_at",
            params![url, now()],
        )?;
        Ok(())
    }

    pub fn mark_clean(&self, urls: &[String]) -> Result<()> {
        let tx = self.db.unchecked_transaction()?;
        for url in urls {
            tx.execute("UPDATE urls SET dirty = 0 WHERE url = ?1", [url])?;
            tx.execute("DELETE FROM index_tombstones WHERE url = ?1", [url])?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn mark_all_dirty(&self) -> Result<()> {
        self.db
            .execute("UPDATE urls SET dirty = 1 WHERE text_z IS NOT NULL", [])?;
        Ok(())
    }

    /// Starts a rebuild once per normalizer version, or resumes its dirty rows.
    pub fn begin_reindex(&self, version: &str) -> Result<bool> {
        let tx = self.db.unchecked_transaction()?;
        let state: Option<(Option<String>, Option<String>)> = tx
            .query_row(
                "SELECT target_version, completed_version FROM index_rebuild WHERE id = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;

        // Skip only when this exact version is fully completed and no
        // different version is currently in progress. A stale completed
        // version must not suppress a rebuild after switching versions.
        if state.as_ref().is_some_and(|(target, completed)| {
            target.is_none() && completed.as_deref() == Some(version)
        }) {
            tx.commit()?;
            return Ok(false);
        }

        let active = state.as_ref().and_then(|(target, _)| target.as_deref());
        if active != Some(version) {
            tx.execute("UPDATE urls SET dirty = 1 WHERE text_z IS NOT NULL", [])?;
            tx.execute(
                "INSERT INTO index_rebuild(id, target_version, completed_version)
                 VALUES(1, ?1, NULL)
                 ON CONFLICT(id) DO UPDATE SET target_version = excluded.target_version",
                [version],
            )?;
        }
        tx.commit()?;
        Ok(true)
    }

    /// Marks a rebuild complete only after every dirty row has been indexed.
    pub fn finish_reindex(&self, version: &str) -> Result<bool> {
        let tx = self.db.unchecked_transaction()?;
        let active: Option<String> = tx
            .query_row(
                "SELECT target_version FROM index_rebuild WHERE id = 1",
                [],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        if active.as_deref() != Some(version) {
            tx.commit()?;
            return Ok(false);
        }
        let dirty: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM urls WHERE dirty = 1)",
            [],
            |r| r.get(0),
        )?;
        if dirty {
            tx.commit()?;
            return Ok(false);
        }
        tx.execute(
            "UPDATE index_rebuild
             SET target_version = NULL, completed_version = ?1
             WHERE id = 1 AND target_version = ?1",
            [version],
        )?;
        tx.commit()?;
        Ok(true)
    }

    /// The title of a stored page, without unpacking its text.
    pub fn title(&self, url: &str) -> Result<Option<String>> {
        let mut q = self
            .db
            .prepare_cached("SELECT title FROM urls WHERE url = ?1 AND text_z IS NOT NULL")?;
        Ok(q.query_row([url], |r| r.get(0)).optional()?)
    }

    /// Loads ranking signals for all candidates with two indexed reads instead
    /// of issuing several SQLite queries for every result.
    pub fn search_rank_signals(
        &self,
        candidates: &[(String, String)],
        about_subject: bool,
    ) -> Result<HashMap<String, SearchRankSignals>> {
        if candidates.is_empty() {
            return Ok(HashMap::new());
        }

        let mut urls = Vec::with_capacity(candidates.len());
        let mut unique_urls = HashSet::new();
        for (url, _) in candidates {
            if unique_urls.insert(url.as_str()) {
                urls.push(url.as_str());
            }
        }
        let mut pages = Vec::with_capacity(urls.len());
        // Keep each SQLite IN clause below the engine's variable limit. News
        // search can rank tens of thousands of candidates before filtering.
        for chunk in urls.chunks(10_000) {
            let url_marks = vec!["?"; chunk.len()].join(",");
            let page_sql = format!(
                "SELECT u.url, COALESCE(u.title,''), u.published, u.spam,
                        COALESCE(u.quality,50), u.host, sr.spam, sr.quality,
                        EXISTS(SELECT 1 FROM trusted_hosts th WHERE th.host=u.host)
                 FROM urls u
                 LEFT JOIN site_ratings sr
                   ON sr.host=CASE WHEN u.host LIKE 'www.%' THEN substr(u.host,5) ELSE u.host END
                 WHERE u.text_z IS NOT NULL AND u.url IN ({url_marks})"
            );
            let mut page_stmt = self.db.prepare(&page_sql)?;
            let page_rows = page_stmt.query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<i64>>(2)?,
                    r.get::<_, Option<f64>>(3)?,
                    r.get::<_, f64>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, Option<f64>>(6)?,
                    r.get::<_, Option<f64>>(7)?,
                    r.get::<_, bool>(8)?,
                ))
            })?;
            pages.extend(page_rows.collect::<rusqlite::Result<Vec<_>>>()?);
        }

        if pages.is_empty() {
            return Ok(HashMap::new());
        }

        let mut sites = HashSet::new();
        for row in &pages {
            sites.insert(site_of(&row.5).to_string());
        }

        // Reuse recent inbound-site counts. A site's cache entry is invalidated
        // immediately when its links or trust/rating data are changed.
        let cache = INBOUND_SITE_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        let mut inbound_counts = HashMap::with_capacity(sites.len());
        let mut missing_sites = HashSet::new();
        {
            let mut cached = cache
                .lock()
                .map_err(|_| anyhow::anyhow!("inbound authority cache poisoned"))?;
            let instant = Instant::now();
            for site in &sites {
                match cached.get(site) {
                    Some((updated, count))
                        if instant.duration_since(*updated) < INBOUND_CACHE_TTL =>
                    {
                        inbound_counts.insert(site.clone(), *count);
                    }
                    _ => {
                        missing_sites.insert(site.clone());
                    }
                }
            }
            if cached.len() > 50_000 {
                cached
                    .retain(|_, (updated, _)| instant.duration_since(*updated) < INBOUND_CACHE_TTL);
            }
        }

        if !missing_sites.is_empty() {
            let mut targets = Vec::with_capacity(missing_sites.len() * 2);
            for site in &missing_sites {
                targets.push(site.clone());
                targets.push(format!("www.{site}"));
            }
            let mut inbound: HashMap<String, HashSet<String>> = HashMap::new();
            let active_since = now() - LINK_ACTIVE_SECS;
            for chunk in targets.chunks(10_000) {
                let target_marks = vec!["?"; chunk.len()].join(",");
                let inbound_sql = format!(
                    "SELECT DISTINCT target, source,
                            EXISTS(SELECT 1 FROM trusted_hosts th WHERE th.host=host_links.source),
                            EXISTS(SELECT 1 FROM site_ratings sr WHERE sr.host=host_links.source),
                            EXISTS(SELECT 1 FROM site_ratings sr WHERE sr.host=host_links.source AND sr.spam >= {})
                     FROM host_links WHERE last_seen >= {} AND target IN ({target_marks})",
                    spam::SITE_SPAM,
                    active_since
                );
                let mut inbound_stmt = self.db.prepare(&inbound_sql)?;
                let inbound_rows =
                    inbound_stmt.query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, bool>(2)?,
                            r.get::<_, bool>(3)?,
                            r.get::<_, bool>(4)?,
                        ))
                    })?;
                for row in inbound_rows {
                    let (target, source, trusted, rated, rated_spam) = row?;
                    if (trusted || (rated && !rated_spam)) && !spam::is_spam_host(&source) {
                        inbound
                            .entry(site_of(&target).to_string())
                            .or_default()
                            .insert(source);
                    }
                }
            }

            let instant = Instant::now();
            let mut cached = cache
                .lock()
                .map_err(|_| anyhow::anyhow!("inbound authority cache poisoned"))?;
            for site in missing_sites {
                let count = inbound.get(&site).map_or(0, |sources| sources.len() as i64);
                cached.insert(site.clone(), (instant, count));
                inbound_counts.insert(site, count);
            }
        }

        let mut result = HashMap::with_capacity(pages.len());
        for (
            url,
            title,
            published,
            page_spam,
            page_quality,
            host,
            site_spam,
            site_quality,
            trusted,
        ) in pages
        {
            let bad_host = spam::is_spam_host(&host);
            let (mut effective_page_spam, effective_page_quality) = match page_spam {
                Some(value) => (value, page_quality),
                None => (0.0, 50.0),
            };
            if bad_host && page_spam.is_none() {
                effective_page_spam = 95.0;
            }
            if about_subject && !bad_host {
                effective_page_spam = 0.0;
            }
            let mut effective_site_spam = site_spam.unwrap_or(0.0);
            if trusted {
                effective_site_spam = 0.0;
            }
            let factor = spam::rank_factor(
                effective_page_spam,
                effective_site_spam,
                effective_page_quality,
                site_quality.unwrap_or(50.0),
            );
            let inbound_sites = inbound_counts.get(site_of(&host)).copied().unwrap_or(0);
            result.insert(
                url,
                SearchRankSignals {
                    title,
                    published,
                    inbound_sites,
                    rank_factor: factor,
                },
            );
        }
        Ok(result)
    }

    /// Title and publication day of a stored page, for ranking.
    pub fn ranking_info(&self, url: &str) -> Result<Option<RankingInfo>> {
        let mut q = self.db.prepare_cached(
            "SELECT title, published, outbound_links, text_chars FROM urls
             WHERE url = ?1 AND text_z IS NOT NULL",
        )?;
        Ok(q.query_row([url], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get::<_, i64>(2)?.max(0) as usize,
                r.get::<_, i64>(3)?.max(0) as usize,
            ))
        })
        .optional()?)
    }

    /// Brings up to `limit` stored pages up to date with the signals and the
    /// formula. Returns how many were scored.
    pub fn scan_spam(&self, limit: usize) -> Result<usize> {
        let read = self.read_pages(limit)?;
        Ok(read + self.rescore(limit - read)?)
    }

    /// Counts pages and pages that still need the current spam formula/signals.
    pub fn spam_scan_status(&self) -> Result<(i64, i64)> {
        let mut q = self.db.prepare_cached(
            "SELECT COUNT(*),
                    SUM(CASE WHEN COALESCE(sig_v, 0) < ?1
                                  OR COALESCE(score_v, 0) < ?2
                             THEN 1 ELSE 0 END)
             FROM urls WHERE text_z IS NOT NULL",
        )?;
        Ok(
            q.query_row(params![spam::SIGNALS_VERSION, spam::VERSION], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, Option<i64>>(1)?.unwrap_or(0),
                ))
            })?,
        )
    }

    /// Reads the text of pages whose signals are missing or old.
    fn read_pages(&self, limit: usize) -> Result<usize> {
        type Row = (String, String, String, Vec<u8>, bool, i64, Option<i64>);
        let rows: Vec<Row> = {
            let mut q = self.db.prepare_cached(
                "SELECT url, COALESCE(title, ''), COALESCE(description, ''), text_z,
                        published IS NOT NULL, outbound_links, ext_links
                 FROM urls
                 WHERE text_z IS NOT NULL AND COALESCE(sig_v, 0) < ?2 LIMIT ?1",
            )?;
            let rows = q.query_map(params![limit as i64, spam::SIGNALS_VERSION], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                ))
            })?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        if rows.is_empty() {
            return Ok(0);
        }
        // Unpacking and normalising is the slow part: use every core.
        let workers = std::thread::available_parallelism().map_or(1, |n| n.get());
        let size = rows.len().div_ceil(workers);
        let rated: Vec<(&str, Rated)> = std::thread::scope(|scope| {
            let tasks: Vec<_> = rows
                .chunks(size)
                .map(|chunk| {
                    scope.spawn(move || {
                        chunk
                            .iter()
                            .map(|(url, title, description, text_z, published, links, ext)| {
                                // A damaged text is judged by its title.
                                let text = zstd::decode_all(text_z.as_slice()).unwrap_or_default();
                                let text = String::from_utf8_lossy(&text);
                                let host = host_of(url);
                                let input = spam::Input {
                                    host: &host,
                                    title,
                                    description,
                                    text: &text,
                                    published: *published,
                                    links: (*links).max(0) as usize,
                                    ext_links: ext.map(|n| n.max(0) as usize),
                                };
                                (url.as_str(), Rated::new(&input))
                            })
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            tasks
                .into_iter()
                .flat_map(|t| t.join().expect("spam scan worker"))
                .collect()
        });
        let tx = self.db.unchecked_transaction()?;
        {
            let mut update = tx.prepare_cached(
                "UPDATE urls SET spam = ?2, quality = ?3, score_v = ?4, signals = ?5,
                   simhash = ?6, sig_v = ?7 WHERE url = ?1",
            )?;
            for (url, r) in &rated {
                update.execute(params![
                    url,
                    r.spam,
                    r.quality,
                    spam::VERSION,
                    r.signals,
                    r.simhash,
                    spam::SIGNALS_VERSION
                ])?;
            }
        }
        tx.commit()?;
        Ok(rated.len())
    }

    /// Applies new weights to stored signals.
    fn rescore(&self, limit: usize) -> Result<usize> {
        let rows: Vec<(String, spam::Signals)> = {
            let mut q = self.db.prepare_cached(
                "SELECT url, signals FROM urls
                 WHERE text_z IS NOT NULL AND COALESCE(score_v, 0) < ?2
                   AND sig_v = ?3 LIMIT ?1",
            )?;
            let rows = q.query_map(
                params![limit as i64, spam::VERSION, spam::SIGNALS_VERSION],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        let tx = self.db.unchecked_transaction()?;
        {
            let mut update =
                tx.prepare_cached("UPDATE urls SET spam = ?2, score_v = ?3 WHERE url = ?1")?;
            for (url, signals) in &rows {
                update.execute(params![url, spam::score(signals), spam::VERSION])?;
            }
        }
        tx.commit()?;
        Ok(rows.len())
    }

    /// Rates every site again from its pages, its copies and its links. Returns
    /// the sites judged spam.
    pub fn refresh_spam_sites(&self) -> Result<usize> {
        #[derive(Default)]
        struct Sum {
            weight: f64,
            spam: f64,
            quality: f64,
            pages: i64,
            titles: HashSet<String>,
            titled_pages: i64,
            repeated: i64,
            copied: i64,
        }
        let mut names: Vec<String> = Vec::new();
        let mut sums: Vec<Sum> = Vec::new();
        let mut ids: HashMap<String, usize> = HashMap::new();
        let mut pages: Vec<RatedSitePage> = Vec::new();
        // Build the page-to-anchor lookup on SQLite while streaming rows. URLs
        // are not retained in the Rust page vector across the whole site scan.
        self.db.execute_batch(
            "CREATE TEMP TABLE IF NOT EXISTS paida_healthy_sources(host TEXT PRIMARY KEY);\n             CREATE TEMP TABLE IF NOT EXISTS paida_page_targets(\n                 page_id INTEGER NOT NULL, target TEXT NOT NULL,\n                 PRIMARY KEY(page_id,target)\n             ) WITHOUT ROWID;\n             CREATE INDEX IF NOT EXISTS paida_page_targets_target ON paida_page_targets(target);\n             DELETE FROM paida_healthy_sources;\n             DELETE FROM paida_page_targets;",
        )?;
        let mut insert_target = self.db.prepare_cached(
            "INSERT OR IGNORE INTO paida_page_targets(page_id,target) VALUES(?1,?2)",
        )?;
        {
            let mut q = self.db.prepare(
                "SELECT url, host, COALESCE(title, ''), spam, COALESCE(quality, 50), simhash, published
                 FROM urls WHERE text_z IS NOT NULL AND spam IS NOT NULL ORDER BY url",
            )?;
            let mut rows = q.query([])?;
            while let Some(r) = rows.next()? {
                let url: String = r.get(0)?;
                let host: String = r.get(1)?;
                let site = site_of(&host).to_string();
                let id = *ids.entry(site.clone()).or_insert_with(|| {
                    names.push(site);
                    sums.push(Sum::default());
                    names.len() - 1
                });
                let title: String = r.get(2)?;
                let page_spam: f64 = r.get(3)?;
                let page_quality: f64 = r.get(4)?;
                let home = url::Url::parse(&url).is_ok_and(|parsed| parsed.path() == "/");
                let page_id = pages.len() as i64;
                for target in address_variants(&url) {
                    insert_target.execute(params![page_id, target])?;
                }
                let weight = spam::page_weight(0, home);
                let sum = &mut sums[id];
                sum.weight += weight;
                sum.spam += weight * page_spam;
                sum.quality += weight * page_quality;
                sum.pages += 1;
                let title = for_query(&title).join(" ");
                if !title.is_empty() {
                    sum.titled_pages += 1;
                    sum.titles.insert(title);
                }
                pages.push((
                    id,
                    page_spam,
                    page_quality,
                    r.get::<_, Option<i64>>(5)?.map(|h| h as u64),
                    r.get(6)?,
                    home,
                ));
            }
        }
        drop(insert_target);

        let trusted: HashSet<String> = self
            .strings("SELECT host FROM trusted_hosts")?
            .iter()
            .map(|h| site_of(h).to_string())
            .collect();
        let links: Vec<(String, String)> = {
            let mut q = self
                .db
                .prepare("SELECT source, target FROM host_links WHERE last_seen >= ?1")?;
            let rows = q.query_map([now() - LINK_ACTIVE_SECS], |r| {
                let source: String = r.get(0)?;
                let target: String = r.get(1)?;
                Ok((site_of(&source).to_string(), site_of(&target).to_string()))
            })?;
            rows.collect::<rusqlite::Result<_>>()?
        };

        // Page and title aggregates were collected while streaming rows above;
        // per-page title copies are not retained in memory.
        let preliminary_bad: HashSet<String> = names
            .iter()
            .zip(&sums)
            .filter(|(name, sum)| {
                !trusted.contains(*name)
                    && (spam::is_spam_host(name)
                        || sum.spam / (sum.weight + spam::SITE_PRIOR) >= spam::SITE_SPAM)
            })
            .map(|(name, _)| name.clone())
            .collect();

        // Only trusted or provisionally clean sites may contribute to a page's
        // authority weight. SQLite counts them in one indexed aggregation.
        self.db.execute("DELETE FROM paida_healthy_sources", [])?;
        {
            let mut insert = self
                .db
                .prepare_cached("INSERT OR IGNORE INTO paida_healthy_sources(host) VALUES(?1)")?;
            for name in names.iter().chain(trusted.iter()) {
                if trusted.contains(name)
                    || (!preliminary_bad.contains(name) && !spam::is_spam_host(name))
                {
                    insert.execute([name])?;
                }
            }
        }
        let mut inbound_counts = vec![0_i64; pages.len()];
        {
            let mut q = self.db.prepare(
                "SELECT p.page_id, COUNT(DISTINCT a.source)
                 FROM paida_page_targets p
                 JOIN anchors a ON a.target = p.target
                 JOIN anchor_observations ao
                   ON ao.target=a.target AND ao.source=a.source AND ao.last_seen >= ?1
                 JOIN paida_healthy_sources h ON h.host = a.source
                 GROUP BY p.page_id",
            )?;
            let rows = q.query_map([now() - LINK_ACTIVE_SECS], |r| {
                Ok((r.get::<_, i64>(0)? as usize, r.get::<_, i64>(1)?))
            })?;
            for row in rows {
                let (page_id, count) = row?;
                inbound_counts[page_id] = count;
            }
        }

        // Second pass: calculate site scores with only healthy inbound sites.
        for sum in &mut sums {
            sum.weight = 0.0;
            sum.spam = 0.0;
            sum.quality = 0.0;
            sum.pages = 0;
            // Keep the title sets gathered in the streaming first pass.
        }
        for (page_id, (site, page_spam, page_quality, _, _, home)) in pages.iter().enumerate() {
            let weight = spam::page_weight(inbound_counts[page_id], *home);
            let sum = &mut sums[*site];
            sum.weight += weight;
            sum.spam += weight * *page_spam;
            sum.quality += weight * *page_quality;
            sum.pages += 1;
        }

        // Static spam hosts remain bad even if no page from them is stored.
        // Anti-TrustRank seeds must be independent of the page-score
        // aggregate. A site cannot become an origin of graph distrust merely
        // because the same page signals already raised its site score above
        // the threshold; that would count one observation twice. Only explicit
        // high-confidence host rules seed distrust. Page-derived suspicion
        // still affects the site's direct spam score and source eligibility.
        let bad: HashSet<String> = links
            .iter()
            .flat_map(|(source, target)| [source, target])
            .filter(|site| spam::is_spam_host(site) && !trusted.contains(*site))
            .cloned()
            .collect();
        let standings = graph::standings(&links, &trusted, &bad);

        // Similarity finds candidate copies, not their author. Link popularity
        // and deterministic host ordering cannot establish who published first.
        // Attribute a copy only when exactly one site is explicitly trusted and
        // its page has a publication date at least a day earlier. Otherwise the
        // cross-site pair remains ambiguous and neither site is penalised.
        let hashes: Vec<Option<u64>> = pages.iter().map(|page| page.3).collect();
        let mut repeated = vec![false; pages.len()];
        let mut copied = vec![false; pages.len()];
        simhash::near_pairs(&hashes, |a, b| {
            let (x, y) = (pages[a].0, pages[b].0);
            if x == y {
                repeated[a] = true;
                repeated[b] = true;
                return;
            }

            let x_trusted = trusted.contains(names[x].as_str());
            let y_trusted = trusted.contains(names[y].as_str());
            if x_trusted == y_trusted {
                return;
            }

            let dates = pages[a].4.zip(pages[b].4);
            if x_trusted
                && dates.is_some_and(|(source, target)| {
                    source < target.saturating_sub(COPY_DATE_LEAD_SECS)
                })
            {
                copied[b] = true;
            } else if y_trusted
                && dates.is_some_and(|(target, source)| {
                    source < target.saturating_sub(COPY_DATE_LEAD_SECS)
                })
            {
                copied[a] = true;
            }
        });
        for (page, record) in pages.iter().enumerate() {
            sums[record.0].repeated += i64::from(repeated[page]);
            sums[record.0].copied += i64::from(copied[page]);
        }

        let tx = self.db.unchecked_transaction()?;
        tx.execute("DELETE FROM site_ratings", [])?;
        let mut judged = 0;
        {
            let mut insert = tx.prepare(
                "INSERT INTO site_ratings(host, spam, quality, pages, trust, distrust, copied)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )?;
            for (name, sum) in names.iter().zip(&sums) {
                let standing = standings.get(name).copied().unwrap_or_default();
                let total = sum.weight + spam::SITE_PRIOR;
                let score = spam::site_spam(sum.spam / total, standing.distrust);
                let pages = sum.pages as f64;
                // Empty titles are missing data, not evidence that pages repeat.
                let same_title = if sum.titled_pages == 0 {
                    0.0
                } else {
                    1.0 - sum.titles.len() as f64 / sum.titled_pages as f64
                };
                let repeated = same_title.max(sum.repeated as f64 / pages.max(1.0));
                let copied = sum.copied as f64 / pages.max(1.0);
                let quality = spam::site_quality(
                    (sum.quality + 50.0 * spam::SITE_PRIOR) / total,
                    standing.trust,
                    repeated,
                    copied,
                );
                judged += usize::from(score >= spam::SITE_SPAM && !trusted.contains(name));
                insert.execute(params![
                    name,
                    score,
                    quality,
                    sum.pages,
                    standing.trust,
                    standing.distrust,
                    copied
                ])?;
            }
        }
        tx.commit()?;
        clear_inbound_site_cache();
        Ok(judged)
    }

    fn strings(&self, sql: &str) -> Result<Vec<String>> {
        let mut q = self.db.prepare(sql)?;
        let rows = q.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Judged by the pages of the site. Seed file hosts are never condemned.
    pub fn is_spam_site(&self, host: &str) -> Result<bool> {
        if self.is_trusted(host)? {
            return Ok(false);
        }
        let mut q = self
            .db
            .prepare_cached("SELECT 1 FROM site_ratings WHERE host = ?1 AND spam >= ?2")?;
        Ok(q.exists(params![site_of(host), spam::SITE_SPAM])?)
    }

    /// What the ranking score of a page is multiplied by. Reads only stored
    /// numbers. `about_subject` is a query that asks for the subject itself.
    pub fn rank_factor(&self, url: &str, host: &str, about_subject: bool) -> Result<f32> {
        // A score of an older formula counts until the page is scored again.
        let mut q = self.db.prepare_cached(
            "SELECT spam, COALESCE(quality, 50) FROM urls WHERE url = ?1 AND spam IS NOT NULL",
        )?;
        let page: Option<(f64, f64)> = q
            .query_row([url], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        let mut q = self
            .db
            .prepare_cached("SELECT spam, quality FROM site_ratings WHERE host = ?1")?;
        let site: Option<(f64, f64)> = q
            .query_row([site_of(host)], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        let (mut page_spam, page_quality) = page.unwrap_or((0.0, 50.0));
        let (mut site_spam, site_quality) = site.unwrap_or((0.0, 50.0));
        let bad_host = spam::is_spam_host(host);
        // Not yet scored: the host name is still known.
        if bad_host && page.is_none() {
            page_spam = 95.0;
        }
        // Who asks about the subject gets its pages, except from bad hosts.
        if about_subject && !bad_host {
            page_spam = 0.0;
        }
        if self.is_trusted(host)? {
            site_spam = 0.0;
        }
        Ok(spam::rank_factor(
            page_spam,
            site_spam,
            page_quality,
            site_quality,
        ))
    }

    /// Replace the observed anchors of one crawled page. Site-level anchor
    /// records remain an aggregate over all its pages, so one page cannot erase
    /// another page's links.
    pub fn replace_page_anchors(
        &self,
        source_page: &str,
        source: &str,
        desired: &[(String, String)],
    ) -> Result<()> {
        let mut wanted = HashMap::new();
        for (target, text) in desired {
            wanted.entry(target.clone()).or_insert_with(|| text.clone());
        }
        let mut query = self
            .db
            .prepare_cached("SELECT target, text FROM anchor_observations WHERE source_page=?1")?;
        let existing = query
            .query_map([source_page], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(query);
        let existing_map: HashMap<&str, &str> = existing
            .iter()
            .map(|(target, text)| (target.as_str(), text.as_str()))
            .collect();
        let mut changed = HashSet::new();
        for (target, text) in &existing {
            if wanted.get(target) != Some(text) {
                self.db.execute(
                    "DELETE FROM anchor_observations WHERE target=?1 AND source_page=?2",
                    params![target, source_page],
                )?;
                changed.insert(target.clone());
            }
        }
        let seen = now();
        for (target, text) in wanted {
            if existing_map.get(target.as_str()).copied() == Some(text.as_str()) {
                self.db.execute(
                    "UPDATE anchor_observations SET last_seen=?3 WHERE target=?1 AND source_page=?2",
                    params![target, source_page, seen],
                )?;
            } else {
                self.db.execute(
                    "INSERT OR REPLACE INTO anchor_observations(target,source_page,source,text,last_seen)\n                     VALUES(?1,?2,?3,?4,?5)",
                    params![target, source_page, source, text, seen],
                )?;
                changed.insert(target);
            }
        }

        for target in changed {
            let current: Option<String> = self
                .db
                .query_row(
                    "SELECT text FROM anchor_observations\n                     WHERE target=?1 AND source=?2 AND last_seen >= ?3\n                     ORDER BY last_seen DESC, source_page LIMIT 1",
                    params![target, source, now() - LINK_ACTIVE_SECS],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(text) = current {
                self.db.execute(
                    "INSERT OR REPLACE INTO anchors(target,source,text) VALUES(?1,?2,?3)",
                    params![target, source, text],
                )?;
            } else {
                self.db.execute(
                    "DELETE FROM anchors WHERE target=?1 AND source=?2",
                    params![target, source],
                )?;
            }
            self.mark_anchor_target_dirty(&target)?;
        }
        Ok(())
    }

    fn mark_anchor_target_dirty(&self, target: &str) -> Result<()> {
        let mut mark = self
            .db
            .prepare_cached("UPDATE urls SET dirty=1 WHERE url=?1 AND text_z IS NOT NULL")?;
        let variants = address_variants(target);
        for (n, url) in variants.iter().enumerate() {
            if !variants[..n].contains(url) {
                mark.execute([url])?;
            }
        }
        Ok(())
    }

    /// Records the words the site `source` uses to link to `target`. One text
    /// per site, so a single site cannot pile words onto a page.
    pub fn add_anchor(&self, target: &str, source: &str, text: &str) -> Result<()> {
        let inserted = self.db.execute(
            "INSERT OR IGNORE INTO anchors(target, source, text) VALUES(?1, ?2, ?3)",
            [target, source, text],
        )?;
        let source_page = format!("legacy-direct:{source}:{target}");
        self.db.execute(
            "INSERT OR IGNORE INTO anchor_observations(target,source_page,source,text,last_seen)\n             VALUES(?1,?2,?3,?4,?5)",
            params![target, source_page, source, text, now()],
        )?;
        if inserted > 0 {
            self.mark_anchor_target_dirty(target)?;
        }
        Ok(())
    }

    /// Anchor texts of the links that point to `url`.
    pub fn anchors(&self, url: &str) -> Result<Vec<String>> {
        let [a, b, c, d] = address_variants(url);
        let mut q = self.db.prepare_cached(
            "SELECT a.text FROM anchors a
             WHERE a.target IN (?1, ?2, ?3, ?4)
               AND EXISTS(
                 SELECT 1 FROM anchor_observations ao
                 WHERE ao.target=a.target AND ao.source=a.source AND ao.last_seen >= ?6
               )
             ORDER BY a.source LIMIT ?5",
        )?;
        let rows = q.query_map(
            params![a, b, c, d, MAX_ANCHORS, now() - LINK_ACTIVE_SECS],
            |r| r.get(0),
        )?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn doc(&self, url: &str) -> Result<Option<Doc>> {
        Ok(self
            .db
            .query_row(
                "SELECT url, title, description, text_z, published, outbound_links, text_chars FROM urls WHERE url = ?1",
                [url],
                Self::doc_from_row,
            )
            .optional()?
            .and_then(|(_, d)| d))
    }

    pub fn hosts(&self) -> Result<Vec<String>> {
        let mut q = self.db.prepare("SELECT host FROM hosts WHERE seed = 1")?;
        let rows = q.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Number of seed hosts whose sitemap retry/refresh time has arrived.
    pub fn sitemap_due_count(&self) -> Result<usize> {
        let count: i64 = self.db.query_row(
            "SELECT COUNT(*) FROM hosts h
             WHERE h.seed = 1 AND NOT EXISTS (
               SELECT 1 FROM sitemap_runs s
               WHERE s.host = h.host AND s.next_fetch > ?1
             )",
            [now()],
            |r| r.get(0),
        )?;
        Ok(count.max(0) as usize)
    }

    /// A bounded, oldest-due-first batch of seed hosts for sitemap discovery.
    /// Hosts already processed or deferred are skipped; completed hosts naturally
    /// rotate out, so a large seed corpus cannot monopolize an entire crawl run.
    /// The caller should request another batch on a later run, not drain this queue.
    pub fn sitemap_due(&self, limit: usize) -> Result<Vec<String>> {
        let mut q = self.db.prepare_cached(
            "SELECT h.host FROM hosts h
             WHERE h.seed = 1 AND NOT EXISTS (
               SELECT 1 FROM sitemap_runs s
               WHERE s.host = h.host AND s.next_fetch > ?1
             )
             ORDER BY COALESCE((
               SELECT s.next_fetch FROM sitemap_runs s WHERE s.host = h.host
             ), 0), h.host
             LIMIT ?2",
        )?;
        let rows = q.query_map(params![now(), limit.min(i64::MAX as usize) as i64], |r| {
            r.get(0)
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn sitemap_done(&self, host: &str) -> Result<()> {
        self.db.execute(
            "INSERT OR REPLACE INTO sitemap_runs(host, next_fetch) VALUES(?1, ?2)",
            params![host, now() + REFRESH_SECS],
        )?;
        Ok(())
    }

    /// The sitemaps could not be read: try again after `secs` seconds.
    pub fn sitemap_later(&self, host: &str, secs: i64) -> Result<()> {
        self.db.execute(
            "INSERT OR REPLACE INTO sitemap_runs(host, next_fetch) VALUES(?1, ?2)",
            params![host, now() + secs],
        )?;
        Ok(())
    }

    /// Number of healthy, independent sites linking to `site`.
    pub fn inbound_sites(&self, site: &str) -> Result<i64> {
        let mut q = self.db.prepare_cached(
            "SELECT DISTINCT source FROM host_links
             WHERE target IN (?1, ?2) AND last_seen >= ?4
               AND (source IN (SELECT host FROM trusted_hosts)
                    OR source IN (SELECT host FROM site_ratings WHERE spam < ?3))",
        )?;
        let rows = q.query_map(
            params![
                site.to_string(),
                format!("www.{site}"),
                spam::SITE_SPAM,
                now() - LINK_ACTIVE_SECS
            ],
            |r| r.get::<_, String>(0),
        )?;
        let mut count = 0_i64;
        for row in rows {
            if !spam::is_spam_host(&row?) {
                count += 1;
            }
        }
        Ok(count)
    }

    pub fn set_availability(&self, host: &str, state: &str, detail: &str) -> Result<()> {
        self.db.execute(
            "UPDATE hosts SET availability = ?2, checked_at = ?3, check_detail = ?4 WHERE host = ?1",
            params![host, state, now(), detail],
        )?;
        Ok(())
    }

    pub fn availability(&self, host: &str) -> Result<(String, Option<i64>)> {
        Ok(self
            .db
            .query_row(
                "SELECT availability, checked_at FROM hosts WHERE host = ?1",
                [host],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
            .unwrap_or_else(|| ("unchecked".into(), None)))
    }

    pub fn stats(&self) -> Result<Stats> {
        Ok(self.db.query_row(
            "SELECT COUNT(*), COUNT(text_z), COALESCE(SUM(LENGTH(text_z)), 0) FROM urls",
            [],
            |r| {
                Ok(Stats {
                    known_urls: r.get(0)?,
                    pages: r.get(1)?,
                    compressed_text_bytes: r.get(2)?,
                })
            },
        )?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn news_backfill_snapshot_is_initialized_from_rowid_without_counting_corpus() {
        let dir = std::env::temp_dir().join(format!(
            "paida-news-backfill-snapshot-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Store::open(&dir).unwrap();
        for i in 0..3 {
            let url = format!("https://legacy.ir/page/{i}");
            store.enqueue(&url, "legacy.ir", 1).unwrap();
        }
        let expected_max: i64 = store
            .db
            .query_row("SELECT MAX(rowid) FROM urls", [], |r| r.get(0))
            .unwrap();
        store.db.execute("DELETE FROM news_backfill", []).unwrap();
        drop(store);

        let store = Store::open(&dir).unwrap();
        let snapshot: (i64, i64, i64) = store
            .db
            .query_row(
                "SELECT cursor_rowid, max_rowid, complete FROM news_backfill WHERE id = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(snapshot, (0, expected_max, 0));

        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn news_backfill_is_bounded_and_resumes_after_reopen() {
        let dir = std::env::temp_dir().join(format!("paida-news-backfill-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Store::open(&dir).unwrap();

        for (url, title, published) in [
            ("https://news.ir/news/one", "خبر اول", Some(20_000_i64)),
            ("https://shop.ir/product/one", "کالای اول", Some(20_000_i64)),
            ("https://daily.ir/world/two", "گزارش دوم", Some(20_001_i64)),
        ] {
            store
                .enqueue(url, url.split('/').nth(2).unwrap(), 1)
                .unwrap();
            store
                .db
                .execute(
                    "UPDATE urls SET title = ?2, published = ?3 WHERE url = ?1",
                    params![url, title, published],
                )
                .unwrap();
        }
        store
            .db
            .execute(
                "UPDATE news_backfill SET cursor_rowid = 0,
               max_rowid = (SELECT MAX(rowid) FROM urls), complete = 0 WHERE id = 1",
                [],
            )
            .unwrap();
        drop(store);

        // A one-row batch advances only part of the snapshot.
        assert!(!Store::backfill_news_batch(&dir, 1).unwrap());
        let store = Store::open(&dir).unwrap();
        let done: i64 = store
            .db
            .query_row(
                "SELECT cursor_rowid FROM news_backfill WHERE id = 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(done > 0);

        // Reopening does not reset the checkpoint; subsequent batches finish it.
        drop(store);
        assert!(!Store::backfill_news_batch(&dir, 1).unwrap());
        assert!(!Store::backfill_news_batch(&dir, 1).unwrap());
        assert!(Store::backfill_news_batch(&dir, 1).unwrap());

        let store = Store::open(&dir).unwrap();
        let rows: Vec<(String, i64)> = {
            let mut q = store
                .db
                .prepare("SELECT url, news FROM urls ORDER BY url")
                .unwrap();
            q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };
        assert_eq!(rows.iter().filter(|(_, news)| *news == 1).count(), 2);
        assert_eq!(
            rows.iter()
                .filter(|(url, news)| url.contains("shop.ir") && *news == 0)
                .count(),
            1
        );
        assert!(Store::backfill_news_batch(&dir, 1).unwrap());

        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn sitemap_due_batch_is_bounded_and_rotates_completed_hosts() {
        let dir = std::env::temp_dir().join(format!("paida-sitemap-batch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Store::open(&dir).unwrap();
        for i in 0..20 {
            let host = format!("s{i:02}.ir");
            store.add_seed(&host, &format!("https://{host}/")).unwrap();
        }

        assert_eq!(store.sitemap_due_count().unwrap(), 20);
        let first = store.sitemap_due(7).unwrap();
        assert_eq!(first.len(), 7);
        for host in &first {
            store.sitemap_done(host).unwrap();
        }
        assert_eq!(store.sitemap_due_count().unwrap(), 13);

        let second = store.sitemap_due(7).unwrap();
        assert_eq!(second.len(), 7);
        assert!(first.iter().all(|host| !second.contains(host)));

        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn legacy_hosts_get_explicit_discovery_state_without_losing_rows() {
        let dir = std::env::temp_dir().join(format!("paida-host-migration-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = Connection::open(dir.join("paida.db")).unwrap();
        db.execute_batch(
            "CREATE TABLE hosts(
               host TEXT PRIMARY KEY, seed INTEGER NOT NULL DEFAULT 0,
               availability TEXT NOT NULL DEFAULT 'unchecked',
               checked_at INTEGER, check_detail TEXT);
             INSERT INTO hosts(host, seed) VALUES
               ('old-seed.ir', 1), ('www.old-seed.ir', 0), ('old-discovery.ir', 0);
             PRAGMA user_version = 5;",
        )
        .unwrap();
        drop(db);

        let store = Store::open(&dir).unwrap();
        assert!(!store.is_trial_domain("old-seed.ir").unwrap());
        assert!(!store.is_trial_domain("www.old-seed.ir").unwrap());
        assert!(store.is_trial_domain("old-discovery.ir").unwrap());
        assert!(!store.is_seed("old-discovery.ir").unwrap());
        let hosts: i64 = store
            .db
            .query_row("SELECT COUNT(*) FROM hosts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(hosts, 3);

        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn established_batches_keep_three_revisits_and_six_new_pages() {
        let dir = std::env::temp_dir().join(format!("paida-balanced-due-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Store::open(&dir).unwrap();
        store
            .add_seed("balanced.ir", "https://balanced.ir/")
            .unwrap();

        for i in 0..3 {
            let url = if i == 0 {
                "https://balanced.ir/".to_string()
            } else {
                format!("https://balanced.ir/old{i}")
            };
            store
                .enqueue(&url, "balanced.ir", if i == 0 { 0 } else { 1 })
                .unwrap();
            store
                .save_page(
                    &Doc {
                        url,
                        title: format!("old {i}"),
                        description: String::new(),
                        text: format!("متن قدیمی صفحه شماره {i}"),
                        published: None,
                        outbound_links: 0,
                        ext_links: None,
                        text_chars: 20,
                    },
                    200,
                )
                .unwrap();
        }
        for i in 0..6 {
            store
                .enqueue(&format!("https://balanced.ir/new{i}"), "balanced.ir", 1)
                .unwrap();
        }
        store
            .db
            .execute("UPDATE urls SET next_fetch = 1", [])
            .unwrap();

        let due = store.due_site_balanced("balanced.ir", 9, 3).unwrap();
        assert_eq!(due.len(), 9);
        assert_eq!(due.iter().filter(|(_, _, revisit)| *revisit).count(), 3);
        assert_eq!(due.iter().filter(|(_, _, revisit)| !*revisit).count(), 6);

        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn only_explicitly_discovered_hosts_enter_and_complete_trial_state() {
        let dir = std::env::temp_dir().join(format!("paida-domain-trial-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Store::open(&dir).unwrap();

        // A regular seed remains established regardless of its page count.
        store.add_seed("old.ir", "https://old.ir/").unwrap();
        assert!(!store.is_trial_domain("old.ir").unwrap());

        // Link discovery is explicit and survives promotion into the crawl queue.
        store.discover_host("fresh.ir").unwrap();
        assert!(store.is_trial_domain("fresh.ir").unwrap());
        store
            .add_discovered_seed("fresh.ir", "https://fresh.ir/")
            .unwrap();
        assert!(store.is_trial_domain("www.fresh.ir").unwrap());

        // Trial progress is based on attempted HTTP requests, not URL counts.
        store.record_trial_attempt("fresh.ir", 4, 5).unwrap();
        assert!(store.is_trial_domain("fresh.ir").unwrap());
        store.record_trial_attempt("www.fresh.ir", 1, 5).unwrap();
        assert!(!store.is_trial_domain("fresh.ir").unwrap());

        // Explicit seed-file promotion overrides discovery status.
        store.discover_host("manual.ir").unwrap();
        store.add_seed("manual.ir", "https://manual.ir/").unwrap();
        assert!(!store.is_trial_domain("manual.ir").unwrap());

        // A www/bare alias inherits the existing site's state, not a new trial.
        store.add_seed("alias.ir", "https://alias.ir/").unwrap();
        store
            .add_discovered_seed("www.alias.ir", "https://www.alias.ir/")
            .unwrap();
        assert!(!store.is_trial_domain("alias.ir").unwrap());

        // Sitemap/redirect discovery can seed a host directly.
        store
            .add_discovered_seed("direct.ir", "https://direct.ir/")
            .unwrap();
        assert!(store.is_trial_domain("direct.ir").unwrap());

        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn reindex_checkpoint_resumes_and_skips_completed_versions() {
        let dir = std::env::temp_dir().join(format!("paida-reindex-{}", std::process::id()));
        let store = Store::open(&dir).unwrap();
        store.add_seed("a.ir", "https://a.ir/").unwrap();
        let doc = Doc {
            url: "https://a.ir/".into(),
            title: "t".into(),
            description: String::new(),
            text: "x".into(),
            published: None,
            outbound_links: 0,
            ext_links: None,
            text_chars: 1,
        };
        store.save_page(&doc, 200).unwrap();

        assert!(store.begin_reindex("v1").unwrap());
        assert_eq!(store.dirty(10).unwrap().len(), 1);
        store.mark_clean(std::slice::from_ref(&doc.url)).unwrap();

        // Simulate a process restart: the checkpoint lives in SQLite.
        drop(store);
        let store = Store::open(&dir).unwrap();

        // A retry must preserve completed batches instead of dirtying them again.
        assert!(store.begin_reindex("v1").unwrap());
        assert!(store.dirty(10).unwrap().is_empty());
        assert!(store.finish_reindex("v1").unwrap());
        assert!(!store.begin_reindex("v1").unwrap());

        // A new version starts a fresh pass and marks stored pages again.
        assert!(store.begin_reindex("v2").unwrap());
        assert_eq!(store.dirty(10).unwrap().len(), 1);
        store.mark_clean(std::slice::from_ref(&doc.url)).unwrap();
        assert!(store.finish_reindex("v2").unwrap());

        // A stale completed version must not skip when a newer version is
        // currently being rebuilt.
        assert!(store.begin_reindex("v3").unwrap());
        assert_eq!(store.dirty(10).unwrap().len(), 1);
        assert!(store.begin_reindex("v2").unwrap());
        assert_eq!(store.dirty(10).unwrap().len(), 1);
        store.mark_clean(std::slice::from_ref(&doc.url)).unwrap();
        assert!(store.finish_reindex("v2").unwrap());

        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn anchors_are_kept_once_per_site_and_reindex_the_target() {
        let dir = std::env::temp_dir().join(format!("paida-anchor-{}", std::process::id()));
        let store = Store::open(&dir).unwrap();
        store.add_seed("a.ir", "https://a.ir/").unwrap();
        let doc = Doc {
            url: "https://a.ir/".into(),
            title: "t".into(),
            description: String::new(),
            text: "x".into(),
            published: Some(20_000),
            outbound_links: 0,
            ext_links: None,
            text_chars: 0,
        };
        store.save_page(&doc, 200).unwrap();
        store.mark_clean(std::slice::from_ref(&doc.url)).unwrap();
        store
            .add_anchor("https://www.a.ir/", "b.ir", "first")
            .unwrap();
        store
            .add_anchor("https://www.a.ir/", "b.ir", "second")
            .unwrap();
        assert_eq!(store.anchors(&doc.url).unwrap(), ["first"]);
        assert_eq!(store.dirty(10).unwrap().len(), 1);
        assert_eq!(
            store.ranking_info(&doc.url).unwrap(),
            Some(("t".to_string(), Some(20_000), 0, 0))
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_long_queue_does_not_stop_revisits() {
        let dir = std::env::temp_dir().join(format!("paida-revisit-{}", std::process::id()));
        let store = Store::open(&dir).unwrap();
        store.add_seed("a.ir", "https://a.ir/").unwrap();
        let doc = Doc {
            url: "https://a.ir/".into(),
            title: "t".into(),
            description: String::new(),
            text: "x".into(),
            published: None,
            outbound_links: 0,
            ext_links: None,
            text_chars: 0,
        };
        store.save_page(&doc, 200).unwrap();
        for i in 0..20 {
            store
                .enqueue(&format!("https://a.ir/{i}"), "a.ir", 1)
                .unwrap();
        }
        let urls = |store: &Store| -> Vec<String> {
            store
                .due(10, 10)
                .unwrap()
                .into_iter()
                .map(|d| d.0)
                .collect()
        };
        // Not due yet.
        assert!(!urls(&store).contains(&doc.url));
        store
            .db
            .execute("UPDATE urls SET next_fetch = 1 WHERE url = ?1", [&doc.url])
            .unwrap();
        let due = urls(&store);
        assert_eq!(due.len(), 10);
        assert_eq!(due[0], doc.url);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn old_derived_objects_are_dropped_and_rows_kept() {
        let dir = std::env::temp_dir().join(format!("paida-migrate-{}", std::process::id()));
        let store = Store::open(&dir).unwrap();
        store.add_seed("a.ir", "https://a.ir/").unwrap();
        store
            .db
            .execute_batch(
                "CREATE TABLE frontier_state(id INTEGER PRIMARY KEY, pending INTEGER NOT NULL);
                 CREATE TRIGGER urls_frontier_insert AFTER INSERT ON urls
                 BEGIN UPDATE frontier_state SET pending = pending + 1; END;
                 CREATE INDEX urls_due ON urls(next_fetch, depth);
                 CREATE INDEX urls_host_due ON urls(host, next_fetch, depth);
                 PRAGMA user_version = 3;",
            )
            .unwrap();
        drop(store);
        let store = Store::open(&dir).unwrap();
        let left: i64 = store
            .db
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name IN
                 ('frontier_state', 'urls_frontier_insert', 'urls_due', 'urls_host_due')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(left, 0);
        store.enqueue("https://a.ir/new", "a.ir", 1).unwrap();
        assert_eq!(store.stats().unwrap().known_urls, 2);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn site_ratings_ignore_spam_linkers_and_missing_titles() {
        let dir = std::env::temp_dir().join(format!("paida-site-signals-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Store::open(&dir).unwrap();
        store.trust_host("trusted.ir").unwrap();

        for n in 0..6 {
            let url = format!("https://spamlink.ir/{n}");
            store.enqueue(&url, "spamlink.ir", 1).unwrap();
            store
                .save_page(
                    &Doc {
                        url,
                        title: "سایت شرط بندی".into(),
                        description: String::new(),
                        text: format!("سایت شرط بندی با بونوس و ضریب بالا {} ", n).repeat(10),
                        published: None,
                        outbound_links: 0,
                        ext_links: None,
                        text_chars: 0,
                    },
                    200,
                )
                .unwrap();
        }

        let target_spam = "https://target.ir/spam";
        let target_clean = "https://target.ir/clean";
        for (url, text) in [
            (
                target_spam,
                "سایت شرط بندی با بونوس و ضریب بالا نسخه هدف ".repeat(10),
            ),
            (
                target_clean,
                "محتوای عمومی درباره کتاب و آموزش در ایران".to_string(),
            ),
        ] {
            store.enqueue(url, "target.ir", 1).unwrap();
            store
                .save_page(
                    &Doc {
                        url: url.into(),
                        title: String::new(),
                        description: String::new(),
                        text,
                        published: None,
                        outbound_links: 0,
                        ext_links: None,
                        text_chars: 0,
                    },
                    200,
                )
                .unwrap();
        }

        store
            .add_anchor(target_spam, "spamlink.ir", "شرط بندی")
            .unwrap();
        store
            .add_anchor(target_clean, "trusted.ir", "آموزش")
            .unwrap();
        store.link_hosts("target.ir", "spamlink.ir").unwrap();
        store.link_hosts("target.ir", "trusted.ir").unwrap();
        store
            .db
            .execute("UPDATE urls SET score_v = NULL", [])
            .unwrap();

        assert_eq!(store.scan_spam(100).unwrap(), 8);
        assert!(store.refresh_spam_sites().unwrap() >= 1);
        assert!(store.is_spam_site("spamlink.ir").unwrap());
        assert_eq!(store.inbound_sites("target.ir").unwrap(), 1);

        let (p1, q1): (f64, f64) = store
            .db
            .query_row(
                "SELECT spam, quality FROM urls WHERE url = ?1",
                [target_spam],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        let (p2, q2): (f64, f64) = store
            .db
            .query_row(
                "SELECT spam, quality FROM urls WHERE url = ?1",
                [target_clean],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        let (site_spam, site_quality, trust, distrust, copied): (f64, f64, f64, f64, f64) = store
            .db
            .query_row(
                "SELECT spam, quality, trust, distrust, copied
                 FROM site_ratings WHERE host = 'target.ir'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .unwrap();

        let expected_spam = spam::site_spam((p1 + 2.0 * p2) / 13.0, distrust);
        let expected_quality = spam::site_quality((q1 + 2.0 * q2 + 500.0) / 13.0, trust, 0.0, 0.0);
        assert!((site_spam - expected_spam).abs() < 0.01);
        assert!((site_quality - expected_quality).abs() < 0.01);
        assert_eq!(copied, 0.0);

        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn similar_pages_without_provenance_are_not_assigned_a_copy_owner() {
        let dir = std::env::temp_dir().join(format!("paida-ambiguous-copy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Store::open(&dir).unwrap();
        let text = "محتوای مشترک درباره آموزش کتاب و اطلاعات عمومی ایران برای آزمایش ".repeat(20);

        for host in ["a.ir", "z.ir"] {
            let url = format!("https://{host}/guide");
            store.enqueue(&url, host, 1).unwrap();
            store
                .save_page(
                    &Doc {
                        url,
                        title: format!("راهنمای مشترک {host}"),
                        description: String::new(),
                        text: text.clone(),
                        published: None,
                        outbound_links: 0,
                        ext_links: None,
                        text_chars: 0,
                    },
                    200,
                )
                .unwrap();
        }

        store.refresh_spam_sites().unwrap();
        for host in ["a.ir", "z.ir"] {
            let copied: f64 = store
                .db
                .query_row(
                    "SELECT copied FROM site_ratings WHERE host = ?1",
                    [host],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                copied, 0.0,
                "{host} must not be arbitrarily labelled a copier"
            );
        }

        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn trusted_earlier_publication_is_required_to_attribute_a_copy() {
        let dir = std::env::temp_dir().join(format!("paida-proven-copy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Store::open(&dir).unwrap();
        store.trust_host("source.ir").unwrap();
        let text = "محتوای مشترک درباره آموزش کتاب و اطلاعات عمومی ایران برای آزمایش ".repeat(20);

        for (host, published) in [
            ("source.ir", 1_700_000_000_i64),
            ("copy.ir", 1_700_100_000_i64),
        ] {
            let url = format!("https://{host}/guide");
            store.enqueue(&url, host, 1).unwrap();
            store
                .save_page(
                    &Doc {
                        url,
                        title: format!("راهنمای مشترک {host}"),
                        description: String::new(),
                        text: text.clone(),
                        published: Some(published),
                        outbound_links: 0,
                        ext_links: None,
                        text_chars: 0,
                    },
                    200,
                )
                .unwrap();
        }

        store.refresh_spam_sites().unwrap();
        let source_copied: f64 = store
            .db
            .query_row(
                "SELECT copied FROM site_ratings WHERE host = 'source.ir'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let copy_copied: f64 = store
            .db
            .query_row(
                "SELECT copied FROM site_ratings WHERE host = 'copy.ir'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(source_copied, 0.0);
        assert_eq!(copy_copied, 1.0);

        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn spam_scan_status_tracks_signal_and_formula_versions() {
        let dir = std::env::temp_dir().join(format!("paida-spam-status-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Store::open(&dir).unwrap();
        let url = "https://status.ir/";
        store.enqueue(url, "status.ir", 1).unwrap();
        store
            .save_page(
                &Doc {
                    url: url.into(),
                    title: "صفحه".into(),
                    description: String::new(),
                    text: "محتوای نمونه برای بررسی وضعیت امتیازدهی".into(),
                    published: None,
                    outbound_links: 0,
                    ext_links: None,
                    text_chars: 0,
                },
                200,
            )
            .unwrap();
        assert_eq!(store.spam_scan_status().unwrap(), (1, 0));
        store
            .db
            .execute("UPDATE urls SET sig_v = 0 WHERE url = ?1", [url])
            .unwrap();
        assert_eq!(store.spam_scan_status().unwrap(), (1, 1));
        assert_eq!(store.scan_spam(10).unwrap(), 1);
        assert_eq!(store.spam_scan_status().unwrap(), (1, 0));
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn old_pages_are_scanned_and_bad_sites_found() {
        let dir = std::env::temp_dir().join(format!("paida-spam-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = super::Store::open(&dir).unwrap();
        for n in 0..6 {
            let url = format!("https://bad.ir/{n}");
            store.enqueue(&url, "bad.ir", 1).unwrap();
            let doc = super::Doc {
                url,
                title: format!("سایت شرط بندی {n}"),
                description: String::new(),
                text: "سایت شرط بندی با بونوس و ضریب بالا ".repeat(10 + n),
                published: None,
                outbound_links: 0,
                ext_links: None,
                text_chars: 5,
            };
            store.save_page(&doc, 200).unwrap();
        }
        store
            .db
            .execute("UPDATE urls SET score_v = NULL", [])
            .unwrap();
        assert_eq!(store.scan_spam(100).unwrap(), 6);
        assert_eq!(store.scan_spam(100).unwrap(), 0);
        assert_eq!(store.refresh_spam_sites().unwrap(), 1);
        assert!(
            store
                .rank_factor("https://bad.ir/0", "bad.ir", false)
                .unwrap()
                < 0.4
        );
        assert!(store.is_spam_site("bad.ir").unwrap());
        store.trust_host("bad.ir").unwrap();
        assert!(!store.is_spam_site("bad.ir").unwrap());
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn physical_delete_tombstone_survives_until_index_acknowledgement() {
        let dir =
            std::env::temp_dir().join(format!("paida-index-tombstone-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Store::open(&dir).unwrap();
        let url = "https://tombstone.ir/page";
        store.enqueue(url, "tombstone.ir", 1).unwrap();
        store
            .save_page(
                &Doc {
                    url: url.into(),
                    title: "صفحه آزمایشی".into(),
                    description: String::new(),
                    text: "متن آزمایشی برای tombstone".into(),
                    published: None,
                    outbound_links: 0,
                    ext_links: None,
                    text_chars: 20,
                },
                200,
            )
            .unwrap();
        store.mark_clean(&[url.to_string()]).unwrap();
        store.record_index_tombstone(url).unwrap();
        store
            .db
            .execute("DELETE FROM urls WHERE url = ?1", [url])
            .unwrap();

        let dirty = store.dirty(10).unwrap();
        assert_eq!(dirty.len(), 1);
        assert_eq!(dirty[0].0, url);
        assert!(dirty[0].1.is_none());

        // A failed/unfinished Tantivy commit must leave the tombstone pending.
        assert_eq!(store.dirty(10).unwrap().len(), 1);
        store.mark_clean(&[url.to_string()]).unwrap();
        assert!(store.dirty(10).unwrap().is_empty());

        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn batched_search_rank_signals_match_single_page_ranking() {
        let dir =
            std::env::temp_dir().join(format!("paida-search-rank-batch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Store::open(&dir).unwrap();
        let url = "https://batch-rank.ir/page";
        store.enqueue(url, "batch-rank.ir", 1).unwrap();
        store
            .save_page(
                &Doc {
                    url: url.into(),
                    title: "صفحه آزمایشی".into(),
                    description: "توضیح آزمایشی".into(),
                    text: "متن آزمایشی برای بررسی رتبه‌بندی دسته‌ای".into(),
                    published: Some(1_700_000_000),
                    outbound_links: 0,
                    ext_links: None,
                    text_chars: 40,
                },
                200,
            )
            .unwrap();

        let candidates = vec![(url.to_string(), "batch-rank.ir".to_string())];
        store.trust_host("rank-source-one.ir").unwrap();
        store
            .link_hosts("batch-rank.ir", "rank-source-one.ir")
            .unwrap();
        let signals = store.search_rank_signals(&candidates, false).unwrap();
        let signal = signals.get(url).unwrap();
        let legacy = store.ranking_info(url).unwrap().unwrap();
        assert_eq!(signal.title, legacy.0);
        assert_eq!(signal.published, legacy.1);
        assert_eq!(signal.inbound_sites, 1);
        assert_eq!(
            signal.inbound_sites,
            store.inbound_sites("batch-rank.ir").unwrap()
        );
        assert!(
            (signal.rank_factor - store.rank_factor(url, "batch-rank.ir", false).unwrap()).abs()
                < 1e-6
        );

        // A newly observed link invalidates the cached authority count at once.
        store.trust_host("rank-source-two.ir").unwrap();
        store
            .link_hosts("batch-rank.ir", "rank-source-two.ir")
            .unwrap();
        let refreshed = store.search_rank_signals(&candidates, false).unwrap();
        assert_eq!(refreshed[url].inbound_sites, 2);

        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn unrated_sites_do_not_contribute_link_authority() {
        let dir = std::env::temp_dir().join(format!("paida-unrated-link-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Store::open(&dir).unwrap();
        let url = "https://target-authority.ir/page";
        store.enqueue(url, "target-authority.ir", 1).unwrap();
        store
            .save_page(
                &Doc {
                    url: url.into(),
                    title: "صفحه مقصد".into(),
                    description: String::new(),
                    text: "متن آزمایشی صفحه مقصد برای سنجش اعتبار لینک".into(),
                    published: None,
                    outbound_links: 0,
                    ext_links: None,
                    text_chars: 40,
                },
                200,
            )
            .unwrap();
        store
            .link_hosts("target-authority.ir", "unknown-source.ir")
            .unwrap();

        let candidates = vec![(url.to_string(), "target-authority.ir".to_string())];
        let unknown = store.search_rank_signals(&candidates, false).unwrap();
        assert_eq!(unknown[url].inbound_sites, 0);
        assert_eq!(store.inbound_sites("target-authority.ir").unwrap(), 0);

        store
            .db
            .execute(
                "INSERT INTO site_ratings(host,spam,quality,pages,trust,distrust,copied)
                 VALUES('unknown-source.ir',1,80,10,0,0,0)",
                [],
            )
            .unwrap();
        // Direct SQL changes bypass refresh_spam_sites' cache invalidation.
        clear_inbound_site_cache();
        let clean = store.search_rank_signals(&candidates, false).unwrap();
        assert_eq!(clean[url].inbound_sites, 1);
        assert_eq!(store.inbound_sites("target-authority.ir").unwrap(), 1);

        store
            .db
            .execute(
                "UPDATE site_ratings SET spam=?1 WHERE host='unknown-source.ir'",
                [spam::SITE_SPAM],
            )
            .unwrap();
        // This direct SQL mutation bypasses refresh_spam_sites' cache invalidation.
        clear_inbound_site_cache();
        let spam_source = store.search_rank_signals(&candidates, false).unwrap();
        assert_eq!(spam_source[url].inbound_sites, 0);
        assert_eq!(store.inbound_sites("target-authority.ir").unwrap(), 0);

        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn expired_links_stop_contributing_until_observed_again() {
        let dir = std::env::temp_dir().join(format!("paida-link-freshness-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Store::open(&dir).unwrap();
        store.trust_host("trusted-source.ir").unwrap();
        store.link_hosts("target.ir", "trusted-source.ir").unwrap();
        store
            .db
            .execute(
                "UPDATE host_links SET last_seen=?1 WHERE target='target.ir' AND source='trusted-source.ir'",
                [now() - LINK_ACTIVE_SECS - 1],
            )
            .unwrap();
        assert_eq!(store.inbound_sites("target.ir").unwrap(), 0);

        store.link_hosts("target.ir", "trusted-source.ir").unwrap();
        assert_eq!(store.inbound_sites("target.ir").unwrap(), 1);

        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn refreshing_one_source_page_does_not_remove_other_page_anchors() {
        let dir = std::env::temp_dir().join(format!("paida-page-anchors-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Store::open(&dir).unwrap();
        let target = "https://target-anchors.ir/article";
        store.enqueue(target, "target-anchors.ir", 1).unwrap();
        store
            .save_page(
                &Doc {
                    url: target.into(),
                    title: "صفحه هدف".into(),
                    description: String::new(),
                    text: "متن صفحه هدف برای بررسی anchor ها".into(),
                    published: None,
                    outbound_links: 0,
                    ext_links: None,
                    text_chars: 35,
                },
                200,
            )
            .unwrap();

        store
            .replace_page_anchors(
                "https://source-anchors.ir/one",
                "source-anchors.ir",
                &[(target.to_string(), "متن لینک اول".to_string())],
            )
            .unwrap();
        store
            .replace_page_anchors(
                "https://source-anchors.ir/two",
                "source-anchors.ir",
                &[(target.to_string(), "متن لینک دوم".to_string())],
            )
            .unwrap();
        let observations: i64 = store
            .db
            .query_row(
                "SELECT COUNT(*) FROM anchor_observations WHERE target=?1",
                [target],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(observations, 2);

        store
            .replace_page_anchors("https://source-anchors.ir/one", "source-anchors.ir", &[])
            .unwrap();
        assert_eq!(
            store.anchors(target).unwrap(),
            vec!["متن لینک دوم".to_string()]
        );

        store
            .replace_page_anchors("https://source-anchors.ir/two", "source-anchors.ir", &[])
            .unwrap();
        assert!(store.anchors(target).unwrap().is_empty());

        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn due_takes_turns_between_hosts() {
        let dir = std::env::temp_dir().join(format!("paida-due-{}", std::process::id()));
        let store = Store::open(&dir).unwrap();
        for host in ["a.ir", "b.ir"] {
            store.add_seed(host, &format!("https://{host}/")).unwrap();
            for i in 0..3 {
                store
                    .enqueue(&format!("https://{host}/{i}"), host, 1)
                    .unwrap();
            }
        }
        let due = store.due(2, 10).unwrap();
        let hosts: Vec<&str> = due.iter().map(|d| d.1.as_str()).collect();
        assert_eq!(hosts, ["a.ir", "b.ir", "a.ir", "b.ir"]);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
