//! Persian/English normalisation. The same code runs at index and query time.

use std::collections::HashMap;

/// Increment only when indexed text produced by normalization changes semantically.
pub const NORMALIZER_VERSION: &str = "1";

pub const ZWNJ: char = '\u{200c}';

const PREFIXES: [&str; 2] = ["می", "نمی"];
const SUFFIXES: [&str; 5] = ["ها", "های", "هایی", "تر", "ترین"];
const NOMINAL_SUFFIXES: [&str; 8] = ["هایی", "های", "ترین", "ها", "تر", "ان", "ات", "ی"];
const VERB_SUFFIXES: [&str; 9] = ["اند", "ند", "یم", "ید", "ام", "ای", "م", "ی", "د"];
const VERB_ROOTS: [&str; 22] = [
    "رفت",
    "کرد",
    "گفت",
    "شد",
    "آمد",
    "دید",
    "داشت",
    "بود",
    "برد",
    "خوان",
    "نوشت",
    "گذاشت",
    "خواست",
    "توان",
    "دان",
    "دار",
    "گیر",
    "کن",
    "گو",
    "رو",
    "آور",
    "ساز",
];
const STEM_EXCEPTIONS: [&str; 20] = [
    "ایران",
    "ایرانی",
    "تنها",
    "رها",
    "خیلی",
    "یعنی",
    "برای",
    "روی",
    "یکی",
    "حتی",
    "ولی",
    "موسیقی",
    "فارسی",
    "عربی",
    "انگلیسی",
    "روسی",
    "ترکی",
    "فرانسوی",
    "آلمانی",
    "ایتالیایی",
];

fn map_char(c: char) -> Option<char> {
    Some(match c {
        'ي' | 'ى' => 'ی',
        'ك' => 'ک',
        'ة' | 'ۀ' => 'ه',
        'أ' | 'إ' | 'ٱ' | 'آ' => 'ا',
        'ؤ' => 'و',
        '۰'..='۹' => char::from(b'0' + (c as u32 - '۰' as u32) as u8),
        '٠'..='٩' => char::from(b'0' + (c as u32 - '٠' as u32) as u8),
        // diacritics, tatweel, combining hamza, bidi marks, soft hyphen
        '\u{064b}'..='\u{065f}' | '\u{0670}' | 'ـ' | '\u{200e}' | '\u{200f}' | '\u{00ad}' => {
            return None;
        }
        ZWNJ => ZWNJ,
        c if c.is_alphanumeric() => c,
        _ => ' ',
    })
}

/// Conservative Persian suffix stripping shared by indexing and querying.
/// Verb endings are stripped only from prefixed verbs or recognised verb roots,
/// avoiding false stemming of nouns such as "خرید" and compounds such as "دست‌دوم".
fn stem(word: &str) -> Option<&str> {
    if STEM_EXCEPTIONS.contains(&word) {
        return None;
    }
    let prefixed_verb = word.starts_with("می") || word.starts_with("نمی");
    let prefixed_root = if prefixed_verb {
        VERB_SUFFIXES.iter().find_map(|suffix| {
            let root = word.strip_suffix(suffix)?.trim_end_matches(ZWNJ);
            let base = root
                .strip_prefix("نمی")
                .or_else(|| root.strip_prefix("می"))?;
            VERB_ROOTS.contains(&base).then_some(root)
        })
    } else {
        None
    };
    if let Some(root) = prefixed_root {
        return Some(root);
    }
    let unprefixed_root = if prefixed_verb {
        None
    } else {
        VERB_SUFFIXES
            .iter()
            .find_map(|suffix| word.strip_suffix(suffix))
            .filter(|root| VERB_ROOTS.contains(root))
    };
    if let Some(root) = unprefixed_root {
        return Some(root);
    }
    NOMINAL_SUFFIXES
        .iter()
        .find_map(|suffix| word.strip_suffix(suffix))
        .map(|rest| rest.trim_end_matches(ZWNJ))
        .filter(|rest| rest.chars().count() >= 3)
}

fn stemmed(word: String) -> String {
    match stem(&word) {
        Some(s) => s.to_string(),
        None => word,
    }
}

/// Words, with ZWNJ kept inside compounds ("می روم" and "می‌روم" become equal).
fn words(input: &str) -> Vec<String> {
    let cleaned: String = input
        .chars()
        .filter_map(map_char)
        .flat_map(char::to_lowercase)
        .collect();
    let mut out: Vec<String> = Vec::new();
    let mut glue_next = false;
    for raw in cleaned.split_whitespace() {
        let word = raw.trim_matches(ZWNJ);
        if word.is_empty() {
            continue;
        }
        match out.last_mut() {
            Some(last) if glue_next || SUFFIXES.contains(&word) => {
                last.push(ZWNJ);
                last.push_str(word);
            }
            _ => out.push(word.to_string()),
        }
        glue_next = PREFIXES.contains(&word);
    }
    out
}

/// Text to be indexed: every compound yields its joined form and then its parts,
/// and a plural also yields its singular.
pub fn for_index(input: &str) -> String {
    let mut out = Vec::new();
    for word in words(input) {
        let joined = word.replace(ZWNJ, "");
        let parts: Vec<&str> = if word.contains(ZWNJ) {
            word.split(ZWNJ)
                .filter(|p| !p.is_empty() && !PREFIXES.contains(p) && !SUFFIXES.contains(p))
                .collect()
        } else {
            Vec::new()
        };
        let singular = stem(&joined)
            .filter(|s| parts.as_slice() != [*s])
            .map(str::to_string);
        let parts: Vec<String> = parts.into_iter().map(str::to_string).collect();
        out.push(joined);
        out.extend(singular);
        out.extend(parts);
    }
    out.join(" ")
}

/// Query terms: compounds are searched in their joined form only, plurals as
/// their singular.
pub fn for_query(input: &str) -> Vec<String> {
    words(input)
        .iter()
        .map(|w| stemmed(w.replace(ZWNJ, "")))
        .collect()
}

/// Compounds written with a ZWNJ in the query, keyed by their joined form, so
/// that pages writing the parts with a space can be found too.
pub fn compound_parts(input: &str) -> HashMap<String, Vec<String>> {
    words(input)
        .iter()
        .filter_map(|word| {
            let parts: Vec<String> = word
                .split(ZWNJ)
                .filter(|p| !p.is_empty() && !PREFIXES.contains(p) && !SUFFIXES.contains(p))
                .map(str::to_string)
                .collect();
            (parts.len() > 1).then(|| (stemmed(word.replace(ZWNJ, "")), parts))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arabic_letters_and_digits() {
        assert_eq!(for_query("كتابي ۱۴۰۵ ٢٠"), ["کتاب", "1405", "20"]);
    }

    #[test]
    fn three_spellings_of_a_verb_match() {
        for q in ["می‌روم", "می روم", "میروم"] {
            assert_eq!(for_query(q), ["میرو"], "{q}");
        }
    }

    #[test]
    fn plural_is_found_by_singular() {
        for text in ["کتاب‌ها", "کتاب ها"] {
            assert_eq!(for_index(text), "کتابها کتاب", "{text}");
        }
    }

    #[test]
    fn joined_plurals_match_the_singular() {
        assert_eq!(for_index("کتابها"), "کتابها کتاب");
        for q in ["کتاب", "کتابها", "کتاب‌ها", "کتاب هایی"] {
            assert_eq!(for_query(q), ["کتاب"], "{q}");
        }
        assert_eq!(for_query("تنها رها"), ["تنها", "رها"]);
    }

    #[test]
    fn plural_indefinite_and_nisba_suffixes() {
        assert_eq!(for_index("کاربران"), "کاربران کاربر");
        assert_eq!(for_query("کاربران"), ["کاربر"]);
        assert_eq!(for_query("کتابی"), ["کتاب"]);
        assert_eq!(for_query("ورزشی"), ["ورزش"]);
        assert_eq!(for_query("ایرانی"), ["ایرانی"]);
        assert_eq!(for_query("ایران"), ["ایران"]);
    }

    #[test]
    fn common_verb_endings_normalise_consistently() {
        for word in ["می‌خوانند", "می‌خواند"] {
            assert_eq!(for_query(word), ["میخوان"], "{word}");
        }
        assert_eq!(for_query("رفتند"), ["رفت"]);
        assert_eq!(for_query("رفتم"), ["رفت"]);
    }

    #[test]
    fn compounds_keep_their_parts() {
        let parts = compound_parts("خودرو دست\u{200c}دوم کتاب\u{200c}ها");
        assert_eq!(parts.len(), 1);
        assert_eq!(parts["دستدوم"], ["دست", "دوم"]);
    }

    #[test]
    fn mixed_language_and_punctuation() {
        assert_eq!(
            for_query("آموزش Rust، (فارسی)!"),
            ["اموزش", "rust", "فارسی"]
        );
    }
}
