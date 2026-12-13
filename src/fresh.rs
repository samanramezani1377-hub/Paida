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
const TIME_SENSITIVE: [&str; 8] = [
    "قیمت",
    "نرخ",
    "امروز",
    "اخبار",
    "خبر",
    "نتایج",
    "وضعیت",
    "جدید",
];
/// 1 Farvardin 1405 (21 March 2026) in days since the Unix epoch.
const FARVARDIN_1405: i64 = 20533;

pub fn is_time_sensitive(terms: &[String]) -> bool {
    let words: Vec<String> = TIME_SENSITIVE.iter().flat_map(|w| for_query(w)).collect();
    terms.iter().any(|t| words.contains(t))
}

/// The first "day month year" in `title`, in days since the Unix epoch. Exact to
/// within a day or so, which is enough for ranking.
pub fn title_day(title: &str) -> Option<i64> {
    let words = for_query(title);
    words.windows(3).find_map(|w| {
        let day: i64 = w[0].parse().ok().filter(|d| (1..=31).contains(d))?;
        let month = MONTHS
            .iter()
            .position(|m| for_query(m).first() == Some(&w[1]))? as i64;
        let year: i64 = w[2].parse().ok().filter(|y| (1300..1500).contains(y))?;
        let before_month = month * 31 - (month - 6).max(0);
        Some(FARVARDIN_1405 + (year - 1405) * 1461 / 4 + before_month + day - 1)
    })
}

/// Score multiplier. Undated pages are left as they are.
pub fn factor(title: &str, today: i64) -> f32 {
    match title_day(title).map(|d| today - d) {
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
    fn old_prices_rank_lower() {
        assert!(factor("۲۲ آذر ۱۴۰۵", 20800) > factor("۳۱ مرداد ۱۴۰۵", 20800));
        assert!(is_time_sensitive(&for_query("قیمت گوشی")));
        assert!(!is_time_sensitive(&for_query("آموزش پایتون")));
    }
}
