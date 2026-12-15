//! Crawl a local fake site, index it and search it.

use std::time::Duration;

use axum::Router;
use axum::http::{StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::get;
use paida::{crawl, fetch::Fetcher, index::SearchIndex, store::Store};

fn html(body: &'static str) -> impl IntoResponse {
    ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], body)
}

#[tokio::test(flavor = "multi_thread")]
async fn crawl_index_search() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/", listener.local_addr().unwrap());
    let sitemap = format!("<urlset><url><loc>{base}only-in-sitemap</loc></url></urlset>");
    let site = Router::new()
        .route(
            "/sitemap.xml",
            get(move || async move { ([(header::CONTENT_TYPE, "application/xml")], sitemap) }),
        )
        .route(
            "/only-in-sitemap",
            get(|| async { html("<title>نقشه</title><body>صفحه یتیم</body>") }),
        )
        .route("/robots.txt", get(|| async { "User-agent: *\nDisallow: /private" }))
        .route("/", get(|| async { html(r#"<title>خانه</title><body>
            <a href="/a">a</a><a href="/private">p</a><a href="/hidden">h</a>
            <a href="/old">o</a><a href="/empty">e</a><a href="/missing">m</a><a href="https://other.example/">x</a></body>"#) }))
        .route("/a", get(|| async { html("<title>خريد كتاب‌ها</title><body>فروشگاه کتاب در شیراز</body>") }))
        .route("/private", get(|| async { html("<title>محرمانه</title><body>راز</body>") }))
        .route("/hidden", get(|| async { html(r#"<meta name="robots" content="noindex"><body>پنهان</body>"#) }))
        .route("/empty", get(|| async { html("<title>shell</title><body><script>app()</script></body>") }))
        .route("/old", get(|| async { (StatusCode::MOVED_PERMANENTLY, [(header::LOCATION, "/a")]) }));
    tokio::spawn(async move { axum::serve(listener, site).await.unwrap() });

    let dir = std::env::temp_dir().join(format!("paida-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let store = Store::open(&dir).unwrap();
    crawl::add_seed(&store, &base).unwrap();
    let opts = crawl::Options {
        delay: Duration::ZERO,
        ..Default::default()
    };
    crawl::crawl(&store, &Fetcher::new(true).unwrap(), &opts)
        .await
        .unwrap();

    let index = SearchIndex::open(&dir).unwrap();
    index.update(&store).unwrap();
    assert_eq!(store.stats().unwrap().pages, 3);
    assert_eq!(index.search(&store, "یتیم", 0, 10).unwrap().len(), 1);
    assert_eq!(store.discovered_hosts().unwrap(), ["other.example"]);

    let hits = index.search(&store, "کتاب شیراز", 0, 10).unwrap();
    assert_eq!(hits.len(), 1);
    assert!(hits[0].url.ends_with("/a"));
    for blocked in ["راز", "پنهان"] {
        assert!(
            index.search(&store, blocked, 0, 10).unwrap().is_empty(),
            "{blocked}"
        );
    }

    assert_eq!(index.rebuild(&store).unwrap(), 3);
    assert_eq!(index.search(&store, "خرید کتابها", 0, 10).unwrap().len(), 1);

    store.remove(&format!("{base}a"), 404, "gone").unwrap();
    index.update(&store).unwrap();
    assert!(index.search(&store, "شیراز", 0, 10).unwrap().is_empty());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn redirect_at_the_depth_limit_is_followed() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/", listener.local_addr().unwrap());
    let site = Router::new()
        .route(
            "/",
            get(|| async { html(r#"<title>خانه</title><body><a href="/old">o</a></body>"#) }),
        )
        .route(
            "/old",
            get(|| async { (StatusCode::MOVED_PERMANENTLY, [(header::LOCATION, "/new")]) }),
        )
        .route(
            "/new",
            get(|| async { html("<title>تازه</title><body>مقصد انتقال</body>") }),
        );
    tokio::spawn(async move { axum::serve(listener, site).await.unwrap() });

    let dir = std::env::temp_dir().join(format!("paida-redirect-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let store = Store::open(&dir).unwrap();
    crawl::add_seed(&store, &base).unwrap();
    let opts = crawl::Options {
        delay: Duration::ZERO,
        max_depth: 1,
        ..Default::default()
    };
    crawl::crawl(&store, &Fetcher::new(true).unwrap(), &opts)
        .await
        .unwrap();
    assert_eq!(store.stats().unwrap().pages, 2);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn failing_site_is_left_alone_after_three_failures() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/", listener.local_addr().unwrap());
    let broken = || async { StatusCode::INTERNAL_SERVER_ERROR };
    let site = Router::new()
        .route(
            "/",
            get(|| async {
                html(
                    r#"<title>خانه</title><body><a href="/a">a</a><a href="/b">b</a>
                <a href="/c">c</a><a href="/d">d</a></body>"#,
                )
            }),
        )
        .route("/a", get(broken))
        .route("/b", get(broken))
        .route("/c", get(broken))
        .route(
            "/d",
            get(|| async { html("<title>چهارم</title><body>صفحه سالم</body>") }),
        );
    tokio::spawn(async move { axum::serve(listener, site).await.unwrap() });

    let dir = std::env::temp_dir().join(format!("paida-failing-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let store = Store::open(&dir).unwrap();
    crawl::add_seed(&store, &base).unwrap();
    let opts = crawl::Options {
        delay: Duration::ZERO,
        ..Default::default()
    };
    crawl::crawl(&store, &Fetcher::new(true).unwrap(), &opts)
        .await
        .unwrap();
    // The home page only: /d waits because /a, /b and /c failed in a row.
    assert_eq!(store.stats().unwrap().pages, 1);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn robots_txt_is_kept_between_runs() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/", listener.local_addr().unwrap());
    let asked = Arc::new(AtomicUsize::new(0));
    let counter = asked.clone();
    let site = Router::new()
        .route(
            "/robots.txt",
            get(move || {
                let counter = counter.clone();
                async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    "User-agent: *\nAllow: /"
                }
            }),
        )
        .route(
            "/",
            get(|| async { html("<title>خانه</title><body>صفحه اصلی</body>") }),
        );
    tokio::spawn(async move { axum::serve(listener, site).await.unwrap() });

    let dir = std::env::temp_dir().join(format!("paida-robots-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let store = Store::open(&dir).unwrap();
    crawl::add_seed(&store, &base).unwrap();
    let opts = crawl::Options {
        delay: Duration::ZERO,
        ..Default::default()
    };
    crawl::crawl(&store, &Fetcher::new(true).unwrap(), &opts)
        .await
        .unwrap();
    assert_eq!(asked.load(Ordering::SeqCst), 1);

    // A second run, with something due again, reads the kept copy.
    crawl::add_seed(&store, &format!("{base}extra")).unwrap();
    crawl::crawl(&store, &Fetcher::new(true).unwrap(), &opts)
        .await
        .unwrap();
    assert_eq!(asked.load(Ordering::SeqCst), 1);
    std::fs::remove_dir_all(&dir).unwrap();
}
