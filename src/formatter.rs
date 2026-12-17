use crate::graph::{Diagnostic, EdgeKind, Node, NodeKind, ProjectGraph, ProjectStats};
use anyhow::{bail, Context, Result};
use serde::Serialize;
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

/// Heuristic token and size reduction statistics comparing raw indexed project
/// files against the rendered Scenemap output.
#[derive(Debug, Clone, PartialEq)]
pub struct TokenEstimate {
    pub raw_files: usize,
    #[allow(dead_code)]
    pub raw_bytes: usize,
    #[allow(dead_code)]
    pub raw_chars: usize,
    pub raw_est_tokens: usize,
    #[allow(dead_code)]
    pub map_bytes: usize,
    #[allow(dead_code)]
    pub map_chars: usize,
    pub map_est_tokens: usize,
    pub reduction_percent: f64,
}

/// Estimates token count from Unicode scalar character count using `ceil(chars / 4)`.
pub fn estimate_tokens_from_chars(chars: usize) -> usize {
    chars.div_ceil(4)
}

/// Computes raw-vs-map size and heuristic token reduction statistics.
pub fn compute_token_estimate(stats: &ProjectStats, rendered_map: &str) -> TokenEstimate {
    let raw_files = stats.indexed_files;
    let raw_bytes = stats.raw_bytes;
    let raw_chars = stats.raw_chars;
    let map_bytes = rendered_map.len();
    let map_chars = rendered_map.chars().count();
    let raw_est_tokens = estimate_tokens_from_chars(raw_chars);
    let map_est_tokens = estimate_tokens_from_chars(map_chars);
    let reduction_percent = if raw_chars == 0 {
        0.0
    } else {
        (1.0 - (map_chars as f64 / raw_chars as f64)) * 100.0
    };

    TokenEstimate {
        raw_files,
        raw_bytes,
        raw_chars,
        raw_est_tokens,
        map_bytes,
        map_chars,
        map_est_tokens,
        reduction_percent,
    }
}

/// Formats a human-readable heuristic token reduction summary for stderr output.
pub fn format_stats_summary(est: &TokenEstimate) -> String {
    let file_word = if est.raw_files == 1 { "file" } else { "files" };
    let reduction = if est.reduction_percent.abs() < 0.05 {
        0.0
    } else {
        est.reduction_percent
    };

    format!(
        "Raw indexed files: {} {} (~{} est. tokens) -> Map: ~{} est. tokens ({:.1}% reduction)\n\
         Note: Heuristic ~chars/4 estimate; raw size counts indexed project files only \
         (project.godot, .tscn, .tres, .gd) excluding ignored directories.",
        format_with_commas(est.raw_files),
        file_word,
        format_with_commas(est.raw_est_tokens),
        format_with_commas(est.map_est_tokens),
        reduction,
    )
}

/// Renders an ultra-compact, LLM-optimized, deterministic architecture map.
pub fn format_compact(graph: &ProjectGraph) -> String {
    let mut autoloads: BTreeMap<&str, &Node> = BTreeMap::new();
    let mut scenes: BTreeMap<&str, SceneSection<'_>> = BTreeMap::new();
    let mut scripts: BTreeMap<&str, &Node> = BTreeMap::new();
    let mut resources: BTreeMap<&str, &Node> = BTreeMap::new();

    for node in &graph.nodes {
        match node.kind {
            NodeKind::Autoload => {
                autoloads.entry(node.id.as_str()).or_insert(node);
            }
            NodeKind::Scene => {
                scenes.entry(node.id.as_str()).or_default();
            }
            NodeKind::SceneNode => {
                let (scene_id, rel_path) = match node.id.split_once("::") {
                    Some((scene_id, rel_path)) => (scene_id, rel_path),
                    None => (
                        node.id.as_str(),
                        node.label.as_deref().unwrap_or(node.id.as_str()),
                    ),
                };
                let scene = scenes.entry(scene_id).or_default();
                let entry =
                    scene
                        .nodes
                        .entry(NodePathKey(rel_path))
                        .or_insert_with(|| SceneNodeEntry {
                            full_id: node.id.as_str(),
                            node_type: None,
                        });
                if entry.node_type.is_none() {
                    entry.node_type = node
                        .metadata
                        .get("node_type")
                        .map(String::as_str)
                        .filter(|s| !s.is_empty());
                }
            }
            NodeKind::Script => {
                scripts.entry(node.id.as_str()).or_insert(node);
            }
            NodeKind::Resource => {
                resources.entry(node.id.as_str()).or_insert(node);
            }
        }
    }

    let mut autoload_targets: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    let mut node_scripts: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    let mut node_instances: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    let mut script_preloads: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    let mut script_loads: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    let mut resource_exts: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();

    for edge in &graph.edges {
        match edge.kind {
            EdgeKind::AutoloadTarget => {
                autoload_targets
                    .entry(edge.from.as_str())
                    .or_default()
                    .insert(edge.to.as_str());
            }
            EdgeKind::ExtResource => {
                if let Some(scene) = scenes.get_mut(edge.from.as_str()) {
                    scene.ext_resources.insert(edge.to.as_str());
                } else if resources.contains_key(edge.from.as_str()) {
                    resource_exts
                        .entry(edge.from.as_str())
                        .or_default()
                        .insert(edge.to.as_str());
                }
            }
            EdgeKind::ScriptAttachment => {
                node_scripts
                    .entry(edge.from.as_str())
                    .or_default()
                    .insert(edge.to.as_str());
            }
            EdgeKind::Instantiates => {
                node_instances
                    .entry(edge.from.as_str())
                    .or_default()
                    .insert(edge.to.as_str());
            }
            EdgeKind::Preload => {
                script_preloads
                    .entry(edge.from.as_str())
                    .or_default()
                    .insert(edge.to.as_str());
            }
            EdgeKind::Load => {
                script_loads
                    .entry(edge.from.as_str())
                    .or_default()
                    .insert(edge.to.as_str());
            }
            EdgeKind::SignalConnection => {
                if let Some((scene_id, from_rel)) = edge.from.split_once("::") {
                    let to_rel = edge
                        .to
                        .strip_prefix(scene_id)
                        .and_then(|rest| rest.strip_prefix("::"))
                        .unwrap_or(edge.to.as_str());
                    let scene = scenes.entry(scene_id).or_default();
                    scene.signals.insert(SignalKey {
                        from_rel: NodePathKey(from_rel),
                        to_rel: NodePathKey(to_rel),
                        detail: edge.detail.as_deref().unwrap_or(""),
                    });
                }
            }
        }
    }

    let mut out = String::new();
    let _ = writeln!(
        out,
        "# scenemap v{} | engine: {} | complete: {}",
        env!("CARGO_PKG_VERSION"),
        graph.engine,
        graph.complete
    );
    let entry_display = graph.entry_point.as_deref().unwrap_or("none");
    let _ = writeln!(out, "entry: {entry_display}");

    if !autoloads.is_empty() {
        out.push_str("\n## Autoloads\n");
        for (id, node) in &autoloads {
            let display_name = node
                .metadata
                .get("autoload_name")
                .map(String::as_str)
                .filter(|s| !s.is_empty())
                .or_else(|| node.label.as_deref().filter(|s| !s.is_empty()))
                .unwrap_or_else(|| id.strip_prefix("autoload::").unwrap_or(id));
            let status = match node.metadata.get("enabled").map(String::as_str) {
                Some("false") => "disabled",
                _ => "enabled",
            };
            let _ = write!(out, "- {display_name} [{status}]");
            if let Some(targets) = autoload_targets.get(id).filter(|s| !s.is_empty()) {
                let joined = join_set(targets);
                let _ = write!(out, " -> {joined}");
            }
            out.push('\n');
        }
    }

    if !scenes.is_empty() {
        out.push_str("\n## Scenes\n");
        for (scene_id, scene) in &scenes {
            let _ = writeln!(out, "- {scene_id}");
            if !scene.ext_resources.is_empty() {
                let joined = join_set(&scene.ext_resources);
                let _ = writeln!(out, "  ext: {joined}");
            }
            if !scene.nodes.is_empty() {
                out.push_str("  nodes:\n");
                for (rel_path, entry) in &scene.nodes {
                    let _ = write!(out, "    {}", rel_path.0);
                    if let Some(node_type) = entry.node_type {
                        let _ = write!(out, " [{node_type}]");
                    }
                    if let Some(attached_scripts) =
                        node_scripts.get(entry.full_id).filter(|s| !s.is_empty())
                    {
                        let joined = join_set(attached_scripts);
                        let _ = write!(out, " script={joined}");
                    }
                    if let Some(instances) =
                        node_instances.get(entry.full_id).filter(|s| !s.is_empty())
                    {
                        let joined = join_set(instances);
                        let _ = write!(out, " inst={joined}");
                    }
                    out.push('\n');
                }
            }
            if !scene.signals.is_empty() {
                out.push_str("  signals:\n");
                for sig in &scene.signals {
                    match parse_signal_detail(sig.detail) {
                        Some((signal_name, method_name)) => {
                            let _ = writeln!(
                                out,
                                "    {} --[{signal_name} -> {method_name}]--> {}",
                                sig.from_rel.0, sig.to_rel.0
                            );
                        }
                        None => {
                            let label = if sig.detail.is_empty() {
                                "signal"
                            } else {
                                sig.detail
                            };
                            let _ = writeln!(
                                out,
                                "    {} --[{label}]--> {}",
                                sig.from_rel.0, sig.to_rel.0
                            );
                        }
                    }
                }
            }
        }
    }

    if !scripts.is_empty() {
        out.push_str("\n## Scripts\n");
        for (script_id, node) in &scripts {
            let _ = write!(out, "- {script_id}");
            let class_name = node
                .metadata
                .get("class_name")
                .map(String::as_str)
                .filter(|s| !s.is_empty());
            let extends = node
                .metadata
                .get("extends")
                .map(String::as_str)
                .filter(|s| !s.is_empty());
            match (class_name, extends) {
                (Some(cn), Some(base)) => {
                    let _ = write!(out, " (class {cn} : {base})");
                }
                (Some(cn), None) => {
                    let _ = write!(out, " (class {cn})");
                }
                (None, Some(base)) => {
                    let _ = write!(out, " (extends {base})");
                }
                (None, None) => {}
            }

            if let Some(raw_signals) = node.metadata.get("signals") {
                let sigs: BTreeSet<&str> = raw_signals
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .collect();
                if !sigs.is_empty() {
                    let joined = join_set(&sigs);
                    let _ = write!(out, " signals=[{joined}]");
                }
            }

            if let Some(preloads) = script_preloads.get(script_id).filter(|s| !s.is_empty()) {
                let joined = join_set(preloads);
                let _ = write!(out, " preload=[{joined}]");
            }

            if let Some(loads) = script_loads.get(script_id).filter(|s| !s.is_empty()) {
                let joined = join_set(loads);
                let _ = write!(out, " load=[{joined}]");
            }

            out.push('\n');
        }
    }

    if !resources.is_empty() {
        out.push_str("\n## Resources\n");
        for res_id in resources.keys() {
            let _ = write!(out, "- {res_id}");
            if let Some(exts) = resource_exts.get(res_id).filter(|s| !s.is_empty()) {
                let joined = join_set(exts);
                let _ = write!(out, " ext=[{joined}]");
            }
            out.push('\n');
        }
    }

    if !graph.diagnostics.is_empty() {
        let _ = writeln!(
            out,
            "\n## Diagnostics (errors: {}, warnings: {})",
            graph.error_count(),
            graph.warning_count()
        );
        for diag in sorted_diagnostics(graph) {
            out.push_str("- ");
            format_diagnostic_line(&mut out, diag);
            out.push('\n');
        }
    }

    out
}

/// Renders the full [`ProjectGraph`] as deterministic pretty-printed JSON.
pub fn format_json(graph: &ProjectGraph) -> Result<String> {
    serde_json::to_string_pretty(graph).context("Failed to serialize project graph as JSON")
}

/// Renders project diagnostics in deterministic human-readable text format.
pub fn format_diagnostics_text(graph: &ProjectGraph) -> String {
    if graph.diagnostics.is_empty() {
        return format!(
            "OK: 0 errors, 0 warnings (engine: {}, complete: {})\n",
            graph.engine, graph.complete
        );
    }

    let mut out = String::new();
    for diag in sorted_diagnostics(graph) {
        format_diagnostic_line(&mut out, diag);
        out.push('\n');
    }
    let _ = writeln!(
        out,
        "Summary: {} error(s), {} warning(s), complete={}",
        graph.error_count(),
        graph.warning_count(),
        graph.complete
    );
    out
}

/// Renders project diagnostics as a deterministic pretty-printed JSON report.
pub fn format_diagnostics_json(graph: &ProjectGraph) -> Result<String> {
    let report = DiagnosticsReport {
        engine: &graph.engine,
        complete: graph.complete,
        errors: graph.error_count(),
        warnings: graph.warning_count(),
        diagnostics: sorted_diagnostics(graph),
    };

    serde_json::to_string_pretty(&report).context("Failed to serialize diagnostics report as JSON")
}

/// Normalizes a user- or AI-provided inspect target into canonical Scenemap ID form.
///
/// - Trims surrounding whitespace.
/// - Preserves `autoload::...` targets as-is.
/// - Strips redundant leading `./` or `/` after `res://` (or when `res://` is omitted) and
///   prefixes `res://`.
pub fn normalize_inspect_target(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.starts_with("autoload::") {
        return trimmed.to_string();
    }
    let without_scheme = trimmed.strip_prefix("res://").unwrap_or(trimmed);
    let mut rest = without_scheme;
    loop {
        if let Some(stripped) = rest.strip_prefix("./") {
            rest = stripped;
        } else if let Some(stripped) = rest.strip_prefix('/') {
            rest = stripped;
        } else {
            break;
        }
    }
    format!("res://{rest}")
}

/// Renders a deterministic, compact inspect report for a single target node in `graph`.
pub fn format_inspect(graph: &ProjectGraph, raw_target: &str) -> Result<String> {
    let trimmed = raw_target.trim();
    if trimmed.is_empty() {
        bail!(
            "Inspect target cannot be empty. Provide a project path (e.g., 'res://scripts/player.gd' or 'scripts/player.gd') or autoload (e.g., 'autoload::GameManager')."
        );
    }
    if trimmed.chars().any(|c| c == '\0' || c.is_control()) {
        bail!("Invalid inspect target '{trimmed}': control characters are not allowed.");
    }
    if trimmed.contains('\\') {
        bail!(
            "Invalid inspect target '{trimmed}': backslashes ('\\') are not allowed; use forward slashes ('/')."
        );
    }

    let normalized = normalize_inspect_target(trimmed);

    if let Some(autoload_name) = normalized.strip_prefix("autoload::") {
        if autoload_name.is_empty() {
            bail!("Invalid inspect target '{trimmed}': autoload name cannot be empty.");
        }
    } else {
        let path_body = normalized.strip_prefix("res://").unwrap_or(&normalized);
        if path_body.is_empty() {
            bail!("Invalid inspect target '{trimmed}': resource path cannot be empty.");
        }
        let has_parent_segment = path_body
            .split("::")
            .any(|part| part.split('/').any(|seg| seg == ".."));
        if has_parent_segment {
            bail!(
                "Invalid inspect target '{trimmed}': parent directory traversal ('..') is not allowed."
            );
        }
    }

    let allow_scene_node = trimmed.contains("::") && !trimmed.starts_with("autoload::");
    let mut resolved = find_inspect_node(graph, &normalized, allow_scene_node);

    if resolved.is_none()
        && !trimmed.contains('/')
        && !trimmed.starts_with("res://")
        && !trimmed.starts_with("autoload::")
        && !trimmed.contains("::")
    {
        let autoload_id = format!("autoload::{trimmed}");
        resolved = find_inspect_node(graph, &autoload_id, false);
    }

    let target_node = match resolved {
        Some(node) => node,
        None => {
            let suggestions = suggest_inspect_targets(graph, trimmed, allow_scene_node);
            if suggestions.is_empty() {
                bail!(
                    "Target '{trimmed}' (normalized: '{normalized}') not found in project graph."
                );
            }
            bail!(
                "Target '{trimmed}' (normalized: '{normalized}') not found in project graph. Did you mean: {}",
                suggestions.join(", ")
            );
        }
    };

    let target_id = target_node.id.as_str();
    let mut out = String::new();
    let _ = writeln!(
        out,
        "# scenemap inspect | target: {} | kind: {} | engine: {} | complete: {}",
        target_id, target_node.kind, graph.engine, graph.complete
    );

    if let Some(label) = target_node.label.as_deref().filter(|s| !s.is_empty()) {
        let _ = writeln!(out, "label: {label}");
    }
    if !target_node.metadata.is_empty() {
        out.push_str("meta: ");
        for (idx, (k, v)) in target_node.metadata.iter().enumerate() {
            if idx > 0 {
                out.push_str(", ");
            }
            let _ = write!(out, "{k}={v}");
        }
        out.push('\n');
    }

    if target_node.kind == NodeKind::Scene {
        let mut scene_nodes: BTreeMap<NodePathKey<'_>, SceneNodeEntry<'_>> = BTreeMap::new();
        for node in &graph.nodes {
            if node.kind == NodeKind::SceneNode {
                if let Some(rel_path) = strip_scene_prefix(&node.id, target_id) {
                    let entry = scene_nodes.entry(NodePathKey(rel_path)).or_insert_with(|| {
                        SceneNodeEntry {
                            full_id: node.id.as_str(),
                            node_type: None,
                        }
                    });
                    if entry.node_type.is_none() {
                        entry.node_type = node
                            .metadata
                            .get("node_type")
                            .map(String::as_str)
                            .filter(|s| !s.is_empty());
                    }
                }
            }
        }

        let mut node_scripts: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
        let mut node_instances: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
        let mut scene_signals: BTreeSet<SignalKey<'_>> = BTreeSet::new();

        for edge in &graph.edges {
            match edge.kind {
                EdgeKind::ScriptAttachment => {
                    if strip_scene_prefix(&edge.from, target_id).is_some() {
                        node_scripts
                            .entry(edge.from.as_str())
                            .or_default()
                            .insert(edge.to.as_str());
                    }
                }
                EdgeKind::Instantiates => {
                    if strip_scene_prefix(&edge.from, target_id).is_some() {
                        node_instances
                            .entry(edge.from.as_str())
                            .or_default()
                            .insert(edge.to.as_str());
                    }
                }
                EdgeKind::SignalConnection => {
                    if let Some(from_rel) = strip_scene_prefix(&edge.from, target_id) {
                        let to_rel =
                            strip_scene_prefix(&edge.to, target_id).unwrap_or(edge.to.as_str());
                        scene_signals.insert(SignalKey {
                            from_rel: NodePathKey(from_rel),
                            to_rel: NodePathKey(to_rel),
                            detail: edge.detail.as_deref().unwrap_or(""),
                        });
                    }
                }
                _ => {}
            }
        }

        if !scene_nodes.is_empty() {
            out.push_str("\n## Scene Nodes\n");
            for (rel_path, entry) in &scene_nodes {
                let _ = write!(out, "- {}", rel_path.0);
                if let Some(node_type) = entry.node_type {
                    let _ = write!(out, " [{node_type}]");
                }
                if let Some(attached_scripts) =
                    node_scripts.get(entry.full_id).filter(|s| !s.is_empty())
                {
                    let joined = join_set(attached_scripts);
                    let _ = write!(out, " script={joined}");
                }
                if let Some(instances) = node_instances.get(entry.full_id).filter(|s| !s.is_empty())
                {
                    let joined = join_set(instances);
                    let _ = write!(out, " inst={joined}");
                }
                out.push('\n');
            }
        }

        if !scene_signals.is_empty() {
            out.push_str("\n## Scene Signals\n");
            for sig in &scene_signals {
                match parse_signal_detail(sig.detail) {
                    Some((signal_name, method_name)) => {
                        let _ = writeln!(
                            out,
                            "- {} --[{signal_name} -> {method_name}]--> {}",
                            sig.from_rel.0, sig.to_rel.0
                        );
                    }
                    None => {
                        let label = if sig.detail.is_empty() {
                            "signal"
                        } else {
                            sig.detail
                        };
                        let _ =
                            writeln!(out, "- {} --[{label}]--> {}", sig.from_rel.0, sig.to_rel.0);
                    }
                }
            }
        }
    }

    let mut outgoing: BTreeSet<(EdgeKind, &str, &str, &str)> = BTreeSet::new();
    let mut incoming: BTreeSet<(EdgeKind, &str, &str)> = BTreeSet::new();

    for edge in &graph.edges {
        let detail = edge.detail.as_deref().unwrap_or("");
        let is_scene_child_edge = target_node.kind == NodeKind::Scene
            && matches!(
                edge.kind,
                EdgeKind::ScriptAttachment | EdgeKind::Instantiates
            )
            && strip_scene_prefix(&edge.from, target_id).is_some();
        if edge.from == target_id || is_scene_child_edge {
            outgoing.insert((edge.kind, edge.from.as_str(), edge.to.as_str(), detail));
        }

        if edge.to == target_id {
            incoming.insert((edge.kind, edge.from.as_str(), detail));
        }
    }

    if !outgoing.is_empty() {
        out.push_str("\n## Outgoing\n");
        for (kind, from, to, detail) in &outgoing {
            if *from == target_id {
                let _ = write!(out, "- [{kind}] -> {to}");
            } else {
                let rel_from = strip_scene_prefix(from, target_id).unwrap_or(from);
                let _ = write!(out, "- [{kind}] {rel_from} -> {to}");
            }
            if !detail.is_empty() {
                let _ = write!(out, " ({detail})");
            }
            out.push('\n');
        }
    }

    if !incoming.is_empty() {
        out.push_str("\n## Incoming (Reverse Dependencies)\n");
        for (kind, from, detail) in &incoming {
            let _ = write!(out, "- [{kind}] {from}");
            if !detail.is_empty() {
                let _ = write!(out, " ({detail})");
            }
            out.push('\n');
        }
    }

    let matching_diags: Vec<&Diagnostic> = sorted_diagnostics(graph)
        .into_iter()
        .filter(|d| d.file == target_id || d.message.contains(target_id))
        .collect();
    if !matching_diags.is_empty() {
        out.push_str("\n## Diagnostics\n");
        for diag in matching_diags {
            out.push_str("- ");
            format_diagnostic_line(&mut out, diag);
            out.push('\n');
        }
    }

    Ok(out)
}

fn find_inspect_node<'a>(
    graph: &'a ProjectGraph,
    candidate_id: &str,
    allow_scene_node: bool,
) -> Option<&'a Node> {
    if let Some(node) = graph
        .nodes
        .iter()
        .find(|n| n.id == candidate_id && n.kind != NodeKind::SceneNode)
    {
        return Some(node);
    }
    if allow_scene_node {
        return graph
            .nodes
            .iter()
            .find(|n| n.id == candidate_id && n.kind == NodeKind::SceneNode);
    }
    None
}

fn strip_scene_prefix<'a>(full_id: &'a str, scene_id: &str) -> Option<&'a str> {
    full_id
        .strip_prefix(scene_id)
        .and_then(|rest| rest.strip_prefix("::"))
}

fn suggest_inspect_targets(
    graph: &ProjectGraph,
    raw_trimmed: &str,
    include_scene_nodes: bool,
) -> Vec<String> {
    let query_clean = raw_trimmed
        .strip_prefix("res://")
        .or_else(|| raw_trimmed.strip_prefix("autoload::"))
        .unwrap_or(raw_trimmed)
        .trim_start_matches("./")
        .trim_start_matches('/');
    let query_lower = query_clean.to_ascii_lowercase();
    let query_base = query_lower
        .rsplit('/')
        .next()
        .unwrap_or(query_lower.as_str());

    let mut ranked: BTreeMap<(u8, &str), ()> = BTreeMap::new();
    for node in &graph.nodes {
        if !include_scene_nodes && node.kind == NodeKind::SceneNode {
            continue;
        }
        let id = node.id.as_str();
        let id_lower = id.to_ascii_lowercase();
        let id_clean = id_lower
            .strip_prefix("res://")
            .or_else(|| id_lower.strip_prefix("autoload::"))
            .unwrap_or(id_lower.as_str());
        let id_base = id_clean.rsplit('/').next().unwrap_or(id_clean);

        let priority = if id_clean == query_lower || id_base == query_base {
            Some(0)
        } else if !query_base.is_empty()
            && (id_base.contains(query_base) || query_base.contains(id_base))
        {
            Some(1)
        } else if !query_lower.is_empty() && id_lower.contains(&query_lower) {
            Some(2)
        } else {
            None
        };

        if let Some(p) = priority {
            ranked.insert((p, id), ());
        }
    }

    let mut seen: BTreeSet<&str> = BTreeSet::new();
    let mut suggestions: Vec<String> = Vec::new();
    for ((_, id), ()) in ranked {
        if seen.insert(id) {
            suggestions.push(id.to_string());
            if suggestions.len() >= 5 {
                break;
            }
        }
    }
    suggestions
}

#[derive(Serialize)]
struct DiagnosticsReport<'a> {
    engine: &'a str,
    complete: bool,
    errors: usize,
    warnings: usize,
    diagnostics: Vec<&'a Diagnostic>,
}

#[derive(Default)]
struct SceneSection<'a> {
    ext_resources: BTreeSet<&'a str>,
    nodes: BTreeMap<NodePathKey<'a>, SceneNodeEntry<'a>>,
    signals: BTreeSet<SignalKey<'a>>,
}

struct SceneNodeEntry<'a> {
    full_id: &'a str,
    node_type: Option<&'a str>,
}

/// Wrapper for scene-relative node paths that sorts parents ahead of their
/// subtrees using slash-separated path segments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct NodePathKey<'a>(&'a str);

impl Ord for NodePathKey<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0
            .split('/')
            .cmp(other.0.split('/'))
            .then_with(|| self.0.cmp(other.0))
    }
}

impl PartialOrd for NodePathKey<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct SignalKey<'a> {
    from_rel: NodePathKey<'a>,
    to_rel: NodePathKey<'a>,
    detail: &'a str,
}

fn parse_signal_detail(detail: &str) -> Option<(&str, &str)> {
    let rest = detail.strip_prefix("signal=")?;
    let (signal_name, method_name) = rest.split_once(";method=")?;
    if signal_name.is_empty() && method_name.is_empty() {
        return None;
    }
    Some((signal_name, method_name))
}

fn sorted_diagnostics(graph: &ProjectGraph) -> Vec<&Diagnostic> {
    let mut diags: Vec<&Diagnostic> = graph.diagnostics.iter().collect();
    diags.sort_by(|a, b| {
        (&a.file, a.line, a.severity, a.code, &a.message)
            .cmp(&(&b.file, b.line, b.severity, b.code, &b.message))
    });
    diags
}

fn format_diagnostic_line(out: &mut String, diag: &Diagnostic) {
    match diag.line {
        Some(line) => {
            let _ = write!(
                out,
                "[{} {}] {}:{}: {}",
                diag.severity, diag.code, diag.file, line, diag.message
            );
        }
        None => {
            let _ = write!(
                out,
                "[{} {}] {}: {}",
                diag.severity, diag.code, diag.file, diag.message
            );
        }
    }
}

fn join_set(items: &BTreeSet<&str>) -> String {
    let mut out = String::new();
    for (idx, item) in items.iter().enumerate() {
        if idx > 0 {
            out.push_str(", ");
        }
        out.push_str(item);
    }
    out
}

fn format_with_commas(value: usize) -> String {
    let digits = value.to_string();
    let len = digits.len();
    let mut out = String::with_capacity(len + len / 3);
    for (idx, ch) in digits.chars().enumerate() {
        if idx > 0 && (len - idx) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}
