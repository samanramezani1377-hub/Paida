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
    images_data: PathBuf,
}

#[derive(Deserialize)]
struct ImageParams {
    q: String,
    #[serde(default)]
    page: usize,
}

#[derive(Deserialize)]
struct VideoParams {
    q: String,
    #[serde(default)]
    page: usize,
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
        let store = Store::open_search(&app.data)?;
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

async fn image_search(
    State(app): State<Arc<App>>,
    Query(p): Query<ImageParams>,
) -> Result<Json<Vec<crate::images::ImageHit>>, StatusCode> {
    if p.q.len() > 500 || p.page > 50 {
        return Err(StatusCode::BAD_REQUEST);
    }
    let images_data = app.images_data.clone();
    let search_data = app.data.clone();
    match tokio::task::spawn_blocking(move || {
        crate::images::search(&images_data, &search_data, &p.q, p.page)
    })
    .await
    {
        Ok(Ok(hits)) => Ok(Json(hits)),
        Ok(Err(error)) => {
            eprintln!("image search failed: {error:#}");
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
        Err(error) => {
            eprintln!("image search task failed: {error}");
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

async fn video_search(
    State(app): State<Arc<App>>,
    Query(p): Query<VideoParams>,
) -> Result<Json<Vec<crate::images::VideoHit>>, StatusCode> {
    if p.q.len() > 500 || p.page > 50 {
        return Err(StatusCode::BAD_REQUEST);
    }
    let data = app.images_data.clone();
    let search_data = app.data.clone();
    match tokio::task::spawn_blocking(move || {
        crate::images::search_videos(&data, &search_data, &p.q, p.page)
    })
    .await
    {
        Ok(Ok(h)) => Ok(Json(h)),
        Ok(Err(error)) => {
            eprintln!("video search failed: {error:#}");
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
        Err(error) => {
            eprintln!("video search task failed: {error}");
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}
async fn news_search(
    State(app): State<Arc<App>>,
    Query(p): Query<Params>,
) -> Result<Json<Vec<Hit>>, StatusCode> {
    if p.q.len() > 500 || p.page > 50 {
        return Err(StatusCode::BAD_REQUEST);
    }
    let result = tokio::task::spawn_blocking(move || {
        let store = Store::open_search(&app.data)?;
        let candidates = app.index.search(&store, &p.q, 0, 500)?;
        let today = crate::store::now() / 86_400;
        let mut news = Vec::new();
        for (order, hit) in candidates.into_iter().enumerate() {
            if store.is_news_url(&hit.url)? {
                let published = store.news_published(&hit.url)?;
                let freshness = crate::fresh::factor(&hit.title, published, today);
                news.push((hit.score * freshness, order, hit));
            }
        }
        news.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
        Ok::<_, anyhow::Error>(
            news.into_iter()
                .skip(p.page.saturating_mul(10))
                .take(10)
                .map(|(_, _, hit)| hit)
                .collect::<Vec<_>>(),
        )
    })
    .await;
    match result {
        Ok(Ok(h)) => Ok(Json(h)),
        other => {
            eprintln!("news search failed: {:?}", other.map(|r| r.map(|_| ())));
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

/// Lightweight process/version health check used by deployment tooling.
async fn health() -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "ok": true,
        "version": crate::VERSION
    }))
}

/// The search page is self-contained: it loads nothing from other hosts.
async fn home() -> impl IntoResponse {
    (
        [(
            header::CONTENT_SECURITY_POLICY,
            "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src http: https:; \
             connect-src 'self'; form-action 'self'; base-uri 'none'",
        )],
        Html(include_str!("search.html")),
    )
}

pub fn router(data: PathBuf) -> anyhow::Result<Router> {
    let images_data = std::env::var("PAIDA_IMAGES_DATA_DIR")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| crate::images::default_data_root(&data));
    // Prepare read-only media indexes before exposing the search routes.
    // The background worker is started by the serve command.
    crate::media_index::initialize(&images_data)?;
    let app = Arc::new(App {
        index: SearchIndex::open_current(&data, &Store::open(&data)?)?,
        data,
        images_data,
    });
    Ok(Router::new()
        .route("/", get(home))
        .route("/health", get(health))
        .route("/search", get(search))
        .route("/images", get(image_search))
        .route("/videos", get(video_search))
        .route("/news", get(news_search))
        .with_state(app))
}
