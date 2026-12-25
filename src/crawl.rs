//! Polite crawler: one task per site, sequential within a site. A site is
//! rescheduled as soon as its task ends, so slow sites do not hold up others.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::Result;
use texting_robots::{Robot, get_robots_url};
use tokio::task::JoinSet;
use url::Url;

use crate::extract::{Page, decode, extract, normalize_url};
use crate::fetch::{Fetcher, Response};
use crate::lang;
use crate::priority::{self, Line};
use crate::sitemap;
use crate::spam;
use crate::store::{Doc, Store, now};

pub struct Options {
    pub max_pages: usize,
    pub max_depth: u32,
    pub concurrency: usize,
    pub delay: Duration,
    /// No new work is started after this long.
    pub deadline: Option<Duration>,
    /// Stop starting crawl work before the data directory reaches this size.
    pub max_disk_bytes: Option<u64>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            max_pages: 1000,
            max_depth: 4,
            concurrency: 32,
            delay: Duration::from_secs(1),
            deadline: None,
            max_disk_bytes: None,
        }
    }
}

pub fn add_seed(store: &Store, line: &str) -> Result<()> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return Ok(());
    }
    let full = if line.contains("://") {
        line.to_string()
    } else {
        format!("https://{line}/")
    };
    let url = normalize_url(Url::parse(&full)?);
    let host = url
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("no host: {line}"))?;
    store.add_seed(host, url.as_str())
}

/// A seed from the seed file: crawled whatever its language looks like.
pub fn add_trusted_seed(store: &Store, line: &str) -> Result<()> {
    add_seed(store, line)?;
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return Ok(());
    }
    let full = if line.contains("://") {
        line.to_string()
    } else {
        format!("https://{line}/")
    };
    match Url::parse(&full)?.host_str() {
        Some(host) => store.trust_host(host),
        None => Ok(()),
    }
}

/// Stored pages looked at to judge a site, and how many are needed.
const LANGUAGE_SAMPLE: usize = 5;
const LANGUAGE_MIN_PAGES: usize = 3;

/// `.ir` sites and those in the seed file are taken as they are.
fn needs_language_check(store: &Store, host: &str) -> Result<bool> {
    Ok(!host.ends_with(".ir") && !store.is_trusted(host)?)
}

/// Where a site's front page usually is, also after a language redirect.
fn is_front_page(url: &Url) -> bool {
    matches!(url.path().trim_end_matches('/'), "" | "/en" | "/en-us")
}

/// Drops sites seeded before languages were checked.
fn drop_foreign_sites(store: &Store) -> Result<()> {
    for host in store.hosts()? {
        if !needs_language_check(store, &host)? {
            continue;
        }
        let mut judged = Vec::new();
        for url in store.sample_pages(&host, LANGUAGE_SAMPLE)? {
            if let Some(d) = store.doc(&url)? {
                judged.extend(lang::is_persian(&[&d.title, &d.description, &d.text]));
            }
        }
        if judged.len() >= LANGUAGE_MIN_PAGES && !judged.contains(&true) {
            store.reject_host(&host)?;
        }
    }
    Ok(())
}

/// Sites checked by hand and found not worth crawling, such as other search
/// engines. Their stored pages are kept.
const BLOCKED_SITES: [&str; 1] = ["search.bertina.ir"];

fn is_blocked(host: &str) -> bool {
    BLOCKED_SITES.contains(&site_key(host))
}

/// Global platforms that are linked from everywhere and are not Iranian sites.
const GLOBAL_PLATFORMS: [&str; 14] = [
    "amazon.com",
    "apple.com",
    "bing.com",
    "cloudflare.com",
    "facebook.com",
    "github.com",
    "google.com",
    "instagram.com",
    "linkedin.com",
    "microsoft.com",
    "twitter.com",
    "whatsapp.com",
    "x.com",
    "youtube.com",
];
/// A `.com` host needs links from this many sites before it is crawled.
const COM_MIN_LINKS: i64 = 3;

fn worth_seeding(host: &str, links: i64) -> bool {
    if is_blocked(host) || spam::is_spam_host(host) {
        return false;
    }
    if host.ends_with(".ir") {
        return true;
    }
    let global = GLOBAL_PLATFORMS
        .iter()
        .any(|d| host == *d || host.ends_with(&format!(".{d}")));
    host.ends_with(".com") && links >= COM_MIN_LINKS && !global
}

/// Turns up to `limit` discovered hosts into seeds, most linked first.
pub fn expand(store: &Store, limit: usize) -> Result<usize> {
    let mut added = 0;
    for (host, links) in store.candidates()? {
        if added >= limit {
            break;
        }
        if store.is_spam_site(&host)? {
            continue;
        }
        // Skip a `www.` or bare twin of a site already being crawled.
        let twin = match host.strip_prefix("www.") {
            Some(bare) => bare.to_string(),
            None => format!("www.{host}"),
        };
        if !worth_seeding(&host, links) || store.is_seed(&twin)? {
            continue;
        }
        store.add_discovered_seed(&host, &format!("https://{host}/"))?;
        added += 1;
    }
    Ok(added)
}

/// Detect common anti-bot interstitials without attempting to bypass them.
fn is_challenge(title: &str, text: &str) -> bool {
    const BODY_MARKS: [&str; 8] = [
        "Transferring to the website",
        "Checking your browser before accessing",
        "Checking if the site connection is secure",
        "Enable JavaScript and cookies to continue",
        "Verify you are human",
        "Incapsula incident ID",
        "Pardon Our Interruption",
        "Attention Required! | Cloudflare",
    ];
    const TITLE_MARKS: [&str; 3] = ["Just a moment", "Access denied", "Attention Required"];
    text.len() < 4_000
        && ((title.is_empty() && BODY_MARKS.iter().any(|m| text.contains(m)))
            || TITLE_MARKS.iter().any(|m| title.contains(m)))
}

/// Drops interstitials that were stored as pages before they were recognised.
fn drop_stored_challenges(store: &Store) -> Result<()> {
    for url in store.untitled_pages()? {
        if let Some(doc) = store.doc(&url)?
            && is_challenge(&doc.title, &doc.text)
        {
            store.remove(&url, 200, "bot challenge")?;
        }
    }
    Ok(())
}

enum Outcome {
    Challenge(u16),
    Unreachable(String),
    Page(Box<Page>, u16),
    Redirect(Url),
    Gone(u16, &'static str),
    Failed(String),
    /// The site asks for a pause, for this many seconds if it says so.
    Throttled(Option<u64>),
}

enum Rules {
    AllowAll,
    /// robots.txt could not be had, so nothing may be fetched. Says why.
    DenyAll(String),
    Parsed(Box<Robot>),
}

impl Rules {
    /// Rules from a kept robots.txt; an empty one allows everything.
    fn from_body(body: &[u8]) -> Option<Self> {
        if body.is_empty() {
            return Some(Self::AllowAll);
        }
        Robot::new("PaidaBot", body)
            .ok()
            .map(|r| Self::Parsed(Box::new(r)))
    }

    /// The rules, and the robots.txt text to keep (empty when everything is
    /// allowed). Nothing is kept when robots.txt could not be had.
    async fn load(fetcher: &Fetcher, page: &Url) -> (Self, Option<Vec<u8>>) {
        let Ok(mut url) = get_robots_url(page.as_str())
            .map_err(|_| ())
            .and_then(|u| Url::parse(&u).map_err(|_| ()))
        else {
            return (Self::DenyAll("no robots.txt address".into()), None);
        };
        for _ in 0..5 {
            match fetcher.get(&url).await {
                Ok(Response::Page { body, .. }) => {
                    return match Robot::new("PaidaBot", &body) {
                        Ok(r) => (Self::Parsed(Box::new(r)), Some(body)),
                        Err(_) => (Self::DenyAll("cannot be parsed".into()), None),
                    };
                }
                Ok(Response::Redirect(next)) => url = next,
                Ok(Response::Status(s)) if s == 408 || s == 425 || s >= 500 => {
                    return (Self::DenyAll(format!("HTTP {s}")), None);
                }
                Ok(Response::Status(s)) if (400..500).contains(&s) => {
                    return (Self::AllowAll, Some(Vec::new()));
                }
                Ok(Response::Status(s)) => return (Self::DenyAll(format!("HTTP {s}")), None),
                Ok(Response::Throttled(_)) => {
                    return (Self::DenyAll("HTTP 429 or 503".into()), None);
                }
                Err(e) => return (Self::DenyAll(e.root_cause().to_string()), None),
            }
        }
        (Self::DenyAll("too many redirects".into()), None)
    }

    fn allowed(&self, url: &Url) -> bool {
        match self {
            Self::AllowAll => true,
            Self::DenyAll(_) => false,
            Self::Parsed(r) => r.allowed(url.as_str()),
        }
    }

    fn delay(&self) -> Option<Duration> {
        match self {
            Self::Parsed(r) => r
                .delay
                .filter(|d| d.is_finite() && *d > 0.0)
                .map(|d| Duration::from_secs_f32(d.min(30.0))),
            _ => None,
        }
    }
}

async fn visit(fetcher: &Fetcher, url: &Url) -> Outcome {
    match fetcher.get(url).await {
        Ok(Response::Redirect(next)) => Outcome::Redirect(normalize_url(next)),
        Ok(Response::Status(s @ (404 | 410))) => Outcome::Gone(s, "gone"),
        Ok(Response::Status(403)) => Outcome::Challenge(403),
        Ok(Response::Status(s)) => Outcome::Failed(format!("HTTP {s}")),
        Ok(Response::Throttled(wait)) => Outcome::Throttled(wait),
        Ok(Response::Page {
            body,
            charset,
            content_type,
            robots,
        }) => {
            if !content_type.contains("html") {
                return Outcome::Gone(200, "not HTML");
            }
            let mut page = extract(url, &decode(&body, charset.as_deref()));
            for value in &robots {
                page.apply_robots_header(value);
            }
            if is_challenge(&page.title, &page.text) {
                return Outcome::Challenge(200);
            }
            Outcome::Page(Box::new(page), 200)
        }
        Err(e) => Outcome::Failed(format!("{e:#}")),
    }
}

/// URLs handed to one task.
const BATCH: usize = 10;
/// A discovered domain gets this many page requests before joining normal crawl.
const NEW_DOMAIN_TRIAL_REQUESTS: usize = 5;
/// Page requests per established-site turn while discovery trials are active.
const ESTABLISHED_TRIAL_BATCH: usize = BATCH - 1;
/// With a longer crawl delay than this, a task fetches only one URL.
const SLOW_DELAY: Duration = Duration::from_secs(2);

/// Redirects followed in a row before the chain is given up.
const MAX_REDIRECTS: u32 = 5;
/// Turns after which a site's weight is worked out again.
const WEIGHT_TURNS: u32 = 20;

/// robots.txt rules per origin (scheme + host + port).
type RuleCache = HashMap<String, Rules>;
/// robots.txt files fetched, as (origin, text), to be kept.
type Robots = Vec<(String, Vec<u8>)>;

/// How long a kept robots.txt is used before it is fetched again.
const ROBOTS_TTL_SECS: i64 = 24 * 3600;
/// Failures in a row after which a site is left alone for a while.
const MAX_FAILURES_IN_A_ROW: u32 = 3;
const FAILING_PAUSE_SECS: i64 = 30 * 60;
const THROTTLED_PAUSE_SECS: i64 = 15 * 60;
/// Sitemaps read at once; the rest of the slots go to pages.
const SITEMAP_TASKS: usize = 24;
/// Sitemap discovery is a bounded background lane, not the whole crawl job.
const MIN_SITEMAP_HOSTS_PER_RUN: usize = 8;
const MAX_SITEMAP_HOSTS_PER_RUN: usize = 64;
fn sitemap_hosts_per_run(concurrency: usize) -> usize {
    concurrency
        .saturating_mul(4)
        .clamp(MIN_SITEMAP_HOSTS_PER_RUN, MAX_SITEMAP_HOSTS_PER_RUN)
}

/// What one turn of a site brought back.
struct HostRun {
    results: Vec<(Url, u32, Outcome)>,
    /// Page-queue slots consumed, including throttled requests.
    attempted: usize,
    /// Of the attempted URLs, those selected from the revisit queue.
    attempted_revisits: usize,
    rules: RuleCache,
    robots: Robots,
    /// Seconds to leave the site alone, when it is failing or refusing.
    pause: Option<i64>,
}

/// The kept rules of a site that are still fresh.
fn saved_rules(store: &Store, site: &str) -> Result<RuleCache> {
    let mut rules = RuleCache::new();
    for (origin, body) in store.robots(site, now() - ROBOTS_TTL_SECS)? {
        if let Some(r) = Rules::from_body(&body) {
            rules.insert(origin, r);
        }
    }
    Ok(rules)
}

async fn crawl_host(
    fetcher: Fetcher,
    jobs: Vec<(Url, u32, bool)>,
    delay: Duration,
    mut rules: RuleCache,
) -> HostRun {
    let mut run = HostRun {
        results: Vec::new(),
        attempted: 0,
        attempted_revisits: 0,
        rules: RuleCache::new(),
        robots: Robots::new(),
        pause: None,
    };
    let mut failures = 0;
    for (url, depth, revisit) in jobs {
        run.attempted += 1;
        if revisit {
            run.attempted_revisits += 1;
        }
        let origin = url.origin().ascii_serialization();
        if !rules.contains_key(&origin) {
            let (loaded, body) = Rules::load(&fetcher, &url).await;
            if let Some(body) = body {
                run.robots.push((origin.clone(), body));
            }
            rules.insert(origin.clone(), loaded);
            tokio::time::sleep(delay).await;
        }
        let r = &rules[&origin];
        let slow = r.delay().is_some_and(|d| d > SLOW_DELAY);
        if let Rules::DenyAll(why) = r {
            // One URL records it; the rest of the host waits.
            let why = format!("robots.txt unavailable: {why}");
            run.results.push((url, depth, Outcome::Unreachable(why)));
            break;
        }
        let outcome = if !r.allowed(&url) {
            Outcome::Gone(0, "blocked by robots.txt")
        } else {
            let outcome = visit(&fetcher, &url).await;
            tokio::time::sleep(r.delay().map_or(delay, |d| d.max(delay))).await;
            outcome
        };
        // The URL stays due; the site is left alone for a while.
        if let Outcome::Throttled(wait) = outcome {
            let secs = wait.map_or(THROTTLED_PAUSE_SECS, |s| (s.min(86_400) as i64).max(60));
            run.pause = Some(secs);
            break;
        }
        let challenged = matches!(outcome, Outcome::Challenge(_));
        failures = if matches!(outcome, Outcome::Failed(_)) {
            failures + 1
        } else {
            0
        };
        run.results.push((url, depth, outcome));
        if failures >= MAX_FAILURES_IN_A_ROW {
            run.pause = Some(FAILING_PAUSE_SECS);
            break;
        }
        if slow || challenged {
            break;
        }
    }
    // An unreachable robots.txt may be temporary: ask again next time.
    rules.retain(|_, r| !matches!(r, Rules::DenyAll(_)));
    run.rules = rules;
    run
}

const SITEMAP_FETCHES: usize = 10;
const SITEMAP_URLS: usize = 2000;
const SITEMAP_BYTES: usize = 10 * 1024 * 1024;

/// Page URLs listed by the sitemaps of the site at `root`, same site only.
/// The retry flag keeps temporary failures from being marked as a completed pass.
async fn read_sitemaps(
    mut fetcher: Fetcher,
    root: Url,
    delay: Duration,
    mut saved: RuleCache,
) -> (Vec<Url>, bool, Option<i64>, RuleCache, Robots) {
    let origin = root.origin().ascii_serialization();
    let (rules, body) = match saved.remove(&origin) {
        Some(rules) => (rules, None),
        None => Rules::load(&fetcher, &root).await,
    };
    let robots: Robots = body.map(|b| (origin.clone(), b)).into_iter().collect();
    if matches!(rules, Rules::DenyAll(_)) {
        return (Vec::new(), true, None, RuleCache::new(), robots);
    }
    let host = root.host_str().unwrap_or_default().to_string();
    let mut queue: Vec<Url> = match &rules {
        Rules::Parsed(r) => r
            .sitemaps
            .iter()
            .filter_map(|s| root.join(s).ok())
            .collect(),
        _ => Vec::new(),
    };
    if queue.is_empty() {
        queue.extend(root.join("/sitemap.xml").ok());
    }
    queue.reverse();
    fetcher.max_bytes = SITEMAP_BYTES;
    let delay = rules.delay().map_or(delay, |d| d.max(delay));
    let mut pages = Vec::new();
    let mut retry = false;
    let mut retry_after = None;
    for _ in 0..SITEMAP_FETCHES {
        let Some(url) = queue.pop() else { break };
        if !url.host_str().is_some_and(|h| same_site(h, &host)) || !rules.allowed(&url) {
            continue;
        }
        tokio::time::sleep(delay).await;
        match fetcher.get(&url).await {
            Ok(Response::Redirect(next)) => queue.push(next),
            Ok(Response::Page { body, charset, .. }) => {
                let body = sitemap::unpack(&body, SITEMAP_BYTES);
                let found = sitemap::parse(&decode(&body, charset.as_deref()));
                let urls = found
                    .locations
                    .iter()
                    .filter_map(|l| Url::parse(l).ok())
                    .map(normalize_url);
                if found.is_index {
                    let mut children: Vec<Url> = urls.take(SITEMAP_FETCHES).collect();
                    children.reverse();
                    queue.extend(children);
                } else {
                    pages.extend(
                        urls.filter(|u| u.host_str().is_some_and(|h| same_site(h, &host)))
                            .take(SITEMAP_URLS - pages.len()),
                    );
                }
            }
            Ok(Response::Throttled(wait)) => {
                retry = true;
                retry_after = wait.map(|seconds| (seconds.min(86_400) as i64).max(60));
            }
            Ok(Response::Status(status)) if status == 408 || status == 425 || status >= 500 => {
                retry = true;
            }
            Ok(Response::Status(_)) => {}
            Err(_) => retry = true,
        }
        if pages.len() >= SITEMAP_URLS {
            break;
        }
    }
    // Hand the rules on, so robots.txt is not fetched twice.
    let cache = RuleCache::from([(origin, rules)]);
    (pages, retry, retry_after, cache, robots)
}

/// Queues the pages that a seed site lists in its sitemaps.
fn queue_sitemap_pages(store: &Store, host: &str, pages: Vec<Url>, max_depth: u32) -> Result<()> {
    for url in pages {
        // `www.` and the bare name are one site.
        if let Some(h) = url.host_str()
            && h != host
            && !store.is_seed(h)?
            && !store.is_foreign(h)?
        {
            store.add_discovered_seed(h, url.join("/")?.as_str())?;
        }
        follow(store, &url, 1, max_depth, host)?;
    }
    Ok(())
}

enum Done {
    Sitemap {
        host: String,
        pages: Vec<Url>,
        retry: bool,
        retry_after: Option<i64>,
        rules: RuleCache,
        robots: Robots,
    },
    Batch {
        site: String,
        sent: usize,
        new_domain: bool,
        run: HostRun,
    },
}

fn follow(store: &Store, url: &Url, depth: u32, max_depth: u32, from: &str) -> Result<()> {
    let Some(host) = url.host_str() else {
        return Ok(());
    };
    // Links to seeds count too: ranking uses them.
    // A spam site's links must not raise anyone's rank.
    if !same_site(host, from) && !spam::is_spam_host(from) {
        store.link_hosts(host, site_key(from))?;
    }
    if !store.is_seed(host)? {
        store.discover_host(host)?;
    } else if depth <= max_depth && url.as_str().len() <= 2000 {
        store.enqueue(url.as_str(), host, depth)?;
    }
    Ok(())
}

/// Keeps what other sites call the pages they link to.
fn record_anchors(store: &Store, from: &Url, page: &Page) -> Result<()> {
    let Some(source) = from.host_str() else {
        return Ok(());
    };
    if spam::is_spam_host(source) {
        store.replace_page_anchors(from.as_str(), site_key(source), &[])?;
        return Ok(());
    }
    let mut current = Vec::new();
    for (target, text) in &page.anchors {
        let Some(host) = target.host_str() else {
            continue;
        };
        // Only sites that are crawled, so the table stays small.
        if !same_site(host, source) && store.is_seed(host)? {
            current.push((target.to_string(), text.clone()));
        }
    }
    store.replace_page_anchors(from.as_str(), site_key(source), &current)
}

/// `example.ir` and `www.example.ir` are one site.
fn site_key(host: &str) -> &str {
    host.strip_prefix("www.").unwrap_or(host)
}

fn same_site(a: &str, b: &str) -> bool {
    site_key(a) == site_key(b)
}

/// Puts sites that got new URLs in line, unless they are already there.
fn enqueue_sites(store: &Store, new_line: &mut Line, line: &mut Line) -> Result<()> {
    for host in store.take_queued() {
        let site = site_key(&host).to_string();
        if store.is_trial_domain(&site)? {
            new_line.push(site);
        } else {
            line.push(site);
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum QueueKind {
    Established,
    Trial,
}

/// Choose a queue using page-request weights, not task or batch counts.
/// A trial request is due after nine established requests. If no established
/// work remains, trials may use otherwise idle capacity.
fn next_queue(
    established_ready: bool,
    trial_ready: bool,
    established_inflight: usize,
    established_reserved: usize,
    trial_reserved: usize,
) -> Option<QueueKind> {
    if trial_ready && established_reserved / 9 > trial_reserved {
        return Some(QueueKind::Trial);
    }
    if established_ready {
        return Some(QueueKind::Established);
    }
    if trial_ready && established_inflight == 0 {
        return Some(QueueKind::Trial);
    }
    None
}

/// A site's weight, remembered for some turns.
fn site_weight(
    store: &Store,
    weights: &mut HashMap<String, (f64, u32)>,
    site: &str,
) -> Result<f64> {
    if let Some((weight, left)) = weights.get_mut(site)
        && *left > 0
    {
        *left -= 1;
        return Ok(*weight);
    }
    let mut weight = priority::weight(&store.site_stats(site)?);
    // Read rarely, not never: a cleaned up site can earn its way back.
    if store.is_spam_site(site)? {
        weight *= 0.2;
    }
    weights.insert(site.to_string(), (weight, WEIGHT_TURNS));
    Ok(weight)
}

/// Returns the number of URLs attempted.
fn directory_bytes(path: &Path) -> Result<u64> {
    let canonical = std::fs::canonicalize(path)?;
    fn walk(path: &Path) -> Result<u64> {
        let metadata = std::fs::symlink_metadata(path)?;
        if metadata.file_type().is_symlink() {
            return Ok(0);
        }
        if metadata.is_file() {
            return Ok(metadata.len());
        }
        if !metadata.is_dir() {
            return Ok(0);
        }
        let mut total = 0u64;
        for entry in std::fs::read_dir(path)? {
            total = total.saturating_add(walk(&entry?.path())?);
        }
        Ok(total)
    }
    walk(&canonical)
}

pub async fn crawl(store: &Store, fetcher: &Fetcher, opts: &Options) -> Result<usize> {
    let started = Instant::now();
    drop_foreign_sites(store)?;
    for host in BLOCKED_SITES {
        store.reject_host(host)?;
    }
    // Sites seeded before their names were known as spam. Their pages stay.
    let seed_hosts = store.hosts()?;
    for host in &seed_hosts {
        if spam::is_spam_host(host) && !store.is_trusted(host)? {
            store.reject_host(host)?;
        }
    }
    // Sitemap discovery gets a small, rotating budget per run. Without this
    // cap, thousands of due seed sitemaps can consume the whole job before a
    // single page URL is attempted.
    let sitemap_batch_limit = sitemap_hosts_per_run(opts.concurrency.max(1));
    let sitemap_due_total = if opts.max_depth == 0 {
        0
    } else {
        store.sitemap_due_count()?
    };
    let mut pending: VecDeque<String> = if opts.max_depth == 0 {
        VecDeque::new()
    } else {
        store.sitemap_due(sitemap_batch_limit)?.into()
    };
    let mut reading = 0;
    drop_stored_challenges(store)?;
    // Sites waiting for a turn. All hosts are scanned once, here; after that
    // only the site whose turn it is gets queried.
    let mut scheduling = std::time::Instant::now();
    // Positions are kept between runs, so no run starts from the same sites.
    let turns = store.turns()?;
    let mut line = Line::new(turns.clone());
    let mut new_line = Line::new(turns);
    let mut sites: Vec<String> = Vec::new();
    let mut new_sites: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for (_, host, _) in store.due(1, usize::MAX)? {
        let site = site_key(&host).to_string();
        if seen.insert(site.clone()) {
            if store.is_trial_domain(&site)? {
                new_sites.push(site);
            } else {
                sites.push(site);
            }
        }
    }
    let page_due_sites = sites.len() + new_sites.len();
    line.start(sites);
    new_line.start(new_sites);
    eprintln!(
        "crawl queue: seed_hosts={} page_due_sites={} sitemap_due_hosts={} sitemap_selected={} sitemap_limit={}",
        seed_hosts.len(),
        page_due_sites,
        sitemap_due_total,
        pending.len(),
        sitemap_batch_limit
    );
    if page_due_sites == 0 && sitemap_due_total > 0 {
        eprintln!(
            "crawl queue reason: no page URL is currently due; this run will perform only a bounded sitemap-discovery batch."
        );
    } else if page_due_sites == 0 && sitemap_due_total == 0 {
        eprintln!("crawl queue reason: no page URL or sitemap host is currently due.");
    }
    let mut weights: HashMap<String, (f64, u32)> = HashMap::new();
    let mut scheduled = scheduling.elapsed();
    store.take_queued();
    // URLs attempted or in flight, split by established and trial domains.
    let mut reserved = 0;
    let mut reserved_existing = 0;
    let mut reserved_new = 0;
    let mut existing_inflight = 0;
    let mut new_inflight = 0;
    let mut actual_revisits = 0usize;
    let mut actual_new_pages = 0usize;
    let mut actual_new_domains = 0usize;
    let mut cache: HashMap<String, RuleCache> = HashMap::new();
    let mut busy: HashSet<String> = HashSet::new();
    let mut tasks = JoinSet::new();
    let stop_at = opts.deadline.map(|d| started + d);
    let over = || stop_at.is_some_and(|t| std::time::Instant::now() >= t);
    let mut sitemap_turn = true;
    let mut last_disk_check = Instant::now();
    let mut disk_check_due = true;
    let disk_limit = opts
        .max_disk_bytes
        .map(|limit| limit.saturating_mul(95) / 100);
    loop {
        if disk_check_due || last_disk_check.elapsed() >= Duration::from_secs(10) {
            disk_check_due = false;
            last_disk_check = Instant::now();
            if let Some(limit) = disk_limit {
                let used = directory_bytes(store.data_dir())?;
                if used >= limit {
                    eprintln!(
                        "crawl stopped at the disk safety threshold: used={} bytes, configured_limit={} bytes",
                        used,
                        opts.max_disk_bytes.unwrap_or(limit)
                    );
                    break;
                }
            }
        }
        // Sitemaps must not occupy every worker while page queues are ready.
        // With one worker, alternate sitemap and page work rather than starving
        // either class; with more workers, reserve most slots for page batches.
        let page_work_waiting =
            !line.is_empty() || !new_line.is_empty() || existing_inflight > 0 || new_inflight > 0;
        let sitemap_limit = if page_work_waiting {
            if opts.concurrency == 1 {
                let allow = sitemap_turn;
                sitemap_turn = !sitemap_turn;
                if allow { 1 } else { 0 }
            } else {
                SITEMAP_TASKS.min((opts.concurrency / 4).max(1))
            }
        } else {
            SITEMAP_TASKS.min(opts.concurrency)
        };
        // A site is busy while its sitemap is read, so it sees one request at a time.
        for _ in 0..pending.len() {
            if tasks.len() >= opts.concurrency
                || reading >= sitemap_limit
                || reserved >= opts.max_pages
                || over()
            {
                break;
            }
            let Some(host) = pending.pop_front() else {
                break;
            };
            let site = site_key(&host).to_string();
            if busy.contains(&site) {
                pending.push_back(host);
                continue;
            }
            // The seed URL carries the scheme and port to use.
            let Some(root) = store.root_url(&host)?.and_then(|u| Url::parse(&u).ok()) else {
                continue;
            };
            busy.insert(site);
            reading += 1;
            let (fetcher, delay) = (fetcher.clone(), opts.delay);
            let saved = saved_rules(store, site_key(&host))?;
            tasks.spawn(async move {
                let (pages, retry, retry_after, rules, robots) =
                    read_sitemaps(fetcher, root, delay, saved).await;
                Done::Sitemap {
                    host,
                    pages,
                    retry,
                    retry_after,
                    rules,
                    robots,
                }
            });
        }
        scheduling = std::time::Instant::now();
        // Fill every available task slot. Queue selection is weighted by
        // page requests (9 established : 1 trial), while each site's own Line
        // continues to enforce its quality/volume weight.
        let mut held = Vec::new();
        let mut held_new = Vec::new();
        while tasks.len() < opts.concurrency && reserved < opts.max_pages && !over() {
            let choice = next_queue(
                !line.is_empty(),
                !new_line.is_empty(),
                existing_inflight,
                reserved_existing,
                reserved_new,
            );
            let Some(choice) = choice else {
                break;
            };
            match choice {
                QueueKind::Established => {
                    let Some((at, site)) = line.pop() else {
                        break;
                    };
                    if busy.contains(&site) {
                        held.push(site);
                        continue;
                    }
                    let trial_active = !new_line.is_empty() || new_inflight > 0;
                    let limit = (if trial_active {
                        ESTABLISHED_TRIAL_BATCH
                    } else {
                        BATCH
                    })
                    .min(opts.max_pages - reserved);
                    let revisit_limit = match limit {
                        9 | 10 => 3,
                        n => n * 3 / 10,
                    };
                    let due = store.due_site_balanced(&site, limit, revisit_limit)?;
                    let mut jobs = Vec::with_capacity(due.len());
                    for (url, depth, revisit) in due {
                        match Url::parse(&url) {
                            Ok(parsed) => jobs.push((parsed, depth, revisit)),
                            Err(e) => store.fail(&url, &e.to_string())?,
                        }
                    }
                    if jobs.is_empty() {
                        continue;
                    }
                    let sent = jobs.len();
                    reserved += sent;
                    reserved_existing += sent;
                    existing_inflight += sent;
                    busy.insert(site.clone());
                    let weight = site_weight(store, &mut weights, &site)?;
                    let next = line.served(&site, at, weight);
                    store.save_turn(&site, next)?;
                    new_line.sync_turn(&site, next);
                    let mut rules = cache.remove(&site).unwrap_or_default();
                    if rules.is_empty() {
                        rules = saved_rules(store, &site)?;
                    }
                    let (fetcher, delay) = (fetcher.clone(), opts.delay);
                    tasks.spawn(async move {
                        let run = crawl_host(fetcher, jobs, delay, rules).await;
                        Done::Batch {
                            site,
                            sent,
                            new_domain: false,
                            run,
                        }
                    });
                }
                QueueKind::Trial => {
                    let Some((at, site)) = new_line.pop() else {
                        break;
                    };
                    if busy.contains(&site) {
                        held_new.push(site);
                        continue;
                    }
                    if !store.is_trial_domain(&site)? {
                        line.push(site);
                        continue;
                    }
                    // One URL per trial turn keeps the global 10% share
                    // independent of the number of URLs found for that host.
                    let mut jobs = Vec::new();
                    for (url, depth) in store.due_site(&site, 1)? {
                        match Url::parse(&url) {
                            Ok(parsed) => jobs.push((parsed, depth, false)),
                            Err(e) => store.fail(&url, &e.to_string())?,
                        }
                    }
                    if jobs.is_empty() {
                        continue;
                    }
                    let sent = jobs.len();
                    reserved += sent;
                    reserved_new += sent;
                    new_inflight += sent;
                    busy.insert(site.clone());
                    let weight = site_weight(store, &mut weights, &site)?;
                    let next = new_line.served(&site, at, weight);
                    store.save_turn(&site, next)?;
                    line.sync_turn(&site, next);
                    let mut rules = cache.remove(&site).unwrap_or_default();
                    if rules.is_empty() {
                        rules = saved_rules(store, &site)?;
                    }
                    let (fetcher, delay) = (fetcher.clone(), opts.delay);
                    tasks.spawn(async move {
                        let run = crawl_host(fetcher, jobs, delay, rules).await;
                        Done::Batch {
                            site,
                            sent,
                            new_domain: true,
                            run,
                        }
                    });
                }
            }
        }
        for site in held {
            line.push(site);
        }
        for site in held_new {
            new_line.push(site);
        }
        scheduled += scheduling.elapsed();
        let Some(finished) = tasks.join_next().await else {
            break;
        };
        let (site, sent, new_domain, run) = match finished? {
            Done::Sitemap {
                host,
                pages,
                retry,
                retry_after,
                rules,
                robots,
            } => {
                let site = site_key(&host).to_string();
                for (origin, body) in robots {
                    store.save_robots(&origin, &body)?;
                }
                busy.remove(&site);
                cache.entry(site).or_default().extend(rules);
                // Keep any pages found before a temporary failure. Retrying
                // the sitemap must not discard discoveries from this pass.
                store.begin()?;
                queue_sitemap_pages(store, &host, pages, opts.max_depth)?;
                if retry {
                    store.sitemap_later(&host, retry_after.unwrap_or(6 * 3600))?;
                } else {
                    store.sitemap_done(&host)?;
                }
                store.commit()?;
                enqueue_sites(store, &mut new_line, &mut line)?;
                reading -= 1;
                if reading == 0 && pending.is_empty() {
                    eprintln!("sitemap phase: done after {:.1?}", started.elapsed());
                }
                continue;
            }
            Done::Batch {
                site,
                sent,
                new_domain,
                run,
            } => (site, sent, new_domain, run),
        };
        let HostRun {
            results,
            attempted,
            attempted_revisits,
            rules,
            robots,
            pause,
        } = run;
        if new_domain {
            actual_new_domains += attempted;
        } else {
            actual_revisits += attempted_revisits;
            actual_new_pages += attempted.saturating_sub(attempted_revisits);
        }
        // Only release slots for URLs that were not attempted. A 429/503 is
        // still a real request and must consume one slot from max_pages.
        reserved -= sent - attempted;
        if new_domain {
            reserved_new -= sent - attempted;
            new_inflight -= sent;
        } else {
            reserved_existing -= sent - attempted;
            existing_inflight -= sent;
        }
        busy.remove(&site);
        let pause = pause.map(|secs| (site.clone(), secs));
        cache.insert(site.clone(), rules);
        // One transaction for the batch instead of one for every link.
        store.begin()?;
        if new_domain {
            store.record_trial_attempt(&site, attempted, NEW_DOMAIN_TRIAL_REQUESTS)?;
        }
        for (url, depth, outcome) in results {
            match outcome {
                Outcome::Page(page, status) => {
                    store.clear_redirect_hops(url.as_str())?;
                    let own = url.host_str().unwrap_or_default();
                    if needs_language_check(store, own)?
                        && lang::is_persian(&[&page.title, &page.description, &page.text])
                            == Some(false)
                    {
                        store.remove(url.as_str(), status, "not Persian")?;
                        if is_front_page(&url) {
                            store.reject_host(own)?;
                        }
                        continue;
                    }
                    for link in &page.links {
                        let from = url.host_str().unwrap_or_default();
                        follow(store, link, depth + 1, opts.max_depth, from)?;
                    }
                    record_anchors(store, &url, &page)?;
                    // Another address of this site named as the original.
                    let other = page
                        .canonical
                        .as_ref()
                        .filter(|c| **c != url && c.host_str().is_some_and(|h| same_site(h, own)));
                    let mut stored_elsewhere = false;
                    if let Some(c) = other {
                        follow(store, c, depth, opts.max_depth, own)?;
                        stored_elsewhere = store.title(c.as_str())?.is_some();
                    }
                    let preferred = page.canonical.as_ref() == Some(&url);
                    let is_news = page.is_news;
                    if page.noindex {
                        store.remove(url.as_str(), status, "noindex")?;
                    } else if page.js_rendered {
                        store.remove(
                            url.as_str(),
                            status,
                            "javascript-rendered; browser execution unavailable",
                        )?;
                    } else if page.text.is_empty()
                        && (page.title.is_empty() || page.description.is_empty())
                    {
                        store.remove(url.as_str(), status, "no text or description")?;
                    } else if stored_elsewhere {
                        // Only dropped once the original is really held.
                        store.remove(url.as_str(), status, "not canonical")?;
                    } else {
                        let outbound_links = page.links.len();
                        let text_chars = page.text.chars().count();
                        let ext_links = Some(page.ext_links);
                        let doc = Doc {
                            url: url.to_string(),
                            title: page.title,
                            description: page.description,
                            text: page.text,
                            published: page.published,
                            outbound_links,
                            ext_links,
                            text_chars,
                        };
                        if preferred {
                            store.save_canonical(&doc, status)?;
                        } else {
                            store.save_page(&doc, status)?;
                        }
                        store.mark_news(url.as_str(), is_news)?;
                    }
                }
                Outcome::Redirect(next) => {
                    if let (Some(from), Some(to)) = (url.host_str(), next.host_str())
                        && from != to
                        && (same_site(from, to) || to.ends_with(".ir"))
                        && !store.is_foreign(to)?
                    {
                        store.add_discovered_seed(to, next.as_str())?;
                    }
                    // A redirect is not a step deeper into the site. Its own
                    // count ends loops and endless chains.
                    let hops = store.redirect_hops(url.as_str())? + 1;
                    if hops <= MAX_REDIRECTS {
                        store.set_redirect_hops(next.as_str(), hops)?;
                        let from = url.host_str().unwrap_or_default();
                        follow(store, &next, depth, opts.max_depth, from)?;
                    }
                    store.remove(url.as_str(), 301, "redirect")?;
                }
                Outcome::Unreachable(why) => {
                    store.fail(url.as_str(), &why)?;
                    if let Some(host) = url.host_str() {
                        store.postpone_host(host, 6 * 3600)?;
                    }
                }
                Outcome::Challenge(status) => {
                    let reason = if status == 403 {
                        "HTTP 403; possible bot challenge"
                    } else {
                        "bot challenge"
                    };
                    store.remove(url.as_str(), status, reason)?;
                    if let Some(host) = url.host_str() {
                        store.postpone_host(host, 24 * 3600)?;
                    }
                }
                Outcome::Gone(status, why) => store.remove(url.as_str(), status, why)?,
                Outcome::Failed(e) => store.fail(url.as_str(), &e)?,
                Outcome::Throttled(_) => {}
            }
        }
        for (origin, body) in robots {
            store.save_robots(&origin, &body)?;
        }
        if let Some((site, secs)) = pause {
            store.postpone_site(&site, secs)?;
        }
        store.commit()?;
        if new_domain && store.is_trial_domain(&site)? {
            new_line.push(site.clone());
        } else {
            line.push(site.clone());
        }
        enqueue_sites(store, &mut new_line, &mut line)?;
    }
    eprintln!("scheduler: {scheduled:.1?} of {:.1?}", started.elapsed());
    let allocated = actual_revisits + actual_new_pages + actual_new_domains;
    if allocated > 0 {
        eprintln!(
            "page URL attempts: revisits={actual_revisits} ({:.1}%), new-pages={actual_new_pages} ({:.1}%), new-domains={actual_new_domains} ({:.1}%)",
            actual_revisits as f64 * 100.0 / allocated as f64,
            actual_new_pages as f64 * 100.0 / allocated as f64,
            actual_new_domains as f64 * 100.0 / allocated as f64,
        );
    }
    Ok(reserved)
}

#[cfg(test)]
mod tests {
    use super::{
        QueueKind, RuleCache, Url, crawl_host, extract, is_challenge, next_queue, read_sitemaps,
        same_site, sitemap_hosts_per_run, worth_seeding,
    };
    use crate::fetch::Fetcher;
    use axum::Router;
    use axum::http::{StatusCode, header};
    use axum::response::IntoResponse;
    use axum::routing::get;
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    #[test]
    fn sitemap_host_batch_is_bounded_and_scales_with_concurrency() {
        assert_eq!(sitemap_hosts_per_run(1), 8);
        assert_eq!(sitemap_hosts_per_run(4), 16);
        assert_eq!(sitemap_hosts_per_run(8), 32);
        assert_eq!(sitemap_hosts_per_run(24), 64);
        assert_eq!(sitemap_hosts_per_run(0), 8);
    }

    #[test]
    fn weighted_scheduler_interleaves_without_serializing_batches() {
        let mut established = 0usize;
        let mut trial = 0usize;
        let mut tasks = 0usize;
        while tasks < 10 {
            match next_queue(true, true, 0, established, trial).unwrap() {
                QueueKind::Established => established += 9,
                QueueKind::Trial => trial += 1,
            }
            tasks += 1;
        }
        // Ten task slots contain five 9-page established batches and five
        // single-page trials: 45:5 requests, not 5:5 tasks.
        assert_eq!((established, trial), (45, 5));
    }

    #[test]
    fn busy_or_empty_trial_queue_never_blocks_established_work() {
        assert_eq!(
            next_queue(true, true, 0, 0, 0),
            Some(QueueKind::Established)
        );
        assert_eq!(
            next_queue(true, false, 1, 8, 0),
            Some(QueueKind::Established)
        );
        assert_eq!(next_queue(false, true, 1, 8, 0), None);
        assert_eq!(next_queue(false, true, 0, 8, 0), Some(QueueKind::Trial));
    }

    #[test]
    fn challenge_detection_covers_common_interstitials() {
        assert!(is_challenge(
            "",
            "Checking if the site connection is secure"
        ));
        assert!(is_challenge("Just a moment...", "Please wait"));
        assert!(!is_challenge("خبر", "متن عادی صفحه"));
    }

    #[test]
    fn which_discovered_hosts_are_crawled() {
        assert!(worth_seeding("a.ir", 0));
        assert!(worth_seeding("a.com", 3));
        assert!(!worth_seeding("a.com", 2));
        assert!(!worth_seeding("maps.google.com", 50));
        assert!(!worth_seeding("search.bertina.ir", 50));
        assert!(!worth_seeding("www.search.bertina.ir", 50));
        assert!(!worth_seeding("a.org", 50));
    }

    #[test]
    fn interstitial_is_recognised() {
        let url = Url::parse("https://a.ir/").unwrap();
        let shell = extract(
            &url,
            "<title></title><body>Transferring to the website...</body>",
        );
        assert!(is_challenge(&shell.title, &shell.text));
        let arvan = "Checking your browser before accessing the website.";
        assert!(is_challenge("", arvan));
        assert!(!is_challenge("x", arvan));
        let article = extract(
            &url,
            "<title>x</title><body>Transferring to the website</body>",
        );
        assert!(!is_challenge(&article.title, &article.text));
    }

    #[test]
    fn www_is_the_same_site() {
        assert!(same_site("a.ir", "www.a.ir"));
        assert!(!same_site("a.ir", "b.a.ir"));
    }

    #[tokio::test]
    async fn sitemap_429_is_retryable_and_retry_after_is_kept() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let root = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let sitemap = format!("<urlset><url><loc>{}found</loc></url></urlset>", root);
        let site = Router::new()
            .route("/robots.txt", get(|| async { StatusCode::NOT_FOUND }))
            .route(
                "/sitemap.xml",
                get(move || {
                    let counter = counter.clone();
                    let sitemap = sitemap.clone();
                    async move {
                        if counter.fetch_add(1, Ordering::SeqCst) == 0 {
                            (
                                StatusCode::TOO_MANY_REQUESTS,
                                [(header::RETRY_AFTER, "120")],
                            )
                                .into_response()
                        } else {
                            (
                                StatusCode::OK,
                                [(header::CONTENT_TYPE, "application/xml")],
                                sitemap,
                            )
                                .into_response()
                        }
                    }
                }),
            );
        tokio::spawn(async move { axum::serve(listener, site).await.unwrap() });

        let first = read_sitemaps(
            Fetcher::new(true).unwrap(),
            root.clone(),
            Duration::ZERO,
            RuleCache::new(),
        )
        .await;
        assert!(first.1);
        assert_eq!(first.2, Some(120));
        assert!(first.0.is_empty());

        let second = read_sitemaps(
            Fetcher::new(true).unwrap(),
            root,
            Duration::ZERO,
            RuleCache::new(),
        )
        .await;
        assert!(!second.1);
        assert_eq!(second.0.len(), 1);
    }

    #[tokio::test]
    async fn transient_robots_failure_keeps_sitemap_pending() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let root = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        let sitemap_calls = Arc::new(AtomicUsize::new(0));
        let counter = sitemap_calls.clone();
        let site = Router::new()
            .route("/robots.txt", get(|| async { StatusCode::REQUEST_TIMEOUT }))
            .route(
                "/sitemap.xml",
                get(move || {
                    let counter = counter.clone();
                    async move {
                        counter.fetch_add(1, Ordering::SeqCst);
                        ([(header::CONTENT_TYPE, "application/xml")], "<urlset/>")
                    }
                }),
            );
        tokio::spawn(async move { axum::serve(listener, site).await.unwrap() });

        let result = read_sitemaps(
            Fetcher::new(true).unwrap(),
            root,
            Duration::ZERO,
            RuleCache::new(),
        )
        .await;
        assert!(result.1);
        assert!(result.0.is_empty());
        assert_eq!(sitemap_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn throttled_page_requests_consume_their_crawl_slots() {
        for status in [
            StatusCode::TOO_MANY_REQUESTS,
            StatusCode::SERVICE_UNAVAILABLE,
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let root = format!("http://{}/", listener.local_addr().unwrap());
            let site = Router::new()
                .route("/robots.txt", get(|| async { StatusCode::NOT_FOUND }))
                .route("/a", get(move || async move { status }))
                .route("/b", get(|| async { StatusCode::OK }));
            tokio::spawn(async move { axum::serve(listener, site).await.unwrap() });

            let jobs = vec![
                (Url::parse(&format!("{root}a")).unwrap(), 1, false),
                (Url::parse(&format!("{root}b")).unwrap(), 1, false),
            ];
            let run = crawl_host(
                Fetcher::new(true).unwrap(),
                jobs,
                Duration::ZERO,
                HashMap::new(),
            )
            .await;
            assert_eq!(run.attempted, 1);
            assert!(run.pause.is_some());
            assert!(run.results.is_empty());
        }
    }
}
