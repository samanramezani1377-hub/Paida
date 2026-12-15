//! A small rule list for pages that sell links, SEO placement or betting. It
//! only lowers their rank, and not when the query asks about these subjects.

use std::sync::LazyLock;

use crate::normalize::for_query;

/// Phrases that mark a doorway page when found in its title.
const TITLE_PHRASES: [&str; 6] = [
    "خرید بک لینک",
    "خرید بکلینک",
    "خرید رپورتاژ",
    "برای کلمه کلیدی",
    "سایت شرط بندی",
    "سایت پیش بینی فوتبال با ضریب",
];
const HOST_MARKS: [&str; 3] = ["backlink", "1xbet", "xborobet"];
/// A query with one of these words is about the subject itself.
const SUBJECT_WORDS: [&str; 5] = ["بک", "بکلینک", "رپورتاژ", "سئو", "شرط"];

/// `TITLE_PHRASES` normalised once: this runs for every search candidate.
static PHRASES: LazyLock<Vec<String>> = LazyLock::new(|| {
    TITLE_PHRASES
        .iter()
        .map(|p| format!(" {} ", for_query(p).join(" ")))
        .collect()
});
static SUBJECTS: LazyLock<Vec<String>> =
    LazyLock::new(|| SUBJECT_WORDS.iter().flat_map(|w| for_query(w)).collect());

pub fn is_spam_host(host: &str) -> bool {
    HOST_MARKS.iter().any(|m| host.contains(m))
}

pub fn is_spam(host: &str, title: &str) -> bool {
    if is_spam_host(host) {
        return true;
    }
    let title = format!(" {} ", for_query(title).join(" "));
    PHRASES.iter().any(|p| title.contains(p.as_str()))
}
pub fn is_spam_signals(host: &str, title: &str, text_chars: usize, outbound_links: usize) -> bool {
    if is_spam(host, title) {
        return true;
    }
    let thin_link_farm = outbound_links >= 45 && text_chars < 1_500;
    let dense_links = outbound_links >= 25
        && text_chars > 0
        && outbound_links.saturating_mul(1_000) / text_chars.max(1) >= 25;
    let very_thin = outbound_links >= 12 && text_chars < 250;
    thin_link_farm || dense_links || very_thin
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
        assert!(is_spam_signals("a.ir", "صفحه", 100, 50));
        assert!(is_spam_signals("a.ir", "فهرست", 500, 25));
        assert!(!is_spam_signals("a.ir", "مقاله آموزشی", 8_000, 30));
        assert!(asks_about_it(&for_query("خرید بک لینک")));
        assert!(!asks_about_it(&for_query("قیمت گوشی")));
    }
}
