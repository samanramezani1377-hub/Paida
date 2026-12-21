//! Read-only Tantivy document-count probe for the isolated Delta workflow.
use std::path::PathBuf;

fn main() -> anyhow::Result<()> {
    let path = PathBuf::from(std::env::args().nth(1).expect("index directory"));
    let index = tantivy::Index::open_in_dir(path)?;
    let reader = index.reader()?;
    println!("{}", reader.searcher().num_docs());
    Ok(())
}
