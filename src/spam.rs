//! Spam detection in three layers: the host name, the words of one page, and
//! the share of bad pages on a site. Spam is never deleted, only ranked below
//! every honest match and, for spam host names, no longer crawled.

use std::collections::HashMap;
use std::sync::LazyLock;

use crate::normalize::for_query;

/// A page score from here up is spam.
pub const THRESHOLD: u8 = 70;
/// A site is spam when it has at least this many spam pages...
pub const SITE_MIN_BAD: i64 = 5;
/// ...and they are at least this percentage of its scanned pages.
pub const SITE_BAD_PERCENT: i64 = 30;

/// Phrases that mark a doorway page when found in its title.
const TITLE_PHRASES: [&str; 6] = [
    "خرید بک لینک",
    "خرید بکلینک",
    "خرید رپورتاژ",
    "برای کلمه کلیدی",
    "سایت شرط بندی",
    "سایت پیش بینی فوتبال با ضریب",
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
const BAIT_PHRASES: [&str; 5] = [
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
/// A query with one of these words is about the subject itself.
const SUBJECT_WORDS: [&str; 10] = [
    "بک",
    "بکلینک",
    "رپورتاژ",
    "سئو",
    "شرط",
    "کازینو",
    "قمار",
    "ویاگرا",
    "viagra",
    "cialis",
];

fn padded(phrases: &[&str]) -> Vec<String> {
    phrases
        .iter()
        .map(|p| format!(" {} ", for_query(p).join(" ")))
        .collect()
}

// Normalised once: these run for every page and search candidate.
static TITLES: LazyLock<Vec<String>> = LazyLock::new(|| padded(&TITLE_PHRASES));
static BETTING: LazyLock<Vec<String>> = LazyLock::new(|| padded(&BETTING_PHRASES));
static BAIT: LazyLock<Vec<String>> = LazyLock::new(|| padded(&BAIT_PHRASES));
static DRUGS: LazyLock<Vec<String>> = LazyLock::new(|| padded(&DRUG_PHRASES));
static COMMON: LazyLock<Vec<String>> =
    LazyLock::new(|| COMMON_WORDS.iter().flat_map(|w| for_query(w)).collect());
static SUBJECTS: LazyLock<Vec<String>> =
    LazyLock::new(|| SUBJECT_WORDS.iter().flat_map(|w| for_query(w)).collect());

pub fn is_spam_host(host: &str) -> bool {
    // "specialist" and "socialism" contain a drug name.
    let host = host
        .to_ascii_lowercase()
        .replace("specialis", "")
        .replace("socialis", "");
    HOST_MARKS.iter().any(|m| host.contains(m))
}

pub fn is_spam(host: &str, title: &str) -> bool {
    if is_spam_host(host) {
        return true;
    }
    let title = format!(" {} ", for_query(title).join(" "));
    TITLES.iter().any(|p| title.contains(p.as_str()))
}

fn hits(text: &str, phrases: &[String]) -> usize {
    phrases
        .iter()
        .map(|p| text.matches(p.as_str()).count())
        .sum()
}

/// How sure we are that a page is spam, from 0 to 100, judged by its words.
pub fn page_score(host: &str, title: &str, text: &str) -> u8 {
    if is_spam(host, title) {
        return 100;
    }
    let words = for_query(&format!("{title} {text}"));
    if words.is_empty() {
        return 0;
    }
    let joined = format!(" {} ", words.join(" "));
    // Matches per thousand words.
    let dense = |n: usize, per_thousand: usize| n * 1_000 >= words.len() * per_thousand;

    let betting = hits(&joined, &BETTING);
    if betting >= 5 && dense(betting, 5) && hits(&joined, &BAIT) >= 2 {
        return 100;
    }
    let drugs = hits(&joined, &DRUGS);
    // A Persian page that sells drugs in English has been broken into.
    let persian = text.chars().any(|c| ('\u{0600}'..='\u{06ff}').contains(&c));
    if persian && drugs >= 3 && dense(drugs, 3) {
        return 90;
    }
    if words.len() >= 300 {
        let mut counts: HashMap<&str, usize> = HashMap::new();
        for word in &words {
            if word.chars().count() >= 3 && !COMMON.contains(word) {
                *counts.entry(word.as_str()).or_default() += 1;
            }
        }
        let top = counts.values().copied().max().unwrap_or(0);
        // One word making up an eighth of a long page is stuffing.
        if top * 8 >= words.len() {
            return 70;
        }
    }
    0
}

/// Pages that are mostly links.
pub fn is_link_farm(text_chars: usize, outbound_links: usize) -> bool {
    let thin_link_farm = outbound_links >= 45 && text_chars < 1_500;
    let dense_links = outbound_links >= 25
        && text_chars > 0
        && outbound_links.saturating_mul(1_000) / text_chars.max(1) >= 25;
    let very_thin = outbound_links >= 12 && text_chars < 250;
    thin_link_farm || dense_links || very_thin
}

/// Whether the scanned pages of a site condemn the whole site.
pub fn is_spam_site(checked: i64, bad: i64) -> bool {
    bad >= SITE_MIN_BAD && bad * 100 >= checked * SITE_BAD_PERCENT
}

pub fn asks_about_it(terms: &[String]) -> bool {
    terms.iter().any(|t| SUBJECTS.contains(t))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn doorway_pages_are_recognised() {
        assert!(is_spam(
            "a.com",
            "خرید بک لینک و رپورتاژ برای کلمه کلیدی قیمت گوشی"
        ));
        assert!(is_spam("behtarinbacklink.com", "قیمت گوشی"));
        assert!(!is_spam("digiato.com", "قیمت گوشی سامسونگ"));
        assert!(is_link_farm(100, 50));
        assert!(is_link_farm(500, 25));
        assert!(!is_link_farm(8_000, 30));
        assert!(asks_about_it(&for_query("خرید بک لینک")));
        assert!(!asks_about_it(&for_query("قیمت گوشی")));
    }

    #[test]
    fn hijacked_drug_domains_are_recognised() {
        for host in [
            "cymbaltarx.com",
            "comprarbaclofensinreceta.com",
            "viagraofferwithoutdoctor.com",
            "canadianpharmaceuticalsplus.com",
        ] {
            assert!(is_spam_host(host), "{host}");
        }
        for host in ["specialist.ir", "socialism.ir", "darooyab.ir"] {
            assert!(!is_spam_host(host), "{host}");
        }
    }

    #[test]
    fn page_words_are_scored() {
        let casino = "سایت شرط بندی با بونوس و ضریب بالا ".repeat(10);
        assert!(page_score("a.ir", "صفحه", &casino) >= THRESHOLD);
        let news = format!(
            "پلیس یک سایت شرط بندی را بست. {}",
            "گزارش خبرنگار از شهر تهران درباره این پرونده ".repeat(5)
        );
        assert!(page_score("a.ir", "خبر", &news) < THRESHOLD);
        let injected = format!("متن فارسی {}", "buy viagra without prescription ".repeat(5));
        assert!(page_score("a.ir", "صفحه", &injected) >= THRESHOLD);
        assert_eq!(page_score("a.ir", "آموزش", "متن کوتاه و سالم"), 0);
    }

    #[test]
    fn a_site_needs_enough_bad_pages() {
        assert!(!is_spam_site(4, 4));
        assert!(!is_spam_site(100, 10));
        assert!(is_spam_site(10, 5));
    }
}
