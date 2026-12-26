//! Search API. No third-party assets or services.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicUsize, Ordering};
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
const RATE_CLEANUP_EVERY: usize = 1024;
const SEARCH_QUEUE_WAIT: Duration = Duration::from_millis(200);
const NEWS_QUEUE_WAIT: Duration = Duration::from_millis(500);
const MEDIA_QUEUE_WAIT: Duration = Duration::from_secs(2);
const MAX_SEARCH_WAITERS: usize = 48;
const MAX_NEWS_WAITERS: usize = 4;
const MAX_MEDIA_WAITERS: usize = 16;

#[derive(Default)]
struct RateLimiter {
    windows: Mutex<HashMap<(IpAddr, u8), RateWindow>>,
    checks: AtomicUsize,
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
        // Expire idle clients periodically, not only after the map has already
        // grown large. The hard key cap remains a final memory bound.
        let checks = self.checks.fetch_add(1, Ordering::Relaxed);
        if checks % RATE_CLEANUP_EVERY == 0 || windows.len() >= MAX_RATE_KEYS {
            windows.retain(|_, window| now.duration_since(window.started) < RATE_WINDOW);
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
    index: Arc<SearchIndex>,
    media_indexes: Arc<crate::media_index::MediaSearchIndexes>,
    data: PathBuf,
    images_data: PathBuf,
    search_slots: Arc<Semaphore>,
    news_slots: Arc<Semaphore>,
    media_slots: Arc<Semaphore>,
    search_waiters: AtomicUsize,
    news_waiters: AtomicUsize,
    media_waiters: AtomicUsize,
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

struct WaiterGuard<'a>(&'a AtomicUsize);

impl Drop for WaiterGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// A bounded, timed admission queue. The RAII guard also releases its queue
/// count when a client disconnects and cancels the request future.
async fn acquire_bounded(
    slots: &Arc<Semaphore>,
    waiters: &AtomicUsize,
    max_waiters: usize,
    wait: Duration,
) -> Result<OwnedSemaphorePermit, StatusCode> {
    if let Ok(permit) = slots.clone().try_acquire_owned() {
        return Ok(permit);
    }

    let mut queued = waiters.load(Ordering::Relaxed);
    loop {
        if queued >= max_waiters {
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
        match waiters.compare_exchange_weak(
            queued,
            queued + 1,
            Ordering::AcqRel,
            Ordering::Relaxed,
        ) {
            Ok(_) => break,
            Err(actual) => queued = actual,
        }
    }
    let _guard = WaiterGuard(waiters);
    match tokio::time::timeout(wait, slots.clone().acquire_owned()).await {
        Ok(Ok(permit)) => Ok(permit),
        Ok(Err(_)) | Err(_) => Err(StatusCode::SERVICE_UNAVAILABLE),
    }
}

async fn reserve(app: &App, ip: IpAddr) -> Result<OwnedSemaphorePermit, StatusCode> {
    if !app.rate.allow(ip, 0, SEARCH_RATE_PER_MINUTE) {
        return Err(StatusCode::TOO_MANY_REQUESTS);
    }
    acquire_bounded(
        &app.search_slots,
        &app.search_waiters,
        MAX_SEARCH_WAITERS,
        SEARCH_QUEUE_WAIT,
    )
    .await
}

async fn reserve_media(app: &App, ip: IpAddr) -> Result<OwnedSemaphorePermit, StatusCode> {
    if !app.rate.allow(ip, 1, MEDIA_RATE_PER_MINUTE) {
        return Err(StatusCode::TOO_MANY_REQUESTS);
    }
    acquire_bounded(
        &app.media_slots,
        &app.media_waiters,
        MAX_MEDIA_WAITERS,
        MEDIA_QUEUE_WAIT,
    )
    .await
}

async fn reserve_news(app: &App, ip: IpAddr) -> Result<OwnedSemaphorePermit, StatusCode> {
    if !app.rate.allow(ip, 2, SEARCH_RATE_PER_MINUTE) {
        return Err(StatusCode::TOO_MANY_REQUESTS);
    }
    acquire_bounded(
        &app.news_slots,
        &app.news_waiters,
        MAX_NEWS_WAITERS,
        NEWS_QUEUE_WAIT,
    )
    .await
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
    let permit = reserve(&app, peer.ip()).await?;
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
    let page_index = app.index.clone();
    let media_indexes = app.media_indexes.clone();
    match tokio::task::spawn_blocking(move || {
        let _permit = permit;
        crate::images::search_with_indexes(
            &images_data,
            &search_data,
            &media_indexes,
            &page_index,
            &p.q,
            p.page,
        )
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
    let page_index = app.index.clone();
    let media_indexes = app.media_indexes.clone();
    match tokio::task::spawn_blocking(move || {
        let _permit = permit;
        crate::images::search_videos_with_indexes(
            &data,
            &search_data,
            &media_indexes,
            &page_index,
            &p.q,
            p.page,
        )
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
    let permit = reserve_news(&app, peer.ip()).await?;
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
    let media_indexes = Arc::new(crate::media_index::open_search_indexes(&images_data)?);
    let app = Arc::new(App {
        index: Arc::new(SearchIndex::open_current(&data, &Store::open(&data)?)?),
        media_indexes,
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
        search_waiters: AtomicUsize::new(0),
        news_waiters: AtomicUsize::new(0),
        media_waiters: AtomicUsize::new(0),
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

    #[tokio::test]
    async fn admission_queue_is_bounded_and_releases_waiter_count_on_timeout() {
        let slots = Arc::new(Semaphore::new(0));
        let waiters = AtomicUsize::new(0);
        let result = acquire_bounded(
            &slots,
            &waiters,
            1,
            Duration::from_millis(1),
        )
        .await;
        assert!(matches!(result, Err(StatusCode::SERVICE_UNAVAILABLE)));
        assert_eq!(waiters.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn admission_queue_grants_a_slot_when_capacity_returns() {
        let slots = Arc::new(Semaphore::new(0));
        let waiters = AtomicUsize::new(0);
        let release = slots.clone();
        let releaser = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(5)).await;
            release.add_permits(1);
        });
        let permit = acquire_bounded(
            &slots,
            &waiters,
            1,
            Duration::from_secs(1),
        )
        .await
        .expect("queued request should receive the released permit");
        assert_eq!(waiters.load(Ordering::Relaxed), 0);
        drop(permit);
        releaser.await.unwrap();
    }

    #[test]
    fn configured_limits_are_bounded() {
        assert_eq!(configured_limit("PAIDA_TEST_MISSING_LIMIT", 24, 128), 24);
    }
}
