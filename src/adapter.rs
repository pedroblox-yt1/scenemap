use crate::graph::ProjectGraph;
use anyhow::{bail, Result};
use std::path::Path;

/// Engine-specific project detector and static graph indexer.
pub trait EngineAdapter: Send + Sync {
    /// Stable short identifier for this engine adapter (e.g., `"godot4"`).
    fn name(&self) -> &'static str;

    /// Returns `true` if `root` looks like a project managed by this engine.
    fn detect(&self, root: &Path) -> bool;

    /// Indexes the project at `root` and returns a normalized [`ProjectGraph`].
    fn index(&self, root: &Path) -> Result<ProjectGraph>;
}

/// Strict auto-detection registry that selects an [`EngineAdapter`] for a project root.
#[derive(Default)]
pub struct AdapterRegistry {
    adapters: Vec<Box<dyn EngineAdapter>>,
}

impl AdapterRegistry {
    /// Creates an empty adapter registry.
    pub fn new() -> Self {
        Self {
            adapters: Vec::new(),
        }
    }

    /// Registers a new engine adapter.
    pub fn register(&mut self, adapter: Box<dyn EngineAdapter>) {
        self.adapters.push(adapter);
    }

    /// Builder-style registration helper.
    pub fn with_adapter(mut self, adapter: Box<dyn EngineAdapter>) -> Self {
        self.register(adapter);
        self
    }

    /// Detects the unique matching adapter for `root`.
    ///
    /// Fails if zero adapters match or if multiple adapters match ambiguously.
    pub fn detect(&self, root: &Path) -> Result<&dyn EngineAdapter> {
        let matches: Vec<&dyn EngineAdapter> = self
            .adapters
            .iter()
            .map(|a| a.as_ref())
            .filter(|a| a.detect(root))
            .collect();

        match matches.len() {
            0 => bail!("No supported game engine detected at {}", root.display()),
            1 => Ok(matches[0]),
            _ => {
                let mut names: Vec<&'static str> = matches.iter().map(|a| a.name()).collect();
                names.sort_unstable();
                bail!(
                    "Ambiguous game engine project at {}: matched multiple adapters ({})",
                    root.display(),
                    names.join(", ")
                )
            }
        }
    }

    /// Detects the engine for `root`, runs its indexer, and normalizes the resulting graph.
    pub fn index(&self, root: &Path) -> Result<ProjectGraph> {
        let adapter = self.detect(root)?;
        let mut graph = adapter.index(root)?;
        graph.normalize();
        Ok(graph)
    }
}
