use crate::adapter::{AdapterRegistry, EngineAdapter};
use crate::adapters::default_registry;
use crate::adapters::godot::{GodotAdapter, MAX_FILE_BYTES};
use crate::formatter::{
    compute_token_estimate, estimate_tokens_from_chars, format_compact, format_diagnostics_json,
    format_diagnostics_text, format_inspect, format_json, format_stats_summary,
    normalize_inspect_target,
};
use crate::graph::{
    Diagnostic, DiagnosticCode, EdgeKind, Node, NodeKind, ProjectGraph, ProjectStats, Severity,
};
use crate::mcp::serve_stdio;
use crate::{run_cli, Cli};
use anyhow::Result;
use clap::Parser;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
    dir_name: String,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let dir_name = format!("scenemap_test_{}_{}_{}", std::process::id(), id, label);
        let path = std::env::temp_dir().join(&dir_name);
        fs::create_dir_all(&path).expect("create temp test directory");
        Self { path, dir_name }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn dir_name(&self) -> &str {
        &self.dir_name
    }

    fn join(&self, rel: impl AsRef<Path>) -> PathBuf {
        self.path.join(rel)
    }

    fn mkdir(&self, rel: impl AsRef<Path>) -> PathBuf {
        let full = self.join(rel);
        fs::create_dir_all(&full).expect("create test subdirectory");
        full
    }

    fn write_file(&self, rel: impl AsRef<Path>, content: &str) -> PathBuf {
        self.write_bytes(rel, content.as_bytes())
    }

    fn write_bytes(&self, rel: impl AsRef<Path>, bytes: &[u8]) -> PathBuf {
        let full = self.join(rel);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).expect("create parent directories for test file");
        }
        fs::write(&full, bytes).expect("write test file");
        full
    }

    #[cfg(unix)]
    fn symlink(&self, target: impl AsRef<Path>, link_rel: impl AsRef<Path>) -> PathBuf {
        let link_path = self.join(link_rel);
        if let Some(parent) = link_path.parent() {
            fs::create_dir_all(parent).expect("create parent directories for symlink");
        }
        std::os::unix::fs::symlink(target.as_ref(), &link_path).expect("create test symlink");
        link_path
    }

    fn write_project_godot(&self, body: &str) -> PathBuf {
        self.write_file("project.godot", body)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        #[cfg(unix)]
        restore_permissions_recursive(&self.path);
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[cfg(unix)]
fn restore_permissions_recursive(path: &Path) {
    use std::os::unix::fs::PermissionsExt;

    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(_) => return,
    };

    // Never chmod symlinks or follow them outside the temporary test root.
    if meta.file_type().is_symlink() {
        return;
    }

    if meta.is_dir() {
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
        if let Ok(entries) = fs::read_dir(path) {
            for entry in entries.flatten() {
                restore_permissions_recursive(&entry.path());
            }
        }
    } else if meta.is_file() {
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
}

fn index_godot(root: &Path) -> ProjectGraph {
    default_registry().index(root).expect("index Godot project")
}

fn find_node<'a>(graph: &'a ProjectGraph, id: &str, kind: NodeKind) -> Option<&'a Node> {
    graph.nodes.iter().find(|n| n.id == id && n.kind == kind)
}

fn has_edge(
    graph: &ProjectGraph,
    from: &str,
    to: &str,
    kind: EdgeKind,
    detail: Option<&str>,
) -> bool {
    graph
        .edges
        .iter()
        .any(|e| e.from == from && e.to == to && e.kind == kind && e.detail.as_deref() == detail)
}

fn diagnostics_by_code(graph: &ProjectGraph, code: DiagnosticCode) -> Vec<&Diagnostic> {
    graph
        .diagnostics
        .iter()
        .filter(|d| d.code == code)
        .collect()
}

fn assert_no_host_path_leak(output: &str, dir: &TempDir) {
    let raw_str = dir.path().to_string_lossy();
    assert!(
        !output.contains(raw_str.as_ref()),
        "Output leaked raw temp path '{raw_str}':\n{output}"
    );
    assert!(
        !output.contains(dir.dir_name()),
        "Output leaked temp directory name '{}':\n{output}",
        dir.dir_name()
    );
    if let Ok(canon) = fs::canonicalize(dir.path()) {
        let canon_str = canon.to_string_lossy();
        assert!(
            !output.contains(canon_str.as_ref()),
            "Output leaked canonical temp path '{canon_str}':\n{output}"
        );
    }
}

fn run_cli_os<I, T>(args: I) -> Result<(i32, String, String)>
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    let cli = Cli::try_parse_from(args)?;
    let mut stdout_buf: Vec<u8> = Vec::new();
    let mut stderr_buf: Vec<u8> = Vec::new();
    let code = run_cli(cli, &mut stdout_buf, &mut stderr_buf)?;
    let stdout = String::from_utf8(stdout_buf).expect("CLI stdout is valid UTF-8");
    let stderr = String::from_utf8(stderr_buf).expect("CLI stderr is valid UTF-8");
    Ok((code, stdout, stderr))
}

#[test]
fn test_01_project_godot_autoloads_and_main_scene() {
    let dir = TempDir::new("autoloads");
    dir.write_project_godot(
        r#"config_version=5

[application]
config/name="Demo"
run/main_scene="res://scenes/main.tscn"

[autoload]
GameManager="*res://scripts/game_manager.gd"
DebugOverlay="res://scripts/debug_overlay.gd"
"Audio Bus"="*res://scripts/audio_bus.gd"
"#,
    );
    dir.write_file(
        "scenes/main.tscn",
        "[gd_scene format=3]\n[node name=\"Main\" type=\"Node\"]\n",
    );
    dir.write_file("scripts/game_manager.gd", "extends Node\n");
    dir.write_file("scripts/debug_overlay.gd", "extends CanvasLayer\n");
    dir.write_file("scripts/audio_bus.gd", "extends Node\n");

    let graph = index_godot(dir.path());
    assert!(graph.complete);
    assert!(
        graph.diagnostics.is_empty(),
        "unexpected diagnostics: {:?}",
        graph.diagnostics
    );
    assert_eq!(graph.entry_point.as_deref(), Some("res://scenes/main.tscn"));

    let gm = find_node(&graph, "autoload::GameManager", NodeKind::Autoload)
        .expect("GameManager autoload node");
    assert_eq!(gm.label.as_deref(), Some("GameManager"));
    assert_eq!(
        gm.metadata.get("autoload_name").map(String::as_str),
        Some("GameManager")
    );
    assert_eq!(gm.metadata.get("enabled").map(String::as_str), Some("true"));

    let dbg = find_node(&graph, "autoload::DebugOverlay", NodeKind::Autoload)
        .expect("DebugOverlay autoload node");
    assert_eq!(dbg.label.as_deref(), Some("DebugOverlay"));
    assert_eq!(
        dbg.metadata.get("autoload_name").map(String::as_str),
        Some("DebugOverlay")
    );
    assert_eq!(
        dbg.metadata.get("enabled").map(String::as_str),
        Some("false")
    );

    let audio = find_node(&graph, "autoload::Audio Bus", NodeKind::Autoload)
        .expect("quoted Audio Bus autoload node");
    assert_eq!(audio.label.as_deref(), Some("Audio Bus"));
    assert_eq!(
        audio.metadata.get("autoload_name").map(String::as_str),
        Some("Audio Bus")
    );
    assert_eq!(
        audio.metadata.get("enabled").map(String::as_str),
        Some("true")
    );

    assert!(has_edge(
        &graph,
        "autoload::GameManager",
        "res://scripts/game_manager.gd",
        EdgeKind::AutoloadTarget,
        None,
    ));
    assert!(has_edge(
        &graph,
        "autoload::DebugOverlay",
        "res://scripts/debug_overlay.gd",
        EdgeKind::AutoloadTarget,
        None,
    ));
    assert!(has_edge(
        &graph,
        "autoload::Audio Bus",
        "res://scripts/audio_bus.gd",
        EdgeKind::AutoloadTarget,
        None,
    ));

    let compact = format_compact(&graph);
    assert!(compact.contains("entry: res://scenes/main.tscn"));
    assert!(compact.contains("- GameManager [enabled] -> res://scripts/game_manager.gd"));
    assert!(compact.contains("- DebugOverlay [disabled] -> res://scripts/debug_overlay.gd"));
    assert!(compact.contains("- Audio Bus [enabled] -> res://scripts/audio_bus.gd"));
}

#[test]
fn test_02_tscn_ext_resources_instances_and_script_attachments() {
    let dir = TempDir::new("tscn_edges");
    dir.write_project_godot("config_version=5\n");
    dir.write_file(
        "scenes/hero.tscn",
        "[gd_scene format=3]\n[node name=\"HeroRoot\" type=\"CharacterBody2D\"]\n",
    );
    dir.write_file("scripts/level.gd", "extends Node2D\n");
    dir.write_file("scripts/hero_override.gd", "extends CharacterBody2D\n");
    dir.write_file(
        "data/theme.tres",
        "[gd_resource type=\"Theme\" format=3]\n[resource]\n",
    );
    dir.write_file(
        "scenes/level.tscn",
        r#"[gd_scene load_steps=5 format=3]

[ext_resource type="PackedScene" path="res://scenes/hero.tscn" id="1_hero"]
[ext_resource type="Script" path="res://scripts/level.gd" id="2_level"]
[ext_resource type="Script" path="res://scripts/hero_override.gd" id="3_override"]
[ext_resource type="Theme" path="res://data/theme.tres" id="4_theme"]

[node name="Level" type="Node2D"]
script = ExtResource("2_level")

[node name="Hero" parent="." instance=ExtResource("1_hero")]
script = ExtResource("3_override")
theme = ExtResource("4_theme")
"#,
    );

    let graph = index_godot(dir.path());
    assert!(graph.complete);
    assert!(
        graph.diagnostics.is_empty(),
        "unexpected diagnostics: {:?}",
        graph.diagnostics
    );

    // File-level ExtResource edges belong to the scene node.
    for target in [
        "res://scenes/hero.tscn",
        "res://scripts/level.gd",
        "res://scripts/hero_override.gd",
        "res://data/theme.tres",
    ] {
        assert!(has_edge(
            &graph,
            "res://scenes/level.tscn",
            target,
            EdgeKind::ExtResource,
            None,
        ));
    }

    // Instantiates belongs strictly to the SceneNode instantiating a PackedScene.
    assert!(has_edge(
        &graph,
        "res://scenes/level.tscn::Level/Hero",
        "res://scenes/hero.tscn",
        EdgeKind::Instantiates,
        None,
    ));
    assert!(!has_edge(
        &graph,
        "res://scenes/level.tscn::Level/Hero",
        "res://scenes/hero.tscn",
        EdgeKind::ScriptAttachment,
        None,
    ));

    // ScriptAttachment belongs strictly to nodes with `script = ExtResource(...)`.
    assert!(has_edge(
        &graph,
        "res://scenes/level.tscn::Level",
        "res://scripts/level.gd",
        EdgeKind::ScriptAttachment,
        None,
    ));
    assert!(has_edge(
        &graph,
        "res://scenes/level.tscn::Level/Hero",
        "res://scripts/hero_override.gd",
        EdgeKind::ScriptAttachment,
        None,
    ));
    assert!(!has_edge(
        &graph,
        "res://scenes/level.tscn::Level/Hero",
        "res://data/theme.tres",
        EdgeKind::ScriptAttachment,
        None,
    ));
}

#[test]
fn test_03_deep_scene_hierarchy_and_spaced_node_names() {
    let dir = TempDir::new("deep_hierarchy");
    dir.write_project_godot("config_version=5\n");
    dir.write_file(
        "scenes/player.tscn",
        r#"[gd_scene format=3]

[node name="Player" type="CharacterBody2D"]

[node name="Body" type="Node2D" parent="."]

[node name="Visuals" type="Node2D" parent="Body"]

[node name="Hit Box" type="Area2D" parent="Body/Visuals"]

[node name="Collision Shape 2D" type="CollisionShape2D" parent="Body/Visuals/Hit Box"]
"#,
    );

    let graph = index_godot(dir.path());
    assert!(graph.complete);
    assert!(graph.diagnostics.is_empty());

    let root = find_node(
        &graph,
        "res://scenes/player.tscn::Player",
        NodeKind::SceneNode,
    )
    .expect("root node");
    assert_eq!(root.label.as_deref(), Some("Player"));
    assert_eq!(
        root.metadata.get("node_type").map(String::as_str),
        Some("CharacterBody2D")
    );
    assert!(!root.metadata.contains_key("parent"));

    let body = find_node(
        &graph,
        "res://scenes/player.tscn::Player/Body",
        NodeKind::SceneNode,
    )
    .expect("Body node");
    assert_eq!(body.metadata.get("parent").map(String::as_str), Some("."));

    let visuals = find_node(
        &graph,
        "res://scenes/player.tscn::Player/Body/Visuals",
        NodeKind::SceneNode,
    )
    .expect("Visuals node");
    assert_eq!(
        visuals.metadata.get("parent").map(String::as_str),
        Some("Body")
    );

    let hitbox = find_node(
        &graph,
        "res://scenes/player.tscn::Player/Body/Visuals/Hit Box",
        NodeKind::SceneNode,
    )
    .expect("Hit Box node with space");
    assert_eq!(hitbox.label.as_deref(), Some("Hit Box"));
    assert_eq!(
        hitbox.metadata.get("parent").map(String::as_str),
        Some("Body/Visuals")
    );

    let shape = find_node(
        &graph,
        "res://scenes/player.tscn::Player/Body/Visuals/Hit Box/Collision Shape 2D",
        NodeKind::SceneNode,
    )
    .expect("deepest child under spaced parent");
    assert_eq!(shape.label.as_deref(), Some("Collision Shape 2D"));
    assert_eq!(
        shape.metadata.get("parent").map(String::as_str),
        Some("Body/Visuals/Hit Box")
    );
}

#[test]
fn test_04_signal_connections_relative_paths() {
    let dir = TempDir::new("signals");
    dir.write_project_godot("config_version=5\n");
    dir.write_file(
        "scenes/player.tscn",
        r#"[gd_scene format=3]

[node name="Player" type="CharacterBody2D"]

[node name="Body" type="Node2D" parent="."]

[node name="Visuals" type="Node2D" parent="Body"]

[node name="Hitbox" type="Area2D" parent="Body/Visuals"]

[node name="Sfx" type="AudioStreamPlayer" parent="."]

[connection signal="area_entered" from="Body/Visuals/Hitbox" to="." method="_on_hitbox_area_entered"]
[connection signal="died" from="." to="Sfx" method="play_death_sound"]
"#,
    );

    let graph = index_godot(dir.path());
    assert!(graph.complete);
    assert!(graph.diagnostics.is_empty());

    assert!(has_edge(
        &graph,
        "res://scenes/player.tscn::Player/Body/Visuals/Hitbox",
        "res://scenes/player.tscn::Player",
        EdgeKind::SignalConnection,
        Some("signal=area_entered;method=_on_hitbox_area_entered"),
    ));
    assert!(has_edge(
        &graph,
        "res://scenes/player.tscn::Player",
        "res://scenes/player.tscn::Player/Sfx",
        EdgeKind::SignalConnection,
        Some("signal=died;method=play_death_sound"),
    ));

    let compact = format_compact(&graph);
    assert!(
        compact.contains(
            "Player/Body/Visuals/Hitbox --[area_entered -> _on_hitbox_area_entered]--> Player"
        ),
        "unexpected compact output:\n{compact}"
    );
}

#[test]
fn test_05_invalid_relative_paths_in_tscn() {
    let dir = TempDir::new("invalid_rel_paths");
    dir.write_project_godot("config_version=5\n");
    dir.write_file("scripts/helper.gd", "extends Node\n");
    dir.write_file(
        "scenes/broken_tree.tscn",
        concat!(
            "[gd_scene load_steps=2 format=3]\n",
            "[ext_resource type=\"Script\" path=\"res://scripts/helper.gd\" id=\"1_help\"]\n",
            "[node name=\"Root\" type=\"Node2D\"]\n",
            "[node name=\"Body\" type=\"Node2D\" parent=\".\"]\n",
            "[node name=\"Ghost\" type=\"Node\" parent=\"NoSuchParent\"]\n",
            "script = ExtResource(\"1_help\")\n",
            "[node name=\"Escape\" type=\"Node\" parent=\"../Bad\"]\n",
            "[node name=\"DoubleSlash\" type=\"Node\" parent=\"Body//Visuals\"]\n",
            "[node name=\"AbsParent\" type=\"Node\" parent=\"/Root\"]\n",
            "[connection signal=\"hit\" from=\"MissingNode\" to=\".\" method=\"_on_hit\"]\n",
            "[connection signal=\"hit\" from=\"Body//Visuals\" to=\"../Bad\" method=\"_on_bad\"]\n",
            "[connection signal=\"hit\" from=\"/Root\" to=\".\" method=\"_on_root\"]\n",
        ),
    );

    let graph = index_godot(dir.path());
    assert!(
        graph.complete,
        "malformed scene paths are parse warnings and must keep complete == true"
    );

    let warnings = diagnostics_by_code(&graph, DiagnosticCode::ParseWarning);
    let warning_lines: Vec<Option<usize>> = warnings.iter().map(|d| d.line).collect();
    assert_eq!(
        warning_lines,
        vec![
            Some(5),
            Some(7),
            Some(8),
            Some(9),
            Some(10),
            Some(11),
            Some(12)
        ],
        "expected ParseWarning at every invalid parent/connection line: {:?}",
        warnings
    );
    assert!(warnings.iter().all(|d| d.severity == Severity::Warning));

    // Only Root and Body should exist as SceneNodes.
    let scene_nodes: Vec<&str> = graph
        .nodes
        .iter()
        .filter(|n| n.kind == NodeKind::SceneNode)
        .map(|n| n.id.as_str())
        .collect();
    assert_eq!(
        scene_nodes,
        vec![
            "res://scenes/broken_tree.tscn::Root",
            "res://scenes/broken_tree.tscn::Root/Body",
        ]
    );

    // No dangling signal or script-attachment edges from skipped invalid nodes.
    assert!(
        !graph
            .edges
            .iter()
            .any(|e| e.kind == EdgeKind::SignalConnection),
        "no dangling SignalConnection edges allowed"
    );
    assert!(
        !graph
            .edges
            .iter()
            .any(|e| e.kind == EdgeKind::ScriptAttachment),
        "skipped invalid node must not create a dangling ScriptAttachment edge"
    );
}

#[test]
fn test_06_invalid_ext_resource_id_and_broken_declaration_suppression() {
    let dir = TempDir::new("invalid_ext_id");
    dir.write_project_godot("config_version=5\n");
    dir.write_file("scripts/valid.gd", "extends Node\n");
    dir.write_file(
        "scenes/ext_errors.tscn",
        concat!(
            "[gd_scene load_steps=3 format=3]\n",
            "[ext_resource type=\"Script\" path=\"res://scripts/valid.gd\" id=\"1_ok\"]\n",
            "[ext_resource type=\"Script\" path=\"res://scripts/does_not_exist.gd\" id=\"2_broken\"]\n",
            "\n",
            "[node name=\"Root\" type=\"Node\"]\n",
            "script = ExtResource(\"2_broken\")\n",
            "label_text = \"ExtResource(\\\"not_a_real_call\\\")\"\n",
            "[node name=\"BadScript\" type=\"Node\" parent=\".\"]\n",
            "script = ExtResource(\"missing_script_id\")\n",
            "\n",
            "[node name=\"BadInstance\" parent=\".\" instance=ExtResource(\"missing_inst_id\")]\n",
            "custom_prop = ExtResource(\"missing_prop_id\")\n",
        ),
    );

    let graph = index_godot(dir.path());
    assert!(graph.complete);

    let broken = diagnostics_by_code(&graph, DiagnosticCode::BrokenReference);
    assert_eq!(broken.len(), 1);
    assert_eq!(broken[0].severity, Severity::Error);
    assert_eq!(broken[0].file, "res://scenes/ext_errors.tscn");
    assert_eq!(broken[0].line, Some(3));
    assert!(broken[0]
        .message
        .contains("res://scripts/does_not_exist.gd"));

    let invalid_ids = diagnostics_by_code(&graph, DiagnosticCode::InvalidResourceId);
    assert_eq!(
        invalid_ids.len(),
        3,
        "expected exactly 3 InvalidResourceId errors, got: {:?}",
        invalid_ids
    );
    assert_eq!(invalid_ids[0].line, Some(9));
    assert!(invalid_ids[0].message.contains("missing_script_id"));
    assert_eq!(invalid_ids[1].line, Some(11));
    assert!(invalid_ids[1].message.contains("missing_inst_id"));
    assert_eq!(invalid_ids[2].line, Some(12));
    assert!(invalid_ids[2].message.contains("missing_prop_id"));

    // Verify neither the broken declared ext_resource nor string literal produced InvalidResourceId.
    assert!(
        !invalid_ids
            .iter()
            .any(|d| d.message.contains("2_broken") || d.message.contains("not_a_real_call")),
        "spurious InvalidResourceId emitted: {:?}",
        invalid_ids
    );
}

#[test]
fn test_07_gdscript_metadata_and_single_script_node_dedup() {
    let dir = TempDir::new("gd_meta_dedup");
    dir.write_project_godot("config_version=5\n");
    dir.write_file(
        "scenes/bullet.tscn",
        "[gd_scene format=3]\n[node name=\"Bullet\" type=\"Area2D\"]\n",
    );
    dir.write_file(
        "data/loot.tres",
        "[gd_resource type=\"Resource\" format=3]\n[resource]\n",
    );
    dir.write_file(
        "scripts/enemy.gd",
        r#"class_name EnemyActor
extends CharacterBody2D

signal died
signal attacked(damage: int)
signal health_changed(new_hp: int, old_hp: int)

const BULLET_SCENE = preload("res://scenes/bullet.tscn")

func drop_loot():
    return load("res://data/loot.tres")
"#,
    );
    let scene_using_enemy = r#"[gd_scene load_steps=2 format=3]
[ext_resource type="Script" path="res://scripts/enemy.gd" id="1_enemy"]
[node name="Stage" type="Node2D"]
[node name="EnemyA" type="CharacterBody2D" parent="."]
script = ExtResource("1_enemy")
[node name="EnemyB" type="CharacterBody2D" parent="."]
script = ExtResource("1_enemy")
"#;
    dir.write_file("scenes/level1.tscn", scene_using_enemy);
    dir.write_file("scenes/level2.tscn", scene_using_enemy);

    let graph = index_godot(dir.path());
    assert!(graph.complete);
    assert!(graph.diagnostics.is_empty());

    let enemy_script_nodes: Vec<&Node> = graph
        .nodes
        .iter()
        .filter(|n| n.kind == NodeKind::Script && n.id == "res://scripts/enemy.gd")
        .collect();
    assert_eq!(
        enemy_script_nodes.len(),
        1,
        "must emit exactly one NodeKind::Script per .gd file even when attached by many scenes/nodes"
    );

    let script_node = enemy_script_nodes[0];
    assert_eq!(
        script_node.metadata.get("class_name").map(String::as_str),
        Some("EnemyActor")
    );
    assert_eq!(
        script_node.metadata.get("extends").map(String::as_str),
        Some("CharacterBody2D")
    );
    assert_eq!(
        script_node.metadata.get("signals").map(String::as_str),
        Some("attacked,died,health_changed")
    );

    assert!(has_edge(
        &graph,
        "res://scripts/enemy.gd",
        "res://scenes/bullet.tscn",
        EdgeKind::Preload,
        None,
    ));
    assert!(has_edge(
        &graph,
        "res://scripts/enemy.gd",
        "res://data/loot.tres",
        EdgeKind::Load,
        None,
    ));

    let attachments: usize = graph
        .edges
        .iter()
        .filter(|e| e.kind == EdgeKind::ScriptAttachment && e.to == "res://scripts/enemy.gd")
        .count();
    assert_eq!(attachments, 4);
}

#[test]
fn test_08_gdscript_multiline_preload_and_hash_handling() {
    let dir = TempDir::new("gd_multiline");
    dir.write_project_godot("config_version=5\n");
    dir.write_file(
        "scenes/target_a.tscn",
        "[gd_scene format=3]\n[node name=\"A\" type=\"Node\"]\n",
    );
    dir.write_file(
        "scenes/room #1.tscn",
        "[gd_scene format=3]\n[node name=\"Room1\" type=\"Node\"]\n",
    );
    dir.write_file(
        "scenes/main.tscn",
        concat!(
            "[gd_scene load_steps=2 format=3]\n",
            "[ext_resource type=\"Script\" path=\"res://scripts/loader.gd\" id=\"1\"]\n",
            "[node name=\"Main\" type=\"Node\"]\n",
            "script = ExtResource(\"1\")\n",
        ),
    );
    dir.write_file(
        "scripts/loader.gd",
        r##"extends Node

const TARGET_A = preload(
    # comment with fake load("res://fake_comment.tscn")
    "res://scenes/target_a.tscn"
)

var accent_color := "#ff00aa" # hash inside string must not start comment
var next_room = load(
    # another comment before hash-bearing path
    "res://scenes/room #1.tscn",
)
"##,
    );

    let graph = index_godot(dir.path());
    assert!(graph.complete);
    assert!(
        graph.diagnostics.is_empty(),
        "unexpected diagnostics: {:?}",
        graph.diagnostics
    );

    assert!(has_edge(
        &graph,
        "res://scripts/loader.gd",
        "res://scenes/target_a.tscn",
        EdgeKind::Preload,
        None,
    ));
    assert!(has_edge(
        &graph,
        "res://scripts/loader.gd",
        "res://scenes/room #1.tscn",
        EdgeKind::Load,
        None,
    ));
    assert!(!graph
        .edges
        .iter()
        .any(|e| e.to.contains("fake_comment.tscn")));
}

#[test]
fn test_09_gdscript_ignores_fake_calls_in_comments_strings_and_triple_quotes() {
    let dir = TempDir::new("gd_fake_calls");
    dir.write_project_godot("config_version=5\n");
    dir.write_file(
        "scenes/real.tscn",
        "[gd_scene format=3]\n[node name=\"Real\" type=\"Node\"]\n",
    );
    dir.write_file(
        "scenes/real2.tscn",
        "[gd_scene format=3]\n[node name=\"Real2\" type=\"Node\"]\n",
    );
    dir.write_file(
        "scenes/main.tscn",
        concat!(
            "[gd_scene load_steps=2 format=3]\n",
            "[ext_resource type=\"Script\" path=\"res://scripts/tricky.gd\" id=\"1\"]\n",
            "[node name=\"Main\" type=\"Node\"]\n",
            "script = ExtResource(\"1\")\n",
        ),
    );
    dir.write_file(
        "scripts/tricky.gd",
        r####"extends Node
# preload("res://fake_comment_1.tscn")
# load('res://fake_comment_2.tscn')
var s1 := "preload(\"res://fake_dq_1.tscn\") and \\\" load(\"res://fake_dq_2.tscn\")"
var s2 := 'load(\'res://fake_sq_1.tscn\') and \\\' preload(\'res://fake_sq_2.tscn\')'
var s3 := "escaped slash \\"; var real_ref = preload("res://scenes/real.tscn")
var doc1 := """
preload("res://fake_triple_dq_1.tscn")
\"\"\" still inside triple double quotes
load("res://fake_triple_dq_2.tscn")
"""
var doc2 := '''
load('res://fake_triple_sq_1.tscn')
\'\'\' still inside triple single quotes
preload("res://fake_triple_sq_2.tscn")
'''
var doc3 := """ends with slash \\"""; var real_load = load("res://scenes/real2.tscn")
func load(path: String):
    var obj := self
    obj.load("res://fake_method.tscn")
    return load(path + "dynamic.tscn")
const REAL_BROKEN = preload("res://scenes/intentionally_missing.tscn")
"####,
    );

    let graph = index_godot(dir.path());
    assert!(graph.complete);

    let script_edges: Vec<_> = graph
        .edges
        .iter()
        .filter(|e| e.from == "res://scripts/tricky.gd")
        .collect();
    assert_eq!(
        script_edges.len(),
        2,
        "only the two real preload/load calls after escaped-backslash strings should emit edges: {:?}",
        script_edges
    );
    assert!(has_edge(
        &graph,
        "res://scripts/tricky.gd",
        "res://scenes/real.tscn",
        EdgeKind::Preload,
        None,
    ));
    assert!(has_edge(
        &graph,
        "res://scripts/tricky.gd",
        "res://scenes/real2.tscn",
        EdgeKind::Load,
        None,
    ));

    // Only the intentional real broken preload on line 22 should emit a diagnostic.
    assert_eq!(
        graph.diagnostics.len(),
        1,
        "no fake calls inside comments/strings/triple-quotes may emit diagnostics: {:?}",
        graph.diagnostics
    );
    assert_eq!(graph.diagnostics[0].code, DiagnosticCode::BrokenReference);
    assert_eq!(graph.diagnostics[0].line, Some(22));
    assert!(graph.diagnostics[0]
        .message
        .contains("res://scenes/intentionally_missing.tscn"));
}

#[test]
fn test_10_unicode_spaced_paths_utf8_stats_and_backslash_rejection() {
    let dir = TempDir::new("unicode_backslash");
    let proj_godot = "config_version=5\n; café 日本語 🚀\n";
    dir.write_project_godot(proj_godot);

    let scene_content = concat!(
        "[gd_scene load_steps=3 format=3]\n",
        "[ext_resource type=\"Script\" path=\"res://scripts/herói ação.gd\" id=\"1_hero\"]\n",
        "[ext_resource type=\"Script\" path=\"res://scripts\\\\win_bad.gd\" id=\"2_win\"]\n",
        "[node name=\"Café Stage\" type=\"Node2D\"]\n",
        "script = ExtResource(\"1_hero\")\n",
    );
    dir.write_file("scenes/café level 1.tscn", scene_content);

    let script_content = concat!(
        "extends Node2D\n",
        "# Comentário em português: ação, coração, 日本語, 🎮\n",
        "const BAD_ESC = preload(\"res://scripts\\\\nested.gd\")\n",
        "var bad_raw = load(\"res://sub\\file.tscn\")\n",
    );
    dir.write_file("scripts/herói ação.gd", script_content);

    let graph = index_godot(dir.path());
    assert!(graph.complete);

    assert!(find_node(&graph, "res://scenes/café level 1.tscn", NodeKind::Scene).is_some());
    assert!(find_node(&graph, "res://scripts/herói ação.gd", NodeKind::Script).is_some());
    assert!(has_edge(
        &graph,
        "res://scenes/café level 1.tscn",
        "res://scripts/herói ação.gd",
        EdgeKind::ExtResource,
        None,
    ));
    assert!(has_edge(
        &graph,
        "res://scenes/café level 1.tscn::Café Stage",
        "res://scripts/herói ação.gd",
        EdgeKind::ScriptAttachment,
        None,
    ));

    // Explicitly verify UTF-8 byte count strictly exceeds Unicode scalar character count.
    let expected_bytes = proj_godot.len() + scene_content.len() + script_content.len();
    let expected_chars =
        proj_godot.chars().count() + scene_content.chars().count() + script_content.chars().count();
    assert_eq!(graph.stats.indexed_files, 3);
    assert_eq!(graph.stats.raw_bytes, expected_bytes);
    assert_eq!(graph.stats.raw_chars, expected_chars);
    assert!(
        graph.stats.raw_bytes > graph.stats.raw_chars,
        "expected raw_bytes ({}) > raw_chars ({}) for multi-byte UTF-8 content",
        graph.stats.raw_bytes,
        graph.stats.raw_chars
    );

    // All three backslash references must emit InvalidPath (never BrokenReference).
    let invalid_paths = diagnostics_by_code(&graph, DiagnosticCode::InvalidPath);
    assert_eq!(
        invalid_paths.len(),
        3,
        "expected 3 InvalidPath errors for backslashes: {:?}",
        graph.diagnostics
    );
    assert!(diagnostics_by_code(&graph, DiagnosticCode::BrokenReference).is_empty());
    assert!(invalid_paths.iter().all(|d| d.severity == Severity::Error));
    assert!(invalid_paths
        .iter()
        .any(|d| d.file == "res://scenes/café level 1.tscn" && d.line == Some(3)));
    assert!(invalid_paths
        .iter()
        .any(|d| d.file == "res://scripts/herói ação.gd" && d.line == Some(3)));
    assert!(invalid_paths
        .iter()
        .any(|d| d.file == "res://scripts/herói ação.gd" && d.line == Some(4)));
}

#[test]
fn test_11_path_traversal_and_os_absolute_paths() {
    let dir = TempDir::new("traversal");
    dir.write_file("outside.gd", "extends Node\n");
    dir.write_file("secret.txt", "top secret\n");

    let project_root = dir.mkdir("project");
    dir.write_file("project/project.godot", "config_version=5\n");
    dir.write_file(
        "project/scenes/main.tscn",
        concat!(
            "[gd_scene load_steps=2 format=3]\n",
            "[ext_resource type=\"Script\" path=\"res://scripts/security.gd\" id=\"1\"]\n",
            "[node name=\"Main\" type=\"Node\"]\n",
            "script = ExtResource(\"1\")\n",
        ),
    );
    dir.write_file(
        "project/scripts/security.gd",
        concat!(
            "extends Node\n",
            "const A = preload(\"res://../outside.gd\")\n",
            "var b = load(\"res://scenes/../../secret.txt\")\n",
            "var c = load(\"/etc/passwd\")\n",
            "var d = load(\"C:/Windows/System32/cmd.exe\")\n",
            "var e = preload(\"res://scenes//double.tscn\")\n",
            "var f = preload(\"res://\")\n",
        ),
    );

    let graph = index_godot(&project_root);
    assert!(graph.complete);
    assert!(
        diagnostics_by_code(&graph, DiagnosticCode::BrokenReference).is_empty(),
        "traversal/invalid paths must never downgrade to BrokenReference: {:?}",
        graph.diagnostics
    );

    let escapes = diagnostics_by_code(&graph, DiagnosticCode::PathEscapesRoot);
    assert_eq!(
        escapes.len(),
        2,
        "expected 2 PathEscapesRoot: {:?}",
        escapes
    );
    assert_eq!(escapes[0].line, Some(2));
    assert_eq!(escapes[1].line, Some(3));
    assert!(escapes.iter().all(|d| d.severity == Severity::Error));

    let invalid = diagnostics_by_code(&graph, DiagnosticCode::InvalidPath);
    assert_eq!(invalid.len(), 4, "expected 4 InvalidPath: {:?}", invalid);
    let invalid_lines: Vec<Option<usize>> = invalid.iter().map(|d| d.line).collect();
    assert_eq!(invalid_lines, vec![Some(4), Some(5), Some(6), Some(7)]);
    assert!(invalid.iter().all(|d| d.severity == Severity::Error));
}

#[test]
fn test_12_external_sibling_prefix_component_containment() {
    let dir = TempDir::new("sibling_prefix");
    let project_root = dir.mkdir("project");
    let external_file = dir.write_file("project-external/leak.gd", "extends Node\n");

    dir.write_file("project/project.godot", "config_version=5\n");
    dir.write_file(
        "project/scenes/main.tscn",
        concat!(
            "[gd_scene load_steps=2 format=3]\n",
            "[ext_resource type=\"Script\" path=\"res://scripts/probe.gd\" id=\"1\"]\n",
            "[node name=\"Main\" type=\"Node\"]\n",
            "script = ExtResource(\"1\")\n",
        ),
    );

    #[cfg(unix)]
    {
        dir.symlink(
            "../../project-external/leak.gd",
            "project/scripts/rel_sibling_link.gd",
        );
        dir.symlink(&external_file, "project/scripts/abs_sibling_link.gd");
        dir.write_file(
            "project/scripts/probe.gd",
            concat!(
                "extends Node\n",
                "const LEX = preload(\"res://../project-external/leak.gd\")\n",
                "const REL_SYM = preload(\"res://scripts/rel_sibling_link.gd\")\n",
                "const ABS_SYM = preload(\"res://scripts/abs_sibling_link.gd\")\n",
            ),
        );
    }

    #[cfg(not(unix))]
    {
        let _ = &external_file;
        dir.write_file(
            "project/scripts/probe.gd",
            concat!(
                "extends Node\n",
                "const LEX = preload(\"res://../project-external/leak.gd\")\n",
            ),
        );
    }

    let graph = index_godot(&project_root);
    assert!(graph.complete);
    assert!(diagnostics_by_code(&graph, DiagnosticCode::BrokenReference).is_empty());

    let escapes = diagnostics_by_code(&graph, DiagnosticCode::PathEscapesRoot);
    #[cfg(unix)]
    {
        assert_eq!(
            escapes.len(),
            3,
            "all 3 sibling-prefix escapes must emit PathEscapesRoot: {:?}",
            graph.diagnostics
        );
        let lines: Vec<Option<usize>> = escapes.iter().map(|d| d.line).collect();
        assert_eq!(lines, vec![Some(2), Some(3), Some(4)]);
    }
    #[cfg(not(unix))]
    {
        assert_eq!(escapes.len(), 1);
        assert_eq!(escapes[0].line, Some(2));
    }
    assert!(escapes.iter().all(|d| d.severity == Severity::Error));
}

#[cfg(unix)]
#[test]
fn test_13_symlinks_containment_broken_and_cycles() {
    let dir = TempDir::new("symlinks");
    let project_root = dir.mkdir("project");
    dir.write_file("outside/external_target.gd", "extends Node\n");

    dir.write_file("project/project.godot", "config_version=5\n");
    dir.write_file("project/scripts/real.gd", "extends Node\n");
    dir.write_file("project/scripts/subdir/nested.gd", "extends Node\n");

    // 1. Valid internal file symlink and directory symlink (must NOT be duplicated by WalkDir),
    // plus an external directory symlink (must NEVER be walked by WalkDir).
    dir.symlink("real.gd", "project/scripts/link_real.gd");
    dir.symlink("scripts", "project/linked_scripts");
    dir.symlink("../outside", "project/external_dir_link");

    // 2. External symlink pointing to an existing file outside project root.
    dir.symlink(
        "../../outside/external_target.gd",
        "project/scripts/ext_existing.gd",
    );

    // 3. Broken internal symlink.
    dir.symlink(
        "nonexistent_inside.gd",
        "project/scripts/broken_internal.gd",
    );

    // 4a. Broken relative external symlink in nested dir (escapes root from scripts/subdir/).
    dir.symlink(
        "../../../outside_missing.gd",
        "project/scripts/subdir/broken_ext.gd",
    );

    // 4b. Broken relative symlink using `..` that stays INSIDE project root when resolved
    // against its parent directory (`scripts/subdir/../../` == project root), proving resolution
    // is relative to symlink parent dir and NOT project root!
    dir.symlink(
        "../../still_inside_missing.gd",
        "project/scripts/subdir/broken_rel_inside.gd",
    );

    // 5. Symlink cycle.
    dir.symlink("cycle_b.gd", "project/scripts/cycle_a.gd");
    dir.symlink("cycle_a.gd", "project/scripts/cycle_b.gd");

    dir.write_file(
        "project/scenes/main.tscn",
        concat!(
            "[gd_scene load_steps=4 format=3]\n",
            "[ext_resource type=\"Script\" path=\"res://scripts/driver.gd\" id=\"1\"]\n",
            "[ext_resource type=\"Script\" path=\"res://scripts/real.gd\" id=\"2\"]\n",
            "[ext_resource type=\"Script\" path=\"res://scripts/subdir/nested.gd\" id=\"3\"]\n",
            "[node name=\"Main\" type=\"Node\"]\n",
            "script = ExtResource(\"1\")\n",
        ),
    );
    dir.write_file(
        "project/scripts/driver.gd",
        concat!(
            "extends Node\n",
            "const OK_FILE_SYM = preload(\"res://scripts/link_real.gd\")\n",
            "const OK_DIR_SYM = load(\"res://linked_scripts/real.gd\")\n",
            "const EXT_EXIST = preload(\"res://scripts/ext_existing.gd\")\n",
            "const BROKEN_INT = preload(\"res://scripts/broken_internal.gd\")\n",
            "const BROKEN_EXT = preload(\"res://scripts/subdir/broken_ext.gd\")\n",
            "const BROKEN_REL_IN = preload(\"res://scripts/subdir/broken_rel_inside.gd\")\n",
            "const CYCLE = preload(\"res://scripts/cycle_a.gd\")\n",
        ),
    );

    let graph = index_godot(&project_root);
    assert!(graph.complete);

    // WalkDir must NOT follow or duplicate internal symlinks into Script nodes.
    let script_ids: Vec<&str> = graph
        .nodes
        .iter()
        .filter(|n| n.kind == NodeKind::Script)
        .map(|n| n.id.as_str())
        .collect();
    assert_eq!(
        script_ids,
        vec![
            "res://scripts/driver.gd",
            "res://scripts/real.gd",
            "res://scripts/subdir/nested.gd",
        ],
        "symlinks must not be indexed as duplicate script nodes"
    );

    // Valid internal symlink references are accepted as edges.
    assert!(has_edge(
        &graph,
        "res://scripts/driver.gd",
        "res://scripts/link_real.gd",
        EdgeKind::Preload,
        None,
    ));
    assert!(has_edge(
        &graph,
        "res://scripts/driver.gd",
        "res://linked_scripts/real.gd",
        EdgeKind::Load,
        None,
    ));

    // External existing symlink (line 4) and broken relative external symlink (line 6) -> PathEscapesRoot.
    let escapes = diagnostics_by_code(&graph, DiagnosticCode::PathEscapesRoot);
    let escape_lines: Vec<Option<usize>> = escapes.iter().map(|d| d.line).collect();
    assert_eq!(
        escape_lines,
        vec![Some(4), Some(6)],
        "expected PathEscapesRoot at lines 4 and 6: {:?}",
        graph.diagnostics
    );

    // Broken internal symlink (line 5) and broken parent-relative internal symlink (line 7) -> BrokenReference.
    let broken = diagnostics_by_code(&graph, DiagnosticCode::BrokenReference);
    let broken_lines: Vec<Option<usize>> = broken.iter().map(|d| d.line).collect();
    assert_eq!(
        broken_lines,
        vec![Some(5), Some(7)],
        "expected BrokenReference at lines 5 and 7: {:?}",
        graph.diagnostics
    );

    // Symlink cycle (line 8) -> ParseWarning (NOT BrokenReference or PathEscapesRoot).
    let warnings = diagnostics_by_code(&graph, DiagnosticCode::ParseWarning);
    assert_eq!(
        warnings.len(),
        1,
        "expected exactly 1 ParseWarning for symlink cycle: {:?}",
        warnings
    );
    assert_eq!(warnings[0].severity, Severity::Warning);
    assert_eq!(warnings[0].line, Some(8));
    assert!(warnings[0].message.to_lowercase().contains("cycle"));
}

#[test]
fn test_14_file_size_limit_exact_10mib_and_10mib_plus_one() {
    assert_eq!(MAX_FILE_BYTES, 10 * 1024 * 1024);

    // Case A: EXACTLY 10 MiB is allowed, indexed, and keeps complete == true.
    let dir_ok = TempDir::new("size_exact_10mib");
    dir_ok.write_project_godot("config_version=5\n");
    dir_ok.write_file(
        "scenes/main.tscn",
        concat!(
            "[gd_scene load_steps=2 format=3]\n",
            "[ext_resource type=\"Script\" path=\"res://scripts/exact_limit.gd\" id=\"1\"]\n",
            "[node name=\"Main\" type=\"Node\"]\n",
            "script = ExtResource(\"1\")\n",
        ),
    );

    let header = b"extends Node\n# ";
    let exact_len = MAX_FILE_BYTES as usize;
    let mut exact_bytes = vec![b'a'; exact_len];
    exact_bytes[..header.len()].copy_from_slice(header);
    exact_bytes[exact_len - 1] = b'\n';
    dir_ok.write_bytes("scripts/exact_limit.gd", &exact_bytes);

    let graph_ok = index_godot(dir_ok.path());
    assert!(
        graph_ok.complete,
        "file of exact MAX_FILE_BYTES must keep complete == true"
    );
    assert!(
        graph_ok.diagnostics.is_empty(),
        "unexpected diagnostics for exact 10 MiB file: {:?}",
        graph_ok.diagnostics
    );
    assert!(find_node(&graph_ok, "res://scripts/exact_limit.gd", NodeKind::Script).is_some());
    assert_eq!(graph_ok.stats.indexed_files, 3);
    assert!(graph_ok.stats.raw_bytes >= exact_len);

    // Case B: 10 MiB + 1 byte is rejected with EXACTLY ONE ParseWarning and complete == false.
    let dir_over = TempDir::new("size_over_10mib");
    dir_over.write_project_godot("config_version=5\n");
    let over_bytes = vec![b'#'; exact_len + 1];
    dir_over.write_bytes("scripts/too_big.gd", &over_bytes);

    let graph_over = index_godot(dir_over.path());
    assert!(
        !graph_over.complete,
        "oversized file must set complete == false"
    );
    assert_eq!(
        graph_over.stats.indexed_files, 1,
        "only project.godot should be counted in indexed_files"
    );
    assert!(find_node(&graph_over, "res://scripts/too_big.gd", NodeKind::Script).is_none());

    let warnings = diagnostics_by_code(&graph_over, DiagnosticCode::ParseWarning);
    assert_eq!(
        warnings.len(),
        1,
        "oversized file must emit exactly one ParseWarning: {:?}",
        graph_over.diagnostics
    );
    assert_eq!(warnings[0].severity, Severity::Warning);
    assert_eq!(warnings[0].file, "res://scripts/too_big.gd");
    assert_eq!(warnings[0].line, None);
    assert_eq!(graph_over.diagnostics.len(), 1);
}

#[test]
fn test_15_invalid_utf8_file_emits_parse_warning() {
    let dir = TempDir::new("invalid_utf8");
    dir.write_project_godot("config_version=5\n");
    dir.write_file(
        "scenes/main.tscn",
        concat!(
            "[gd_scene load_steps=2 format=3]\n",
            "[ext_resource type=\"Script\" path=\"res://scripts/good.gd\" id=\"1\"]\n",
            "[node name=\"Main\" type=\"Node\"]\n",
            "script = ExtResource(\"1\")\n",
        ),
    );
    dir.write_file("scripts/good.gd", "extends Node\n");
    dir.write_bytes("scripts/corrupt.gd", b"extends Node\n\xff\xfe\xfd\x80\n");

    let graph = index_godot(dir.path());
    assert!(!graph.complete);
    assert!(find_node(&graph, "res://scripts/good.gd", NodeKind::Script).is_some());
    assert!(find_node(&graph, "res://scripts/corrupt.gd", NodeKind::Script).is_none());

    let warnings = diagnostics_by_code(&graph, DiagnosticCode::ParseWarning);
    assert_eq!(warnings.len(), 1);
    assert_eq!(warnings[0].severity, Severity::Warning);
    assert_eq!(warnings[0].file, "res://scripts/corrupt.gd");
    assert!(warnings[0].message.contains("UTF-8"));
}

#[cfg(unix)]
#[test]
fn test_16_inaccessible_directory_partial_coverage_no_leak() {
    use std::os::unix::fs::PermissionsExt;

    let dir = TempDir::new("inaccessible_dir");
    dir.write_project_godot("config_version=5\n");
    let locked_dir = dir.mkdir("locked");
    dir.write_file("locked/hidden.gd", "extends Node\n");
    dir.write_file(
        "scenes/main.tscn",
        concat!(
            "[gd_scene load_steps=2 format=3]\n",
            "[ext_resource type=\"Script\" path=\"res://accessible/ok.gd\" id=\"1\"]\n",
            "[node name=\"Main\" type=\"Node\"]\n",
            "script = ExtResource(\"1\")\n",
        ),
    );
    dir.write_file(
        "accessible/ok.gd",
        "extends Node\nvar hidden = load(\"res://locked/hidden.gd\")\n",
    );

    fs::set_permissions(&locked_dir, fs::Permissions::from_mode(0o000))
        .expect("chmod 0o000 on locked dir");

    // Detect root/CAP_DAC_OVERRIDE bypass cleanly without libc.
    if fs::read_dir(&locked_dir).is_ok() {
        return;
    }

    let graph = index_godot(dir.path());
    assert!(
        !graph.complete,
        "unreadable directory must set complete == false"
    );

    // Accessible sibling files must still be indexed.
    assert!(find_node(&graph, "res://scenes/main.tscn", NodeKind::Scene).is_some());
    assert!(find_node(&graph, "res://accessible/ok.gd", NodeKind::Script).is_some());

    // Must emit ParseWarning (for unreadable dir and unverifiable reference) and NO false BrokenReference.
    let warnings = diagnostics_by_code(&graph, DiagnosticCode::ParseWarning);
    assert!(
        warnings
            .iter()
            .any(|d| d.file == "res://locked" && d.severity == Severity::Warning),
        "expected traversal ParseWarning for res://locked: {:?}",
        graph.diagnostics
    );
    assert!(
        diagnostics_by_code(&graph, DiagnosticCode::BrokenReference).is_empty(),
        "inaccessible directory must not produce false BrokenReference: {:?}",
        graph.diagnostics
    );

    // Verify zero host temp path leakage across all output formats.
    let compact = format_compact(&graph);
    let json = format_json(&graph).expect("format json");
    let diag_text = format_diagnostics_text(&graph);
    assert_no_host_path_leak(&compact, &dir);
    assert_no_host_path_leak(&json, &dir);
    assert_no_host_path_leak(&diag_text, &dir);
}

#[test]
fn test_17_script_referenced_only_by_tres_is_not_orphaned() {
    let dir = TempDir::new("tres_script_ref");
    dir.write_project_godot("config_version=5\n");
    dir.write_file(
        "scripts/item_data.gd",
        "class_name ItemData\nextends Resource\n",
    );
    dir.write_file(
        "data/sword.tres",
        concat!(
            "[gd_resource type=\"Resource\" script_class=\"ItemData\" load_steps=2 format=3]\n",
            "[ext_resource type=\"Script\" path=\"res://scripts/item_data.gd\" id=\"1_item\"]\n",
            "[resource]\n",
            "script = ExtResource(\"1_item\")\n",
        ),
    );

    let graph = index_godot(dir.path());
    assert!(graph.complete);
    assert!(find_node(&graph, "res://data/sword.tres", NodeKind::Resource).is_some());
    assert!(find_node(&graph, "res://scripts/item_data.gd", NodeKind::Script).is_some());
    assert!(has_edge(
        &graph,
        "res://data/sword.tres",
        "res://scripts/item_data.gd",
        EdgeKind::ExtResource,
        None,
    ));
    assert!(
        diagnostics_by_code(&graph, DiagnosticCode::OrphanedScript).is_empty(),
        "script referenced by .tres ExtResource must NOT be flagged as OrphanedScript: {:?}",
        graph.diagnostics
    );
    assert!(graph.diagnostics.is_empty());
}

#[test]
fn test_18_orphaned_script_and_cli_strict_exit_codes() {
    // 1. Clean project -> exit 0 without --strict AND exit 0 with --strict.
    let clean = TempDir::new("cli_clean");
    clean.write_project_godot("config_version=5\n");
    clean.write_file("scripts/used.gd", "extends Node\n");
    clean.write_file(
        "scenes/main.tscn",
        concat!(
            "[gd_scene load_steps=2 format=3]\n",
            "[ext_resource type=\"Script\" path=\"res://scripts/used.gd\" id=\"1\"]\n",
            "[node name=\"Main\" type=\"Node\"]\n",
            "script = ExtResource(\"1\")\n",
        ),
    );

    let (code_clean, out_clean, err_clean) = run_cli_os([
        OsStr::new("scenemap"),
        OsStr::new("check"),
        clean.path().as_os_str(),
    ])
    .expect("run check on clean project");
    assert_eq!(code_clean, 0);
    assert!(out_clean.starts_with("OK: 0 errors, 0 warnings"));
    assert!(err_clean.is_empty());

    let (code_clean_strict, _, _) = run_cli_os([
        OsStr::new("scenemap"),
        OsStr::new("check"),
        clean.path().as_os_str(),
        OsStr::new("--strict"),
    ])
    .expect("run strict check on clean project");
    assert_eq!(code_clean_strict, 0);

    // 2. Warning-only project (1 referenced script + 1 orphaned script) ->
    // exit 0 without --strict, exit 1 with --strict.
    let warn_only = TempDir::new("cli_orphan");
    warn_only.write_project_godot("config_version=5\n");
    warn_only.write_file("scripts/used.gd", "extends Node\n");
    warn_only.write_file("scripts/unused.gd", "extends Node\n");
    warn_only.write_file(
        "scenes/main.tscn",
        concat!(
            "[gd_scene load_steps=2 format=3]\n",
            "[ext_resource type=\"Script\" path=\"res://scripts/used.gd\" id=\"1\"]\n",
            "[node name=\"Main\" type=\"Node\"]\n",
            "script = ExtResource(\"1\")\n",
        ),
    );

    let warn_graph = index_godot(warn_only.path());
    let orphans = diagnostics_by_code(&warn_graph, DiagnosticCode::OrphanedScript);
    assert_eq!(orphans.len(), 1);
    assert_eq!(orphans[0].severity, Severity::Warning);
    assert_eq!(orphans[0].file, "res://scripts/unused.gd");

    let (code_warn, out_warn, _) = run_cli_os([
        OsStr::new("scenemap"),
        OsStr::new("check"),
        warn_only.path().as_os_str(),
    ])
    .expect("run check on warning-only project");
    assert_eq!(code_warn, 0);
    assert!(out_warn.contains("[WARN OrphanedScript] res://scripts/unused.gd:"));

    let (code_warn_strict, _, _) = run_cli_os([
        OsStr::new("scenemap"),
        OsStr::new("check"),
        warn_only.path().as_os_str(),
        OsStr::new("--strict"),
    ])
    .expect("run strict check on warning-only project");
    assert_eq!(code_warn_strict, 1);

    let (code_warn_json, out_warn_json, _) = run_cli_os([
        OsStr::new("scenemap"),
        OsStr::new("check"),
        warn_only.path().as_os_str(),
        OsStr::new("--format"),
        OsStr::new("json"),
    ])
    .expect("run json check on warning-only project");
    assert_eq!(code_warn_json, 0);
    let parsed: serde_json::Value =
        serde_json::from_str(&out_warn_json).expect("check --format json produces valid JSON");
    assert_eq!(parsed["engine"], "godot4");
    assert_eq!(parsed["complete"], true);
    assert_eq!(parsed["errors"], 0);
    assert_eq!(parsed["warnings"], 1);

    // 3. Error project -> exit 1 both without and with --strict.
    let err_proj = TempDir::new("cli_error");
    err_proj.write_project_godot("config_version=5\n");
    err_proj.write_file(
        "scenes/broken.tscn",
        concat!(
            "[gd_scene load_steps=2 format=3]\n",
            "[ext_resource type=\"Script\" path=\"res://scripts/missing.gd\" id=\"1\"]\n",
            "[node name=\"Root\" type=\"Node\"]\n",
        ),
    );

    let (code_err, _, _) = run_cli_os([
        OsStr::new("scenemap"),
        OsStr::new("check"),
        err_proj.path().as_os_str(),
    ])
    .expect("run check on error project");
    assert_eq!(code_err, 1);

    let (code_err_strict, _, _) = run_cli_os([
        OsStr::new("scenemap"),
        OsStr::new("check"),
        err_proj.path().as_os_str(),
        OsStr::new("--strict"),
    ])
    .expect("run strict check on error project");
    assert_eq!(code_err_strict, 1);
}

struct DummyAdapter(&'static str);

impl EngineAdapter for DummyAdapter {
    fn name(&self) -> &'static str {
        self.0
    }

    fn detect(&self, _root: &Path) -> bool {
        true
    }

    fn index(&self, _root: &Path) -> Result<ProjectGraph> {
        Ok(ProjectGraph::new(self.0))
    }
}

#[test]
fn test_19_adapter_registry_autodetect_and_invalid_godot_projects() {
    let empty_dir = TempDir::new("registry_empty");

    // 0 matches error.
    let no_match = default_registry()
        .detect(empty_dir.path())
        .err()
        .expect("empty dir must fail engine auto-detection");
    let no_match_msg = no_match.to_string();
    assert!(
        no_match_msg.starts_with("No supported game engine detected at "),
        "unexpected 0-match error message: {no_match_msg}"
    );

    // >1 matches ambiguity error listing all matched adapters deterministically.
    let ambig_registry = AdapterRegistry::new()
        .with_adapter(Box::new(DummyAdapter("zeta")))
        .with_adapter(Box::new(DummyAdapter("alpha")));
    let ambig_err = ambig_registry
        .detect(empty_dir.path())
        .err()
        .expect("ambiguous adapters must fail");
    let ambig_msg = ambig_err.to_string();
    assert!(
        ambig_msg.contains("Ambiguous game engine project") && ambig_msg.contains("alpha, zeta"),
        "unexpected ambiguity error message: {ambig_msg}"
    );

    // Direct GodotAdapter::index on missing project.godot returns error.
    let missing_err = GodotAdapter::new()
        .index(empty_dir.path())
        .expect_err("missing project.godot must fail");
    assert!(missing_err.to_string().contains("project.godot"));

    // Direct GodotAdapter::index on a regular file (not a directory) returns error.
    let not_a_dir = empty_dir.write_file("not_a_dir.txt", "hello");
    assert!(GodotAdapter::new().index(&not_a_dir).is_err());

    // Malformed project.godot emits ParseWarnings without panicking and keeps complete == true.
    let malformed = TempDir::new("malformed_project_godot");
    malformed.write_file("scripts/good.gd", "extends Node\n");
    malformed.write_project_godot(concat!(
        "config_version=5\n",
        "[unclosed_section\n",
        "[]\n",
        "line_without_equals\n",
        "=empty_key\n",
        "[application]\n",
        "run/main_scene=12345\n",
        "[autoload]\n",
        "BadAuto=not_a_string\n",
        "Good=\"*res://scripts/good.gd\"\n",
    ));

    let graph = index_godot(malformed.path());
    assert!(
        graph.complete,
        "malformed syntax in project.godot should keep complete == true"
    );
    let warnings = diagnostics_by_code(&graph, DiagnosticCode::ParseWarning);
    let lines: Vec<Option<usize>> = warnings.iter().map(|d| d.line).collect();
    assert_eq!(
        lines,
        vec![Some(2), Some(3), Some(4), Some(5), Some(7), Some(9)],
        "expected ParseWarnings for every malformed line: {:?}",
        warnings
    );
    assert!(find_node(&graph, "autoload::Good", NodeKind::Autoload).is_some());
    assert!(has_edge(
        &graph,
        "autoload::Good",
        "res://scripts/good.gd",
        EdgeKind::AutoloadTarget,
        None,
    ));
}

#[test]
fn test_20_determinism_token_reduction_and_cli_json_stats_separation() {
    let dir = TempDir::new("determinism_stats");
    dir.write_project_godot(
        r#"config_version=5

[application]
config/name="DeterministicDemo"
run/main_scene="res://scenes/world.tscn"

[autoload]
Events="*res://scripts/events.gd"
"#,
    );
    dir.write_file(
        "scripts/events.gd",
        concat!(
            "extends Node\n",
            "signal score_changed(score: int)\n",
            "signal game_over\n",
            "# Repeated documentary comments to exercise realistic raw-vs-map reduction.\n",
            "# The compact map omits verbose implementation bodies and comments.\n",
            "func emit_score(value: int) -> void:\n",
            "    score_changed.emit(value)\n",
            "func reset_state() -> void:\n",
            "    pass\n",
        ),
    );
    dir.write_file(
        "scripts/player.gd",
        concat!(
            "class_name PlayerController\n",
            "extends CharacterBody2D\n",
            "signal jumped\n",
            "const ITEM_DATA = preload(\"res://data/boots.tres\")\n",
            "var speed: float = 240.0\n",
            "var jump_velocity: float = -420.0\n",
            "func _physics_process(delta: float) -> void:\n",
            "    velocity.y += 980.0 * delta\n",
            "    move_and_slide()\n",
        ),
    );
    dir.write_file(
        "data/boots.tres",
        "[gd_resource type=\"Resource\" format=3]\n[resource]\n",
    );
    dir.write_file(
        "scenes/world.tscn",
        concat!(
            "[gd_scene load_steps=2 format=3]\n",
            "[ext_resource type=\"Script\" path=\"res://scripts/player.gd\" id=\"1_player\"]\n",
            "[node name=\"World\" type=\"Node2D\"]\n",
            "[node name=\"Player\" type=\"CharacterBody2D\" parent=\".\"]\n",
            "script = ExtResource(\"1_player\")\n",
        ),
    );

    let g1 = index_godot(dir.path());
    let g2 = index_godot(dir.path());
    assert_eq!(g1, g2);

    let compact1 = format_compact(&g1);
    let compact2 = format_compact(&g2);
    assert_eq!(compact1, compact2);
    assert_no_host_path_leak(&compact1, &dir);

    let json1 = format_json(&g1).expect("format json run 1");
    let json2 = format_json(&g2).expect("format json run 2");
    assert_eq!(json1, json2);
    assert_no_host_path_leak(&json1, &dir);

    let diag_text1 = format_diagnostics_text(&g1);
    let diag_text2 = format_diagnostics_text(&g2);
    assert_eq!(diag_text1, diag_text2);
    assert_no_host_path_leak(&diag_text1, &dir);

    let diag_json1 = format_diagnostics_json(&g1).expect("diag json 1");
    let diag_json2 = format_diagnostics_json(&g2).expect("diag json 2");
    assert_eq!(diag_json1, diag_json2);

    // Heuristic token estimator and reduction formula verification.
    assert_eq!(estimate_tokens_from_chars(0), 0);
    assert_eq!(estimate_tokens_from_chars(1), 1);
    assert_eq!(estimate_tokens_from_chars(4), 1);
    assert_eq!(estimate_tokens_from_chars(5), 2);
    assert_eq!(estimate_tokens_from_chars(100), 25);

    let est = compute_token_estimate(&g1.stats, &compact1);
    assert_eq!(est.raw_files, g1.stats.indexed_files);
    assert_eq!(est.raw_bytes, g1.stats.raw_bytes);
    assert_eq!(est.raw_chars, g1.stats.raw_chars);
    assert_eq!(est.raw_est_tokens, g1.stats.raw_chars.div_ceil(4));
    assert_eq!(est.map_chars, compact1.chars().count());
    assert_eq!(est.map_bytes, compact1.len());
    assert_eq!(est.map_est_tokens, compact1.chars().count().div_ceil(4));
    let expected_reduction = (1.0 - (est.map_chars as f64 / est.raw_chars as f64)) * 100.0;
    assert!((est.reduction_percent - expected_reduction).abs() < 1e-9);

    let zero_est = compute_token_estimate(&ProjectStats::default(), "");
    assert_eq!(zero_est.reduction_percent, 0.0);
    assert!(format_stats_summary(&zero_est).contains("0.0% reduction"));

    // CLI `--format json --stats`: stdout MUST be valid JSON ONLY; stats go ONLY to stderr!
    let (code, stdout, stderr) = run_cli_os([
        OsStr::new("scenemap"),
        OsStr::new("map"),
        dir.path().as_os_str(),
        OsStr::new("--format"),
        OsStr::new("json"),
        OsStr::new("--stats"),
    ])
    .expect("run map --format json --stats");
    assert_eq!(code, 0);

    let parsed: serde_json::Value =
        serde_json::from_str(&stdout).expect("stdout must remain strictly valid JSON with --stats");
    assert_eq!(parsed["engine"], "godot4");
    assert_eq!(parsed["complete"], true);
    assert_eq!(parsed["entry_point"], "res://scenes/world.tscn");
    assert!(!stdout.contains("Raw indexed files:"));
    assert_no_host_path_leak(&stdout, &dir);

    assert!(stderr.contains("Raw indexed files:"));
    assert!(stderr.contains("est. tokens"));
    assert!(stderr.contains("Heuristic ~chars/4 estimate"));
    assert!(stderr.contains("reduction)"));
    assert_no_host_path_leak(&stderr, &dir);
}

#[cfg(unix)]
#[test]
fn test_21_non_utf8_filenames_deterministic_injective_warnings() {
    use std::os::unix::ffi::OsStrExt;

    let dir = TempDir::new("non_utf8_names");
    dir.write_project_godot("config_version=5\n");
    dir.write_file(
        "scenes/main.tscn",
        "[gd_scene format=3]\n[node name=\"Main\" type=\"Node\"]\n",
    );
    let scripts_dir = dir.mkdir("scripts");

    let file_a = scripts_dir.join(OsStr::from_bytes(b"bad_\x80.gd"));
    let file_b = scripts_dir.join(OsStr::from_bytes(b"bad_\xff.gd"));

    // Some non-Linux Unix filesystems (e.g., macOS APFS) reject non-UTF-8 filenames at the kernel
    // level; on Linux and Android, creation must succeed strictly.
    if let Err(err) = fs::write(&file_a, b"extends Node\n") {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        panic!("expected Linux/Android filesystem to allow non-UTF-8 filename: {err}");
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        {
            let _ = err;
            return;
        }
    }
    fs::write(&file_b, b"extends Node\n").expect("write second non-UTF-8 file");

    let bad_dir = dir.path().join(OsStr::from_bytes(b"dir_\xfe"));
    fs::create_dir(&bad_dir).expect("create non-UTF-8 directory");
    fs::write(bad_dir.join("ignored.gd"), b"extends Node\n").expect("write inside non-UTF-8 dir");

    let g1 = index_godot(dir.path());
    let g2 = index_godot(dir.path());
    assert_eq!(g1, g2, "non-UTF-8 diagnostics must be deterministic");
    assert!(!g1.complete);

    let file_warnings: Vec<&Diagnostic> = g1
        .diagnostics
        .iter()
        .filter(|d| {
            d.code == DiagnosticCode::ParseWarning && d.message.contains("non-UTF-8 filename")
        })
        .collect();
    assert_eq!(
        file_warnings.len(),
        2,
        "expected 2 distinct non-UTF-8 filename ParseWarnings: {:?}",
        g1.diagnostics
    );
    assert_ne!(
        file_warnings[0].file, file_warnings[1].file,
        "distinct non-UTF-8 filenames must map to distinct deterministic identifiers"
    );
    assert_eq!(file_warnings[0].file, "res://scripts/bad_\\x80.gd");
    assert_eq!(file_warnings[1].file, "res://scripts/bad_\\xff.gd");

    let dir_warnings: Vec<&Diagnostic> = g1
        .diagnostics
        .iter()
        .filter(|d| d.code == DiagnosticCode::ParseWarning && d.message.contains("non-UTF-8 name"))
        .collect();
    assert_eq!(dir_warnings.len(), 1);
    assert_eq!(dir_warnings[0].file, "res://dir_\\xfe");

    for diag in &g1.diagnostics {
        assert!(
            !diag.file.contains('\u{FFFD}'),
            "placeholder must never use U+FFFD replacement char: {}",
            diag.file
        );
    }

    let compact = format_compact(&g1);
    let json = format_json(&g1).expect("format json");
    assert_no_host_path_leak(&compact, &dir);
    assert_no_host_path_leak(&json, &dir);
}

#[test]
fn test_22_ignored_directories_and_cli_out_with_stats() {
    let dir = TempDir::new("ignored_and_out");
    let project_root = dir.mkdir("project");

    let proj_godot = "config_version=5\n";
    let main_tscn = concat!(
        "[gd_scene load_steps=2 format=3]\n",
        "[ext_resource type=\"Script\" path=\"res://scripts/real.gd\" id=\"1\"]\n",
        "[node name=\"Main\" type=\"Node\"]\n",
        "script = ExtResource(\"1\")\n",
    );
    let real_gd = "extends Node\n";

    dir.write_file("project/project.godot", proj_godot);
    dir.write_file("project/scenes/main.tscn", main_tscn);
    dir.write_file("project/scripts/real.gd", real_gd);

    // Place invalid/broken files inside all 5 ignored directories; none may be indexed.
    let broken_gd = "extends Node\nconst X = preload(\"res://does/not/exist.tscn\")\n";
    dir.write_file("project/.git/hooks.gd", broken_gd);
    dir.write_file("project/.godot/cached.tscn", "[gd_scene format=3]\n");
    dir.write_file("project/.import/imported.tres", "[gd_resource format=3]\n");
    dir.write_file("project/node_modules/pkg/index.gd", broken_gd);
    dir.write_file("project/target/debug/out.gd", broken_gd);

    let graph = index_godot(&project_root);
    assert!(graph.complete);
    assert!(
        graph.diagnostics.is_empty(),
        "files inside ignored directories must be excluded completely: {:?}",
        graph.diagnostics
    );

    let expected_bytes = proj_godot.len() + main_tscn.len() + real_gd.len();
    let expected_chars =
        proj_godot.chars().count() + main_tscn.chars().count() + real_gd.chars().count();
    assert_eq!(graph.stats.indexed_files, 3);
    assert_eq!(graph.stats.raw_bytes, expected_bytes);
    assert_eq!(graph.stats.raw_chars, expected_chars);

    for ignored in [".git", ".godot", ".import", "node_modules", "target"] {
        assert!(
            !graph.nodes.iter().any(|n| n.id.contains(ignored)),
            "ignored dir '{ignored}' leaked into graph nodes: {:?}",
            graph.nodes
        );
    }

    // CLI `--out <FILE>` writes map to file, keeps stdout empty, and writes `--stats` to stderr.
    let out_file = dir.join("map_output.txt");
    let (code, stdout, stderr) = run_cli_os([
        OsStr::new("scenemap"),
        OsStr::new("map"),
        project_root.as_os_str(),
        OsStr::new("--out"),
        out_file.as_os_str(),
        OsStr::new("--stats"),
    ])
    .expect("run map --out --stats");
    assert_eq!(code, 0);
    assert!(
        stdout.is_empty(),
        "stdout must be empty when --out is used, got: {stdout}"
    );
    assert!(stderr.contains("Raw indexed files: 3 files"));
    assert!(stderr.contains("Heuristic ~chars/4 estimate"));

    let written = fs::read_to_string(&out_file).expect("read output map file");
    let expected_compact = format_compact(&graph);
    assert_eq!(written, expected_compact);
}

#[test]
fn test_23_tscn_multiline_properties_brackets_and_utf8_bom() {
    let dir = TempDir::new("tscn_multiline_bom");
    dir.write_project_godot("\u{FEFF}config_version=5\n");
    dir.write_file("scripts/ok.gd", "\u{FEFF}extends Node2D\n");
    dir.write_file(
        "scenes/complex.tscn",
        concat!(
            "\u{FEFF}[gd_scene load_steps=2 format=3]\n",
            "[ext_resource type=\"Script\" path=\"res://scripts/ok.gd\" id=\"1_ok\"]\n",
            "[node name=\"Arena\" type=\"Node2D\" groups=[\"levels\", \"playable\"]]\n",
            "script = ExtResource(\"1_ok\") ; inline comment\n",
            "description = \"line one\n",
            "[node name=\\\"FakeNode\\\" type=\\\"Node\\\"]\n",
            "ExtResource(\\\"999_fake\\\")\n",
            "line four\"\n",
            "items = [\n",
            "    ExtResource(\"1_ok\"),\n",
            "]\n",
        ),
    );

    let graph = index_godot(dir.path());
    assert!(graph.complete);
    assert!(
        graph.diagnostics.is_empty(),
        "multiline string and BOM must parse cleanly without false diagnostics: {:?}",
        graph.diagnostics
    );
    assert!(find_node(
        &graph,
        "res://scenes/complex.tscn::Arena",
        NodeKind::SceneNode
    )
    .is_some());
    assert!(find_node(
        &graph,
        "res://scenes/complex.tscn::Arena/FakeNode",
        NodeKind::SceneNode
    )
    .is_none());
    assert!(has_edge(
        &graph,
        "res://scenes/complex.tscn::Arena",
        "res://scripts/ok.gd",
        EdgeKind::ScriptAttachment,
        None,
    ));
}

#[test]
fn test_24_project_godot_counted_once_and_main_scene_diagnostics() {
    // Broken main_scene sets entry_point and emits BrokenReference at exact line;
    // project.godot itself is counted exactly once in ProjectStats.
    let dir_broken = TempDir::new("main_scene_broken");
    let cfg_broken = concat!(
        "config_version=5\n",
        "[application]\n",
        "run/main_scene=\"res://scenes/missing_main.tscn\"\n",
    );
    dir_broken.write_project_godot(cfg_broken);

    let graph_broken = index_godot(dir_broken.path());
    assert!(graph_broken.complete);
    assert_eq!(graph_broken.stats.indexed_files, 1);
    assert_eq!(graph_broken.stats.raw_bytes, cfg_broken.len());
    assert_eq!(graph_broken.stats.raw_chars, cfg_broken.chars().count());
    assert_eq!(
        graph_broken.entry_point.as_deref(),
        Some("res://scenes/missing_main.tscn")
    );
    let broken = diagnostics_by_code(&graph_broken, DiagnosticCode::BrokenReference);
    assert_eq!(broken.len(), 1);
    assert_eq!(broken[0].file, "res://project.godot");
    assert_eq!(broken[0].line, Some(3));

    // Escaping main_scene leaves entry_point as None and emits PathEscapesRoot.
    let dir_escape = TempDir::new("main_scene_escape");
    dir_escape.write_project_godot(concat!(
        "config_version=5\n",
        "[application]\n",
        "run/main_scene=\"res://../evil.tscn\"\n",
    ));
    let graph_escape = index_godot(dir_escape.path());
    assert!(graph_escape.complete);
    assert_eq!(graph_escape.entry_point, None);
    let escapes = diagnostics_by_code(&graph_escape, DiagnosticCode::PathEscapesRoot);
    assert_eq!(escapes.len(), 1);
    assert_eq!(escapes[0].file, "res://project.godot");
    assert_eq!(escapes[0].line, Some(3));
}

#[test]
fn test_25_malformed_section_reset_and_single_quoted_header_ext_resource() {
    let dir = TempDir::new("audit_regressions");
    dir.write_project_godot(concat!(
        "config_version=5\n",
        "[autoload]\n",
        "RealAuto=\"*res://scripts/real_auto.gd\"\n",
        "[unclosed_section\n",
        "NotAnAutoload=\"*res://scripts/should_not_be_autoload.gd\"\n",
    ));
    dir.write_file("scripts/real_auto.gd", "extends Node\n");
    dir.write_file(
        "scenes/child.tscn",
        "[gd_scene format=3]\n[node name=\"Child\" type=\"Node2D\"]\n",
    );
    dir.write_file(
        "scenes/parent.tscn",
        concat!(
            "[gd_scene load_steps=2 format=3]\n",
            "[ext_resource type=\"PackedScene\" path=\"res://scenes/child.tscn\" id=\"id with space\"]\n",
            "[node name=\"Root\" type=\"Node2D\"]\n",
            "[node name=\"Spawn\" parent=\".\" instance=ExtResource('id with space')]\n",
        ),
    );

    let graph = index_godot(dir.path());
    assert!(graph.complete);

    // Keys after a malformed section header must NOT be misattributed to [autoload].
    assert!(find_node(&graph, "autoload::RealAuto", NodeKind::Autoload).is_some());
    assert!(find_node(&graph, "autoload::NotAnAutoload", NodeKind::Autoload).is_none());
    let warnings = diagnostics_by_code(&graph, DiagnosticCode::ParseWarning);
    assert_eq!(warnings.len(), 1);
    assert_eq!(warnings[0].file, "res://project.godot");
    assert_eq!(warnings[0].line, Some(4));

    // Single-quoted ExtResource('id with space') in [node] header must resolve cleanly.
    assert!(has_edge(
        &graph,
        "res://scenes/parent.tscn::Root/Spawn",
        "res://scenes/child.tscn",
        EdgeKind::Instantiates,
        None,
    ));
    assert!(diagnostics_by_code(&graph, DiagnosticCode::BrokenReference).is_empty());
    assert!(diagnostics_by_code(&graph, DiagnosticCode::InvalidResourceId).is_empty());
}

#[test]
fn test_26_instanced_editable_children_and_inherited_scenes() {
    let dir = TempDir::new("instanced_editable_children");
    dir.write_project_godot("config_version=5\n");
    dir.write_bytes("models/robot.glb", b"glTF");
    dir.write_file(
        "gui/pause_menu.tscn",
        concat!(
            "[gd_scene format=3]\n",
            "[node name=\"PauseMenu\" type=\"Control\"]\n",
            "[node name=\"ColorRect\" type=\"ColorRect\" parent=\".\"]\n",
            "[node name=\"VBoxContainer\" type=\"VBoxContainer\" parent=\"ColorRect\"]\n",
        ),
    );
    // Case A: Editable children & added descendants under an instanced child node.
    dir.write_file(
        "player/player.tscn",
        concat!(
            "[gd_scene load_steps=2 format=3]\n",
            "[ext_resource type=\"PackedScene\" path=\"res://models/robot.glb\" id=\"1_glb\"]\n",
            "[node name=\"Player\" type=\"CharacterBody3D\"]\n",
            "[node name=\"Model\" parent=\".\" instance=ExtResource(\"1_glb\")]\n",
            "[node name=\"Skeleton3D\" parent=\"Model/Skeleton\" index=\"0\"]\n",
            "[node name=\"CoinCount\" type=\"Label3D\" parent=\"Model/Skeleton\" index=\"1\"]\n",
            "[node name=\"Parallax\" type=\"Label3D\" parent=\"Model/Skeleton/CoinCount\"]\n",
            "[node name=\"BadEscape\" type=\"Node\" parent=\"Model/../Bad\"]\n",
        ),
    );
    // Case B: Inherited scene (root has instance=...) with child added under inherited path + signal.
    dir.write_file(
        "gui/pause_menu_singleplayer.tscn",
        concat!(
            "[gd_scene format=3]\n",
            "[ext_resource type=\"PackedScene\" path=\"res://gui/pause_menu.tscn\" id=\"1_base\"]\n",
            "[node name=\"PauseMenu\" instance=ExtResource(\"1_base\")]\n",
            "[node name=\"SplitscreenButton\" type=\"Button\" parent=\"ColorRect/VBoxContainer\" index=\"3\"]\n",
            "[connection signal=\"pressed\" from=\"ColorRect/VBoxContainer/SplitscreenButton\" to=\".\" method=\"_on_splitscreen_pressed\"]\n",
        ),
    );

    let graph = index_godot(dir.path());
    assert!(graph.complete);

    // Editable children under instanced Model resolve cleanly.
    assert!(find_node(
        &graph,
        "res://player/player.tscn::Player/Model/Skeleton/Skeleton3D",
        NodeKind::SceneNode,
    )
    .is_some());
    assert!(find_node(
        &graph,
        "res://player/player.tscn::Player/Model/Skeleton/CoinCount/Parallax",
        NodeKind::SceneNode,
    )
    .is_some());

    // Invalid relative segment under instanced node STILL emits ParseWarning.
    let warnings = diagnostics_by_code(&graph, DiagnosticCode::ParseWarning);
    assert_eq!(
        warnings.len(),
        1,
        "only the invalid relative segment parent='Model/../Bad' should warn: {:?}",
        warnings
    );
    assert_eq!(warnings[0].file, "res://player/player.tscn");
    assert_eq!(warnings[0].line, Some(8));

    // Inherited scene child and its signal connection resolve cleanly with zero warnings.
    assert!(find_node(
        &graph,
        "res://gui/pause_menu_singleplayer.tscn::PauseMenu/ColorRect/VBoxContainer/SplitscreenButton",
        NodeKind::SceneNode,
    )
    .is_some());
    assert!(has_edge(
        &graph,
        "res://gui/pause_menu_singleplayer.tscn::PauseMenu/ColorRect/VBoxContainer/SplitscreenButton",
        "res://gui/pause_menu_singleplayer.tscn::PauseMenu",
        EdgeKind::SignalConnection,
        Some("signal=pressed;method=_on_splitscreen_pressed"),
    ));
}

fn run_mcp_session(input: &str) -> Vec<serde_json::Value> {
    let mut out_buf: Vec<u8> = Vec::new();
    serve_stdio(std::io::Cursor::new(input.as_bytes()), &mut out_buf)
        .expect("MCP stdio session must succeed");
    let raw = String::from_utf8(out_buf).expect("MCP output must be valid UTF-8");
    raw.lines()
        .map(|line| {
            serde_json::from_str::<serde_json::Value>(line)
                .unwrap_or_else(|e| panic!("MCP output line is not valid JSON: {e}\nline: {line}"))
        })
        .collect()
}

#[test]
fn test_27_normalize_inspect_target_and_validation() {
    assert_eq!(
        normalize_inspect_target("res://scripts/player.gd"),
        "res://scripts/player.gd"
    );
    assert_eq!(
        normalize_inspect_target("  res://./scripts/player.gd  "),
        "res://scripts/player.gd"
    );
    assert_eq!(
        normalize_inspect_target("res:///scripts/player.gd"),
        "res://scripts/player.gd"
    );
    assert_eq!(
        normalize_inspect_target("player/player.gd"),
        "res://player/player.gd"
    );
    assert_eq!(
        normalize_inspect_target("./scripts/main.gd"),
        "res://scripts/main.gd"
    );
    assert_eq!(
        normalize_inspect_target("/scripts/main.gd"),
        "res://scripts/main.gd"
    );
    assert_eq!(
        normalize_inspect_target("autoload::GameManager"),
        "autoload::GameManager"
    );
    assert_eq!(
        normalize_inspect_target("  autoload::GameManager  "),
        "autoload::GameManager"
    );

    let graph = ProjectGraph::new("godot4");
    for bad in [
        "",
        "   ",
        "res://",
        "autoload::",
        r"scripts\player.gd",
        r"res://scripts\player.gd",
        "../secret.gd",
        "res://scripts/../secret.gd",
        "scenes/a.tscn::Root/../Other",
    ] {
        assert!(
            format_inspect(&graph, bad).is_err(),
            "expected format_inspect to reject invalid target '{bad}'"
        );
    }
}

#[test]
fn test_28_format_inspect_scene_script_autoload_and_suggestions() {
    let dir = TempDir::new("format_inspect");
    dir.write_project_godot(
        r#"config_version=5

[application]
run/main_scene="res://scenes/level.tscn"

[autoload]
GameManager="*res://scripts/game_manager.gd"
"#,
    );
    dir.write_file("scripts/game_manager.gd", "extends Node\n");
    dir.write_file(
        "scripts/player.gd",
        r#"class_name PlayerActor
extends CharacterBody2D

signal health_changed

const MISSING = preload("res://scenes/missing_fx.tscn")
"#,
    );
    dir.write_file(
        "scenes/player.tscn",
        r#"[gd_scene load_steps=2 format=3]
[ext_resource type="Script" path="res://scripts/player.gd" id="1_p"]
[node name="Player" type="CharacterBody2D"]
script = ExtResource("1_p")
"#,
    );
    dir.write_file(
        "scenes/level.tscn",
        r#"[gd_scene load_steps=2 format=3]
[ext_resource type="PackedScene" path="res://scenes/player.tscn" id="1_pl"]
[node name="Level" type="Node2D"]
[node name="Hero" parent="." instance=ExtResource("1_pl")]
[node name="Goal" type="Area2D" parent="."]
[connection signal="body_entered" from="Goal" to="." method="_on_goal_entered"]
"#,
    );

    let graph = index_godot(dir.path());

    // Inspect script via relative path without res://
    let script_report = format_inspect(&graph, "scripts/player.gd").expect("inspect player.gd");
    assert_no_host_path_leak(&script_report, &dir);
    assert!(script_report.contains(
        "# scenemap inspect | target: res://scripts/player.gd | kind: Script | engine: godot4 | complete: true"
    ));
    assert!(script_report.contains("class_name=PlayerActor"));
    assert!(script_report.contains("extends=CharacterBody2D"));
    assert!(script_report.contains("## Incoming (Reverse Dependencies)"));
    assert!(script_report.contains("[ExtResource] res://scenes/player.tscn"));
    assert!(script_report.contains("[ScriptAttachment] res://scenes/player.tscn::Player"));
    assert!(script_report.contains("## Diagnostics"));
    assert!(script_report.contains("BrokenReference"));

    // Inspect scene: verifies Scene Nodes, Scene Signals, and Outgoing (including SceneNode Instantiates)
    let scene_report = format_inspect(&graph, "res://scenes/level.tscn").expect("inspect level");
    assert!(scene_report.contains("## Scene Nodes"));
    assert!(scene_report.contains("- Level [Node2D]"));
    assert!(scene_report.contains("- Level/Hero inst=res://scenes/player.tscn"));
    assert!(scene_report.contains("## Scene Signals"));
    assert!(scene_report.contains("- Level/Goal --[body_entered -> _on_goal_entered]--> Level"));
    assert!(scene_report.contains("## Outgoing"));
    assert!(scene_report.contains("[ExtResource] -> res://scenes/player.tscn"));
    assert!(scene_report.contains("[Instantiates] Level/Hero -> res://scenes/player.tscn"));

    // Inspect autoload by bare name fallback and explicit autoload:: prefix
    let autoload_bare = format_inspect(&graph, "GameManager").expect("inspect bare autoload");
    let autoload_explicit =
        format_inspect(&graph, "autoload::GameManager").expect("inspect explicit autoload");
    assert_eq!(autoload_bare, autoload_explicit);
    assert!(autoload_bare.contains("target: autoload::GameManager | kind: Autoload"));
    assert!(autoload_bare.contains("[AutoloadTarget] -> res://scripts/game_manager.gd"));

    // Missing target returns deterministic suggestions and excludes SceneNodes without '::'
    let err = format_inspect(&graph, "player").unwrap_err().to_string();
    assert!(err.contains("Did you mean:"), "unexpected error: {err}");
    assert!(
        err.contains("res://scenes/player.tscn") && err.contains("res://scripts/player.gd"),
        "expected player file suggestions in: {err}"
    );
    assert!(
        !err.contains("::Player"),
        "suggestions must exclude SceneNode when query has no '::': {err}"
    );
}

#[test]
fn test_29_mcp_initialize_negotiation_ping_and_tools_list() {
    let input = concat!(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"test","version":"1.0"}}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":2,"method":"initialize","params":{"protocolVersion":"2099-01-01"}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":0,"method":"ping"}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":"list-1","method":"tools/list"}"#,
        "\n",
    );

    let responses = run_mcp_session(input);
    // Notification must produce ZERO responses -> exactly 4 responses for 4 requests.
    assert_eq!(responses.len(), 4, "responses: {responses:?}");

    // 1. Supported protocolVersion echoed
    assert_eq!(responses[0]["id"], 1);
    assert_eq!(responses[0]["result"]["protocolVersion"], "2025-11-25");
    assert_eq!(responses[0]["result"]["serverInfo"]["name"], "scenemap");
    assert_eq!(
        responses[0]["result"]["serverInfo"]["version"],
        env!("CARGO_PKG_VERSION")
    );
    assert!(responses[0]["result"]["capabilities"]["tools"].is_object());
    assert!(responses[0]["result"]["instructions"]
        .as_str()
        .unwrap()
        .contains("scenemap_inspect"));

    // 2. Unsupported protocolVersion falls back to 2025-03-26
    assert_eq!(responses[1]["id"], 2);
    assert_eq!(responses[1]["result"]["protocolVersion"], "2025-03-26");

    // 3. ping with numeric id 0
    assert_eq!(responses[2]["id"], 0);
    assert_eq!(responses[2]["result"], serde_json::json!({}));

    // 4. tools/list schema & readOnlyHint annotations
    assert_eq!(responses[3]["id"], "list-1");
    let tools = responses[3]["result"]["tools"]
        .as_array()
        .expect("tools array");
    let names: Vec<&str> = tools
        .iter()
        .map(|t| t["name"].as_str().expect("tool name"))
        .collect();
    assert_eq!(
        names,
        vec!["scenemap_map", "scenemap_check", "scenemap_inspect"]
    );

    for tool in tools {
        assert_eq!(tool["annotations"]["readOnlyHint"], true);
        assert_eq!(tool["annotations"]["destructiveHint"], false);
        assert_eq!(tool["annotations"]["idempotentHint"], true);
        assert_eq!(tool["annotations"]["openWorldHint"], false);
        assert_eq!(tool["inputSchema"]["type"], "object");
        assert_eq!(tool["inputSchema"]["additionalProperties"], false);
    }
    assert_eq!(
        tools[2]["inputSchema"]["required"],
        serde_json::json!(["target"])
    );
}

#[test]
fn test_30_mcp_tools_call_map_and_check() {
    let dir = TempDir::new("mcp_map_check");
    dir.write_project_godot("config_version=5\n");
    dir.write_file(
        "scenes/main.tscn",
        r#"[gd_scene load_steps=2 format=3]
[ext_resource type="Script" path="res://scripts/missing.gd" id="1_bad"]
[node name="Main" type="Node"]
script = ExtResource("1_bad")
"#,
    );
    let path_str = dir.path().to_string_lossy().to_string();

    let reqs = [
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "scenemap_map",
                "arguments": { "path": path_str, "format": "compact", "include_stats": true }
            }
        }),
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "scenemap_map",
                "arguments": { "path": path_str, "format": "json" }
            }
        }),
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "scenemap_check",
                "arguments": { "path": path_str, "format": "text" }
            }
        }),
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "scenemap_check",
                "arguments": { "path": path_str, "format": "json" }
            }
        }),
    ];
    let mut input = String::new();
    for r in &reqs {
        input.push_str(&serde_json::to_string(r).unwrap());
        input.push('\n');
    }

    let responses = run_mcp_session(&input);
    assert_eq!(responses.len(), 4);

    // 1. compact + stats
    assert_eq!(responses[0]["result"]["isError"], false);
    let compact_text = responses[0]["result"]["content"][0]["text"]
        .as_str()
        .unwrap();
    assert_no_host_path_leak(compact_text, &dir);
    assert!(compact_text.contains("# scenemap v"));
    assert!(compact_text.contains("\n---\nRaw indexed files:"));

    // 2. json map
    assert_eq!(responses[1]["result"]["isError"], false);
    let json_text = responses[1]["result"]["content"][0]["text"]
        .as_str()
        .unwrap();
    assert_no_host_path_leak(json_text, &dir);
    let parsed_graph: serde_json::Value =
        serde_json::from_str(json_text).expect("scenemap_map json must be valid JSON");
    assert_eq!(parsed_graph["engine"], "godot4");
    assert_eq!(parsed_graph["complete"], true);

    // 3. check text
    assert_eq!(responses[2]["result"]["isError"], false);
    let check_text = responses[2]["result"]["content"][0]["text"]
        .as_str()
        .unwrap();
    assert_no_host_path_leak(check_text, &dir);
    assert!(check_text.contains("BrokenReference"));
    assert!(check_text.contains("res://scripts/missing.gd"));

    // 4. check json
    assert_eq!(responses[3]["result"]["isError"], false);
    let check_json_text = responses[3]["result"]["content"][0]["text"]
        .as_str()
        .unwrap();
    assert_no_host_path_leak(check_json_text, &dir);
    let parsed_diag: serde_json::Value =
        serde_json::from_str(check_json_text).expect("scenemap_check json must be valid JSON");
    assert_eq!(parsed_diag["errors"], 1);
}

#[test]
fn test_31_mcp_tools_call_inspect_relative_path() {
    let dir = TempDir::new("mcp_inspect_rel");
    dir.write_project_godot("config_version=5\n");
    dir.write_file("scripts/player.gd", "extends CharacterBody2D\n");
    dir.write_file(
        "scenes/player.tscn",
        r#"[gd_scene load_steps=2 format=3]
[ext_resource type="Script" path="res://scripts/player.gd" id="1_p"]
[node name="Player" type="CharacterBody2D"]
script = ExtResource("1_p")
"#,
    );
    let req = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 10,
        "method": "tools/call",
        "params": {
            "name": "scenemap_inspect",
            "arguments": {
                "path": dir.path().to_string_lossy().to_string(),
                "target": "scripts/player.gd"
            }
        }
    });
    let input = format!("{}\n", serde_json::to_string(&req).unwrap());
    let responses = run_mcp_session(&input);
    assert_eq!(responses.len(), 1);
    assert_eq!(responses[0]["id"], 10);
    assert_eq!(responses[0]["result"]["isError"], false);

    let text = responses[0]["result"]["content"][0]["text"]
        .as_str()
        .unwrap();
    assert_no_host_path_leak(text, &dir);
    assert!(text.contains("target: res://scripts/player.gd | kind: Script"));
    assert!(text.contains("## Incoming (Reverse Dependencies)"));
    assert!(text.contains("[ScriptAttachment] res://scenes/player.tscn::Player"));
}

#[test]
fn test_32_mcp_stateless_call_without_prior_initialize() {
    let dir = TempDir::new("mcp_stateless");
    dir.write_project_godot("config_version=5\n");
    dir.write_file(
        "scenes/main.tscn",
        "[gd_scene format=3]\n[node name=\"Main\" type=\"Node\"]\n",
    );
    let req = serde_json::json!({
        "jsonrpc": "2.0",
        "id": "stateless-1",
        "method": "tools/call",
        "params": {
            "name": "scenemap_map",
            "arguments": {
                "path": dir.path().to_string_lossy().to_string(),
                "include_stats": false
            }
        }
    });
    let input = format!("{}\n", serde_json::to_string(&req).unwrap());
    let responses = run_mcp_session(&input);
    assert_eq!(responses.len(), 1);
    assert_eq!(responses[0]["id"], "stateless-1");
    assert_eq!(responses[0]["result"]["isError"], false);
    let text = responses[0]["result"]["content"][0]["text"]
        .as_str()
        .unwrap();
    assert!(text.contains("res://scenes/main.tscn"));
    assert!(!text.contains("Raw indexed files:"));
}

#[test]
fn test_33_mcp_error_handling_and_strict_ndjson_framing() {
    let dir = TempDir::new("mcp_errors");
    dir.write_project_godot("config_version=5\n");
    dir.write_file("scripts/only.gd", "extends Node\n");

    let missing_target_req = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 5,
        "method": "tools/call",
        "params": {
            "name": "scenemap_inspect",
            "arguments": {
                "path": dir.path().to_string_lossy().to_string(),
                "target": "scripts/does_not_exist.gd"
            }
        }
    });

    let input = format!(
        "\n   \n{{not valid json\n\
         {{\"jsonrpc\":\"1.0\",\"id\":1,\"method\":\"ping\"}}\n\
         {{\"jsonrpc\":\"1.0\",\"method\":\"ping\"}}\n\
         {{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"unknown/method\"}}\n\
         {{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/call\",\"params\":{{}}}}\n\
         {{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"tools/call\",\"params\":{{\"name\":\"nonexistent_tool\"}}}}\n\
         {}\n",
        serde_json::to_string(&missing_target_req).unwrap()
    );

    let mut out_buf: Vec<u8> = Vec::new();
    serve_stdio(std::io::Cursor::new(input.as_bytes()), &mut out_buf).expect("serve_stdio ok");
    let raw = String::from_utf8(out_buf).expect("valid utf-8");

    // Every non-empty line must be a single valid JSON-RPC object (strict NDJSON framing).
    let lines: Vec<&str> = raw.lines().collect();
    assert_eq!(lines.len(), 6, "raw output:\n{raw}");
    let responses: Vec<serde_json::Value> = lines
        .iter()
        .map(|l| serde_json::from_str(l).expect("valid single-line JSON"))
        .collect();

    // 1. Parse error -32700 with id: null
    assert_eq!(responses[0]["id"], serde_json::Value::Null);
    assert_eq!(responses[0]["error"]["code"], -32700);

    // 2. Invalid Request -32600 (with id: 1); invalid notification without id was ignored
    assert_eq!(responses[1]["id"], 1);
    assert_eq!(responses[1]["error"]["code"], -32600);

    // 3. Unknown method -32601
    assert_eq!(responses[2]["id"], 2);
    assert_eq!(responses[2]["error"]["code"], -32601);

    // 4. tools/call missing name -32602
    assert_eq!(responses[3]["id"], 3);
    assert_eq!(responses[3]["error"]["code"], -32602);

    // 5. tools/call unknown tool -32602
    assert_eq!(responses[4]["id"], 4);
    assert_eq!(responses[4]["error"]["code"], -32602);

    // 6. Domain error (missing inspect target) -> JSON-RPC result with isError: true
    assert_eq!(responses[5]["id"], 5);
    assert_eq!(responses[5]["result"]["isError"], true);
    let err_text = responses[5]["result"]["content"][0]["text"]
        .as_str()
        .unwrap();
    assert!(err_text.starts_with("Error: "), "unexpected: {err_text}");
    assert!(err_text.contains("not found"));
}

#[test]
fn test_34_cli_mcp_print_config_all_clients() {
    let cases = [
        ("claude", "claude mcp add scenemap -- scenemap mcp"),
        ("codex", "[mcp_servers.scenemap]"),
        ("cursor", ".cursor/mcp.json"),
        ("agy", "mcp_config.json"),
        ("opencode", "https://opencode.ai/config.json"),
        ("generic", "\"mcpServers\""),
    ];

    for (client, expected_snippet) in cases {
        let (code, stdout, stderr) = run_cli_os(["scenemap", "mcp", "--print-config", client])
            .expect("run mcp print-config");
        assert_eq!(code, 0, "client {client} failed");
        assert!(
            stderr.is_empty(),
            "client {client} wrote to stderr: {stderr}"
        );
        assert!(
            stdout.contains(expected_snippet),
            "client {client} output missing '{expected_snippet}':\n{stdout}"
        );
        assert!(
            stdout.contains("scenemap"),
            "client {client} output missing 'scenemap':\n{stdout}"
        );
    }
}
