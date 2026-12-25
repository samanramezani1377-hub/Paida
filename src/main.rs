use std::io::{self, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use paida::{
    api, bench, check, crawl, eval, fetch::Fetcher, index, index::SearchIndex, store::Store,
};

#[derive(Parser)]
#[command(about = "Paida: independent search engine prototype", version = paida::VERSION)]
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
        /// Sites in flight. Their pauses between requests use no request slot.
        #[arg(long, default_value_t = 32)]
        concurrency: usize,
        /// Requests in flight at once
        #[arg(long, default_value_t = 128)]
        requests: usize,
        /// Start no new work after this many minutes
        #[arg(long)]
        max_minutes: Option<u64>,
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
    /// Score stored pages for spam and judge their sites
    SpamScan {
        /// Stop after this many minutes; the next run goes on from there
        #[arg(long, default_value_t = 10)]
        max_minutes: u64,
    },
    /// Rebuild the index from stored text
    Reindex,
    /// Apply pending incremental SQLite-to-Tantivy updates, including durable delete tombstones
    IndexUpdate,
    Search {
        query: String,
    },
    /// Probe seed hosts (run from inside Iran)
    Check,
    /// Measure hit@10 and MRR on a TSV file: query<TAB>accepted URL parts (a|b)
    Eval {
        file: PathBuf,
        /// Rank without the bonus for inbound links, for comparison
        #[arg(long)]
        no_links: bool,
    },
    /// Hosts found through links, as candidates for new seeds
    Discovered,
    Stats,
    /// Crawl image metadata into the independent images dataset and export a versioned delta
    ImagesCrawl {
        #[arg(long, default_value = "seeds/seeds.txt")]
        seed_file: PathBuf,
        #[arg(long, default_value_t = 10000)]
        max_pages: usize,
        #[arg(long, default_value_t = 60)]
        minutes: u64,
        #[arg(long, default_value_t = 1000)]
        delay_ms: u64,
        #[arg(long, default_value = "vps")]
        producer: String,
    },
    /// Import a versioned image metadata bundle
    ImagesImport {
        file: PathBuf,
    },
    /// List image metadata bundles staged for import
    ImagesVersions,
    /// Load test with synthetic pages, in an empty data directory
    Synth {
        #[arg(long, default_value_t = 100_000)]
        pages: usize,
        #[arg(long, default_value_t = 300)]
        queries: usize,
    },
    /// Create the first administrator interactively from a local SSH session
    AdminInit {
        username: String,
        /// Read the password from one line of standard input (for automation)
        #[arg(long)]
        password_stdin: bool,
    },
    Serve {
        #[arg(long, default_value = "127.0.0.1:8080")]
        addr: SocketAddr,
    },
}

fn start_news_backfill(data: PathBuf) {
    tokio::spawn(async move {
        loop {
            let path = data.clone();
            match tokio::task::spawn_blocking(move || Store::backfill_news_batch(&path, 1_000))
                .await
            {
                Ok(Ok(true)) => {
                    println!("legacy news classification is complete");
                    break;
                }
                Ok(Ok(false)) => tokio::time::sleep(Duration::from_millis(100)).await,
                Ok(Err(error)) => {
                    eprintln!("legacy news classification paused; it will retry: {error:#}");
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
                Err(error) => {
                    eprintln!("legacy news worker failed; it will retry: {error}");
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
            }
        }
    });
}

fn dir_size(path: &Path) -> std::io::Result<u64> {
    fn walk(path: &Path) -> std::io::Result<u64> {
        let metadata = std::fs::symlink_metadata(path)?;
        if metadata.file_type().is_symlink() {
            return Ok(0);
        }
        if metadata.is_file() {
            return Ok(metadata.len());
        }
        if !metadata.is_dir() {
            return Ok(0);
        }
        let mut total = 0u64;
        for entry in std::fs::read_dir(path)? {
            total = total.saturating_add(walk(&entry?.path())?);
        }
        Ok(total)
    }
    walk(&std::fs::canonicalize(path)?)
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    // Image-only operations must not open, migrate, or otherwise touch paida.db.
    match &cli.cmd {
        Cmd::ImagesCrawl {
            seed_file,
            max_pages,
            minutes,
            delay_ms,
            producer,
        } => {
            let path = paida::images::crawl(
                &cli.data, seed_file, *max_pages, *minutes, *delay_ms, producer,
            )
            .await?;
            println!("{}", path.display());
            return Ok(());
        }
        Cmd::ImagesImport { file } => {
            println!(
                "{}",
                serde_json::to_string(&paida::images::import_bundle(&cli.data, file)?)?
            );
            return Ok(());
        }
        Cmd::ImagesVersions => {
            println!(
                "{}",
                serde_json::to_string_pretty(&paida::images::incoming_versions(&cli.data)?)?
            );
            return Ok(());
        }
        _ => {}
    }
    let store = Store::open(&cli.data)?;
    match cli.cmd {
        Cmd::Seed { file } => {
            let text = std::fs::read_to_string(&file).context("reading seed file")?;
            for line in text.lines() {
                if let Err(e) = crawl::add_trusted_seed(&store, line) {
                    eprintln!("skipped {line}: {e}");
                }
            }
        }
        Cmd::Crawl {
            max_pages,
            max_depth,
            concurrency,
            requests,
            max_minutes,
            delay_ms,
            max_disk_gb,
        } => {
            let opts = crawl::Options {
                max_pages,
                max_depth,
                concurrency: concurrency.max(1),
                delay: Duration::from_millis(delay_ms),
                deadline: max_minutes.map(|m| Duration::from_secs(m * 60)),
                max_disk_bytes: Some(max_disk_gb.saturating_mul(1_000_000_000)),
            };
            let fetcher = Fetcher::new(false)?.limit_requests(requests);
            let n = crawl::crawl(&store, &fetcher, &opts).await?;
            let changed = SearchIndex::open_current(&cli.data, &store)?.update(&store)?;
            println!("attempted {n} URLs, {changed} index changes");
        }
        Cmd::Expand { limit } => {
            println!("added {} seeds", crawl::expand(&store, limit)?);
        }
        Cmd::SpamScan { max_minutes } => {
            let end = std::time::Instant::now() + Duration::from_secs(max_minutes * 60);
            let mut scanned = 0;
            while std::time::Instant::now() < end {
                let n = store.scan_spam(2_000)?;
                if n == 0 {
                    break;
                }
                scanned += n;
            }
            let (total, pending) = store.spam_scan_status()?;
            if pending == 0 {
                let sites = store.refresh_spam_sites()?;
                println!(
                    "spam scan: {scanned} pages scored, {sites} spam sites, complete={total}/{total}, pending=0; site ratings refreshed"
                );
            } else {
                println!(
                    "spam scan: {scanned} pages scored, complete={}/{total}, pending={pending}; site ratings preserved until the full corpus is scored",
                    total - pending
                );
            }
        }
        Cmd::Reindex => {
            let n = SearchIndex::open(&cli.data)?.rebuild(&store)?;
            println!("reindexed {n} pages");
        }
        Cmd::IndexUpdate => {
            let n = SearchIndex::open_current(&cli.data, &store)?.update(&store)?;
            println!("applied {n} incremental index changes");
        }
        Cmd::Search { query } => {
            let hits =
                SearchIndex::open_current(&cli.data, &store)?.search(&store, &query, 0, 10)?;
            println!("{}", serde_json::to_string_pretty(&hits)?);
        }
        Cmd::Check => check::check_all(&store, &Fetcher::new(false)?).await?,
        Cmd::Eval { file, no_links } => {
            let mut index = SearchIndex::open_current(&cli.data, &store)?;
            index.use_links = !no_links;
            let text = std::fs::read_to_string(file)?;
            println!("{}", eval::run(&index, &store, &text)?);
        }
        Cmd::Discovered => {
            for host in store.discovered_hosts()? {
                println!("{host}");
            }
        }
        Cmd::ImagesCrawl { .. } | Cmd::ImagesImport { .. } | Cmd::ImagesVersions => {
            unreachable!("handled before opening paida.db")
        }
        Cmd::Stats => {
            SearchIndex::open_current(&cli.data, &store)?;
            let s = store.stats()?;
            let index = dir_size(&cli.data.join(index::INDEX_DIR))?;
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
        Cmd::AdminInit {
            username,
            password_stdin,
        } => {
            let mut password = String::new();
            if password_stdin {
                io::stdin()
                    .read_line(&mut password)
                    .context("خواندن رمز عبور")?;
            } else {
                print!("رمز عبور مدیر (حداقل ۱۲ نویسه): ");
                io::stdout().flush()?;
                let hidden = Command::new("stty")
                    .arg("-echo")
                    .status()
                    .context("برای ورود امن رمز، دستور stty و یک ترمینال SSH لازم است")?;
                if !hidden.success() {
                    anyhow::bail!("ترمینال اجازه مخفی‌کردن رمز را نداد");
                }
                let read = io::stdin().read_line(&mut password);
                let _ = Command::new("stty").arg("echo").status();
                println!();
                read.context("خواندن رمز عبور")?;
            }
            let password = password.trim_end_matches(['\r', '\n']);
            paida::admin::init_first_manager(&username, password)?;
            println!("حساب مدیر کل ساخته شد. رمز را در محل امن نگه دارید.");
        }
        Cmd::Serve { addr } => {
            paida::admin::validate_setup()?;
            let admin_router = paida::admin::router(cli.data.clone())?;
            let _admin_worker = paida::admin::start_worker(cli.data.clone());
            let mut router = api::router(cli.data.clone())?;
            let _media_index_worker = paida::media_index::start_worker(cli.data.clone())?;
            // Historical news classification is maintenance work, not a
            // prerequisite for binding either listener or passing /health.
            start_news_backfill(cli.data.clone());
            if let Some(admin_addr) = paida::admin::admin_addr()? {
                // The panel gets its own listener (the WireGuard address); the public
                // listener then does not serve /admin at all.
                anyhow::ensure!(
                    admin_addr != addr,
                    "PAIDA_ADMIN_ADDR باید با آدرس جست‌وجوی عمومی فرق کند"
                );
                let admin_listener = tokio::net::TcpListener::bind(admin_addr).await?;
                println!("admin panel listening on http://{admin_addr}");
                tokio::spawn(async move {
                    let served = axum::serve(
                        admin_listener,
                        admin_router.into_make_service_with_connect_info::<SocketAddr>(),
                    )
                    .await;
                    if let Err(e) = served {
                        eprintln!("admin listener stopped: {e}");
                    }
                });
            } else {
                router = router.merge(admin_router);
            }
            let listener = tokio::net::TcpListener::bind(addr).await?;
            println!("listening on http://{addr}");
            axum::serve(
                listener,
                router.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await?;
        }
    }
    Ok(())
}
