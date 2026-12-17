mod adapter;
mod graph;

use anyhow::Result;
use std::path::Path;

fn main() -> Result<()> {
    let registry = adapter::AdapterRegistry::new();
    let _graph = registry.index(Path::new("."))?;
    Ok(())
}
