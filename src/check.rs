//! Availability probe. Run it from inside Iran.
//! A success on a normal day does NOT prove the site works during a blackout.

use std::time::Instant;

use anyhow::Result;
use url::Url;

use crate::extract::{decode, extract};
use crate::fetch::{Fetcher, Response};
use crate::store::Store;

pub async fn probe(fetcher: &Fetcher, host: &str) -> (&'static str, String) {
    let started = Instant::now();
    let Ok(mut url) = Url::parse(&format!("https://{host}/")) else {
        return ("unreachable", "invalid host".into());
    };
    for _ in 0..5 {
        match fetcher.get(&url).await {
            Ok(Response::Redirect(next)) => url = next,
            Ok(Response::Status(s)) => return ("unreachable", format!("HTTP {s}")),
            Ok(Response::Throttled(_)) => return ("unreachable", "HTTP 429 or 503".into()),
            Ok(Response::Page { body, charset, .. }) => {
                let page = extract(&url, &decode(&body, charset.as_deref()));
                let ms = started.elapsed().as_millis();
                let assets: Vec<_> = page.external_assets.into_iter().collect();
                let state = if assets.is_empty() {
                    "reachable"
                } else {
                    "reachable_with_external_assets"
                };
                return (state, format!("{ms} ms; external: {}", assets.join(",")));
            }
            Err(e) => return ("unreachable", format!("{e:#}")),
        }
    }
    ("unreachable", "too many redirects".into())
}

pub async fn check_all(store: &Store, fetcher: &Fetcher) -> Result<()> {
    for host in store.hosts()? {
        let (state, detail) = probe(fetcher, &host).await;
        println!("{host}\t{state}\t{detail}");
        store.set_availability(&host, state, &detail)?;
    }
    Ok(())
}
