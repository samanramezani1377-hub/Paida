//! Isolated API-only server used by the Delta workflow to test data-generation switching.
use std::{env, net::SocketAddr, path::PathBuf};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut args = env::args().skip(1);
    let data = PathBuf::from(args.next().expect("data path"));
    let addr: SocketAddr = args.next().expect("listen address").parse()?;
    let app = paida::api::router(data)?;
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, app).await?;
    Ok(())
}
