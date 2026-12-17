use crate::adapter::EngineAdapter;
use crate::graph::{
    Diagnostic, DiagnosticCode, Edge, EdgeKind, Node, NodeKind, ProjectGraph, Severity,
};
use anyhow::{bail, Context, Result};
use regex::Regex;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf, Prefix, PrefixComponent};
use std::sync::OnceLock;
use walkdir::WalkDir;

/// Hard upper bound (10 MiB) on the size of any single indexed project file.
pub const MAX_FILE_BYTES: u64 = 10 * 1024 * 1024;

const MAX_SYMLINK_DEPTH: usize = 40;
const IGNORED_DIRS: &[&str] = &[".git", ".godot", ".import", "node_modules", "target"];

/// Static dependency graph indexer for Godot 4 projects.
#[derive(Debug, Default, Clone, Copy)]
pub struct GodotAdapter;

impl GodotAdapter {
    /// Creates a new Godot 4 adapter instance.
    pub fn new() -> Self {
        Self
    }
}

impl EngineAdapter for GodotAdapter {
    fn name(&self) -> &'static str {
        "godot4"
    }

    fn detect(&self, root: &Path) -> bool {
        root.join("project.godot").is_file()
    }

    fn index(&self, root: &Path) -> Result<ProjectGraph> {
        let root_meta = fs::metadata(root)
            .with_context(|| format!("Failed to access project root '{}'", root.display()))?;
        if !root_meta.is_dir() {
            bail!("Project root '{}' is not a directory", root.display());
        }

        let canonical_root = fs::canonicalize(root)
            .with_context(|| format!("Failed to canonicalize project root '{}'", root.display()))?;

        let project_godot_path = canonical_root.join("project.godot");
        if !project_godot_path.is_file() {
            bail!("Missing project.godot in '{}'", root.display());
        }

        let mut ctx = IndexContext {
            graph: ProjectGraph::new(self.name()),
            resolver: PathResolver::new(canonical_root.clone()),
        };

        // Index project.godot exactly once.
        match read_bounded_utf8(&project_godot_path) {
            Ok(content) => {
                ctx.record_file_stats(&content);
                let text = strip_utf8_bom(&content);
                parse_project_godot(text, &mut ctx);
            }
            Err(err) => {
                ctx.record_read_error("res://project.godot", err);
            }
        }

        // Discover project files deterministically without following symlinks.
        let mut discovered: Vec<DiscoveredFile> = Vec::new();
        let mut walker = WalkDir::new(&canonical_root)
            .follow_links(false)
            .into_iter();

        while let Some(next_entry) = walker.next() {
            match next_entry {
                Err(err) => {
                    ctx.graph.complete = false;
                    let file_id = walk_error_res_path(&err, &canonical_root);
                    let reason = err
                        .io_error()
                        .map(describe_io_error)
                        .unwrap_or_else(|| "directory traversal error".to_string());
                    ctx.graph.diagnostics.push(Diagnostic {
                        severity: Severity::Warning,
                        code: DiagnosticCode::ParseWarning,
                        file: file_id,
                        line: None,
                        message: format!("Failed to traverse directory: {reason}"),
                    });
                }
                Ok(entry) => {
                    if entry.depth() == 0 {
                        continue;
                    }
                    let ft = entry.file_type();
                    if ft.is_symlink() {
                        continue;
                    }
                    if ft.is_dir() {
                        if is_ignored_dir_name(entry.file_name()) {
                            walker.skip_current_dir();
                            continue;
                        }
                        if entry.file_name().to_str().is_none() {
                            ctx.graph.complete = false;
                            let placeholder = match entry.path().strip_prefix(&canonical_root) {
                                Ok(rel) => encode_rel_path_injective(rel),
                                Err(_) => "res://<non-utf8-dir>".to_string(),
                            };
                            ctx.graph.diagnostics.push(Diagnostic {
                                severity: Severity::Warning,
                                code: DiagnosticCode::ParseWarning,
                                file: placeholder,
                                line: None,
                                message: "Skipped directory with non-UTF-8 name".to_string(),
                            });
                            walker.skip_current_dir();
                            continue;
                        }
                        continue;
                    }
                    if !ft.is_file() {
                        continue;
                    }

                    let rel = match entry.path().strip_prefix(&canonical_root) {
                        Ok(r) => r,
                        Err(_) => continue,
                    };

                    let res_id = match rel_path_to_res_id(rel) {
                        Some(id) => id,
                        None => {
                            ctx.graph.complete = false;
                            let placeholder = encode_rel_path_injective(rel);
                            ctx.graph.diagnostics.push(Diagnostic {
                                severity: Severity::Warning,
                                code: DiagnosticCode::ParseWarning,
                                file: placeholder,
                                line: None,
                                message: "Skipped file with non-UTF-8 filename".to_string(),
                            });
                            continue;
                        }
                    };

                    if res_id == "res://project.godot" {
                        continue;
                    }

                    let kind = match rel.extension().and_then(OsStr::to_str) {
                        Some("tscn") => DiscoveredKind::Scene,
                        Some("tres") => DiscoveredKind::Resource,
                        Some("gd") => DiscoveredKind::Script,
                        _ => continue,
                    };

                    discovered.push(DiscoveredFile {
                        res_id,
                        abs_path: entry.into_path(),
                        kind,
                    });
                }
            }
        }

        discovered.sort_by(|a, b| a.res_id.cmp(&b.res_id));

        for file in discovered {
            match read_bounded_utf8(&file.abs_path) {
                Ok(content) => {
                    ctx.record_file_stats(&content);
                    let text = strip_utf8_bom(&content);
                    match file.kind {
                        DiscoveredKind::Scene => {
                            parse_godot_resource_file(&file.res_id, text, true, &mut ctx);
                        }
                        DiscoveredKind::Resource => {
                            parse_godot_resource_file(&file.res_id, text, false, &mut ctx);
                        }
                        DiscoveredKind::Script => {
                            parse_gdscript(&file.res_id, text, &mut ctx);
                        }
                    }
                }
                Err(err) => {
                    ctx.record_read_error(&file.res_id, err);
                }
            }
        }

        detect_orphaned_scripts(&mut ctx.graph);
        ctx.graph.normalize();
        Ok(ctx.graph)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiscoveredKind {
    Scene,
    Resource,
    Script,
}

struct DiscoveredFile {
    res_id: String,
    abs_path: PathBuf,
    kind: DiscoveredKind,
}

struct IndexContext {
    graph: ProjectGraph,
    resolver: PathResolver,
}

impl IndexContext {
    fn record_file_stats(&mut self, content: &str) {
        self.graph.stats.indexed_files += 1;
        self.graph.stats.raw_bytes += content.len();
        self.graph.stats.raw_chars += content.chars().count();
    }

    fn record_read_error(&mut self, file_id: &str, err: ReadFileError) {
        self.graph.complete = false;
        let message = match err {
            ReadFileError::TooLarge => {
                format!("File exceeds maximum allowed size of {MAX_FILE_BYTES} bytes; skipped")
            }
            ReadFileError::InvalidUtf8 => {
                "File contains invalid UTF-8 content; skipped".to_string()
            }
            ReadFileError::Io(io_err) => {
                format!(
                    "Failed to read file: {}; skipped",
                    describe_io_error(&io_err)
                )
            }
        };
        self.graph.diagnostics.push(Diagnostic {
            severity: Severity::Warning,
            code: DiagnosticCode::ParseWarning,
            file: file_id.to_string(),
            line: None,
            message,
        });
    }

    fn emit_parse_warning(&mut self, file: &str, line: Option<usize>, message: impl Into<String>) {
        self.graph.diagnostics.push(Diagnostic {
            severity: Severity::Warning,
            code: DiagnosticCode::ParseWarning,
            file: file.to_string(),
            line,
            message: message.into(),
        });
    }

    fn resolve_and_diagnose(
        &mut self,
        raw_path: &str,
        source_file: &str,
        line: Option<usize>,
    ) -> ResolvedOutcome {
        let resolution = self.resolver.resolve(raw_path);
        match resolution {
            PathResolution::Valid { normalized_res } => ResolvedOutcome::Valid(normalized_res),
            PathResolution::BrokenReference { normalized_res } => {
                self.graph.diagnostics.push(Diagnostic {
                    severity: Severity::Error,
                    code: DiagnosticCode::BrokenReference,
                    file: source_file.to_string(),
                    line,
                    message: format!("Referenced resource '{normalized_res}' does not exist"),
                });
                ResolvedOutcome::Broken(normalized_res)
            }
            PathResolution::InvalidPath { message } => {
                self.graph.diagnostics.push(Diagnostic {
                    severity: Severity::Error,
                    code: DiagnosticCode::InvalidPath,
                    file: source_file.to_string(),
                    line,
                    message,
                });
                ResolvedOutcome::Rejected
            }
            PathResolution::EscapesRoot { message } => {
                self.graph.diagnostics.push(Diagnostic {
                    severity: Severity::Error,
                    code: DiagnosticCode::PathEscapesRoot,
                    file: source_file.to_string(),
                    line,
                    message,
                });
                ResolvedOutcome::Rejected
            }
            PathResolution::SymlinkWarning { message } => {
                self.graph.diagnostics.push(Diagnostic {
                    severity: Severity::Warning,
                    code: DiagnosticCode::ParseWarning,
                    file: source_file.to_string(),
                    line,
                    message,
                });
                ResolvedOutcome::Rejected
            }
            PathResolution::IoWarning { message } => {
                self.graph.complete = false;
                self.graph.diagnostics.push(Diagnostic {
                    severity: Severity::Warning,
                    code: DiagnosticCode::ParseWarning,
                    file: source_file.to_string(),
                    line,
                    message,
                });
                ResolvedOutcome::Rejected
            }
        }
    }
}

enum ResolvedOutcome {
    Valid(String),
    Broken(String),
    Rejected,
}

enum ReadFileError {
    TooLarge,
    InvalidUtf8,
    Io(io::Error),
}

fn read_bounded_utf8(path: &Path) -> std::result::Result<String, ReadFileError> {
    let meta = fs::metadata(path).map_err(ReadFileError::Io)?;
    if meta.len() > MAX_FILE_BYTES {
        return Err(ReadFileError::TooLarge);
    }
    let file = fs::File::open(path).map_err(ReadFileError::Io)?;
    let initial_cap = usize::try_from(meta.len()).unwrap_or(0).min(1024 * 1024);
    let mut buf = Vec::with_capacity(initial_cap);
    file.take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(ReadFileError::Io)?;
    if (buf.len() as u64) > MAX_FILE_BYTES {
        return Err(ReadFileError::TooLarge);
    }
    String::from_utf8(buf).map_err(|_| ReadFileError::InvalidUtf8)
}

fn strip_utf8_bom(s: &str) -> &str {
    s.strip_prefix('\u{FEFF}').unwrap_or(s)
}

fn describe_io_error(err: &io::Error) -> String {
    match err.kind() {
        io::ErrorKind::NotFound => "not found".to_string(),
        io::ErrorKind::PermissionDenied => "permission denied".to_string(),
        io::ErrorKind::InvalidData => "invalid data".to_string(),
        other => format!("I/O error ({other:?})"),
    }
}

fn is_ignored_dir_name(name: &OsStr) -> bool {
    name.to_str().is_some_and(|s| IGNORED_DIRS.contains(&s))
}

fn rel_path_to_res_id(rel: &Path) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    for comp in rel.components() {
        if let Component::Normal(os) = comp {
            parts.push(os.to_str()?);
        }
    }
    Some(format!("res://{}", parts.join("/")))
}

fn encode_rel_path_injective(rel: &Path) -> String {
    let mut parts: Vec<String> = Vec::new();
    for comp in rel.components() {
        if let Component::Normal(os) = comp {
            parts.push(encode_os_str_injective(os));
        }
    }
    format!("res://{}", parts.join("/"))
}

#[cfg(unix)]
fn encode_os_str_injective(os: &OsStr) -> String {
    use std::fmt::Write as _;
    use std::os::unix::ffi::OsStrExt;
    let bytes = os.as_bytes();
    let mut out = String::with_capacity(bytes.len());
    for &byte in bytes {
        if byte == b'\\' {
            out.push_str("\\\\");
        } else if (0x20..=0x7E).contains(&byte) {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "\\x{byte:02x}");
        }
    }
    out
}

#[cfg(windows)]
fn encode_os_str_injective(os: &OsStr) -> String {
    use std::fmt::Write as _;
    use std::os::windows::ffi::OsStrExt;
    let mut out = String::new();
    for unit in os.encode_wide() {
        if unit == u16::from(b'\\') {
            out.push_str("\\\\");
        } else if (0x20..=0x7E).contains(&unit) {
            out.push(char::from(unit as u8));
        } else {
            let _ = write!(out, "\\u{unit:04x}");
        }
    }
    out
}

#[cfg(not(any(unix, windows)))]
fn encode_os_str_injective(os: &OsStr) -> String {
    format!("{os:?}")
}

fn walk_error_res_path(err: &walkdir::Error, canonical_root: &Path) -> String {
    let Some(path) = err.path() else {
        return "res://".to_string();
    };
    let rel = match path.strip_prefix(canonical_root) {
        Ok(r) => r,
        Err(_) => return "res://".to_string(),
    };
    match rel_path_to_res_id(rel) {
        Some(id) => id,
        None => encode_rel_path_injective(rel),
    }
}

// ============================================================================
// Dedicated Path & Symlink Containment Resolver
// ============================================================================

enum LexicalPathResult {
    Valid {
        normalized_res: String,
        segments: Vec<String>,
    },
    InvalidPath(String),
    EscapesRoot(String),
}

fn normalize_res_path(raw: &str) -> LexicalPathResult {
    if raw.is_empty() || raw.trim().is_empty() {
        return LexicalPathResult::InvalidPath(
            "Empty or whitespace-only resource path".to_string(),
        );
    }
    if raw.contains('\0') {
        return LexicalPathResult::InvalidPath("Resource path contains NUL byte".to_string());
    }
    if raw.chars().any(char::is_control) {
        return LexicalPathResult::InvalidPath(
            "Resource path contains control characters".to_string(),
        );
    }
    if raw.contains('\\') {
        return LexicalPathResult::InvalidPath(format!(
            "Resource path '{raw}' contains backslash separator"
        ));
    }

    let Some(rest) = raw.strip_prefix("res://") else {
        return LexicalPathResult::InvalidPath(format!(
            "Resource path '{raw}' must start with 'res://'"
        ));
    };

    if rest.is_empty() || rest.trim().is_empty() {
        return LexicalPathResult::InvalidPath(format!(
            "Resource path '{raw}' has no path after 'res://'"
        ));
    }

    // Reject empty segments (leading '/', trailing '/', or '//') upfront.
    for seg in rest.split('/') {
        if seg.is_empty() {
            return LexicalPathResult::InvalidPath(format!(
                "Resource path '{raw}' contains empty path segment"
            ));
        }
    }

    let mut stack: Vec<String> = Vec::new();
    for seg in rest.split('/') {
        if seg == "." {
            continue;
        }
        if seg == ".." {
            if stack.pop().is_none() {
                return LexicalPathResult::EscapesRoot(format!(
                    "Resource path '{raw}' escapes project root"
                ));
            }
            continue;
        }
        stack.push(seg.to_string());
    }

    if stack.is_empty() {
        return LexicalPathResult::InvalidPath(format!(
            "Resource path '{raw}' normalizes to project root"
        ));
    }

    let normalized_res = format!("res://{}", stack.join("/"));
    LexicalPathResult::Valid {
        normalized_res,
        segments: stack,
    }
}

#[derive(Debug, Clone)]
enum PathResolution {
    Valid { normalized_res: String },
    BrokenReference { normalized_res: String },
    InvalidPath { message: String },
    EscapesRoot { message: String },
    SymlinkWarning { message: String },
    IoWarning { message: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum PathStep {
    CurDir,
    ParentDir,
    Normal(OsString),
}

struct PathResolver {
    canonical_root: PathBuf,
    cache: HashMap<String, PathResolution>,
}

impl PathResolver {
    fn new(canonical_root: PathBuf) -> Self {
        Self {
            canonical_root,
            cache: HashMap::new(),
        }
    }

    fn resolve(&mut self, raw: &str) -> PathResolution {
        if let Some(cached) = self.cache.get(raw) {
            return cached.clone();
        }
        let result = self.resolve_uncached(raw);
        self.cache.insert(raw.to_string(), result.clone());
        result
    }

    fn resolve_uncached(&self, raw: &str) -> PathResolution {
        let (normalized_res, segments) = match normalize_res_path(raw) {
            LexicalPathResult::Valid {
                normalized_res,
                segments,
            } => (normalized_res, segments),
            LexicalPathResult::InvalidPath(message) => {
                return PathResolution::InvalidPath { message };
            }
            LexicalPathResult::EscapesRoot(message) => {
                return PathResolution::EscapesRoot { message };
            }
        };

        let mut current = self.canonical_root.clone();
        let mut queue: VecDeque<PathStep> = segments
            .into_iter()
            .map(|seg| PathStep::Normal(OsString::from(seg)))
            .collect();
        let mut visited: HashSet<(PathBuf, Vec<PathStep>)> = HashSet::new();
        let mut symlink_depth: usize = 0;

        while let Some(step) = queue.pop_front() {
            match step {
                PathStep::CurDir => {}
                PathStep::ParentDir => {
                    let _ = current.pop();
                }
                PathStep::Normal(seg) => {
                    let next = current.join(&seg);
                    let meta = match fs::symlink_metadata(&next) {
                        Ok(m) => m,
                        Err(err) if err.kind() == io::ErrorKind::NotFound => {
                            let mut candidate = next;
                            while let Some(rem) = queue.pop_front() {
                                match rem {
                                    PathStep::CurDir => {}
                                    PathStep::ParentDir => {
                                        let _ = candidate.pop();
                                    }
                                    PathStep::Normal(rem_seg) => {
                                        candidate.push(rem_seg);
                                    }
                                }
                            }
                            if !candidate.starts_with(&self.canonical_root) {
                                return PathResolution::EscapesRoot {
                                    message: format!(
                                        "Resource path '{normalized_res}' resolves outside project root"
                                    ),
                                };
                            }
                            return PathResolution::BrokenReference { normalized_res };
                        }
                        Err(err) => {
                            return PathResolution::IoWarning {
                                message: format!(
                                    "Cannot verify containment for '{normalized_res}': {}",
                                    describe_io_error(&err)
                                ),
                            };
                        }
                    };

                    if meta.file_type().is_symlink() {
                        let remaining: Vec<PathStep> = queue.iter().cloned().collect();
                        if !visited.insert((next.clone(), remaining)) {
                            return PathResolution::SymlinkWarning {
                                message: format!(
                                    "Symlink cycle detected while resolving '{normalized_res}'"
                                ),
                            };
                        }
                        symlink_depth += 1;
                        if symlink_depth > MAX_SYMLINK_DEPTH {
                            return PathResolution::SymlinkWarning {
                                message: format!(
                                    "Maximum symlink depth ({MAX_SYMLINK_DEPTH}) exceeded while resolving '{normalized_res}'"
                                ),
                            };
                        }

                        let target = match fs::read_link(&next) {
                            Ok(t) => t,
                            Err(err) => {
                                return PathResolution::IoWarning {
                                    message: format!(
                                        "Failed to read symlink while resolving '{normalized_res}': {}",
                                        describe_io_error(&err)
                                    ),
                                };
                            }
                        };

                        let verbatim_root = root_is_verbatim(&self.canonical_root);
                        let mut has_root_or_prefix = false;
                        let mut new_base = PathBuf::new();
                        let mut target_steps: Vec<PathStep> = Vec::new();
                        for comp in target.components() {
                            match comp {
                                Component::Prefix(prefix) => {
                                    has_root_or_prefix = true;
                                    new_base.push(normalize_prefix_for_root(prefix, verbatim_root));
                                }
                                Component::RootDir => {
                                    has_root_or_prefix = true;
                                    new_base.push(comp.as_os_str());
                                }
                                Component::CurDir => target_steps.push(PathStep::CurDir),
                                Component::ParentDir => target_steps.push(PathStep::ParentDir),
                                Component::Normal(s) => {
                                    target_steps.push(PathStep::Normal(s.to_os_string()));
                                }
                            }
                        }

                        if has_root_or_prefix {
                            if matches!(target.components().next(), Some(Component::RootDir)) {
                                if let Some(Component::Prefix(cur_prefix)) =
                                    current.components().next()
                                {
                                    let mut combined = PathBuf::from(cur_prefix.as_os_str());
                                    combined.push(&new_base);
                                    new_base = combined;
                                }
                            }
                            current = new_base;
                        }
                        // For relative symlink targets, `current` is already `next`'s parent dir.
                        for ts in target_steps.into_iter().rev() {
                            queue.push_front(ts);
                        }
                        continue;
                    }

                    if !queue.is_empty() && !meta.is_dir() {
                        if !next.starts_with(&self.canonical_root) {
                            return PathResolution::EscapesRoot {
                                message: format!(
                                    "Resource path '{normalized_res}' resolves outside project root"
                                ),
                            };
                        }
                        return PathResolution::BrokenReference { normalized_res };
                    }

                    current = next;
                }
            }
        }

        let final_path = fs::canonicalize(&current).unwrap_or(current);
        if !final_path.starts_with(&self.canonical_root) {
            return PathResolution::EscapesRoot {
                message: format!("Resource path '{normalized_res}' resolves outside project root"),
            };
        }

        PathResolution::Valid { normalized_res }
    }
}

fn root_is_verbatim(root: &Path) -> bool {
    matches!(
        root.components().next(),
        Some(Component::Prefix(p))
            if matches!(
                p.kind(),
                Prefix::Verbatim(_) | Prefix::VerbatimUNC(_, _) | Prefix::VerbatimDisk(_)
            )
    )
}

fn normalize_prefix_for_root(prefix: PrefixComponent<'_>, verbatim_root: bool) -> OsString {
    if !verbatim_root {
        return prefix.as_os_str().to_os_string();
    }
    match prefix.kind() {
        Prefix::Disk(drive) => {
            let upper = char::from(drive.to_ascii_uppercase());
            OsString::from(format!(r"\\?\{upper}:"))
        }
        Prefix::UNC(server, share) => {
            let mut s = OsString::from(r"\\?\UNC\");
            s.push(server);
            s.push(r"\");
            s.push(share);
            s
        }
        _ => prefix.as_os_str().to_os_string(),
    }
}

// ============================================================================
// Godot String Literal & ExtResource Regex Helpers
// ============================================================================

fn ext_resource_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"\bExtResource\s*\(\s*(?:"([^"\\]*(?:\\.[^"\\]*)*)"|'([^'\\]*(?:\\.[^'\\]*)*)'|([0-9]+))\s*\)"#,
        )
        .expect("valid ExtResource regex")
    })
}

fn unescape_godot_string(raw_inner: &str) -> String {
    let mut out = String::with_capacity(raw_inner.len());
    let mut chars = raw_inner.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('\\') => out.push('\\'),
                Some('"') => out.push('"'),
                Some('\'') => out.push('\''),
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some('0') => out.push('\0'),
                Some(other) => {
                    // Preserve backslash on unrecognized escapes so accidental
                    // Windows paths like "res://a\path.gd" remain invalid paths.
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

/// Parses a single double-quoted Godot string literal starting at `s`.
/// Returns `(unescaped_value, remainder_after_closing_quote)` if valid.
fn parse_godot_quoted_string(s: &str) -> Option<(String, &str)> {
    let rest = s.strip_prefix('"')?;
    let mut escaped = false;
    for (idx, ch) in rest.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
        } else if ch == '"' {
            let inner = &rest[..idx];
            let after = &rest[idx + 1..];
            return Some((unescape_godot_string(inner), after));
        }
    }
    None
}

fn extract_ext_resource_id(slice: &str) -> Option<String> {
    let caps = ext_resource_regex().captures(slice)?;
    if let Some(m) = caps.get(1) {
        Some(unescape_godot_string(m.as_str()))
    } else if let Some(m) = caps.get(2) {
        Some(unescape_godot_string(m.as_str()))
    } else {
        caps.get(3).map(|m| m.as_str().to_string())
    }
}

// ============================================================================
// project.godot Parser
// ============================================================================

fn parse_project_godot(text: &str, ctx: &mut IndexContext) {
    const FILE_ID: &str = "res://project.godot";

    let mut current_section: Option<String> = None;
    let mut in_string = false;
    let mut escaped = false;
    let mut brace_depth: usize = 0;
    let mut bracket_depth: usize = 0;
    let mut paren_depth: usize = 0;
    let mut multiline_start_line: Option<usize> = None;
    let mut multiline_warned = false;

    for (idx, raw_line) in text.lines().enumerate() {
        let line_no = idx + 1;
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);

        if in_string || brace_depth > 0 || bracket_depth > 0 || paren_depth > 0 {
            update_config_multiline_state(
                line,
                &mut in_string,
                &mut escaped,
                &mut brace_depth,
                &mut bracket_depth,
                &mut paren_depth,
            );
            if !in_string && brace_depth == 0 && bracket_depth == 0 && paren_depth == 0 {
                multiline_start_line = None;
                multiline_warned = false;
            }
            continue;
        }

        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with(';') {
            continue;
        }

        if trimmed.starts_with('[') {
            if let Some(inner) = trimmed.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
                let sec = inner.trim();
                if sec.is_empty() || sec.contains('[') || sec.contains(']') {
                    current_section = None;
                    ctx.emit_parse_warning(
                        FILE_ID,
                        Some(line_no),
                        "Malformed section header in project.godot",
                    );
                } else {
                    current_section = Some(sec.to_string());
                }
            } else {
                current_section = None;
                ctx.emit_parse_warning(
                    FILE_ID,
                    Some(line_no),
                    "Unclosed section header in project.godot",
                );
            }
            continue;
        }

        let Some(eq_idx) = find_top_level_char(trimmed, '=') else {
            ctx.emit_parse_warning(
                FILE_ID,
                Some(line_no),
                "Malformed entry without '=' in project.godot",
            );
            continue;
        };

        let raw_key = trimmed[..eq_idx].trim();
        let raw_val = trimmed[eq_idx + 1..].trim();

        if raw_key.is_empty() {
            ctx.emit_parse_warning(
                FILE_ID,
                Some(line_no),
                "Empty configuration key in project.godot",
            );
            continue;
        }

        update_config_multiline_state(
            raw_val,
            &mut in_string,
            &mut escaped,
            &mut brace_depth,
            &mut bracket_depth,
            &mut paren_depth,
        );
        if in_string || brace_depth > 0 || bracket_depth > 0 || paren_depth > 0 {
            multiline_start_line = Some(line_no);
            // If this multiline value starts inside [application] run/main_scene or [autoload],
            // flag it as malformed since those entries must be single-line strings.
            if matches!(
                (current_section.as_deref(), raw_key),
                (Some("application"), "run/main_scene") | (Some("autoload"), _)
            ) {
                multiline_warned = true;
                ctx.emit_parse_warning(
                    FILE_ID,
                    Some(line_no),
                    format!("Malformed or unterminated value for '{raw_key}' in project.godot"),
                );
            }
            continue;
        }

        match current_section.as_deref() {
            Some("application") if raw_key == "run/main_scene" => {
                match parse_config_string_value(raw_val) {
                    Some(scene_path) => {
                        match ctx.resolve_and_diagnose(&scene_path, FILE_ID, Some(line_no)) {
                            ResolvedOutcome::Valid(norm) | ResolvedOutcome::Broken(norm) => {
                                ctx.graph.entry_point = Some(norm);
                            }
                            ResolvedOutcome::Rejected => {}
                        }
                    }
                    None => {
                        ctx.emit_parse_warning(
                            FILE_ID,
                            Some(line_no),
                            "Malformed 'run/main_scene' value in project.godot",
                        );
                    }
                }
            }
            Some("autoload") => {
                let autoload_name = if raw_key.starts_with('"') {
                    match parse_config_string_value(raw_key) {
                        Some(unquoted) if !unquoted.is_empty() => unquoted,
                        _ => {
                            ctx.emit_parse_warning(
                                FILE_ID,
                                Some(line_no),
                                "Malformed quoted autoload name in project.godot",
                            );
                            continue;
                        }
                    }
                } else {
                    raw_key.to_string()
                };

                let Some(val_str) = parse_config_string_value(raw_val) else {
                    ctx.emit_parse_warning(
                        FILE_ID,
                        Some(line_no),
                        format!("Malformed autoload value for '{autoload_name}' in project.godot"),
                    );
                    continue;
                };

                let (enabled, target_raw) = if let Some(stripped) = val_str.strip_prefix('*') {
                    (true, stripped)
                } else {
                    (false, val_str.as_str())
                };

                let autoload_id = format!("autoload::{autoload_name}");
                let mut metadata = BTreeMap::new();
                metadata.insert("autoload_name".to_string(), autoload_name.clone());
                metadata.insert(
                    "enabled".to_string(),
                    if enabled { "true" } else { "false" }.to_string(),
                );
                ctx.graph.nodes.push(Node {
                    id: autoload_id.clone(),
                    kind: NodeKind::Autoload,
                    label: Some(autoload_name),
                    metadata,
                });

                if let ResolvedOutcome::Valid(norm) =
                    ctx.resolve_and_diagnose(target_raw, FILE_ID, Some(line_no))
                {
                    ctx.graph.edges.push(Edge {
                        from: autoload_id,
                        to: norm,
                        kind: EdgeKind::AutoloadTarget,
                        detail: None,
                    });
                }
            }
            _ => {}
        }
    }

    if !multiline_warned && (in_string || brace_depth > 0 || bracket_depth > 0 || paren_depth > 0) {
        ctx.emit_parse_warning(
            FILE_ID,
            multiline_start_line,
            "Unterminated multiline value or string in project.godot",
        );
    }
}

fn find_top_level_char(s: &str, needle: char) -> Option<usize> {
    let mut in_string = false;
    let mut escaped = false;
    for (idx, ch) in s.char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
        } else if ch == '"' {
            in_string = true;
        } else if ch == needle {
            return Some(idx);
        }
    }
    None
}

fn parse_config_string_value(val: &str) -> Option<String> {
    let (parsed, rest) = parse_godot_quoted_string(val)?;
    let trailing = rest.trim();
    if trailing.is_empty() || trailing.starts_with(';') {
        Some(parsed)
    } else {
        None
    }
}

fn update_config_multiline_state(
    s: &str,
    in_string: &mut bool,
    escaped: &mut bool,
    brace_depth: &mut usize,
    bracket_depth: &mut usize,
    paren_depth: &mut usize,
) {
    for ch in s.chars() {
        if *in_string {
            if *escaped {
                *escaped = false;
            } else if ch == '\\' {
                *escaped = true;
            } else if ch == '"' {
                *in_string = false;
            }
        } else {
            match ch {
                '"' => *in_string = true,
                '{' => *brace_depth += 1,
                '}' => *brace_depth = brace_depth.saturating_sub(1),
                '[' => *bracket_depth += 1,
                ']' => *bracket_depth = bracket_depth.saturating_sub(1),
                '(' => *paren_depth += 1,
                ')' => *paren_depth = paren_depth.saturating_sub(1),
                ';' if *brace_depth == 0 && *bracket_depth == 0 && *paren_depth == 0 => break,
                _ => {}
            }
        }
    }
    // A trailing backslash escapes the stripped line ending, not the first char of the next line.
    *escaped = false;
}

// ============================================================================
// .tscn & .tres Stateful Section-Aware Parser
// ============================================================================

#[derive(Debug, Clone)]
enum ExtResState {
    Valid(String),
    Unresolved,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ActiveSection {
    None,
    HeaderOnly,
    SubResource,
    Resource,
    ValidNode(String),
    SkippedNode,
}

#[derive(Debug, Clone)]
enum HeaderAttrValue {
    String(String),
    Expr(String),
}

struct PendingConnection {
    line: usize,
    signal: String,
    from: String,
    to: String,
    method: String,
}

struct ResourceScanner<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
    line: usize,
}

impl<'a> ResourceScanner<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            src,
            bytes: src.as_bytes(),
            pos: 0,
            line: 1,
        }
    }

    fn is_eof(&self) -> bool {
        self.pos >= self.bytes.len()
    }

    fn peek_byte(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn advance_char(&mut self) -> Option<char> {
        let ch = self.src[self.pos..].chars().next()?;
        self.pos += ch.len_utf8();
        if ch == '\n' {
            self.line += 1;
        }
        Some(ch)
    }

    fn skip_whitespace_and_comments(&mut self) {
        while let Some(b) = self.peek_byte() {
            match b {
                b' ' | b'\t' | b'\r' => self.pos += 1,
                b'\n' => {
                    self.pos += 1;
                    self.line += 1;
                }
                b';' => self.skip_to_eol(),
                _ => break,
            }
        }
    }

    fn skip_to_eol(&mut self) {
        while let Some(b) = self.peek_byte() {
            self.pos += 1;
            if b == b'\n' {
                self.line += 1;
                break;
            }
        }
    }

    /// Scans a `[...]` header starting at `[` respecting strings and nested brackets.
    /// Returns `Some((start_line, inner_slice))` or `None` if unclosed at EOF.
    fn scan_section_header(&mut self) -> Option<(usize, &'a str)> {
        let start_line = self.line;
        if self.peek_byte() != Some(b'[') {
            return None;
        }
        self.pos += 1;
        let inner_start = self.pos;

        let mut bracket_depth: usize = 1;
        let mut quote: Option<char> = None;
        let mut escaped = false;

        while !self.is_eof() {
            let ch_pos = self.pos;
            let ch = self.advance_char()?;
            if let Some(q) = quote {
                if escaped {
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == q {
                    quote = None;
                }
            } else {
                match ch {
                    '"' | '\'' => quote = Some(ch),
                    '[' => bracket_depth += 1,
                    ']' => {
                        bracket_depth -= 1;
                        if bracket_depth == 0 {
                            let inner = &self.src[inner_start..ch_pos];
                            // Consume optional trailing spaces/comments to end of line.
                            self.consume_trailing_line_whitespace();
                            return Some((start_line, inner));
                        }
                    }
                    _ => {}
                }
            }
        }
        None
    }

    fn consume_trailing_line_whitespace(&mut self) {
        while let Some(b) = self.peek_byte() {
            match b {
                b' ' | b'\t' | b'\r' => self.pos += 1,
                b'\n' => {
                    self.pos += 1;
                    self.line += 1;
                    break;
                }
                b';' => {
                    self.skip_to_eol();
                    break;
                }
                _ => break,
            }
        }
    }

    /// Scans a property assignment (`key = value`) starting at the current position.
    /// Handles multiline strings and multiline `()`, `[]`, `{}` collections.
    fn scan_property_entry(&mut self) -> PropertyScanResult<'a> {
        let start_line = self.line;
        let key_start = self.pos;

        // Scan key until '=' or newline/EOF (respecting quoted keys if any).
        let mut in_key_string = false;
        let mut key_escaped = false;
        let mut eq_pos: Option<usize> = None;

        while !self.is_eof() {
            let cur_pos = self.pos;
            let Some(ch) = self.advance_char() else {
                break;
            };
            if in_key_string {
                if key_escaped {
                    key_escaped = false;
                } else if ch == '\\' {
                    key_escaped = true;
                } else if ch == '"' {
                    in_key_string = false;
                } else if ch == '\n' {
                    return PropertyScanResult::Malformed(start_line);
                }
            } else {
                match ch {
                    '"' => in_key_string = true,
                    '=' => {
                        eq_pos = Some(cur_pos);
                        break;
                    }
                    '\n' => {
                        return PropertyScanResult::Malformed(start_line);
                    }
                    _ => {}
                }
            }
        }

        let Some(eq_pos) = eq_pos else {
            return PropertyScanResult::Malformed(start_line);
        };

        let key = self.src[key_start..eq_pos].trim();
        if key.is_empty() {
            self.skip_to_eol();
            return PropertyScanResult::Malformed(start_line);
        }

        // Scan value, extracting ExtResource(...) calls ONLY outside top-level strings.
        let val_start = self.pos;
        let mut in_string = false;
        let mut escaped = false;
        let mut paren_depth: usize = 0;
        let mut bracket_depth: usize = 0;
        let mut brace_depth: usize = 0;
        let mut ext_refs: Vec<(usize, String)> = Vec::new();
        let mut malformed_ext_lines: Vec<usize> = Vec::new();
        let mut prev_was_ident_char = false;

        let mut val_end = self.pos;
        while !self.is_eof() {
            let cur_pos = self.pos;
            let cur_line = self.line;

            if in_string {
                let Some(ch) = self.advance_char() else {
                    break;
                };
                if escaped {
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == '"' {
                    in_string = false;
                }
                val_end = self.pos;
                prev_was_ident_char = false;
                continue;
            }

            // Detect `ExtResource(...)` outside string literals at an identifier boundary.
            if !prev_was_ident_char {
                if let Some(after_kw_slice) = self.src[cur_pos..].strip_prefix("ExtResource") {
                    let next_is_ident =
                        after_kw_slice.chars().next().is_some_and(is_ident_continue);
                    if !next_is_ident {
                        if let Some((call_slice, after_call_pos, after_call_line)) =
                            self.try_scan_ext_resource_call(cur_pos, cur_line)
                        {
                            match extract_ext_resource_id(call_slice) {
                                Some(id) => ext_refs.push((cur_line, id)),
                                None => malformed_ext_lines.push(cur_line),
                            }
                            self.pos = after_call_pos;
                            self.line = after_call_line;
                            val_end = self.pos;
                            prev_was_ident_char = false;
                            continue;
                        }
                    }
                }
            }

            let Some(ch) = self.advance_char() else {
                break;
            };
            match ch {
                '"' => {
                    in_string = true;
                    val_end = self.pos;
                    prev_was_ident_char = false;
                }
                '(' => {
                    paren_depth += 1;
                    val_end = self.pos;
                    prev_was_ident_char = false;
                }
                ')' => {
                    paren_depth = paren_depth.saturating_sub(1);
                    val_end = self.pos;
                    prev_was_ident_char = false;
                }
                '[' => {
                    bracket_depth += 1;
                    val_end = self.pos;
                    prev_was_ident_char = false;
                }
                ']' => {
                    bracket_depth = bracket_depth.saturating_sub(1);
                    val_end = self.pos;
                    prev_was_ident_char = false;
                }
                '{' => {
                    brace_depth += 1;
                    val_end = self.pos;
                    prev_was_ident_char = false;
                }
                '}' => {
                    brace_depth = brace_depth.saturating_sub(1);
                    val_end = self.pos;
                    prev_was_ident_char = false;
                }
                ';' if paren_depth == 0 && bracket_depth == 0 && brace_depth == 0 => {
                    // Inline comment outside collections terminates the property value.
                    val_end = cur_pos;
                    self.skip_to_eol();
                    break;
                }
                '\n' if paren_depth == 0 && bracket_depth == 0 && brace_depth == 0 => {
                    val_end = cur_pos;
                    break;
                }
                _ => {
                    val_end = self.pos;
                    prev_was_ident_char = is_ident_continue(ch);
                }
            }
        }

        let unterminated = in_string || paren_depth > 0 || bracket_depth > 0 || brace_depth > 0;
        let raw_value = self.src[val_start..val_end].trim();

        PropertyScanResult::Property {
            line: start_line,
            key,
            raw_value,
            ext_refs,
            malformed_ext_lines,
            unterminated,
        }
    }

    /// Attempts to scan `ExtResource(...)` starting at `start_pos`.
    /// Returns `Some((slice, end_pos, end_line))` if followed by `(` and a matching `)`.
    fn try_scan_ext_resource_call(
        &self,
        start_pos: usize,
        start_line: usize,
    ) -> Option<(&'a str, usize, usize)> {
        let mut p = start_pos + "ExtResource".len();
        let mut ln = start_line;

        // Skip optional whitespace before '('.
        while p < self.bytes.len() {
            match self.bytes[p] {
                b' ' | b'\t' | b'\r' => p += 1,
                b'\n' => {
                    p += 1;
                    ln += 1;
                }
                _ => break,
            }
        }

        if self.bytes.get(p).copied() != Some(b'(') {
            return None;
        }
        p += 1;

        let mut depth: usize = 1;
        let mut quote: Option<u8> = None;
        let mut escaped = false;

        while p < self.bytes.len() {
            let ch = self.src[p..].chars().next()?;
            p += ch.len_utf8();
            if ch == '\n' {
                ln += 1;
            }
            if let Some(q) = quote {
                if escaped {
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == char::from(q) {
                    quote = None;
                }
            } else {
                match ch {
                    '"' => quote = Some(b'"'),
                    '\'' => quote = Some(b'\''),
                    '(' => depth += 1,
                    ')' => {
                        depth -= 1;
                        if depth == 0 {
                            return Some((&self.src[start_pos..p], p, ln));
                        }
                    }
                    _ => {}
                }
            }
        }
        None
    }
}

enum PropertyScanResult<'a> {
    Property {
        line: usize,
        key: &'a str,
        raw_value: &'a str,
        ext_refs: Vec<(usize, String)>,
        malformed_ext_lines: Vec<usize>,
        unterminated: bool,
    },
    Malformed(usize),
}

fn parse_section_header_contents(
    inner: &str,
) -> std::result::Result<(&str, HashMap<String, HeaderAttrValue>), String> {
    let trimmed = inner.trim();
    if trimmed.is_empty() {
        return Err("Empty section header".to_string());
    }

    // First whitespace-delimited token is the section tag.
    let tag_end = trimmed
        .find(|c: char| c.is_ascii_whitespace())
        .unwrap_or(trimmed.len());
    let tag = &trimmed[..tag_end];
    if tag.is_empty() {
        return Err("Missing section tag".to_string());
    }

    let mut attrs: HashMap<String, HeaderAttrValue> = HashMap::new();
    let rest = &trimmed[tag_end..];
    let bytes = rest.as_bytes();
    let mut pos: usize = 0;

    while pos < bytes.len() {
        while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if pos >= bytes.len() {
            break;
        }

        // Parse attribute key.
        let key_start = pos;
        while pos < bytes.len() {
            let b = bytes[pos];
            if b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b == b'/' {
                pos += 1;
            } else {
                break;
            }
        }
        let key = &rest[key_start..pos];
        if key.is_empty() {
            return Err("Invalid attribute key in section header".to_string());
        }

        while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if bytes.get(pos).copied() != Some(b'=') {
            return Err(format!("Expected '=' after header attribute '{key}'"));
        }
        pos += 1;
        while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if pos >= bytes.len() {
            return Err(format!("Missing value for header attribute '{key}'"));
        }

        if bytes[pos] == b'"' {
            let Some((val, after)) = parse_godot_quoted_string(&rest[pos..]) else {
                return Err(format!("Unterminated string for header attribute '{key}'"));
            };
            let consumed = rest[pos..].len() - after.len();
            pos += consumed;
            attrs.insert(key.to_string(), HeaderAttrValue::String(val));
        } else {
            // Balanced expression value until top-level whitespace.
            let val_start = pos;
            let mut quote: Option<char> = None;
            let mut escaped = false;
            let mut paren: usize = 0;
            let mut bracket: usize = 0;
            let mut brace: usize = 0;

            while pos < bytes.len() {
                let ch = match rest[pos..].chars().next() {
                    Some(c) => c,
                    None => break,
                };
                if let Some(q) = quote {
                    pos += ch.len_utf8();
                    if escaped {
                        escaped = false;
                    } else if ch == '\\' {
                        escaped = true;
                    } else if ch == q {
                        quote = None;
                    }
                } else {
                    if ch.is_ascii_whitespace() && paren == 0 && bracket == 0 && brace == 0 {
                        break;
                    }
                    pos += ch.len_utf8();
                    match ch {
                        '"' | '\'' => quote = Some(ch),
                        '(' => paren += 1,
                        ')' => paren = paren.saturating_sub(1),
                        '[' => bracket += 1,
                        ']' => bracket = bracket.saturating_sub(1),
                        '{' => brace += 1,
                        '}' => brace = brace.saturating_sub(1),
                        _ => {}
                    }
                }
            }

            if quote.is_some() || paren > 0 || bracket > 0 || brace > 0 {
                return Err(format!(
                    "Unterminated expression for header attribute '{key}'"
                ));
            }

            let expr = rest[val_start..pos].trim();
            if expr.is_empty() {
                return Err(format!("Empty value for header attribute '{key}'"));
            }
            attrs.insert(key.to_string(), HeaderAttrValue::Expr(expr.to_string()));
        }
    }

    Ok((tag, attrs))
}

fn attr_as_string(attrs: &HashMap<String, HeaderAttrValue>, key: &str) -> Option<String> {
    match attrs.get(key) {
        Some(HeaderAttrValue::String(s)) => Some(s.clone()),
        _ => None,
    }
}

fn attr_as_id_string(attrs: &HashMap<String, HeaderAttrValue>, key: &str) -> Option<String> {
    match attrs.get(key) {
        Some(HeaderAttrValue::String(s)) if !s.is_empty() => Some(s.clone()),
        Some(HeaderAttrValue::Expr(e)) if !e.is_empty() => Some(e.clone()),
        _ => None,
    }
}

fn validate_node_rel_path(path: &str) -> bool {
    if path.is_empty() || path.contains('\\') {
        return false;
    }
    for seg in path.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return false;
        }
    }
    true
}

fn validate_node_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains('\0')
}

fn is_under_instanced_node(rel_path: &str, instanced_node_paths: &HashSet<String>) -> bool {
    if instanced_node_paths.is_empty() {
        return false;
    }
    if instanced_node_paths.contains("") {
        return true;
    }
    if instanced_node_paths.contains(rel_path) {
        return true;
    }
    let mut prefix = rel_path;
    while let Some((parent, _)) = prefix.rsplit_once('/') {
        if instanced_node_paths.contains(parent) {
            return true;
        }
        prefix = parent;
    }
    false
}

fn resolve_scene_node_endpoint(
    file_res_id: &str,
    endpoint: &str,
    root_name: Option<&str>,
    node_paths: &HashMap<String, String>,
    instanced_node_paths: &HashSet<String>,
) -> Option<String> {
    let root = root_name?;
    if endpoint == "." {
        return node_paths.get("").cloned();
    }
    if !validate_node_rel_path(endpoint) {
        return None;
    }
    if let Some(existing) = node_paths.get(endpoint) {
        return Some(existing.clone());
    }
    if is_under_instanced_node(endpoint, instanced_node_paths) {
        return Some(format!("{file_res_id}::{root}/{endpoint}"));
    }
    None
}

fn parse_godot_resource_file(
    file_res_id: &str,
    text: &str,
    is_scene: bool,
    ctx: &mut IndexContext,
) {
    ctx.graph.nodes.push(Node {
        id: file_res_id.to_string(),
        kind: if is_scene {
            NodeKind::Scene
        } else {
            NodeKind::Resource
        },
        label: None,
        metadata: BTreeMap::new(),
    });

    let mut scanner = ResourceScanner::new(text);
    let mut ext_resources: HashMap<String, ExtResState> = HashMap::new();
    let mut root_name: Option<String> = None;
    let mut node_paths: HashMap<String, String> = HashMap::new();
    let mut instanced_node_paths: HashSet<String> = HashSet::new();
    let mut pending_connections: Vec<PendingConnection> = Vec::new();
    let mut active_section = ActiveSection::None;

    while !scanner.is_eof() {
        scanner.skip_whitespace_and_comments();
        if scanner.is_eof() {
            break;
        }

        if scanner.peek_byte() == Some(b'[') {
            let header_line = scanner.line;
            let Some((start_line, inner)) = scanner.scan_section_header() else {
                ctx.emit_parse_warning(file_res_id, Some(header_line), "Unclosed section header");
                break;
            };

            let (tag, attrs) = match parse_section_header_contents(inner) {
                Ok(parsed) => parsed,
                Err(msg) => {
                    ctx.emit_parse_warning(file_res_id, Some(start_line), msg);
                    active_section = ActiveSection::None;
                    continue;
                }
            };

            match tag {
                "gd_scene" | "gd_resource" | "editable" => {
                    active_section = ActiveSection::HeaderOnly;
                }
                "ext_resource" => {
                    active_section = ActiveSection::HeaderOnly;
                    let path_val = attr_as_string(&attrs, "path");
                    let id_val = attr_as_id_string(&attrs, "id");
                    match (path_val, id_val) {
                        (Some(raw_path), Some(ext_id)) => {
                            match ctx.resolve_and_diagnose(&raw_path, file_res_id, Some(start_line))
                            {
                                ResolvedOutcome::Valid(norm) => {
                                    ext_resources.insert(ext_id, ExtResState::Valid(norm.clone()));
                                    ctx.graph.edges.push(Edge {
                                        from: file_res_id.to_string(),
                                        to: norm,
                                        kind: EdgeKind::ExtResource,
                                        detail: None,
                                    });
                                }
                                ResolvedOutcome::Broken(_) | ResolvedOutcome::Rejected => {
                                    ext_resources.insert(ext_id, ExtResState::Unresolved);
                                }
                            }
                        }
                        _ => {
                            ctx.emit_parse_warning(
                                file_res_id,
                                Some(start_line),
                                "Malformed [ext_resource] missing 'path' or 'id'",
                            );
                        }
                    }
                }
                "sub_resource" => {
                    active_section = ActiveSection::SubResource;
                }
                "resource" => {
                    active_section = ActiveSection::Resource;
                }
                "node" if is_scene => {
                    let Some(name) = attr_as_string(&attrs, "name") else {
                        ctx.emit_parse_warning(
                            file_res_id,
                            Some(start_line),
                            "Malformed [node] missing 'name' attribute",
                        );
                        active_section = ActiveSection::SkippedNode;
                        continue;
                    };
                    if !validate_node_name(&name) {
                        ctx.emit_parse_warning(
                            file_res_id,
                            Some(start_line),
                            format!("Invalid node name '{name}'"),
                        );
                        active_section = ActiveSection::SkippedNode;
                        continue;
                    }

                    let parent_attr = match attrs.get("parent") {
                        None => None,
                        Some(HeaderAttrValue::String(p)) => Some(p.clone()),
                        Some(HeaderAttrValue::Expr(_)) => {
                            ctx.emit_parse_warning(
                                file_res_id,
                                Some(start_line),
                                format!("Malformed non-string 'parent' attribute on node '{name}'"),
                            );
                            active_section = ActiveSection::SkippedNode;
                            continue;
                        }
                    };

                    let (node_rel_path, node_id) = match parent_attr.as_deref() {
                        None => {
                            if root_name.is_some() {
                                ctx.emit_parse_warning(
                                    file_res_id,
                                    Some(start_line),
                                    format!("Duplicate root node '{name}' in scene"),
                                );
                                active_section = ActiveSection::SkippedNode;
                                continue;
                            }
                            let id = format!("{file_res_id}::{name}");
                            root_name = Some(name.clone());
                            node_paths.insert(String::new(), id.clone());
                            (String::new(), id)
                        }
                        Some(".") => {
                            let Some(ref root) = root_name else {
                                ctx.emit_parse_warning(
                                    file_res_id,
                                    Some(start_line),
                                    format!("Child node '{name}' declared before root node"),
                                );
                                active_section = ActiveSection::SkippedNode;
                                continue;
                            };
                            if node_paths.contains_key(&name) {
                                ctx.emit_parse_warning(
                                    file_res_id,
                                    Some(start_line),
                                    format!("Duplicate node path '{name}'"),
                                );
                                active_section = ActiveSection::SkippedNode;
                                continue;
                            }
                            let id = format!("{file_res_id}::{root}/{name}");
                            node_paths.insert(name.clone(), id.clone());
                            (name.clone(), id)
                        }
                        Some(parent_rel) => {
                            let Some(ref root) = root_name else {
                                ctx.emit_parse_warning(
                                    file_res_id,
                                    Some(start_line),
                                    format!(
                                        "Node '{name}' references parent '{parent_rel}' before root node"
                                    ),
                                );
                                active_section = ActiveSection::SkippedNode;
                                continue;
                            };
                            let parent_exists = node_paths.contains_key(parent_rel)
                                || is_under_instanced_node(parent_rel, &instanced_node_paths);
                            if !validate_node_rel_path(parent_rel) || !parent_exists {
                                ctx.emit_parse_warning(
                                    file_res_id,
                                    Some(start_line),
                                    format!(
                                        "Invalid or non-existent parent '{parent_rel}' for node '{name}'"
                                    ),
                                );
                                active_section = ActiveSection::SkippedNode;
                                continue;
                            }
                            let child_rel = format!("{parent_rel}/{name}");
                            if node_paths.contains_key(&child_rel) {
                                ctx.emit_parse_warning(
                                    file_res_id,
                                    Some(start_line),
                                    format!("Duplicate node path '{child_rel}'"),
                                );
                                active_section = ActiveSection::SkippedNode;
                                continue;
                            }
                            let id = format!("{file_res_id}::{root}/{child_rel}");
                            node_paths.insert(child_rel.clone(), id.clone());
                            (child_rel, id)
                        }
                    };

                    let mut metadata = BTreeMap::new();
                    if let Some(node_type) = attr_as_string(&attrs, "type") {
                        if !node_type.is_empty() {
                            metadata.insert("node_type".to_string(), node_type);
                        }
                    }
                    if let Some(parent_val) = parent_attr {
                        metadata.insert("parent".to_string(), parent_val);
                    }

                    ctx.graph.nodes.push(Node {
                        id: node_id.clone(),
                        kind: NodeKind::SceneNode,
                        label: Some(name),
                        metadata,
                    });

                    // Handle `instance=ExtResource("...")` if present on [node].
                    if let Some(inst_attr) = attrs.get("instance") {
                        match inst_attr {
                            HeaderAttrValue::Expr(expr) if is_single_ext_resource_value(expr) => {
                                match extract_ext_resource_id(expr) {
                                    Some(ext_id) => {
                                        instanced_node_paths.insert(node_rel_path);
                                        match ext_resources.get(&ext_id) {
                                            Some(ExtResState::Valid(target_res)) => {
                                                ctx.graph.edges.push(Edge {
                                                    from: node_id.clone(),
                                                    to: target_res.clone(),
                                                    kind: EdgeKind::Instantiates,
                                                    detail: None,
                                                });
                                            }
                                            Some(ExtResState::Unresolved) => {}
                                            None => {
                                                ctx.graph.diagnostics.push(Diagnostic {
                                                    severity: Severity::Error,
                                                    code: DiagnosticCode::InvalidResourceId,
                                                    file: file_res_id.to_string(),
                                                    line: Some(start_line),
                                                    message: format!(
                                                        "Unknown ExtResource id '{ext_id}' in node instance"
                                                    ),
                                                });
                                            }
                                        }
                                    }
                                    None => {
                                        ctx.emit_parse_warning(
                                            file_res_id,
                                            Some(start_line),
                                            "Malformed 'instance' attribute on [node]",
                                        );
                                    }
                                }
                            }
                            HeaderAttrValue::Expr(_) => {
                                ctx.emit_parse_warning(
                                    file_res_id,
                                    Some(start_line),
                                    "Malformed 'instance' attribute on [node]",
                                );
                            }
                            HeaderAttrValue::String(_) => {
                                ctx.emit_parse_warning(
                                    file_res_id,
                                    Some(start_line),
                                    "Unexpected string literal for 'instance' attribute on [node]",
                                );
                            }
                        }
                    }

                    active_section = ActiveSection::ValidNode(node_id);
                }
                "connection" if is_scene => {
                    active_section = ActiveSection::HeaderOnly;
                    let signal = attr_as_string(&attrs, "signal");
                    let from = attr_as_string(&attrs, "from");
                    let to = attr_as_string(&attrs, "to");
                    let method = attr_as_string(&attrs, "method");
                    match (signal, from, to, method) {
                        (Some(signal), Some(from), Some(to), Some(method))
                            if !signal.is_empty() && !method.is_empty() =>
                        {
                            pending_connections.push(PendingConnection {
                                line: start_line,
                                signal,
                                from,
                                to,
                                method,
                            });
                        }
                        _ => {
                            ctx.emit_parse_warning(
                                file_res_id,
                                Some(start_line),
                                "Malformed [connection] missing required attributes",
                            );
                        }
                    }
                }
                _ => {
                    ctx.emit_parse_warning(
                        file_res_id,
                        Some(start_line),
                        format!("Unrecognized section '[{tag}]'"),
                    );
                    active_section = ActiveSection::None;
                }
            }
            continue;
        }

        // Otherwise parse a property entry inside the current section.
        match scanner.scan_property_entry() {
            PropertyScanResult::Malformed(line_no) => {
                ctx.emit_parse_warning(
                    file_res_id,
                    Some(line_no),
                    "Malformed property line outside section header",
                );
            }
            PropertyScanResult::Property {
                line,
                key,
                raw_value,
                ext_refs,
                malformed_ext_lines,
                unterminated,
            } => {
                if unterminated {
                    ctx.emit_parse_warning(
                        file_res_id,
                        Some(line),
                        format!("Unterminated value for property '{key}'"),
                    );
                }
                for bad_line in malformed_ext_lines {
                    ctx.emit_parse_warning(
                        file_res_id,
                        Some(bad_line),
                        "Malformed ExtResource() reference",
                    );
                }

                match &active_section {
                    ActiveSection::None => {
                        ctx.emit_parse_warning(
                            file_res_id,
                            Some(line),
                            format!("Property '{key}' declared before any section header"),
                        );
                    }
                    ActiveSection::HeaderOnly => {
                        // Header-only sections (gd_scene, ext_resource, etc.) don't take body props.
                        ctx.emit_parse_warning(
                            file_res_id,
                            Some(line),
                            format!("Unexpected property '{key}' in header-only section"),
                        );
                    }
                    ActiveSection::ValidNode(node_id) => {
                        if key == "script"
                            && ext_refs.len() == 1
                            && is_single_ext_resource_value(raw_value)
                        {
                            let (ref_line, ref_id) = &ext_refs[0];
                            match ext_resources.get(ref_id) {
                                Some(ExtResState::Valid(target_res)) => {
                                    ctx.graph.edges.push(Edge {
                                        from: node_id.clone(),
                                        to: target_res.clone(),
                                        kind: EdgeKind::ScriptAttachment,
                                        detail: None,
                                    });
                                }
                                Some(ExtResState::Unresolved) => {}
                                None => {
                                    ctx.graph.diagnostics.push(Diagnostic {
                                        severity: Severity::Error,
                                        code: DiagnosticCode::InvalidResourceId,
                                        file: file_res_id.to_string(),
                                        line: Some(*ref_line),
                                        message: format!(
                                            "Unknown ExtResource id '{ref_id}' in script property"
                                        ),
                                    });
                                }
                            }
                        } else {
                            validate_body_ext_refs(
                                file_res_id,
                                &ext_refs,
                                &ext_resources,
                                &mut ctx.graph,
                            );
                        }
                    }
                    ActiveSection::SkippedNode
                    | ActiveSection::SubResource
                    | ActiveSection::Resource => {
                        validate_body_ext_refs(
                            file_res_id,
                            &ext_refs,
                            &ext_resources,
                            &mut ctx.graph,
                        );
                    }
                }
            }
        }
    }

    // Resolve all [connection] entries after all [node] entries have been indexed.
    for conn in pending_connections {
        let from_id = resolve_scene_node_endpoint(
            file_res_id,
            &conn.from,
            root_name.as_deref(),
            &node_paths,
            &instanced_node_paths,
        );
        let to_id = resolve_scene_node_endpoint(
            file_res_id,
            &conn.to,
            root_name.as_deref(),
            &node_paths,
            &instanced_node_paths,
        );
        match (from_id, to_id) {
            (Some(from_node), Some(to_node)) => {
                ctx.graph.edges.push(Edge {
                    from: from_node,
                    to: to_node,
                    kind: EdgeKind::SignalConnection,
                    detail: Some(format!("signal={};method={}", conn.signal, conn.method)),
                });
            }
            _ => {
                ctx.emit_parse_warning(
                    file_res_id,
                    Some(conn.line),
                    format!(
                        "Unresolved signal connection '{}' from '{}' to '{}'",
                        conn.signal, conn.from, conn.to
                    ),
                );
            }
        }
    }
}

fn is_single_ext_resource_value(raw_value: &str) -> bool {
    let trimmed = raw_value.trim();
    match ext_resource_regex().find(trimmed) {
        Some(m) => m.start() == 0 && m.end() == trimmed.len(),
        None => false,
    }
}

fn validate_body_ext_refs(
    file_res_id: &str,
    ext_refs: &[(usize, String)],
    ext_resources: &HashMap<String, ExtResState>,
    graph: &mut ProjectGraph,
) {
    for (ref_line, ref_id) in ext_refs {
        if !ext_resources.contains_key(ref_id) {
            graph.diagnostics.push(Diagnostic {
                severity: Severity::Error,
                code: DiagnosticCode::InvalidResourceId,
                file: file_res_id.to_string(),
                line: Some(*ref_line),
                message: format!("Unknown ExtResource id '{ref_id}'"),
            });
        }
    }
}

fn is_ident_start(ch: char) -> bool {
    ch.is_alphabetic() || ch == '_'
}

fn is_ident_continue(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

// ============================================================================
// GDScript (.gd) Stateful Lexer & Parser
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
enum GdTokenKind {
    Ident(String),
    StringLit(String),
    LParen,
    RParen,
    Dot,
    Comma,
    Newline,
    Other,
}

#[derive(Debug, Clone)]
struct GdToken {
    kind: GdTokenKind,
    line: usize,
    col: usize,
}

fn lex_gdscript(src: &str, file_res_id: &str, ctx: &mut IndexContext) -> Vec<GdToken> {
    let mut tokens: Vec<GdToken> = Vec::new();
    let bytes = src.as_bytes();
    let mut pos: usize = 0;
    let mut line: usize = 1;
    let mut line_start_pos: usize = 0;

    while pos < bytes.len() {
        let b = bytes[pos];
        match b {
            b' ' | b'\t' | b'\r' => {
                pos += 1;
            }
            b'\n' => {
                tokens.push(GdToken {
                    kind: GdTokenKind::Newline,
                    line,
                    col: pos - line_start_pos,
                });
                pos += 1;
                line += 1;
                line_start_pos = pos;
            }
            b'\\' => {
                // Explicit line continuation `\<newline>` joins logical lines.
                if bytes.get(pos + 1).copied() == Some(b'\n') {
                    pos += 2;
                    line += 1;
                    line_start_pos = pos;
                } else if bytes.get(pos + 1).copied() == Some(b'\r')
                    && bytes.get(pos + 2).copied() == Some(b'\n')
                {
                    pos += 3;
                    line += 1;
                    line_start_pos = pos;
                } else {
                    tokens.push(GdToken {
                        kind: GdTokenKind::Other,
                        line,
                        col: pos - line_start_pos,
                    });
                    pos += 1;
                }
            }
            b'#' => {
                // Comment outside string literals: skip until newline without consuming '\n'.
                while pos < bytes.len() && bytes[pos] != b'\n' {
                    pos += 1;
                }
            }
            b'"' | b'\'' => {
                let start_line = line;
                let start_col = pos - line_start_pos;
                let (val, terminated) =
                    scan_gd_string(src, &mut pos, &mut line, &mut line_start_pos, b, false);
                if !terminated {
                    ctx.emit_parse_warning(
                        file_res_id,
                        Some(start_line),
                        "Unterminated string literal in GDScript",
                    );
                }
                tokens.push(GdToken {
                    kind: GdTokenKind::StringLit(val),
                    line: start_line,
                    col: start_col,
                });
            }
            b'r' if matches!(bytes.get(pos + 1).copied(), Some(b'"' | b'\'')) => {
                let start_line = line;
                let start_col = pos - line_start_pos;
                let quote = bytes[pos + 1];
                pos += 1; // consume 'r' prefix
                let (val, terminated) =
                    scan_gd_string(src, &mut pos, &mut line, &mut line_start_pos, quote, true);
                if !terminated {
                    ctx.emit_parse_warning(
                        file_res_id,
                        Some(start_line),
                        "Unterminated raw string literal in GDScript",
                    );
                }
                tokens.push(GdToken {
                    kind: GdTokenKind::StringLit(val),
                    line: start_line,
                    col: start_col,
                });
            }
            b'(' => {
                tokens.push(GdToken {
                    kind: GdTokenKind::LParen,
                    line,
                    col: pos - line_start_pos,
                });
                pos += 1;
            }
            b')' => {
                tokens.push(GdToken {
                    kind: GdTokenKind::RParen,
                    line,
                    col: pos - line_start_pos,
                });
                pos += 1;
            }
            b'.' => {
                tokens.push(GdToken {
                    kind: GdTokenKind::Dot,
                    line,
                    col: pos - line_start_pos,
                });
                pos += 1;
            }
            b',' => {
                tokens.push(GdToken {
                    kind: GdTokenKind::Comma,
                    line,
                    col: pos - line_start_pos,
                });
                pos += 1;
            }
            _ => {
                let Some(ch) = src[pos..].chars().next() else {
                    break;
                };
                let start_col = pos - line_start_pos;
                if is_ident_start(ch) {
                    let start = pos;
                    pos += ch.len_utf8();
                    while pos < bytes.len() {
                        let Some(next_ch) = src[pos..].chars().next() else {
                            break;
                        };
                        if is_ident_continue(next_ch) {
                            pos += next_ch.len_utf8();
                        } else {
                            break;
                        }
                    }
                    tokens.push(GdToken {
                        kind: GdTokenKind::Ident(src[start..pos].to_string()),
                        line,
                        col: start_col,
                    });
                } else {
                    tokens.push(GdToken {
                        kind: GdTokenKind::Other,
                        line,
                        col: start_col,
                    });
                    pos += ch.len_utf8();
                }
            }
        }
    }

    tokens
}

fn scan_gd_string(
    src: &str,
    pos: &mut usize,
    line: &mut usize,
    line_start_pos: &mut usize,
    quote: u8,
    raw: bool,
) -> (String, bool) {
    let bytes = src.as_bytes();
    let is_triple =
        bytes.get(*pos + 1).copied() == Some(quote) && bytes.get(*pos + 2).copied() == Some(quote);

    if is_triple {
        *pos += 3;
    } else {
        *pos += 1;
    }

    let mut out = String::new();
    while *pos < bytes.len() {
        if is_triple {
            if bytes[*pos] == quote
                && bytes.get(*pos + 1).copied() == Some(quote)
                && bytes.get(*pos + 2).copied() == Some(quote)
            {
                *pos += 3;
                return (out, true);
            }
        } else if bytes[*pos] == quote {
            *pos += 1;
            return (out, true);
        }

        let Some(ch) = src[*pos..].chars().next() else {
            break;
        };
        *pos += ch.len_utf8();

        if ch == '\\' {
            let Some(next_ch) = src[*pos..].chars().next() else {
                out.push('\\');
                break;
            };
            *pos += next_ch.len_utf8();
            if next_ch == '\n' {
                *line += 1;
                *line_start_pos = *pos;
                if raw {
                    out.push('\\');
                    out.push('\n');
                }
                continue;
            }
            if next_ch == '\r' && bytes.get(*pos).copied() == Some(b'\n') {
                *pos += 1;
                *line += 1;
                *line_start_pos = *pos;
                if raw {
                    out.push('\\');
                    out.push('\n');
                }
                continue;
            }
            if raw {
                out.push('\\');
                out.push(next_ch);
            } else {
                match next_ch {
                    '\\' => out.push('\\'),
                    '"' => out.push('"'),
                    '\'' => out.push('\''),
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    '0' => out.push('\0'),
                    other => {
                        // Preserve backslash so accidental Windows paths remain invalid.
                        out.push('\\');
                        out.push(other);
                    }
                }
            }
        } else if ch == '\n' {
            *line += 1;
            *line_start_pos = *pos;
            out.push('\n');
        } else if ch == '\r' {
            if bytes.get(*pos).copied() != Some(b'\n') {
                out.push('\r');
            }
        } else {
            out.push(ch);
        }
    }

    (out, false)
}

fn parse_gdscript(file_res_id: &str, text: &str, ctx: &mut IndexContext) {
    let tokens = lex_gdscript(text, file_res_id, ctx);

    let mut class_name: Option<String> = None;
    let mut extends_base: Option<String> = None;
    let mut signals: BTreeSet<String> = BTreeSet::new();

    // Extract top-level `class_name`, `extends`, and `signal` declarations.
    let mut i: usize = 0;
    let mut at_logical_line_start = true;
    while i < tokens.len() {
        if tokens[i].kind == GdTokenKind::Newline {
            at_logical_line_start = true;
            i += 1;
            continue;
        }

        if at_logical_line_start && tokens[i].col == 0 {
            match &tokens[i].kind {
                GdTokenKind::Ident(kw) if kw == "class_name" => {
                    if let Some(GdToken {
                        kind: GdTokenKind::Ident(name),
                        ..
                    }) = tokens.get(i + 1)
                    {
                        class_name = Some(name.clone());
                        i += 2;
                        // Support inline `class_name Foo extends Bar` on the same line.
                        if let Some(GdToken {
                            kind: GdTokenKind::Ident(ext_kw),
                            ..
                        }) = tokens.get(i)
                        {
                            if ext_kw == "extends" {
                                if let Some((base, next_i)) = parse_extends_target(&tokens, i + 1) {
                                    extends_base = Some(base);
                                    i = next_i;
                                }
                            }
                        }
                        at_logical_line_start = false;
                        continue;
                    }
                }
                GdTokenKind::Ident(kw) if kw == "extends" => {
                    if let Some((base, next_i)) = parse_extends_target(&tokens, i + 1) {
                        extends_base = Some(base);
                        i = next_i;
                        at_logical_line_start = false;
                        continue;
                    }
                }
                GdTokenKind::Ident(kw) if kw == "signal" => {
                    if let Some(GdToken {
                        kind: GdTokenKind::Ident(sig_name),
                        ..
                    }) = tokens.get(i + 1)
                    {
                        signals.insert(sig_name.clone());
                        i += 2;
                        at_logical_line_start = false;
                        continue;
                    }
                }
                _ => {}
            }
        }

        at_logical_line_start = false;
        i += 1;
    }

    let mut metadata = BTreeMap::new();
    if let Some(cn) = class_name {
        metadata.insert("class_name".to_string(), cn);
    }
    if let Some(base) = extends_base {
        metadata.insert("extends".to_string(), base);
    }
    if !signals.is_empty() {
        let joined: Vec<String> = signals.into_iter().collect();
        metadata.insert("signals".to_string(), joined.join(","));
    }

    ctx.graph.nodes.push(Node {
        id: file_res_id.to_string(),
        kind: NodeKind::Script,
        label: None,
        metadata,
    });

    // Extract static `preload("...")` and `load("...")` calls across lines and comments.
    let non_nl: Vec<&GdToken> = tokens
        .iter()
        .filter(|t| t.kind != GdTokenKind::Newline)
        .collect();

    for (idx, tok) in non_nl.iter().enumerate() {
        let edge_kind = match &tok.kind {
            GdTokenKind::Ident(name) if name == "preload" => EdgeKind::Preload,
            GdTokenKind::Ident(name) if name == "load" => EdgeKind::Load,
            _ => continue,
        };

        // Must NOT be preceded by `.` (method call) or `func` (function definition).
        if idx > 0 {
            match &non_nl[idx - 1].kind {
                GdTokenKind::Dot => continue,
                GdTokenKind::Ident(prev) if prev == "func" => continue,
                _ => {}
            }
        }

        // Must be followed by `(`, a single StringLit, and optional trailing `,` then `)`.
        let Some(tok_lparen) = non_nl.get(idx + 1) else {
            continue;
        };
        if tok_lparen.kind != GdTokenKind::LParen {
            continue;
        }
        let Some(tok_arg) = non_nl.get(idx + 2) else {
            continue;
        };
        let GdTokenKind::StringLit(raw_path) = &tok_arg.kind else {
            continue;
        };
        let closed_cleanly = match non_nl.get(idx + 3) {
            Some(t) if t.kind == GdTokenKind::RParen => true,
            Some(t) if t.kind == GdTokenKind::Comma => non_nl
                .get(idx + 4)
                .is_some_and(|next| next.kind == GdTokenKind::RParen),
            _ => false,
        };
        if !closed_cleanly {
            continue;
        }

        if let ResolvedOutcome::Valid(norm) =
            ctx.resolve_and_diagnose(raw_path, file_res_id, Some(tok_arg.line))
        {
            ctx.graph.edges.push(Edge {
                from: file_res_id.to_string(),
                to: norm,
                kind: edge_kind,
                detail: None,
            });
        }
    }
}

fn parse_extends_target(tokens: &[GdToken], start: usize) -> Option<(String, usize)> {
    let first = tokens.get(start)?;
    match &first.kind {
        GdTokenKind::StringLit(s) if !s.is_empty() => Some((s.clone(), start + 1)),
        GdTokenKind::Ident(ident) => {
            let mut base = ident.clone();
            let mut idx = start + 1;
            while idx + 1 < tokens.len() && tokens[idx].kind == GdTokenKind::Dot {
                if let GdTokenKind::Ident(part) = &tokens[idx + 1].kind {
                    base.push('.');
                    base.push_str(part);
                    idx += 2;
                } else {
                    break;
                }
            }
            Some((base, idx))
        }
        _ => None,
    }
}

// ============================================================================
// Orphaned Script Detection
// ============================================================================

fn detect_orphaned_scripts(graph: &mut ProjectGraph) {
    let referenced: HashSet<String> = graph
        .edges
        .iter()
        .filter(|e| {
            matches!(
                e.kind,
                EdgeKind::ScriptAttachment
                    | EdgeKind::AutoloadTarget
                    | EdgeKind::Preload
                    | EdgeKind::Load
                    | EdgeKind::ExtResource
            )
        })
        .map(|e| e.to.clone())
        .collect();

    let orphaned_ids: Vec<String> = graph
        .nodes
        .iter()
        .filter(|n| n.kind == NodeKind::Script && !referenced.contains(&n.id))
        .map(|n| n.id.clone())
        .collect();

    for script_id in orphaned_ids {
        graph.diagnostics.push(Diagnostic {
            severity: Severity::Warning,
            code: DiagnosticCode::OrphanedScript,
            file: script_id.clone(),
            line: None,
            message: format!(
                "Script '{script_id}' is not referenced by any scene, resource, script, or autoload"
            ),
        });
    }
}
