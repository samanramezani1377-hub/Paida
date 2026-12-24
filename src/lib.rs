pub mod admin;
pub mod api;
pub mod bench;
pub mod check;
pub mod crawl;
pub mod eval;
pub mod extract;
pub mod fetch;
pub mod fresh;
pub mod graph;
pub mod images;
pub mod index;
pub mod lang;
pub mod media_index;
pub mod normalize;
pub mod priority;
pub mod simhash;
pub mod sitemap;
pub mod spam;
pub mod store;

/// Release version of this build. The release workflow sets `PAIDA_VERSION`.
pub const VERSION: &str = match option_env!("PAIDA_VERSION") {
    Some(version) => version,
    None => env!("CARGO_PKG_VERSION"),
};
