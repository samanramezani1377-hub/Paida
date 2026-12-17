//! Persian/English normalisation. The same code runs at index and query time.

use std::collections::HashMap;

/// Increment only when indexed text produced by normalization changes semantically.
pub const NORMALIZER_VERSION: &str = "2";

pub const ZWNJ: char = '\u{200c}';

const PREFIXES: [&str; 2] = ["می", "نمی"];
const SUFFIXES: [&str; 5] = ["ها", "های", "هایی", "تر", "ترین"];

// Stemming is deliberately light. A missed match costs far less than a wrong
// one: "ی", "ان" and "ات" are part of too many words ("گوشی", "تهران", "نبات")
// to be cut by rule, so only listed plurals lose them.

/// Past stems, safe to recognise without the "می" prefix.
const PAST_ROOTS: [&str; 12] = [
    "رفت",
    "کرد",
    "گفت",
    "شد",
    "امد",
    "دید",
    "داشت",
    "بود",
    "برد",
    "نوشت",
    "گذاشت",
    "خواست",
];
/// Present stems, too short or ambiguous ("رود", "دارم") without the prefix.
const PRESENT_ROOTS: [&str; 10] = [
    "خوان", "توان", "دان", "دار", "گیر", "کن", "گو", "رو", "اور", "ساز",
];
const PREFIXED_ENDINGS: [&str; 9] = ["اند", "ند", "یم", "ید", "ام", "ای", "م", "ی", "د"];
const PAST_ENDINGS: [&str; 5] = ["ند", "یم", "ید", "م", "د"];
/// Words that only look like a past verb with an ending.
const NOT_VERBS: [&str; 1] = ["شدید"];
/// Words whose final "ها" is not a plural.
const HA_WORDS: [&str; 6] = ["تنها", "انتها", "اشتها", "منها", "گرانبها", "پربها"];
/// Words whose final "ای" is not a long vowel followed by the linking "ی".
const AY_WORDS: [&str; 1] = ["برای"];
/// Adjectives whose "تر" may be written joined. Elsewhere it is usually part of
/// the word ("کامپیوتر", "فیلتر", "لیتر").
const ADJECTIVES: [&str; 24] = [
    "بزرگ",
    "کوچک",
    "ارزان",
    "گران",
    "سریع",
    "قوی",
    "ضعیف",
    "ساده",
    "جدید",
    "قدیمی",
    "راحت",
    "سخت",
    "اسان",
    "بالا",
    "پایین",
    "سبک",
    "سنگین",
    "بلند",
    "کوتاه",
    "مناسب",
    "مهم",
    "زیبا",
    "دقیق",
    "محبوب",
];
/// Common plurals in "ان" and "ات", in their normalised spelling.
const PLURALS: [(&str, &str); 41] = [
    ("کاربران", "کاربر"),
    ("مشتریان", "مشتری"),
    ("دانشجویان", "دانشجو"),
    ("پزشکان", "پزشک"),
    ("کودکان", "کودک"),
    ("نوزادان", "نوزاد"),
    ("بیماران", "بیمار"),
    ("زنان", "زن"),
    ("مردان", "مرد"),
    ("جوانان", "جوان"),
    ("معلمان", "معلم"),
    ("کارمندان", "کارمند"),
    ("کارگران", "کارگر"),
    ("مدیران", "مدیر"),
    ("متخصصان", "متخصص"),
    ("مهندسان", "مهندس"),
    ("نویسندگان", "نویسنده"),
    ("بازیگران", "بازیگر"),
    ("بازیکنان", "بازیکن"),
    ("رانندگان", "راننده"),
    ("فروشندگان", "فروشنده"),
    ("سالمندان", "سالمند"),
    ("داوطلبان", "داوطلب"),
    ("درختان", "درخت"),
    ("گیاهان", "گیاه"),
    ("حیوانات", "حیوان"),
    ("محصولات", "محصول"),
    ("خدمات", "خدمت"),
    ("امکانات", "امکان"),
    ("مقالات", "مقاله"),
    ("نکات", "نکته"),
    ("قطعات", "قطعه"),
    ("موضوعات", "موضوع"),
    ("سوالات", "سوال"),
    ("تغییرات", "تغییر"),
    ("تعمیرات", "تعمیر"),
    ("تولیدات", "تولید"),
    ("ترکیبات", "ترکیب"),
    ("خصوصیات", "خصوصیت"),
    ("نظرات", "نظر"),
    ("ازمایشات", "ازمایش"),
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

/// Removes a plural or comparative ending written joined to its word.
fn strip_attached(word: &str) -> Option<&str> {
    let long_enough = |rest: &&str| rest.chars().count() >= 3;
    let ha_word = HA_WORDS.iter().any(|w| {
        word.strip_prefix(w)
            .is_some_and(|rest| matches!(rest, "" | "ی" | "یی"))
    });
    if ha_word {
        return None;
    }
    ["هایی", "های", "ها", "ترین"]
        .iter()
        .find_map(|suffix| word.strip_suffix(suffix).filter(long_enough))
        .or_else(|| {
            word.strip_suffix("تر")
                .filter(|rest| ADJECTIVES.contains(rest))
        })
        // The linking "ی" after a long vowel: "راهنمای", "هوای".
        .or_else(|| {
            word.strip_suffix('ی')
                .filter(|rest| rest.ends_with('ا') && long_enough(rest))
                .filter(|_| !AY_WORDS.contains(&word))
        })
}

/// The stem of a verb form.
fn verb_stem(word: &str) -> Option<&str> {
    if let Some(bare) = word.strip_prefix("نمی").or_else(|| word.strip_prefix("می")) {
        let prefix = word.len() - bare.len();
        return PREFIXED_ENDINGS.iter().find_map(|ending| {
            let root = bare.strip_suffix(ending)?;
            (PAST_ROOTS.contains(&root) || PRESENT_ROOTS.contains(&root))
                .then(|| &word[..prefix + root.len()])
        });
    }
    if NOT_VERBS.contains(&word) {
        return None;
    }
    PAST_ENDINGS.iter().find_map(|ending| {
        word.strip_suffix(ending)
            .filter(|root| PAST_ROOTS.contains(root))
    })
}

/// The stem of a word, joined, shared by indexing and querying. A ZWNJ before
/// a suffix marks it as a suffix for certain, so it is read before it is lost.
fn stem(word: &str) -> Option<String> {
    let mut base = word;
    while let Some(rest) = SUFFIXES
        .iter()
        .find_map(|suffix| base.strip_suffix(suffix)?.strip_suffix(ZWNJ))
    {
        base = rest;
    }
    let joined = base.replace(ZWNJ, "");
    // "حرفه‌ای": an adjective ending, not a plural or a linking "ی".
    let adjective = base
        .strip_suffix("ای")
        .is_some_and(|rest| rest.ends_with(ZWNJ));
    let mut out = match strip_attached(&joined) {
        Some(rest) if !adjective => rest,
        _ => &joined,
    };
    if let Some((_, singular)) = PLURALS.iter().find(|(plural, _)| *plural == out) {
        out = singular;
    }
    out = verb_stem(out).unwrap_or(out);
    (out != word.replace(ZWNJ, "")).then(|| out.to_string())
}

fn stemmed(word: &str) -> String {
    stem(word).unwrap_or_else(|| word.replace(ZWNJ, ""))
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
        let singular = stem(&word).filter(|s| parts.as_slice() != [s.as_str()]);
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
    words(input).iter().map(|w| stemmed(w)).collect()
}

/// The words of a query as written (joined), keyed by their stem, where the two
/// differ. Pages using the same form as the query should rank first.
pub fn query_surfaces(input: &str) -> HashMap<String, Vec<String>> {
    let mut out: HashMap<String, Vec<String>> = HashMap::new();
    for word in words(input) {
        let surface = word.replace(ZWNJ, "");
        let term = stemmed(&word);
        if term != surface {
            let forms = out.entry(term).or_default();
            if !forms.contains(&surface) {
                forms.push(surface);
            }
        }
    }
    out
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
            (parts.len() > 1).then(|| (stemmed(word), parts))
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
    fn endings_that_belong_to_the_word_are_kept() {
        for word in [
            "گوشی",
            "تهران",
            "ساختمان",
            "درمان",
            "ابان",
            "ایرانی",
            "نبات",
            "کامپیوتر",
            "فیلتر",
            "انتهای",
            "تنهایی",
            "رود",
            "شدید",
            "دارم",
        ] {
            assert_eq!(for_query(word), [word], "{word}");
            assert_eq!(for_index(word), word, "{word}");
        }
    }

    #[test]
    fn listed_plurals_and_comparatives_are_stemmed() {
        assert_eq!(for_index("کاربران"), "کاربران کاربر");
        assert_eq!(for_query("محصولات"), ["محصول"]);
        for word in ["بزرگ‌ترین", "بزرگترین", "بزرگتر", "بزرگ‌ترین‌ها"]
        {
            assert_eq!(for_query(word), ["بزرگ"], "{word}");
        }
        assert_eq!(for_query("گوشی‌ها گوشیهای"), ["گوشی", "گوشی"]);
    }

    #[test]
    fn linking_ye_is_removed_but_not_from_words_that_own_it() {
        assert_eq!(for_query("راهنمای هوای"), ["راهنما", "هوا"]);
        assert_eq!(for_query("برای حرفه‌ای"), ["برای", "حرفهای"]);
    }

    #[test]
    fn query_surfaces_keep_the_written_form() {
        let surfaces = query_surfaces("کاربران گوشی");
        assert_eq!(surfaces.len(), 1);
        assert_eq!(surfaces["کاربر"], ["کاربران"]);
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
