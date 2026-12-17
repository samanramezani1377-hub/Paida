//! Relevance measurement. Each line: query<TAB>accepted URL parts split by `|`.

use anyhow::Result;

use crate::index::SearchIndex;
use crate::spam;
use crate::store::Store;

const TOP: usize = 10;

fn parse(line: &str) -> Option<(&str, Vec<&str>)> {
    if line.starts_with('#') {
        return None;
    }
    let (query, expected) = line.split_once('\t')?;
    let accepted: Vec<&str> = expected
        .split('|')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect();
    (!accepted.is_empty()).then_some((query, accepted))
}

/// A summary line, then one line per missed query.
pub fn run(index: &SearchIndex, store: &Store, text: &str) -> Result<String> {
    let (mut total, mut found) = (0_u32, 0_u32);
    let (mut reciprocal, mut spam_hits) = (0.0_f64, 0_usize);
    let mut misses = String::new();
    for (query, accepted) in text.lines().filter_map(parse) {
        total += 1;
        let hits = index.search(store, query, 0, TOP)?;
        spam_hits += hits
            .iter()
            .filter(|h| {
                let input = spam::Input {
                    host: &h.host,
                    title: &h.title,
                    ..Default::default()
                };
                spam::page_score(&input) >= spam::THRESHOLD
            })
            .count();
        match hits
            .iter()
            .position(|h| accepted.iter().any(|p| h.url.contains(p)))
        {
            Some(rank) => {
                found += 1;
                reciprocal += 1.0 / (rank + 1) as f64;
            }
            None => misses.push_str(&format!("\nmiss: {query}")),
        }
    }
    let mrr = reciprocal / f64::from(total.max(1));
    Ok(format!(
        "hit@10: {found}/{total}, MRR: {mrr:.3}, spam in results: {spam_hits}{misses}"
    ))
}

#[cfg(test)]
mod tests {
    use super::parse;

    #[test]
    fn lines_with_several_accepted_sites() {
        assert_eq!(parse("q\ta.ir| b.ir"), Some(("q", vec!["a.ir", "b.ir"])));
        assert_eq!(parse("# q\ta.ir"), None);
        assert_eq!(parse("q"), None);
    }
}
