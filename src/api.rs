//! Search API. No third-party assets or services.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::{ConnectInfo, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde::Deserialize;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::index::{Hit, SearchIndex};
use crate::store::Store;

const RATE_WINDOW: Duration = Duration::from_secs(60);
const SEARCH_RATE_PER_MINUTE: u32 = 120;
const MEDIA_RATE_PER_MINUTE: u32 = 60;
const MAX_RATE_KEYS: usize = 50_000;

#[derive(Default)]
struct RateLimiter {
    windows: Mutex<HashMap<(IpAddr, u8), RateWindow>>,
}

struct RateWindow {
    started: Instant,
    requests: u32,
}

impl RateLimiter {
    fn allow(&self, ip: IpAddr, class: u8, limit: u32) -> bool {
        let now = Instant::now();
        let Ok(mut windows) = self.windows.lock() else {
            return false;
        };
        if windows.len() > 20_000 {
            windows.retain(|_, window| now.duration_since(window.started) < RATE_WINDOW * 2);
        }
        let key = (ip, class);
        if !windows.contains_key(&key) && windows.len() >= MAX_RATE_KEYS {
            return false;
        }
        let window = windows.entry(key).or_insert(RateWindow {
            started: now,
            requests: 0,
        });
        if now.duration_since(window.started) >= RATE_WINDOW {
            window.started = now;
            window.requests = 0;
        }
        if window.requests >= limit {
            return false;
        }
        window.requests += 1;
        true
    }
}

struct App {
    index: SearchIndex,
    data: PathBuf,
    images_data: PathBuf,
    search_slots: Arc<Semaphore>,
    news_slots: Arc<Semaphore>,
    media_slots: Arc<Semaphore>,
    rate: RateLimiter,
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

fn configured_limit(name: &str, default: usize, maximum: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(default)
        .clamp(1, maximum)
}

fn reserve(app: &App, ip: IpAddr) -> Result<OwnedSemaphorePermit, StatusCode> {
    if !app.rate.allow(ip, 0, SEARCH_RATE_PER_MINUTE) {
        return Err(StatusCode::TOO_MANY_REQUESTS);
    }
    app.search_slots
        .clone()
        .try_acquire_owned()
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
}

async fn reserve_media(app: &App, ip: IpAddr) -> Result<OwnedSemaphorePermit, StatusCode> {
    if !app.rate.allow(ip, 1, MEDIA_RATE_PER_MINUTE) {
        return Err(StatusCode::TOO_MANY_REQUESTS);
    }
    // Media ranking can be I/O-heavy. Queue within the existing per-process
    // limit instead of rejecting an otherwise valid search with an immediate
    // 503 whenever all media workers are briefly occupied.
    app.media_slots
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
}

fn reserve_news(app: &App, ip: IpAddr) -> Result<OwnedSemaphorePermit, StatusCode> {
    if !app.rate.allow(ip, 2, SEARCH_RATE_PER_MINUTE) {
        return Err(StatusCode::TOO_MANY_REQUESTS);
    }
    app.news_slots
        .clone()
        .try_acquire_owned()
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
}

async fn search(
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Query(p): Query<Params>,
    headers: HeaderMap,
) -> Result<Json<Vec<Hit>>, StatusCode> {
    if p.q.len() > 500 || p.page > 50 {
        return Err(StatusCode::BAD_REQUEST);
    }
    let permit = reserve(&app, peer.ip())?;
    let started = Instant::now();
    let user_agent = headers
        .get(header::USER_AGENT)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("unknown")
        .to_string();
    let result = tokio::task::spawn_blocking(move || {
        let _permit = permit;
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
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Query(p): Query<ImageParams>,
) -> Result<Json<Vec<crate::images::ImageHit>>, StatusCode> {
    if p.q.len() > 500 || p.page > 50 {
        return Err(StatusCode::BAD_REQUEST);
    }
    let permit = reserve_media(&app, peer.ip()).await?;
    let images_data = app.images_data.clone();
    let search_data = app.data.clone();
    match tokio::task::spawn_blocking(move || {
        let _permit = permit;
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
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Query(p): Query<VideoParams>,
) -> Result<Json<Vec<crate::images::VideoHit>>, StatusCode> {
    if p.q.len() > 500 || p.page > 50 {
        return Err(StatusCode::BAD_REQUEST);
    }
    let permit = reserve_media(&app, peer.ip()).await?;
    let data = app.images_data.clone();
    let search_data = app.data.clone();
    match tokio::task::spawn_blocking(move || {
        let _permit = permit;
        crate::images::search_videos(&data, &search_data, &p.q, p.page)
    })
    .await
    {
        Ok(Ok(hits)) => Ok(Json(hits)),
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
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Query(p): Query<Params>,
) -> Result<Json<Vec<Hit>>, StatusCode> {
    if p.q.len() > 500 || p.page > 50 {
        return Err(StatusCode::BAD_REQUEST);
    }
    let permit = reserve_news(&app, peer.ip())?;
    let result = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let store = Store::open_search(&app.data)?;
        app.index.search_news(&store, &p.q, p.page, 10)
    })
    .await;
    match result {
        Ok(Ok(hits)) => Ok(Json(hits)),
        other => {
            eprintln!("news search failed: {:?}", other.map(|r| r.map(|_| ())));
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

/// Process liveness only; it deliberately does not open databases or run queries.
async fn health() -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "ok": true,
        "version": crate::VERSION
    }))
}

/// Readiness checks that the actual search DB, query index and both media indexes open.
async fn ready(State(app): State<Arc<App>>) -> Response {
    let check = tokio::task::spawn_blocking(move || {
        let store = Store::open_search(&app.data)?;
        // An empty result is fine; opening Tantivy and executing a real query is
        // what proves that the index is queryable.
        let _ = app.index.search(&store, "paida readiness probe", 0, 1)?;
        let media = crate::media_index::check_ready(&app.images_data)?;
        Ok::<_, anyhow::Error>(media)
    })
    .await;
    match check {
        Ok(Ok(media)) => Json(serde_json::json!({
            "ok": true,
            "version": crate::VERSION,
            "media": {
                "images": media.images,
                "videos": media.videos,
                "pendingImages": media.pending_images,
                "pendingVideos": media.pending_videos
            }
        }))
        .into_response(),
        Ok(Err(error)) => {
            eprintln!("readiness check failed: {error:#}");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({"ok":false,"error":"readiness check failed"})),
            )
                .into_response()
        }
        Err(error) => {
            eprintln!("readiness task failed: {error}");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({"ok":false,"error":"readiness task failed"})),
            )
                .into_response()
        }
    }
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
        .filter(|value| !value.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| crate::images::default_data_root(&data));
    crate::media_index::initialize(&images_data)?;
    let app = Arc::new(App {
        index: SearchIndex::open_current(&data, &Store::open(&data)?)?,
        data,
        images_data,
        search_slots: Arc::new(Semaphore::new(configured_limit(
            "PAIDA_SEARCH_CONCURRENCY",
            24,
            128,
        ))),
        news_slots: Arc::new(Semaphore::new(configured_limit(
            "PAIDA_NEWS_CONCURRENCY",
            2,
            8,
        ))),
        media_slots: Arc::new(Semaphore::new(configured_limit(
            "PAIDA_MEDIA_CONCURRENCY",
            4,
            16,
        ))),
        rate: RateLimiter::default(),
    });
    Ok(Router::new()
        .route("/", get(home))
        .route("/health", get(health))
        .route("/ready", get(ready))
        .route("/search", get(search))
        .route("/images", get(image_search))
        .route("/videos", get(video_search))
        .route("/news", get(news_search))
        .with_state(app))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_and_media_have_separate_rate_buckets() {
        let limiter = RateLimiter::default();
        let ip = "127.0.0.1".parse().unwrap();
        assert!(limiter.allow(ip, 0, 1));
        assert!(!limiter.allow(ip, 0, 1));
        assert!(limiter.allow(ip, 1, 1));
        assert!(limiter.allow(ip, 2, 1));
    }

    #[test]
    fn configured_limits_are_bounded() {
        assert_eq!(configured_limit("PAIDA_TEST_MISSING_LIMIT", 24, 128), 24);
    }
}
