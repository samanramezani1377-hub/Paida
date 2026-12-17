//! SimHash of a page's words: near-equal texts get near-equal numbers.

use std::collections::HashMap;

/// Shorter pages share too much by chance to be compared.
const MIN_WORDS: usize = 50;
/// Hashes this many bits apart or less are the same text. With four bands, two
/// such hashes always agree on at least one band.
const MAX_DISTANCE: u32 = 3;
/// Neighbours looked at in a crowded band, to keep the work linear.
const MAX_NEIGHBOURS: usize = 64;

/// FNV-1a: the same on every build, so stored hashes stay comparable.
fn hash(words: &[String]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325_u64;
    for word in words {
        for byte in word.bytes().chain([b' ']) {
            h = (h ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
        }
    }
    // FNV mixes its high bits poorly on short input.
    h = (h ^ (h >> 33)).wrapping_mul(0xff51_afd7_ed55_8ccd);
    h ^ (h >> 33)
}

/// The hash of the three word runs of `words`, or `None` for a short text.
pub fn simhash(words: &[String]) -> Option<u64> {
    if words.len() < MIN_WORDS {
        return None;
    }
    let mut votes = [0_i64; 64];
    for run in words.windows(3) {
        let h = hash(run);
        for (bit, vote) in votes.iter_mut().enumerate() {
            *vote += if (h >> bit) & 1 == 1 { 1 } else { -1 };
        }
    }
    Some(
        votes
            .iter()
            .enumerate()
            .fold(0, |h, (bit, &v)| h | (u64::from(v > 0) << bit)),
    )
}

/// Calls `found(a, b)` for pairs of near-equal hashes. A pair may repeat.
pub fn near_pairs(hashes: &[Option<u64>], mut found: impl FnMut(usize, usize)) {
    for band in 0..4 {
        let mut buckets: HashMap<u16, Vec<(u64, usize)>> = HashMap::new();
        for (i, h) in hashes.iter().enumerate() {
            if let Some(h) = *h {
                buckets
                    .entry((h >> (band * 16)) as u16)
                    .or_default()
                    .push((h, i));
            }
        }
        for bucket in buckets.values_mut() {
            bucket.sort_unstable();
            for (at, &(a, i)) in bucket.iter().enumerate() {
                for &(b, j) in bucket.iter().skip(at + 1).take(MAX_NEIGHBOURS) {
                    if (a ^ b).count_ones() <= MAX_DISTANCE {
                        found(i, j);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::normalize::for_query;

    #[test]
    fn equal_texts_pair_and_short_texts_are_skipped() {
        let words = for_query(&"متن نمونه درباره خرید کتاب در شیراز ".repeat(20));
        let h = simhash(&words);
        assert!(h.is_some());
        assert_eq!(simhash(&words[..10]), None);
        let mut pairs = Vec::new();
        near_pairs(&[h, None, h], |a, b| pairs.push((a, b)));
        assert!(pairs.contains(&(0, 2)));
    }

    #[test]
    fn distant_hashes_do_not_pair() {
        let mut pairs = 0;
        near_pairs(&[Some(0), Some(u64::MAX), Some(0xffff)], |_, _| pairs += 1);
        assert_eq!(pairs, 0);
    }
}
