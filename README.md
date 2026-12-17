# Scenemap

[![CI](https://github.com/Pedrinfnf/scenemap/actions/workflows/ci.yml/badge.svg)](https://github.com/Pedrinfnf/scenemap/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![MSRV: 1.80](https://img.shields.io/badge/MSRV-1.80-orange.svg)](Cargo.toml)

Fast, deterministic, offline-first Rust CLI that indexes game projects into ultra-compact, AI-optimized architecture maps and catches broken references without launching the game engine.

- **Built for AI coding agents**: Distills scenes, node hierarchies, signal wiring, autoloads, scripts, and resources into a single dense text or JSON graph—cutting context token overhead dramatically compared to feeding raw project files into an LLM.
- **Deterministic & reproducible**: Sorted, deduplicated output with normalized forward-slash `res://` IDs and zero timestamps or absolute host paths.
- **Offline static diagnostics**: Detects broken references, invalid paths, root-escaping paths/symlinks, invalid `ExtResource` IDs, orphaned scripts, and parse warnings in milliseconds.
- **Zero native bloat**: Pure Rust (MSRV `1.80`) with zero C/C++ or OpenSSL dependencies, running cleanly on Linux, macOS, Windows, and Android Termux (ARM64).

## Supported Engines

| Engine | Version | Status | Indexed Files |
| --- | --- | --- | --- |
| **Godot 4** (`godot4`) | v0.1.0 | Supported | `project.godot`, `.tscn`, `.tres`, `.gd` |
| **Roblox / Luau** | v0.2.0+ | Planned | Core `EngineAdapter` trait & registry ready |
| **Minecraft Bedrock** | v0.2.0+ | Planned | Core `EngineAdapter` trait & registry ready |

## Installation

Requires Rust **1.80** or newer (`cargo`).

### Build from source

```bash
cargo build --release
# Release binary: ./target/release/scenemap
```

### Install locally

```bash
cargo install --path .
```

## CLI Reference

### `scenemap map [PATH]`

Generates a deterministic architecture and dependency map for the project at `PATH` (defaults to `.`).

| Flag | Default | Description |
| --- | --- | --- |
| `--format <compact\|json>` | `compact` | Output format (`compact` LLM-friendly text or pretty-printed `json`). |
| `--stats` | off | Print heuristic token reduction statistics to **`stderr` only** (keeps `stdout` clean for piping and `--format json`). |
| `--out <FILE>` | stdout | Write the generated map to `<FILE>` instead of `stdout` (`--stats` still prints to `stderr`). |

**Examples:**

```bash
# Print a compact map for the current directory
scenemap map

# Print a compact map with heuristic token savings on stderr
scenemap map ./my-godot-game --stats

# Emit valid JSON to stdout while still seeing stats on stderr
scenemap map ./my-godot-game --format json --stats > project-graph.json

# Write the compact map directly to a file for an AI agent
scenemap map ./my-godot-game --out SCENEMAP.txt --stats
```

### `scenemap check [PATH]`

Validates project references and emits sorted diagnostics for the project at `PATH` (defaults to `.`).

| Flag | Default | Description |
| --- | --- | --- |
| `--format <text\|json>` | `text` | Diagnostic output format (`text` or pretty-printed `json`). |
| `--strict` | off | Exit with status code `1` if **any** error or warning diagnostic is present. |

**Exit Codes (`scenemap check`):**

| Condition | Default (`scenemap check`) | Strict (`scenemap check --strict`) |
| --- | :---: | :---: |
| `0` errors, `0` warnings | `0` | `0` |
| `0` errors, `>= 1` warning (e.g., `OrphanedScript`, `ParseWarning`) | `0` | `1` |
| `>= 1` error (e.g., `BrokenReference`, `InvalidPath`, `PathEscapesRoot`, `InvalidResourceId`) | `1` | `1` |
| Fatal runtime error (e.g., unreadable path, undetected or ambiguous engine) | `1` | `1` |

*(Invalid CLI flag usage exits non-zero via `clap`.)*

**Examples:**

```bash
# Check references (fails only on errors)
scenemap check ./my-godot-game

# Fail CI on any warning or error, with machine-readable JSON output
scenemap check ./my-godot-game --strict --format json
```

## Sample Output

### Compact Map (`scenemap map ./my-game --stats`)

**stdout:**

```text
# scenemap v0.1.0 | engine: godot4 | complete: true
entry: res://scenes/main.tscn

## Autoloads
- AudioManager [disabled] -> res://scripts/audio_manager.gd
- GameState [enabled] -> res://scripts/game_state.gd

## Scenes
- res://scenes/main.tscn
  ext: res://scenes/player.tscn, res://scripts/hud.gd, res://scripts/main.gd
  nodes:
    Main [Node2D] script=res://scripts/main.gd
    Main/HUD [CanvasLayer] script=res://scripts/hud.gd
    Main/Player inst=res://scenes/player.tscn
  signals:
    Main/Player --[health_changed -> _on_player_health_changed]--> Main/HUD
- res://scenes/player.tscn
  ext: res://scripts/player.gd
  nodes:
    Player [CharacterBody2D] script=res://scripts/player.gd
    Player/Hurtbox [Area2D]
  signals:
    Player/Hurtbox --[area_entered -> _on_hurtbox_area_entered]--> Player

## Scripts
- res://scripts/audio_manager.gd (extends Node)
- res://scripts/game_state.gd (extends Node) signals=[score_updated]
- res://scripts/hud.gd (extends CanvasLayer)
- res://scripts/main.gd (extends Node2D) preload=[res://scenes/player.tscn]
- res://scripts/player.gd (class Player : CharacterBody2D) signals=[died, health_changed] load=[res://resources/player_stats.tres]
- res://scripts/player_stats.gd (class PlayerStats : Resource)
- res://scripts/unused_helper.gd (extends RefCounted)

## Resources
- res://resources/player_stats.tres ext=[res://scripts/player_stats.gd]

## Diagnostics (errors: 1, warnings: 1)
- [ERROR BrokenReference] res://scenes/main.tscn:4: Referenced resource 'res://scenes/missing_boss.tscn' does not exist
- [WARN OrphanedScript] res://scripts/unused_helper.gd: Script 'res://scripts/unused_helper.gd' is not referenced by any scene, resource, script, or autoload
```

*(Empty sections—including `## Diagnostics` on clean projects—are omitted automatically.)*

**stderr (`--stats`):**

```text
Raw indexed files: 11 files (~18,400 est. tokens) -> Map: ~428 est. tokens (97.7% reduction)
Note: Heuristic ~chars/4 estimate; raw size counts indexed project files only (project.godot, .tscn, .tres, .gd) excluding ignored directories.
```

> **How `--stats` is calculated:**
> - Token counts are a fast, tokenizer-free heuristic: `ceil(chars / 4)` (`~chars/4`) computed over Unicode scalar characters.
> - Raw totals count **only successfully indexed project files** (`project.godot`, `.tscn`, `.tres`, `.gd`), excluding ignored directories (`.git`, `.godot`, `.import`, `node_modules`, `target`) as well as non-indexed binary assets and skipped/unreadable files.

### Diagnostics Text (`scenemap check ./my-game`)

With issues:

```text
[ERROR BrokenReference] res://scenes/main.tscn:4: Referenced resource 'res://scenes/missing_boss.tscn' does not exist
[WARN OrphanedScript] res://scripts/unused_helper.gd: Script 'res://scripts/unused_helper.gd' is not referenced by any scene, resource, script, or autoload
Summary: 1 error(s), 1 warning(s), complete=true
```

When clean:

```text
OK: 0 errors, 0 warnings (engine: godot4, complete: true)
```

## Real-World Godot 4 Benchmarks

Measured with `scenemap map <project> --stats` and `scenemap check <project>` against official projects from [`godotengine/godot-demo-projects`](https://github.com/godotengine/godot-demo-projects):

| Demo Project | Indexed Files | Raw Est. Tokens (`~chars/4`) | Compact Map Est. Tokens | Reduction | Diagnostics |
| --- | :---: | :---: | :---: | :---: | --- |
| `2d/dodge_the_creeps` | 9 | ~4,358 | ~618 | **85.8%** | `0` errors, `0` warnings |
| `3d/platformer` | 26 | ~49,116 | ~2,829 | **94.2%** | `0` errors, `0` warnings |
| `2d/platformer` | 30 | ~39,160 | ~5,207 | **86.7%** | `0` errors, `1` warning (`OrphanedScript` on `res://level/level.gd`, verified unreferenced) |

*Token counts are heuristic `~chars/4` estimates (`ceil(chars / 4)`) computed across successfully indexed project files (`project.godot`, `.tscn`, `.tres`, `.gd`) excluding ignored directories.*

## Parser Scope & v0.1.0 Limitations

Scenemap v0.1.0 is an intentionally focused static indexer for Godot 4 text project files (`project.godot`, `.tscn`, `.tres`, `.gd`).

### What is out of scope in v0.1.0

- **Dynamic runtime paths**: Expressions such as `load(base_dir + name)`, variables, formatted strings, dictionaries/arrays of paths, or `ResourceLoader.load(...)` with non-literal arguments are not evaluated and are intentionally ignored. Only static single-string-literal `preload("res://...")` and `load("res://...")` calls are indexed.
- **Binary Godot formats & import metadata**: Binary `.scn` and `.res` files and `.import` metadata files are not parsed. Standalone `uid://` references without a `res://` path are not resolved via `.import`/UID caches (and are flagged as `InvalidPath` where a `res://` path is expected).
- **Full GDScript AST, type inference, and macro evaluation**: Scenemap uses a lightweight stateful tokenizer (correctly skipping `#` comments and single/double/triple-quoted strings) rather than a full compiler AST; it does not resolve inherited class graphs, dynamic `connect(...)` calls, or runtime metaprogramming.

### Safety & Traversal Guardrails

- **10 MiB per-file safety cap**: Individual project files up to exactly `10 MiB` (`10,485,760` bytes) are indexed. Any indexed file larger than `10 MiB` (or containing invalid UTF-8) is skipped gracefully with a single `ParseWarning` and sets `complete: false`.
- **Symlink containment policy**: Directory traversal runs with `follow_links(false)` and skips symlink entries so internal symlinks are never double-indexed and external trees are never walked. Referenced `res://` paths are resolved component-by-component against the canonical project root (resolving relative symlinks relative to the symlink's parent directory); paths that escape the project root emit `PathEscapesRoot`, while symlink cycles or symlink depth > `40` emit `ParseWarning`.
- **Ignored directories**: `.git`, `.godot`, `.import`, `node_modules`, and `target` are always excluded from traversal and stats.

## Android Termux (ARM64) Local Verification

GitHub Actions does not provide a native Android Termux (`aarch64`) runner—CI validates Linux, Windows, macOS, and Rust `1.80.0` MSRV on hosted runners. Because Scenemap has zero native/C/OpenSSL dependencies, it compiles and runs natively inside Termux on Android ARM64.

Run the full verification suite and a real end-to-end Godot 4 smoke test in `$TMPDIR` on Termux:

```bash
# 1. Verify formatting, lints, tests, and release build
cargo fmt --check
cargo clippy -- -D warnings
cargo test --locked
cargo build --release

# 2. Smoke-test the release binary on a Godot 4 fixture in $TMPDIR
FIXTURE="$TMPDIR/scenemap-smoke"
rm -rf "$FIXTURE"
mkdir -p "$FIXTURE/scenes" "$FIXTURE/scripts" "$FIXTURE/resources"

cat > "$FIXTURE/project.godot" <<'EOF'
config_version=5

[application]
config/name="SmokeGame"
run/main_scene="res://scenes/main.tscn"

[autoload]
GameState="*res://scripts/game_state.gd"
EOF

cat > "$FIXTURE/scripts/game_state.gd" <<'EOF'
extends Node
signal score_changed(value: int)
EOF

cat > "$FIXTURE/scripts/player.gd" <<'EOF'
class_name Player
extends CharacterBody2D
signal damaged(amount: int)
const STATS = preload("res://resources/stats.tres")
EOF

cat > "$FIXTURE/resources/stats.tres" <<'EOF'
[gd_resource type="Resource" format=3]

[resource]
max_hp = 100
EOF

cat > "$FIXTURE/scenes/main.tscn" <<'EOF'
[gd_scene load_steps=2 format=3]

[ext_resource type="Script" path="res://scripts/player.gd" id="1"]

[node name="Main" type="Node2D"]

[node name="Player" type="CharacterBody2D" parent="."]
script = ExtResource("1")
EOF

./target/release/scenemap map "$FIXTURE" --stats
./target/release/scenemap check "$FIXTURE" --strict
rm -rf "$FIXTURE"
```

## License

Licensed under the [MIT License](LICENSE).
