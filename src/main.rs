use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use paida::{api, bench, check, crawl, fetch::Fetcher, index::SearchIndex, store::Store};

#[derive(Parser)]
#[command(about = "Paida: independent search engine prototype")]
struct Cli {
    #[arg(long, default_value = "data")]
    data: PathBuf,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Add seed domains or URLs from a file, one per line
    Seed {
        file: PathBuf,
    },
    /// Crawl due URLs, then update the index
    Crawl {
        #[arg(long, default_value_t = 1000)]
        max_pages: usize,
        #[arg(long, default_value_t = 4)]
        max_depth: u32,
        #[arg(long, default_value_t = 32)]
        concurrency: usize,
        #[arg(long, default_value_t = 1000)]
        delay_ms: u64,
        /// Do not crawl once the data directory is this large
        #[arg(long, default_value_t = 100)]
        max_disk_gb: u64,
    },
    /// Seed `.ir` hosts found through links
    Expand {
        #[arg(long, default_value_t = 100)]
        limit: usize,
    },
    /// Rebuild the index from stored text
    Reindex,
    Search {
        query: String,
    },
    /// Probe seed hosts (run from inside Iran)
    Check,
    /// Measure hit@10 on a TSV file: query<TAB>expected URL part
    Eval {
        file: PathBuf,
    },
    /// Hosts found through links, as candidates for new seeds
    Discovered,
    Stats,
    /// Load test with synthetic pages, in an empty data directory
    Synth {
        #[arg(long, default_value_t = 100_000)]
        pages: usize,
        #[arg(long, default_value_t = 300)]
        queries: usize,
    },
    Serve {
        #[arg(long, default_value = "127.0.0.1:8080")]
        addr: SocketAddr,
    },
}

fn dir_size(path: &Path) -> std::io::Result<u64> {
    std::fs::read_dir(path)?
        .map(|e| Ok(e?.metadata()?.len()))
        .sum()
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let store = Store::open(&cli.data)?;
    match cli.cmd {
        Cmd::Seed { file } => {
            let text = std::fs::read_to_string(&file).context("reading seed file")?;
            for line in text.lines() {
                if let Err(e) = crawl::add_seed(&store, line) {
                    eprintln!("skipped {line}: {e}");
                }
            }
        }
        Cmd::Crawl {
            max_pages,
            max_depth,
            concurrency,
            delay_ms,
            max_disk_gb,
        } => {
            let used = dir_size(&cli.data)? + dir_size(&cli.data.join("index")).unwrap_or(0);
            if used >= max_disk_gb.saturating_mul(1_000_000_000) {
                println!("disk limit reached ({used} bytes): not crawling");
                return Ok(());
            }
            let opts = crawl::Options {
                max_pages,
                max_depth,
                concurrency: concurrency.max(1),
                delay: Duration::from_millis(delay_ms),
            };
            let n = crawl::crawl(&store, &Fetcher::new(false)?, &opts).await?;
            let changed = SearchIndex::open(&cli.data)?.update(&store)?;
            println!("attempted {n} URLs, {changed} index changes");
        }
        Cmd::Expand { limit } => {
            println!("added {} seeds", crawl::expand(&store, limit)?);
        }
        Cmd::Reindex => {
            let n = SearchIndex::open(&cli.data)?.rebuild(&store)?;
            println!("reindexed {n} pages");
        }
        Cmd::Search { query } => {
            let hits = SearchIndex::open(&cli.data)?.search(&store, &query, 0, 10)?;
            println!("{}", serde_json::to_string_pretty(&hits)?);
        }
        Cmd::Check => check::check_all(&store, &Fetcher::new(false)?).await?,
        Cmd::Eval { file } => {
            let index = SearchIndex::open(&cli.data)?;
            let (mut total, mut found) = (0, 0);
            for line in std::fs::read_to_string(file)?.lines() {
                if line.starts_with('#') {
                    continue;
                }
                let Some((query, expected)) = line.split_once('\t') else {
                    continue;
                };
                total += 1;
                let hits = index.search(&store, query, 0, 10)?;
                if hits.iter().any(|h| h.url.contains(expected.trim())) {
                    found += 1;
                } else {
                    println!("miss: {query}");
                }
            }
            println!("hit@10: {found}/{total}");
        }
        Cmd::Discovered => {
            for host in store.discovered_hosts()? {
                println!("{host}");
            }
        }
        Cmd::Stats => {
            SearchIndex::open(&cli.data)?;
            let s = store.stats()?;
            let index = dir_size(&cli.data.join("index"))?;
            println!("{s:?}\nindex_bytes: {index}");
            if s.pages > 0 {
                let per_page = (index as i64 + s.compressed_text_bytes) / s.pages;
                println!("index+text bytes per page: {per_page}");
            }
        }
        Cmd::Synth { pages, queries } => {
            let r = bench::run(&cli.data, pages, queries)?;
            println!(
                "result pages={} insert_s={:.0} index_s={:.0} schedule_ms={:.0} \
                 query_p50_ms={:.1} query_p95_ms={:.1} page50_ms={:.1} disk_mb={}",
                r.pages,
                r.insert_secs,
                r.index_secs,
                r.schedule_ms,
                r.query_p50_ms,
                r.query_p95_ms,
                r.deep_page_ms,
                r.disk_bytes / 1_000_000
            );
        }
        Cmd::Serve { addr } => {
            let router = api::router(cli.data)?;
            let listener = tokio::net::TcpListener::bind(addr).await?;
            println!("listening on http://{addr}");
            axum::serve(listener, router).await?;
        }
    }
    Ok(())
}
