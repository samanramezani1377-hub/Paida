//! A small rule list for pages that sell links, SEO placement or betting. It
//! only lowers their rank, and not when the query asks about these subjects.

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

pub fn is_spam_host(host: &str) -> bool {
    HOST_MARKS.iter().any(|m| host.contains(m))
}

pub fn is_spam(host: &str, title: &str) -> bool {
    if is_spam_host(host) {
        return true;
    }
    let title = format!(" {} ", for_query(title).join(" "));
    TITLE_PHRASES
        .iter()
        .any(|p| title.contains(&format!(" {} ", for_query(p).join(" "))))
}

pub fn asks_about_it(terms: &[String]) -> bool {
    let subject: Vec<String> = SUBJECT_WORDS.iter().flat_map(|w| for_query(w)).collect();
    terms.iter().any(|t| subject.contains(t))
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
        assert!(asks_about_it(&for_query("خرید بک لینک")));
        assert!(!asks_about_it(&for_query("قیمت گوشی")));
    }
}
