//! A rough test of whether a page is written in Persian.

/// With fewer letters than this there is nothing to judge.
const MIN_LETTERS: usize = 100;
/// Persian text this long surely uses a letter that Arabic does not have.
const ARABIC_CHECK_LETTERS: usize = 200;
const SAMPLE_CHARS: usize = 5000;

/// `None` when the parts hold too little text to tell.
pub fn is_persian(parts: &[&str]) -> Option<bool> {
    let (mut letters, mut arabic, mut persian_only) = (0usize, 0usize, false);
    let chars = parts.iter().flat_map(|p| p.chars()).take(SAMPLE_CHARS);
    for c in chars.filter(|c| c.is_alphabetic()) {
        letters += 1;
        if ('\u{0621}'..='\u{06d3}').contains(&c) {
            arabic += 1;
            persian_only |= matches!(c, 'پ' | 'چ' | 'ژ' | 'گ');
        }
    }
    if letters < MIN_LETTERS {
        return None;
    }
    // Persian pages often carry many Latin names, so a share is enough.
    Some(arabic * 10 >= letters * 3 && (arabic < ARABIC_CHECK_LETTERS || persian_only))
}

#[cfg(test)]
mod tests {
    use super::is_persian;

    #[test]
    fn tells_persian_from_other_languages() {
        let persian = "آموزش برنامه نویسی پایتون برای همه ".repeat(10);
        let english = "Latest technology news and reviews ".repeat(10);
        let arabic = "أخبار العالم العربي اليوم ".repeat(20);
        assert_eq!(is_persian(&[&persian]), Some(true));
        assert_eq!(is_persian(&[&english]), Some(false));
        assert_eq!(is_persian(&[&arabic]), Some(false));
        assert_eq!(is_persian(&["shell"]), None);
    }
}
