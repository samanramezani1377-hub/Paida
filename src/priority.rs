//! Which site is crawled next. Every site keeps getting turns; a site with a
//! weight of 0.5 gets them half as often as a site with a weight of 1.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};

/// Distance between two turns of a site with full weight.
const STEP: f64 = 1000.0;
/// Fetched URLs a site may have before its share starts to shrink.
const FREE_FETCHES: f64 = 500.0;
const MIN_WEIGHT: f64 = 0.1;
/// Lowest quality of a site from the seed file.
const TRUSTED_QUALITY: f64 = 0.8;

/// What is known about a site when its share is decided.
#[derive(Debug, Default, Clone, Copy)]
pub struct SiteStats {
    /// URLs fetched so far.
    pub fetched: i64,
    /// Of those, the ones kept as pages.
    pub stored: i64,
    /// Other sites linking to it.
    pub inbound: i64,
    /// Share of its unread URLs that carry a query string, from 0 to 1.
    pub query_share: f64,
    /// Listed in the seed file.
    pub trusted: bool,
}

/// How much of what is fetched is worth keeping, from 0 to 1.
pub fn quality(s: &SiteStats) -> f64 {
    // A new site starts near the top and is judged as pages come in.
    let kept = (s.stored as f64 + 3.0) / (s.fetched as f64 + 3.0);
    let links = (0.7 + 0.1 * (s.inbound.max(0) as f64).ln_1p()).min(1.0);
    let query = 1.0 - 0.4 * s.query_share.clamp(0.0, 1.0);
    let quality = (0.4 + 0.6 * kept.min(1.0)) * links * query;
    if s.trusted {
        quality.max(TRUSTED_QUALITY)
    } else {
        quality
    }
}

/// Share of turns: quality, reduced gradually for sites already read a lot.
pub fn weight(s: &SiteStats) -> f64 {
    let volume = (FREE_FETCHES / (s.fetched as f64).max(FREE_FETCHES)).sqrt();
    (quality(s) * volume).clamp(MIN_WEIGHT, 1.0)
}

/// Sites waiting for a turn, the one that is due first at the front.
#[derive(Default)]
pub struct Line {
    heap: BinaryHeap<Reverse<(i64, u64, String)>>,
    queued: HashSet<String>,
    /// The position from which each site may next be served.
    next: HashMap<String, i64>,
    clock: i64,
    order: u64,
}

impl Line {
    /// `next` holds the positions saved by earlier runs.
    pub fn new(next: HashMap<String, i64>) -> Self {
        Self {
            next,
            ..Self::default()
        }
    }

    /// Starts the clock at the earliest saved position among `sites`, then
    /// lines them up. Sites never served go in at that position.
    pub fn start(&mut self, sites: Vec<String>) {
        self.clock = sites
            .iter()
            .filter_map(|s| self.next.get(s).copied())
            .min()
            .unwrap_or(0);
        for site in sites {
            self.push(site);
        }
    }

    /// Adds a site unless it is already waiting. Time spent away is not saved
    /// up: an idle site cannot take many turns in a row when it returns.
    pub fn push(&mut self, site: String) {
        if !self.queued.insert(site.clone()) {
            return;
        }
        let at = self.next.get(&site).copied().unwrap_or(0).max(self.clock);
        self.order += 1;
        self.heap.push(Reverse((at, self.order, site)));
    }

    pub fn pop(&mut self) -> Option<(i64, String)> {
        let Reverse((at, _, site)) = self.heap.pop()?;
        self.queued.remove(&site);
        Some((at, site))
    }

    pub fn len(&self) -> usize {
        self.heap.len()
    }

    pub fn is_empty(&self) -> bool {
        self.heap.is_empty()
    }

    /// Records a turn taken at position `at` and returns the site's next one.
    pub fn served(&mut self, site: &str, at: i64, weight: f64) -> i64 {
        self.clock = self.clock.max(at);
        let next = at + (STEP / weight.clamp(MIN_WEIGHT, 1.0)).round() as i64;
        self.next.insert(site.to_string(), next);
        next
    }

    /// Keeps the other scheduling line's saved position current when a site
    /// moves between established and discovery-trial queues.
    pub fn sync_turn(&mut self, site: &str, next: i64) {
        self.next.insert(site.to_string(), next);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn site(fetched: i64, stored: i64, query_share: f64) -> SiteStats {
        SiteStats {
            fetched,
            stored,
            inbound: 20,
            query_share,
            trusted: false,
        }
    }

    #[test]
    fn large_and_poor_sites_weigh_less_but_not_nothing() {
        assert!(weight(&site(100, 90, 0.0)) > weight(&site(5000, 4500, 0.0)));
        assert!(weight(&site(100, 90, 0.0)) > weight(&site(100, 10, 0.0)));
        assert!(weight(&site(100, 90, 0.0)) > weight(&site(100, 90, 0.9)));
        assert!(weight(&site(1_000_000, 0, 1.0)) >= MIN_WEIGHT);
    }

    #[test]
    fn synced_turn_survives_moving_between_scheduling_lines() {
        let mut established = Line::default();
        let mut trial = Line::default();
        established.start(vec!["site".into()]);
        let (at, site) = established.pop().unwrap();
        let next = established.served(&site, at, 0.5);

        trial.sync_turn(&site, next);
        trial.push(site.clone());
        assert_eq!(trial.pop(), Some((next, site)));
    }

    #[test]
    fn turns_are_shared_by_weight() {
        let mut line = Line::default();
        line.start(vec!["full".into(), "half".into()]);
        let mut full = 0;
        for _ in 0..30 {
            let (at, name) = line.pop().unwrap();
            let w = if name == "full" { 1.0 } else { 0.5 };
            full += usize::from(name == "full");
            line.served(&name, at, w);
            line.push(name);
        }
        assert!((19..=21).contains(&full), "{full}");
    }
}
