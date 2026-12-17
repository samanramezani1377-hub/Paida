//! SimHash of a page's words: near-equal texts get near-equal numbers.

use std::collections::HashMap;

/// Shorter pages share too much by chance to be compared.
const MIN_WORDS: usize = 50;
/// Hashes this many bits apart or less are the same text. With four bands, two
/// such hashes always agree on at least one band.
const MAX_DISTANCE: u32 = 3;
/// Distinct neighbouring hashes looked at in a crowded band.
const MAX_NEIGHBOURS: usize = 64;

/// FNV-1a: the same on every build, so stored hashes stay comparable.
fn hash(words: &[String]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325_u64;
    for word in words {
        for byte in word.bytes().chain(*b" ") {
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
        // Group equal hashes first. A popular duplicate must not consume the
        // neighbour budget and hide every other copy behind the first 64 rows.
        let mut buckets: HashMap<u16, HashMap<u64, Vec<usize>>> = HashMap::new();
        for (i, h) in hashes.iter().enumerate() {
            if let Some(h) = *h {
                buckets
                    .entry((h >> (band * 16)) as u16)
                    .or_default()
                    .entry(h)
                    .or_default()
                    .push(i);
            }
        }
        for bucket in buckets.into_values() {
            let mut groups: Vec<(u64, Vec<usize>)> = bucket.into_iter().collect();
            groups.sort_unstable_by_key(|(hash, _)| *hash);
            for (_, indices) in &groups {
                // A star marks every member of an exact-duplicate group while
                // keeping work linear in the number of copies.
                if let Some((&first, rest)) = indices.split_first() {
                    for &other in rest {
                        found(first, other);
                    }
                }
            }
            for (at, (a, left)) in groups.iter().enumerate() {
                for (b, right) in groups.iter().skip(at + 1).take(MAX_NEIGHBOURS) {
                    if (*a ^ *b).count_ones() <= MAX_DISTANCE {
                        let left_first = left[0];
                        let right_first = right[0];
                        found(left_first, right_first);
                        for &other in left.iter().skip(1) {
                            found(left_first, other);
                        }
                        for &other in right.iter().skip(1) {
                            found(right_first, other);
                        }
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

    #[test]
    fn three_bit_neighbours_pair() {
        let mut pairs = Vec::new();
        near_pairs(&[Some(0), Some(7), Some(15)], |a, b| pairs.push((a, b)));
        assert!(
            pairs
                .iter()
                .any(|&(a, b)| (a == 0 && b == 1) || (a == 1 && b == 0))
        );
        assert!(
            !pairs
                .iter()
                .any(|&(a, b)| (a == 0 && b == 2) || (a == 2 && b == 0))
        );
    }

    #[test]
    fn large_exact_duplicate_groups_are_not_cut_off_at_sixty_four() {
        let hashes = vec![Some(0x1234_5678_9abc_def0); 130];
        let mut touched = vec![false; hashes.len()];
        near_pairs(&hashes, |a, b| {
            touched[a] = true;
            touched[b] = true;
        });
        assert!(touched.into_iter().all(|seen| seen));
    }
}
