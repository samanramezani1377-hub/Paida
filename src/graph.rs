//! Trust and distrust carried along the links between sites.

use std::collections::{HashMap, HashSet};

const DAMPING: f64 = 0.85;
const ROUNDS: usize = 20;
/// Links to clean sites assumed for every site, so one bad link says little.
const PRIOR_LINKS: f64 = 3.0;

/// What the links say about one site, both from 0 to 1.
#[derive(Debug, Default, Clone, Copy)]
pub struct Standing {
    /// Reached from trusted sites (TrustRank); 1 is an average share or more.
    pub trust: f64,
    /// Links to bad sites, directly or through others (Anti-TrustRank). Being
    /// linked to by a bad site costs nothing.
    pub distrust: f64,
}

/// Judges every site named in `links`, given as (source, target).
pub fn standings(
    links: &[(String, String)],
    trusted: &HashSet<String>,
    bad: &HashSet<String>,
) -> HashMap<String, Standing> {
    let mut ids: HashMap<&str, usize> = HashMap::new();
    let mut names: Vec<&str> = Vec::new();
    let mut edges = HashSet::new();
    for (source, target) in links {
        if source == target {
            continue;
        }
        let mut ends = [0; 2];
        for (end, name) in ends.iter_mut().zip([source.as_str(), target.as_str()]) {
            *end = *ids.entry(name).or_insert_with(|| {
                names.push(name);
                names.len() - 1
            });
        }
        edges.insert((ends[0], ends[1]));
    }
    let n = names.len();
    let mut out = vec![0_usize; n];
    for &(source, _) in &edges {
        out[source] += 1;
    }

    let seeds: Vec<bool> = names.iter().map(|s| trusted.contains(*s)).collect();
    let count = seeds.iter().filter(|&&s| s).count().max(1) as f64;
    let restart: Vec<f64> = seeds
        .iter()
        .map(|&s| if s { 1.0 / count } else { 0.0 })
        .collect();
    let mut trust = restart.clone();
    for _ in 0..ROUNDS {
        let mut next: Vec<f64> = restart.iter().map(|r| (1.0 - DAMPING) * r).collect();
        for &(source, target) in &edges {
            // A site already judged bad cannot pass on trust it received.
            if !bad.contains(names[source]) {
                next[target] += DAMPING * trust[source] / out[source] as f64;
            }
        }
        trust = next;
    }

    let start: Vec<f64> = names
        .iter()
        .map(|s| if bad.contains(*s) { 1.0 } else { 0.0 })
        .collect();
    let mut distrust = start.clone();
    for _ in 0..ROUNDS {
        let mut sum = vec![0.0; n];
        for &(source, target) in &edges {
            sum[source] += distrust[target];
        }
        for (((d, &start), &seed), (&sum, &links)) in distrust
            .iter_mut()
            .zip(&start)
            .zip(&seeds)
            .zip(sum.iter().zip(&out))
        {
            *d = if start > 0.0 {
                1.0
            } else if seed {
                0.0
            } else {
                DAMPING * sum / (links as f64 + PRIOR_LINKS)
            };
        }
    }

    names
        .iter()
        .enumerate()
        .map(|(i, name)| {
            let standing = Standing {
                trust: (trust[i] * n as f64).min(1.0),
                distrust: distrust[i],
            };
            (name.to_string(), standing)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bad_sites_cannot_pass_trust_to_their_outbound_links() {
        let links = vec![
            ("good".to_string(), "bad".to_string()),
            ("bad".to_string(), "downstream".to_string()),
        ];
        let trusted = HashSet::from(["good".to_string()]);
        let bad = HashSet::from(["bad".to_string()]);
        let standing = standings(&links, &trusted, &bad);
        assert!(standing["bad"].trust > 0.0);
        assert_eq!(standing["downstream"].trust, 0.0);
    }

    #[test]
    fn trust_flows_forward_and_distrust_backward() {
        let links: Vec<(String, String)> =
            [("good", "friend"), ("seller", "bad"), ("bad", "victim")]
                .iter()
                .map(|(a, b)| (a.to_string(), b.to_string()))
                .collect();
        let trusted = HashSet::from(["good".to_string()]);
        let bad = HashSet::from(["bad".to_string()]);
        let s = standings(&links, &trusted, &bad);
        assert!(s["friend"].trust > 0.0);
        assert!(s["seller"].distrust > 0.0);
        assert!(s["victim"].distrust == 0.0);
        assert!(s["friend"].distrust == 0.0);
    }
}
