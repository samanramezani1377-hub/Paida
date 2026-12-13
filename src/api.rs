//! Search API. No third-party assets or services.

use std::path::PathBuf;
use std::sync::Arc;

use axum::extract::{Query, State};
use axum::http::StatusCode;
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
) -> Result<Json<Vec<Hit>>, StatusCode> {
    if p.q.len() > 500 || p.page > 50 {
        return Err(StatusCode::BAD_REQUEST);
    }
    let result = tokio::task::spawn_blocking(move || {
        let store = Store::open(&app.data)?;
        app.index.search(&store, &p.q, p.page, 10)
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

pub fn router(data: PathBuf) -> anyhow::Result<Router> {
    let app = Arc::new(App {
        index: SearchIndex::open(&data)?,
        data,
    });
    Ok(Router::new()
        .route("/health", get(|| async { "ok" }))
        .route("/search", get(search))
        .with_state(app))
}
