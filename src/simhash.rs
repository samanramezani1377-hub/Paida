//! SimHash of a page's words: near-equal texts get near-equal numbers.

use std::collections::HashMap;

/// Shorter pages share too much by chance to be compared.
const MIN_WORDS: usize = 50;
/// Hashes this many bits apart or less are the same text.
const MAX_DISTANCE: u32 = 3;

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

/// The hash of the three word runs of words, or None for a short text.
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

#[derive(Default)]
struct Node {
    hash: u64,
    group: usize,
    /// BK-tree edges are Hamming distances from this node.
    children: Vec<(u32, usize)>,
}

fn mixed_order(value: u64) -> u64 {
    // SplitMix64 finalizer: deterministic but avoids inserting ordered hashes
    // into the metric tree in their numeric order.
    let mut z = value;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// Calls found(a, b) for pairs of near-equal hashes. A pair may repeat.
///
/// A BK-tree over Hamming distance finds every distinct hash within distance 3;
/// unlike the old sorted-band scan, there is no fixed 64-neighbour cutoff.
/// Exact duplicate groups are collapsed into one tree node, keeping a popular
/// repeated hash linear in the number of copies rather than quadratic.
pub fn near_pairs(hashes: &[Option<u64>], mut found: impl FnMut(usize, usize)) {
    let mut grouped: HashMap<u64, Vec<usize>> = HashMap::new();
    for (index, hash) in hashes.iter().enumerate() {
        if let Some(hash) = hash {
            grouped.entry(*hash).or_default().push(index);
        }
    }

    let mut groups: Vec<(u64, Vec<usize>)> = grouped.into_iter().collect();
    groups.sort_unstable_by_key(|(hash, _)| mixed_order(*hash));

    let mut tree: Vec<Node> = Vec::with_capacity(groups.len());
    for (group_index, (hash, indices)) in groups.iter().enumerate() {
        let Some((&first, rest)) = indices.split_first() else {
            continue;
        };
        for &other in rest {
            found(first, other);
        }

        // Query the tree before inserting this distinct hash. Every matching
        // BK-tree node represents a group of exact duplicate pages.
        if !tree.is_empty() {
            let mut pending = vec![0usize];
            while let Some(node_index) = pending.pop() {
                let node = &tree[node_index];
                let distance = (node.hash ^ *hash).count_ones();
                if distance <= MAX_DISTANCE {
                    let matched = &groups[node.group].1;
                    if let Some((&matched_first, matched_rest)) = matched.split_first() {
                        found(matched_first, first);
                        for &other in matched_rest {
                            found(other, first);
                        }
                        for &other in rest {
                            found(matched_first, other);
                        }
                    }
                }
                let low = distance.saturating_sub(MAX_DISTANCE);
                let high = distance.saturating_add(MAX_DISTANCE);
                for &(edge, child) in &node.children {
                    if (low..=high).contains(&edge) {
                        pending.push(child);
                    }
                }
            }
        }

        // Standard BK-tree insertion. Children are keyed by exact Hamming
        // distance, so later radius queries can safely prune distant branches.
        if tree.is_empty() {
            tree.push(Node {
                hash: *hash,
                group: group_index,
                children: Vec::new(),
            });
            continue;
        }
        let mut current = 0usize;
        loop {
            let distance = (tree[current].hash ^ *hash).count_ones();
            let next = tree[current]
                .children
                .iter()
                .find_map(|&(edge, child)| (edge == distance).then_some(child));
            if let Some(child) = next {
                current = child;
            } else {
                let child = tree.len();
                tree.push(Node {
                    hash: *hash,
                    group: group_index,
                    children: Vec::new(),
                });
                tree[current].children.push((distance, child));
                break;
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

    #[test]
    fn near_hash_after_sixty_four_unrelated_values_is_still_found() {
        let mut hashes: Vec<Option<u64>> = (1..=64).map(|v| Some((v as u64) << 16)).collect();
        let first = hashes.len();
        let close = 1u64 << 63;
        let neighbour = close | (1u64 << 47);
        hashes.push(Some(close));
        hashes.push(Some(neighbour));

        let mut found_pair = false;
        near_pairs(&hashes, |a, b| {
            if (a == first && b == first + 1) || (a == first + 1 && b == first) {
                found_pair = true;
            }
        });
        assert!(found_pair);
    }

    #[test]
    fn all_matches_within_radius_three_are_found() {
        let base = 0x1234_5678_9abc_def0u64;
        let hashes = [
            Some(base),
            Some(base ^ 1),
            Some(base ^ 0b111),
            Some(base ^ 0b1111),
            Some(base ^ (1 << 20)),
            Some(base ^ u64::MAX),
        ];
        let mut pairs = HashMap::new();
        near_pairs(&hashes, |a, b| {
            pairs.insert((a.min(b), a.max(b)), true);
        });
        for a in 0..hashes.len() {
            for b in a + 1..hashes.len() {
                let distance = (hashes[a].unwrap() ^ hashes[b].unwrap()).count_ones();
                assert_eq!(
                    pairs.contains_key(&(a, b)),
                    distance <= MAX_DISTANCE,
                    "pair {a},{b} has distance {distance}"
                );
            }
        }
    }
}
