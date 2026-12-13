//! Persian/English normalisation. The same code runs at index and query time.

use std::collections::HashMap;

pub const ZWNJ: char = '\u{200c}';

const PREFIXES: [&str; 2] = ["می", "نمی"];
const SUFFIXES: [&str; 5] = ["ها", "های", "هایی", "تر", "ترین"];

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

/// Text to be indexed: every compound yields its joined form and then its parts.
pub fn for_index(input: &str) -> String {
    let mut out = Vec::new();
    for word in words(input) {
        if word.contains(ZWNJ) {
            out.push(word.replace(ZWNJ, ""));
            out.extend(
                word.split(ZWNJ)
                    .filter(|p| !p.is_empty() && !PREFIXES.contains(p) && !SUFFIXES.contains(p))
                    .map(str::to_string),
            );
        } else {
            out.push(word);
        }
    }
    out.join(" ")
}

/// Query terms: compounds are searched in their joined form only.
pub fn for_query(input: &str) -> Vec<String> {
    words(input).iter().map(|w| w.replace(ZWNJ, "")).collect()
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
            (parts.len() > 1).then(|| (word.replace(ZWNJ, ""), parts))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arabic_letters_and_digits() {
        assert_eq!(for_query("كتابي ۱۴۰۵ ٢٠"), ["کتابی", "1405", "20"]);
    }

    #[test]
    fn three_spellings_of_a_verb_match() {
        for q in ["می‌روم", "می روم", "میروم"] {
            assert_eq!(for_query(q), ["میروم"], "{q}");
        }
    }

    #[test]
    fn plural_is_found_by_singular() {
        for text in ["کتاب‌ها", "کتاب ها"] {
            assert_eq!(for_index(text), "کتابها کتاب", "{text}");
        }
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
