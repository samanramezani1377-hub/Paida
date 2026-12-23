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

fn jalali_leap_year(year: i64) -> bool {
    const BREAKS: [i64; 20] = [
        -61, 9, 38, 199, 426, 686, 756, 818, 1111, 1181, 1210, 1635, 2060, 2097, 2192,
        2262, 2324, 2394, 2456, 3178,
    ];
    let mut leap_j = -14;
    let mut jp = BREAKS[0];
    let mut jump = 0;
    for jm in BREAKS.iter().skip(1) {
        jump = *jm - jp;
        if year < *jm {
            break;
        }
        leap_j += jump.div_euclid(33) * 8 + jump.rem_euclid(33) / 4;
        jp = *jm;
    }
    let n = year - jp;
    leap_j += n.div_euclid(33) * 8 + (n.rem_euclid(33) + 3) / 4;
    if jump.rem_euclid(33) == 4 && jump - n == 4 {
        leap_j += 1;
    }
    let gy = year + 621;
    let leap_g = gy.div_euclid(4) - ((gy.div_euclid(100) + 1) * 3).div_euclid(4) - 150;
    let _march = 20 + leap_j - leap_g;
    let mut n = n;
    if jump - n < 6 {
        n = n - jump + (jump + 4).div_euclid(33) * 33;
    }
    let cycle_position = (n + 1).rem_euclid(33);
    let leap = if cycle_position == 0 {
        4
    } else {
        (cycle_position - 1).rem_euclid(4)
    };
    leap == 0
}

fn calendar_day(year: i64, month: i64, day: i64) -> Option<i64> {
    if !(1..=12).contains(&month) {
        return None;
    }
    match year {
        1300..1500 => {
            // Jalali months 1-6 have 31 days, 7-11 have 30, and Esfand
            // has 29 or 30 depending on the leap year.
            let max_day = if month <= 6 {
                31
            } else if month <= 11 {
                30
            } else if jalali_leap_year(year) {
                30
            } else {
                29
            };
            if !(1..=max_day).contains(&day) {
                return None;
            }
            Some(jalali_day(year, month, day))
        }
        1990..2100 => {
            let max_day = match month {
                1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
                4 | 6 | 9 | 11 => 30,
                2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
                2 => 28,
                _ => return None,
            };
            (1..=max_day)
                .contains(&day)
                .then(|| gregorian_day(year, month, day))
        }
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
        let day = w[0].parse().ok()?;
        calendar_day(jalali_year(&w[2])?, month_number(&w[1])?, day)
    });
    // Do not reinterpret an impossible day/month/year as a month-only date.
    let has_written_date = words.windows(3).any(|w| {
        w[0].parse::<i64>().is_ok()
            && month_number(&w[1]).is_some()
            && jalali_year(&w[2]).is_some()
    });
    if has_written_date {
        return written;
    }
    let numeric = || {
        words
            .windows(3)
            .find_map(|w| calendar_day(jalali_year(&w[0])?, w[1].parse().ok()?, w[2].parse().ok()?))
    };
    let month_only = || {
        words
            .windows(2)
            .find_map(|w| calendar_day(jalali_year(&w[1])?, month_number(&w[0])?, 15))
    };
    written.or_else(numeric).or_else(month_only)
}

/// Gregorian year/month/day for a Unix-epoch day.
fn gregorian_date(day: i64) -> (i64, i64, i64) {
    let z = day + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let date = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    year += if month <= 2 { 1 } else { 0 };
    (year, month, date)
}
fn current_jalali_year(today: i64) -> i64 {
    let (year, month, day) = gregorian_date(today);
    year - if (month, day) >= (3, 21) { 621 } else { 622 }
}

/// The latest recent Jalali year written alone in a title. A number followed
/// by a unit of money is a price.
fn title_year(title: &str, today: i64) -> Option<i64> {
    let words = split_digits(title);
    let money: Vec<String> = ["تومان", "ریال", "هزار", "میلیون"]
        .iter()
        .flat_map(|w| for_query(w))
        .collect();
    let newest = current_jalali_year(today) + 1;
    words
        .iter()
        .enumerate()
        .filter(|(i, _)| words.get(i + 1).is_none_or(|next| !money.contains(next)))
        .filter_map(|(_, word)| jalali_year(word))
        .filter(|year| (1390..=newest).contains(year))
        .max()
}

fn title_day_without_year(title: &str, today: i64) -> Option<i64> {
    let words = split_digits(title);
    let current_year = current_jalali_year(today);
    let date = words
        .windows(2)
        .find_map(|w| {
            let day = w[0].parse().ok().filter(|d| (1..=31).contains(d))?;
            Some((month_number(&w[1])?, day))
        })
        .or_else(|| {
            words.windows(2).find_map(|w| {
                let day = w[1].parse().ok().filter(|d| (1..=31).contains(d))?;
                Some((month_number(&w[0])?, day))
            })
        })?;
    let (month, day) = date;
    if day > if month <= 6 { 31 } else { 30 } {
        return None;
    }
    [current_year, current_year - 1]
        .into_iter()
        .map(|year| jalali_day(year, month, day))
        .filter(|candidate| *candidate <= today + 1)
        .max()
}
/// Score multiplier. Undated pages are left as they are, unless the title
/// names a past year.
pub fn factor(title: &str, published: Option<i64>, today: i64) -> f32 {
    let title_date = title_day(title);
    // A future full date must not fall through to the yearless parser, which
    // could otherwise reinterpret it as a date in the current year.
    let date = match title_date {
        Some(day) if day <= today.saturating_add(1) => Some(day),
        Some(_) => None,
        None => title_day_without_year(title, today),
    }
    .or_else(|| published.filter(|day| *day <= today.saturating_add(1)));
    match date.map(|day| today - day) {
        None if title_year(title, today).is_some_and(|y| y < current_jalali_year(today)) => 0.8,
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
    fn month_day_without_year_uses_a_plausible_jalali_year() {
        assert_eq!(
            title_day_without_year("خبر امروز ۲۳ آذر", 20_800),
            Some(20_801)
        );
        assert!(title_day_without_year("خبر ۱۲ دی", 20_800).unwrap() < 20_800);
        assert!(title_day_without_year("خبر ۳۲ آذر", 20_800).is_none());
        assert_eq!(factor("خبر ۲۳ آذر", None, 20_800), 1.5);
    }

    #[test]
    fn a_past_year_alone_lowers_undated_pages() {
        assert_eq!(factor("ثبت نام ۱۴۰۴", None, 20_800), 0.8);
        assert_eq!(factor("ثبت نام ۱۴۰۵", None, 20_800), 1.0);
        assert_eq!(factor("گوشی ۱۴۰۰ تومان", None, 20_800), 1.0);
        // A stated publication day wins over the year in the title.
        assert_eq!(factor("پژو مدل ۱۴۰۲", Some(20_800), 20_800), 1.5);
    }

    #[test]
    fn impossible_and_future_dates_do_not_get_a_freshness_bonus() {
        assert_eq!(title_day("۳۱ مهر ۱۴۰۵"), None);
        assert_eq!(title_day("۳۱ آذر ۱۴۰۵"), None);
        assert!(calendar_day(1403, 12, 30).is_some());
        assert!(calendar_day(1404, 12, 30).is_none());
        assert_eq!(factor("خبر ۲۳ آذر ۱۴۰۶", None, 20_800), 1.0);
        assert_eq!(factor("خبر", Some(20_810), 20_800), 1.0);
        // An invalid/future title date may still use a valid stored publication date.
        assert_eq!(factor("خبر ۲۳ آذر ۱۴۰۶", Some(20_780), 20_800), 0.8);
    }

    #[test]
    fn old_prices_rank_lower() {
        assert!(factor("۲۲ آذر ۱۴۰۵", None, 20800) > factor("۳۱ مرداد ۱۴۰۵", None, 20800));
        assert!(factor("خبر", Some(20800), 20800) > factor("خبر", Some(20000), 20800));
        assert!(is_time_sensitive(&for_query("قیمت گوشی")));
        assert!(!is_time_sensitive(&for_query("آموزش پایتون")));
    }
}
