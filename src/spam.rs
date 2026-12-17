//! Spam and quality scores. One formula scores every page: each signal has a
//! strength from 0 to 1 and a weight. Sites are the weighted mean of their
//! pages. Ranking only multiplies by the stored numbers; nothing is deleted.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use crate::normalize::for_query;

/// Raise this when a weight changes: scores are worked out again from the
/// stored signals, without reading any text.
pub const VERSION: i64 = 3;
/// Raise this when a signal changes: stored pages are read again.
pub const SIGNALS_VERSION: i64 = 1;
/// A page score from here up counts as spam in reports.
pub const THRESHOLD: u8 = 70;
/// A site score from here up is not taken as a new seed.
pub const SITE_SPAM: f64 = 25.0;
/// Weight of neutral evidence, so a few pages cannot condemn a site.
pub const SITE_PRIOR: f64 = 10.0;

// Starting weights, set by hand. They are not learned from labelled data.
const BASE: f64 = -4.0;
const W_HOST: f64 = 7.0;
const W_TITLE: f64 = 3.0;
const W_BETTING: f64 = 3.0;
const W_INVITE: f64 = 3.0;
const W_DRUGS: f64 = 5.0;
const W_STUFFING: f64 = 4.0;
const W_LINKS: f64 = 4.0;
const W_NEWS: f64 = -1.5;
/// Words around a betting phrase in which an invitation counts.
const NEAR: usize = 15;

/// Titles of link sellers. Betting titles are not listed: their words already
/// count in the text, and news uses them too.
const TITLE_PHRASES: [&str; 4] = [
    "خرید بک لینک",
    "خرید بکلینک",
    "خرید رپورتاژ",
    "برای کلمه کلیدی",
];
/// Parts of host names used by link sellers, betting and drug spam. Hijacked
/// and expired domains keep such names while showing unrelated Persian text.
const HOST_MARKS: [&str; 14] = [
    "backlink",
    "1xbet",
    "xborobet",
    "shartbandi",
    "onlinecasino",
    "viagra",
    "cialis",
    "levitra",
    "baclofen",
    "cymbalta",
    "tramadol",
    "canadianpharm",
    "withoutdoctor",
    "withoutprescription",
];
/// Betting words. News may use them too, so they only count together with
/// `BAIT_PHRASES` and when they make up a large part of the page.
const BETTING_PHRASES: [&str; 6] = [
    "سایت شرط بندی",
    "کازینو آنلاین",
    "بازی انفجار",
    "سایت پیش بینی",
    "سایت بت",
    "شرط بندی فوتبال",
];
/// Words that invite the reader to play.
const BAIT_PHRASES: [&str; 8] = [
    "ثبت نام کنید",
    "واریز کنید",
    "کلیک کنید",
    "بونوس",
    "ضریب",
    "شارژ حساب",
    "ثبت نام در سایت",
    "برداشت جایزه",
];
/// Sales lines of drug spam, injected in English into hijacked pages.
const DRUG_PHRASES: [&str; 6] = [
    "viagra",
    "cialis",
    "levitra",
    "without prescription",
    "without a doctor",
    "canadian pharmacy",
];
/// Frequent words that say nothing about keyword stuffing.
const COMMON_WORDS: [&str; 8] = ["است", "این", "برای", "تومان", "قیمت", "شود", "های", "خرید"];
/// Words of reporting and warning.
const NEWS_PHRASES: [&str; 6] = [
    "پلیس",
    "دستگیر",
    "کلاهبرداری",
    "غیرقانونی",
    "خبرگزاری",
    "اعلام کرد",
];
/// A query with one of these is about the subject itself.
const SUBJECT_PHRASES: [&str; 11] = [
    "بک لینک",
    "بکلینک",
    "رپورتاژ",
    "سئو",
    "شرط بندی",
    "کازینو",
    "قمار",
    "ویاگرا",
    "سیالیس",
    "viagra",
    "cialis",
];
/// English words that contain a drug name.
const HOST_INNOCENT: [&str; 8] = [
    "specialis",
    "socialis",
    "commercialis",
    "officialis",
    "financialis",
    "artificialis",
    "racialis",
    "provincialis",
];

fn padded(phrases: &[&str]) -> Vec<String> {
    phrases
        .iter()
        .map(|p| format!(" {} ", for_query(p).join(" ")))
        .collect()
}

// Normalised once: these run for every page.
static TITLES: LazyLock<Vec<String>> = LazyLock::new(|| padded(&TITLE_PHRASES));
static BETTING: LazyLock<Vec<String>> = LazyLock::new(|| padded(&BETTING_PHRASES));
static BAIT: LazyLock<Vec<String>> = LazyLock::new(|| padded(&BAIT_PHRASES));
static DRUGS: LazyLock<Vec<String>> = LazyLock::new(|| padded(&DRUG_PHRASES));
static NEWS: LazyLock<Vec<String>> = LazyLock::new(|| padded(&NEWS_PHRASES));
static SUBJECTS: LazyLock<Vec<String>> = LazyLock::new(|| padded(&SUBJECT_PHRASES));
static COMMON: LazyLock<Vec<String>> =
    LazyLock::new(|| COMMON_WORDS.iter().flat_map(|w| for_query(w)).collect());

pub fn is_spam_host(host: &str) -> bool {
    let mut host = host.to_ascii_lowercase();
    for word in HOST_INNOCENT {
        host = host.replace(word, " ");
    }
    HOST_MARKS.iter().any(|m| host.contains(m))
}

fn hits(text: &str, phrases: &[String]) -> usize {
    phrases
        .iter()
        .map(|p| text.matches(p.as_str()).count())
        .sum()
}

/// Everything a page is judged by.
#[derive(Debug, Default, Clone, Copy)]
pub struct Input<'a> {
    pub host: &'a str,
    pub title: &'a str,
    pub description: &'a str,
    pub text: &'a str,
    pub published: bool,
    /// All links, menus included.
    pub links: usize,
    /// Links to other hosts from the content itself. Unknown for old pages.
    pub ext_links: Option<usize>,
}

/// Invitations to play that stand near a betting phrase.
fn invitations(words: &[String]) -> usize {
    let mut near = vec![false; words.len()];
    let size = words.len();
    for start in 0..size {
        let window = format!(" {} ", words[start..size.min(start + 4)].join(" "));
        if BETTING.iter().any(|p| window.starts_with(p.as_str())) {
            let end = size.min(start + NEAR);
            near[start.saturating_sub(NEAR)..end].fill(true);
        }
    }
    let marked: Vec<&str> = words
        .iter()
        .zip(near)
        .map(|(w, n)| if n { w.as_str() } else { "|" })
        .collect();
    hits(&format!(" {} ", marked.join(" ")), &BAIT)
}

fn link_signal(input: &Input) -> f64 {
    let chars = input.text.chars().count().max(1) as f64;
    match input.ext_links {
        Some(n) => {
            let n = n as f64;
            (n / 25.0).min(1.0) * (n * 1_000.0 / chars / 25.0).min(1.0)
        }
        // Old pages only know all links, menus included: weaker evidence.
        None if input.links >= 45 && chars < 1_500.0 => 0.5,
        None => 0.0,
    }
}

/// The signals of a page, each from 0 to 255. They are stored, so they also say
/// why a page got its score.
pub type Signals = [u8; 8];
/// The names of the signals, in order.
pub const SIGNAL_NAMES: [&str; 8] = [
    "host", "title", "betting", "invite", "drugs", "stuffing", "links", "news",
];

pub fn signals(input: &Input) -> Signals {
    let words = for_query(&format!("{} {}", input.title, input.text));
    let joined = format!(" {} ", words.join(" "));
    let title = format!(" {} ", for_query(input.title).join(" "));
    let per_thousand = |n: usize| n as f64 * 1_000.0 / words.len().max(1) as f64;
    // Strength grows with both the number of matches and their density.
    let strength = |n: usize, enough: f64, dense: f64| {
        (n as f64 / enough).min(1.0) * (per_thousand(n) / dense).min(1.0)
    };

    let host = f64::from(u8::from(is_spam_host(input.host)));
    let titled = f64::from(u8::from(TITLES.iter().any(|p| title.contains(p.as_str()))));
    let betting_hits = hits(&joined, &BETTING);
    let betting = strength(betting_hits, 3.0, 10.0);
    // An invitation without the subject is every shop and university.
    let invite = if betting_hits > 0 {
        (invitations(&words) as f64 / 3.0).min(1.0)
    } else {
        0.0
    };
    let persian = input
        .text
        .chars()
        .any(|c| ('\u{0600}'..='\u{06ff}').contains(&c));
    let drugs = if persian {
        strength(hits(&joined, &DRUGS), 3.0, 3.0)
    } else {
        0.0
    };
    let mut stuffing = 0.0;
    if words.len() >= 300 {
        let mut counts: HashMap<&str, usize> = HashMap::new();
        for word in &words {
            if word.chars().count() >= 3 && !COMMON.contains(word) {
                *counts.entry(word.as_str()).or_default() += 1;
            }
        }
        let top = counts.values().copied().max().unwrap_or(0);
        let share = top as f64 / words.len() as f64;
        stuffing = ((share - 0.06) / 0.08).clamp(0.0, 1.0);
    }
    let news = (hits(&joined, &NEWS) as f64 / 2.0).min(1.0);

    [
        host,
        titled,
        betting,
        invite,
        drugs,
        stuffing,
        link_signal(input),
        news,
    ]
    .map(|v| (v * 255.0).round() as u8)
}

/// Spam score, 0 to 100, of a page with these signals.
pub fn score(signals: &Signals) -> u8 {
    let [host, titled, betting, invite, drugs, stuffing, links, news] =
        signals.map(|v| f64::from(v) / 255.0);
    let z = BASE
        + W_HOST * host
        + W_TITLE * titled
        + W_BETTING * betting
        + W_INVITE * invite
        + W_DRUGS * drugs
        + W_STUFFING * stuffing
        + W_LINKS * links
        // Reporting words cannot excuse a bad host name or bad links.
        + W_NEWS * news * betting.max(titled);
    let p = 100.0 / (1.0 + (-z).exp());
    // The base alone is not evidence.
    if p < 5.0 { 0 } else { p.round() as u8 }
}

pub fn page_score(input: &Input) -> u8 {
    score(&signals(input))
}

/// Content quality of a page, 0 to 100, from cheap signs of real writing.
pub fn quality(input: &Input) -> u8 {
    let words = for_query(input.text);
    let depth = (words.len() as f64 / 300.0).min(1.0);
    // Variety of the first words, so long pages are not marked down.
    let sample = &words[..words.len().min(300)];
    let unique: HashSet<&String> = sample.iter().collect();
    let variety = if sample.len() < 30 {
        0.0
    } else {
        ((unique.len() as f64 / sample.len() as f64 - 0.2) / 0.4).clamp(0.0, 1.0)
    };
    let title = input.title.trim().chars().count();
    let titled = f64::from(u8::from((10..=120).contains(&title)));
    let description = input.description.trim();
    let described = f64::from(u8::from(
        !description.is_empty() && description != input.title.trim(),
    ));
    let dated = f64::from(u8::from(input.published));
    let q = 0.35 * depth + 0.30 * variety + 0.15 * titled + 0.10 * described + 0.10 * dated;
    (q * 100.0).round() as u8
}

/// How much a page matters to its site's score.
pub fn page_weight(linking_sites: i64, home: bool) -> f64 {
    let weight = 1.0 + (1.0 + linking_sites.max(0) as f64).log2();
    if home { weight * 2.0 } else { weight }
}

/// The spam score of a site, from the mean of its pages and the distrust its
/// own links earn (0 to 1).
pub fn site_spam(pages: f64, distrust: f64) -> f64 {
    100.0 * (1.0 - (1.0 - pages / 100.0) * (1.0 - 0.4 * distrust))
}

/// The quality of a site. `repeated` and `copied` are shares of its pages.
pub fn site_quality(pages: f64, trust: f64, repeated: f64, copied: f64) -> f64 {
    (pages + 15.0 * trust - 30.0 * repeated - 30.0 * copied).clamp(0.0, 100.0)
}

/// What the ranking score is multiplied by. `page` and `site` are spam scores,
/// the qualities are 0 to 100 with 50 as unknown.
pub fn rank_factor(page: f64, site: f64, page_quality: f64, site_quality: f64) -> f32 {
    let unit = |v: f64| (v / 100.0).clamp(0.0, 1.0);
    // Squared: weak suspicion costs little, near certainty costs a lot.
    let spam = (1.0 - 0.9 * unit(page).powi(2)) * (1.0 - 0.5 * unit(site));
    let quality = 1.0 + 0.2 * (unit(page_quality) - 0.5) + 0.2 * (unit(site_quality) - 0.5);
    (spam * quality) as f32
}

pub fn asks_about_it(terms: &[String]) -> bool {
    let query = format!(" {} ", terms.join(" "));
    SUBJECTS.iter().any(|p| query.contains(p.as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page<'a>(title: &'a str, text: &'a str) -> Input<'a> {
        Input {
            host: "a.ir",
            title,
            text,
            ..Input::default()
        }
    }

    #[test]
    fn inviting_casino_pages_score_high() {
        let casino = "سایت شرط بندی با بونوس و ضریب بالا ".repeat(10);
        assert!(page_score(&page("صفحه", &casino)) >= THRESHOLD);
        let drugs = format!("متن فارسی {}", "buy viagra without prescription ".repeat(5));
        assert!(page_score(&page("صفحه", &drugs)) >= THRESHOLD);
    }

    #[test]
    fn news_about_betting_is_not_spam() {
        let news = format!(
            "پلیس یک سایت شرط بندی را بست. {}",
            "گزارش خبرنگار از شهر تهران درباره این پرونده ".repeat(5)
        );
        assert!(page_score(&page("کشف سایت شرط بندی", &news)) < 50);
        assert_eq!(page_score(&page("آموزش", "متن کوتاه و سالم")), 0);
    }

    #[test]
    fn host_names_match_without_innocent_words() {
        for host in ["cymbaltarx.com", "behtarinbacklink.com", "buycialis.com"] {
            assert!(is_spam_host(host), "{host}");
        }
        for host in ["specialist.ir", "socialism.ir", "commercialism.ir"] {
            assert!(!is_spam_host(host), "{host}");
        }
    }

    #[test]
    fn only_content_links_make_a_link_farm() {
        let mut input = page("دسته بندی", "فهرست کالا");
        input.links = 100;
        input.ext_links = Some(0);
        assert_eq!(page_score(&input), 0);
        input.ext_links = Some(60);
        assert!(page_score(&input) >= 50);
    }

    #[test]
    fn common_words_do_not_switch_penalties_off() {
        assert!(asks_about_it(&for_query("خرید بک لینک")));
        assert!(!asks_about_it(&for_query("شرط معدل دانشگاه")));
        assert!(!asks_about_it(&for_query("بک آپ گوشی")));
    }

    #[test]
    fn rank_factor_falls_with_spam_and_rises_with_quality() {
        assert!(rank_factor(0.0, 0.0, 50.0, 50.0) == 1.0);
        assert!(rank_factor(95.0, 0.0, 50.0, 50.0) < 0.3);
        assert!(rank_factor(30.0, 0.0, 50.0, 50.0) > 0.9);
        assert!(rank_factor(0.0, 0.0, 90.0, 90.0) > 1.0);
    }
}
