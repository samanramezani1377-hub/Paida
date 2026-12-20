//! Search API. No third-party assets or services.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{Html, IntoResponse};
use axum::routing::get;
use axum::{Json, Router};
use serde::Deserialize;

use crate::index::{Hit, SearchIndex};
use crate::store::Store;

struct App {
    index: SearchIndex,
    data: PathBuf,
}

#[derive(Deserialize)]
struct Params {
    q: String,
    #[serde(default)]
    page: usize,
}

async fn search(
    State(app): State<Arc<App>>,
    Query(p): Query<Params>,
    headers: HeaderMap,
) -> Result<Json<Vec<Hit>>, StatusCode> {
    if p.q.len() > 500 || p.page > 50 {
        return Err(StatusCode::BAD_REQUEST);
    }
    let started = Instant::now();
    let user_agent = headers
        .get(header::USER_AGENT)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("unknown")
        .to_string();
    let result = tokio::task::spawn_blocking(move || {
        let store = Store::open(&app.data)?;
        let hits = app.index.search(&store, &p.q, p.page, 10)?;
        let _ = crate::admin::record_search(
            &p.q,
            &user_agent,
            hits.len(),
            started.elapsed().as_millis(),
        );
        Ok::<_, anyhow::Error>(hits)
    })
    .await;
    match result {
        Ok(Ok(hits)) => Ok(Json(hits)),
        other => {
            eprintln!("search failed: {:?}", other.map(|r| r.map(|_| ())));
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

/// Lightweight process/version health check used by deployment tooling.
async fn health() -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "ok": true,
        "version": env!("CARGO_PKG_VERSION")
    }))
}

/// The search page is self-contained: it loads nothing from other hosts.
async fn home() -> impl IntoResponse {
    (
        [(
            header::CONTENT_SECURITY_POLICY,
            "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; \
             connect-src 'self'; form-action 'self'; base-uri 'none'",
        )],
        Html(include_str!("search.html")),
    )
}

pub fn router(data: PathBuf) -> anyhow::Result<Router> {
    let app = Arc::new(App {
        index: SearchIndex::open_current(&data, &Store::open(&data)?)?,
        data,
    });
    Ok(Router::new()
        .route("/", get(home))
        .route("/health", get(health))
        .route("/search", get(search))
        .with_state(app))
}
