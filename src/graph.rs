use serde::Serialize;
use std::collections::BTreeMap;
use std::fmt;

/// Engine-agnostic dependency and architecture graph for a game project.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ProjectGraph {
    pub engine: String,
    pub entry_point: Option<String>,
    pub complete: bool,
    pub nodes: Vec<Node>,
    pub edges: Vec<Edge>,
    pub diagnostics: Vec<Diagnostic>,
    pub stats: ProjectStats,
}

impl ProjectGraph {
    /// Creates an empty graph for the given engine identifier with `complete = true`.
    pub fn new(engine: impl Into<String>) -> Self {
        Self {
            engine: engine.into(),
            entry_point: None,
            complete: true,
            nodes: Vec::new(),
            edges: Vec::new(),
            diagnostics: Vec::new(),
            stats: ProjectStats::default(),
        }
    }

    /// Deterministically sorts and deduplicates all nodes, edges, and diagnostics.
    pub fn normalize(&mut self) {
        self.nodes.sort_by(|a, b| {
            (&a.id, a.kind, &a.label, &a.metadata).cmp(&(&b.id, b.kind, &b.label, &b.metadata))
        });

        let mut deduped_nodes: Vec<Node> = Vec::with_capacity(self.nodes.len());
        for node in self.nodes.drain(..) {
            if let Some(last) = deduped_nodes.last_mut() {
                if last.id == node.id && last.kind == node.kind {
                    if last.label.is_none() && node.label.is_some() {
                        last.label = node.label;
                    }
                    for (k, v) in node.metadata {
                        last.metadata.entry(k).or_insert(v);
                    }
                    continue;
                }
            }
            deduped_nodes.push(node);
        }
        self.nodes = deduped_nodes;

        self.edges.sort_by(|a, b| {
            (&a.from, &a.to, a.kind, &a.detail).cmp(&(&b.from, &b.to, b.kind, &b.detail))
        });
        self.edges.dedup();

        self.diagnostics.sort_by(|a, b| {
            (&a.file, a.line, a.severity, a.code, &a.message)
                .cmp(&(&b.file, b.line, b.severity, b.code, &b.message))
        });
        self.diagnostics.dedup();
    }

    /// Returns the number of error-severity diagnostics.
    pub fn error_count(&self) -> usize {
        self.diagnostics
            .iter()
            .filter(|d| d.severity == Severity::Error)
            .count()
    }

    /// Returns the number of warning-severity diagnostics.
    pub fn warning_count(&self) -> usize {
        self.diagnostics
            .iter()
            .filter(|d| d.severity == Severity::Warning)
            .count()
    }

    /// Computes the CLI exit code for `scenemap check` according to `--strict`.
    pub fn check_exit_code(&self, strict: bool) -> i32 {
        if strict {
            if self.diagnostics.is_empty() {
                0
            } else {
                1
            }
        } else if self.error_count() > 0 {
            1
        } else {
            0
        }
    }
}

/// A project entity such as a scene, scene node, script, resource, or autoload singleton.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Node {
    pub id: String,
    pub kind: NodeKind,
    pub label: Option<String>,
    pub metadata: BTreeMap<String, String>,
}

/// Discriminator for nodes in a [`ProjectGraph`].
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum NodeKind {
    Scene,
    SceneNode,
    Script,
    Resource,
    Autoload,
}

impl fmt::Display for NodeKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Self::Scene => "Scene",
            Self::SceneNode => "SceneNode",
            Self::Script => "Script",
            Self::Resource => "Resource",
            Self::Autoload => "Autoload",
        };
        f.write_str(s)
    }
}

/// Directed relationship between two nodes in a [`ProjectGraph`].
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Edge {
    pub from: String,
    pub to: String,
    pub kind: EdgeKind,
    pub detail: Option<String>,
}

/// Semantic kind of relationship between two nodes.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EdgeKind {
    ExtResource,
    ScriptAttachment,
    Instantiates,
    Preload,
    Load,
    SignalConnection,
    AutoloadTarget,
}

impl fmt::Display for EdgeKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Self::ExtResource => "ExtResource",
            Self::ScriptAttachment => "ScriptAttachment",
            Self::Instantiates => "Instantiates",
            Self::Preload => "Preload",
            Self::Load => "Load",
            Self::SignalConnection => "SignalConnection",
            Self::AutoloadTarget => "AutoloadTarget",
        };
        f.write_str(s)
    }
}

/// Static analysis or indexing diagnostic emitted during project scanning.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Diagnostic {
    pub severity: Severity,
    pub code: DiagnosticCode,
    pub file: String,
    pub line: Option<usize>,
    pub message: String,
}

/// Severity level for a [`Diagnostic`].
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Severity {
    Error,
    Warning,
}

impl fmt::Display for Severity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Self::Error => "ERROR",
            Self::Warning => "WARN",
        };
        f.write_str(s)
    }
}

/// Machine-readable diagnostic category.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DiagnosticCode {
    BrokenReference,
    InvalidPath,
    PathEscapesRoot,
    InvalidResourceId,
    OrphanedScript,
    ParseWarning,
}

impl fmt::Display for DiagnosticCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Self::BrokenReference => "BrokenReference",
            Self::InvalidPath => "InvalidPath",
            Self::PathEscapesRoot => "PathEscapesRoot",
            Self::InvalidResourceId => "InvalidResourceId",
            Self::OrphanedScript => "OrphanedScript",
            Self::ParseWarning => "ParseWarning",
        };
        f.write_str(s)
    }
}

/// Indexing statistics across all successfully indexed project files.
#[derive(Debug, Clone, Copy, Default, Serialize, PartialEq, Eq)]
pub struct ProjectStats {
    pub indexed_files: usize,
    pub raw_bytes: usize,
    pub raw_chars: usize,
}
