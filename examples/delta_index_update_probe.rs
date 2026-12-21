//! Apply only the current dirty-row Tantivy updates in an isolated data copy.
use paida::{index::SearchIndex, store::Store};
use std::path::PathBuf;

fn main() -> anyhow::Result<()> {
    let data = PathBuf::from(std::env::args().nth(1).expect("data directory"));
    let store = Store::open(&data)?;
    let index = SearchIndex::open_current(&data, &store)?;
    println!("{}", index.update(&store)?);
    Ok(())
}
