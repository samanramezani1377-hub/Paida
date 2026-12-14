//! Freshness for queries about prices and news, using the Jalali date that such
//! pages usually carry in their title.

use crate::normalize::for_query;

const MONTHS: [&str; 12] = [
    "فروردین",
    "اردیبهشت",
    "خرداد",
    "تیر",
    "مرداد",
    "شهریور",
    "مهر",
    "آبان",
    "آذر",
    "دی",
    "بهمن",
    "اسفند",
];
const TIME_SENSITIVE: [&str; 15] = [
    "قیمت",
    "نرخ",
    "امروز",
    "اخبار",
    "خبر",
    "نتایج",
    "وضعیت",
    "جدید",
    "فردا",
    "امشب",
    "تعطیلی",
    "زلزله",
    "الودگی",
    "هواشناسی",
    "قطعی",
];
/// 1 Farvardin 1405 (21 March 2026) in days since the Unix epoch.
const FARVARDIN_1405: i64 = 20533;

pub fn is_time_sensitive(terms: &[String]) -> bool {
    let words: Vec<String> = TIME_SENSITIVE.iter().flat_map(|w| for_query(w)).collect();
    terms.iter().any(|t| words.contains(t))
}

/// A Jalali date in days since the Unix epoch. Exact to within a day or so,
/// which is enough for ranking.
fn jalali_day(year: i64, month: i64, day: i64) -> i64 {
    let index = month - 1;
    let before_month = index * 31 - (index - 6).max(0);
    FARVARDIN_1405 + (year - 1405) * 1461 / 4 + before_month + day - 1
}

/// A Gregorian date in days since the Unix epoch.
fn gregorian_day(year: i64, month: i64, day: i64) -> i64 {
    // Years counted from March, so the leap day comes last.
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let of_era = y - era * 400;
    let of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    era * 146_097 + of_era * 365 + of_era / 4 - of_era / 100 + of_year - 719_468
}

fn calendar_day(year: i64, month: i64, day: i64) -> Option<i64> {
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    match year {
        1300..1500 => Some(jalali_day(year, month, day)),
        1990..2100 => Some(gregorian_day(year, month, day)),
        _ => None,
    }
}

/// A numeric date that starts `text`, such as "2026-12-13T10:00" or
/// "1405/09/22".
pub fn parse_date(text: &str) -> Option<i64> {
    let words = split_digits(text);
    match words.as_slice() {
        [year, month, day, ..] => {
            calendar_day(year.parse().ok()?, month.parse().ok()?, day.parse().ok()?)
        }
        _ => None,
    }
}

/// Normalised words, also split where digits meet letters: titles often write
/// "۱۲دی۱۴۰۳".
fn split_digits(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for word in for_query(text) {
        let mut part = String::new();
        for c in word.chars() {
            if part
                .chars()
                .last()
                .is_some_and(|p| p.is_ascii_digit() != c.is_ascii_digit())
            {
                out.push(std::mem::take(&mut part));
            }
            part.push(c);
        }
        out.push(part);
    }
    out
}

fn month_number(word: &str) -> Option<i64> {
    let index = MONTHS
        .iter()
        .position(|m| for_query(m).first().is_some_and(|n| n == word))?;
    Some(index as i64 + 1)
}

fn jalali_year(word: &str) -> Option<i64> {
    word.parse().ok().filter(|y| (1300..1500).contains(y))
}

/// The date in `title`: "day month year", else year/month/day in numbers, else
/// "month year" taken as the middle of that month.
pub fn title_day(title: &str) -> Option<i64> {
    let words = split_digits(title);
    let written = words.windows(3).find_map(|w| {
        let day = w[0].parse().ok().filter(|d| (1..=31).contains(d))?;
        Some(jalali_day(jalali_year(&w[2])?, month_number(&w[1])?, day))
    });
    let numeric = || {
        words
            .windows(3)
            .find_map(|w| calendar_day(jalali_year(&w[0])?, w[1].parse().ok()?, w[2].parse().ok()?))
    };
    let month_only = || {
        words
            .windows(2)
            .find_map(|w| Some(jalali_day(jalali_year(&w[1])?, month_number(&w[0])?, 15)))
    };
    written.or_else(numeric).or_else(month_only)
}

/// Score multiplier. Undated pages are left as they are.
pub fn factor(title: &str, published: Option<i64>, today: i64) -> f32 {
    // The date in the title is about the content; page dates are the fallback.
    match title_day(title).or(published).map(|d| today - d) {
        None => 1.0,
        Some(age) if age <= 2 => 1.5,
        Some(age) if age <= 14 => 1.2,
        Some(age) if age <= 60 => 0.8,
        Some(_) => 0.5,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jalali_dates_in_titles() {
        assert_eq!(title_day("قیمت دلار امروز یکشنبه ۲۲ آذر ۱۴۰۵"), Some(20800));
        assert_eq!(title_day("1 فروردین 1405"), Some(FARVARDIN_1405));
        assert_eq!(title_day("قیمت دلار امروز"), None);
    }

    #[test]
    fn joined_numeric_and_partial_dates() {
        assert_eq!(title_day("آلودگی هوا در ۲۲آذر۱۴۰۵"), Some(20800));
        assert_eq!(title_day("گزارش ۱۴۰۵/۹/۲۲"), Some(20800));
        assert!(title_day("قیمت‌ها در آذر ۱۴۰۵").is_some());
        assert_eq!(parse_date("2026-12-13T10:00:00+03:30"), Some(20800));
        assert_eq!(parse_date("1405-09-22"), Some(20800));
        assert_eq!(parse_date("yesterday"), None);
    }

    #[test]
    fn old_prices_rank_lower() {
        assert!(factor("۲۲ آذر ۱۴۰۵", None, 20800) > factor("۳۱ مرداد ۱۴۰۵", None, 20800));
        assert!(factor("خبر", Some(20800), 20800) > factor("خبر", Some(20000), 20800));
        assert!(is_time_sensitive(&for_query("قیمت گوشی")));
        assert!(!is_time_sensitive(&for_query("آموزش پایتون")));
    }
}
