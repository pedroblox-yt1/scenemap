# AGENTS.md

Engineering guidelines for AI coding agents contributing to `scenemap`.

## Project Overview & Repository Structure

`scenemap` is a fast, deterministic, offline-first Rust CLI (Edition 2021, MSRV `1.80`) that statically indexes game projects into AI-optimized architecture/dependency maps and detects broken or unsafe references without launching the game engine.

```text
.
├── Cargo.toml                      # Package metadata, 6 pure-Rust deps, release profile
├── Cargo.lock                      # Committed MSRV-1.80-compatible lockfile (version = 3)
├── install.sh                      # POSIX installer for Linux, macOS, and Android Termux
├── install.ps1                     # Windows PowerShell installer with SHA-256 verification
├── .github/workflows/
│   ├── ci.yml                      # Cross-platform CI matrix + MSRV 1.80.0 gate
│   └── release.yml                 # Tagged release builds (5 targets) + SHA256SUMS.txt + GitHub Release
└── src/
    ├── main.rs                     # clap CLI (`map`, `check`, `mcp`), `run_cli` stdout/stderr wiring, ExitCode
    ├── mcp.rs                      # Universal stdio MCP server (JSON-RPC 2.0 NDJSON) + `--print-config` snippets
    ├── graph.rs                    # Engine-agnostic ProjectGraph, Node/Edge/Diagnostic types, normalize(), check_exit_code()
    ├── adapter.rs                  # EngineAdapter trait and strict AdapterRegistry
    ├── adapters/
    │   ├── mod.rs                  # Adapter module exports and default_registry()
    │   └── godot.rs                # Godot 4 indexer (project.godot, .tscn, .tres, .gd, PathResolver, OrphanedScript)
    ├── formatter.rs                # Deterministic compact/JSON map, inspect & diagnostics renderers + heuristic token stats
    └── tests.rs                    # Unit & integration test suite (loaded via `#[cfg(test)] mod tests;` in src/main.rs)
```

## Dependency & MSRV 1.80 Policy

- **Pure Rust only**: Current direct dependencies are strictly limited to `anyhow`, `clap` (`derive`), `regex`, `serde` (`derive`), `serde_json`, and `walkdir`.
- **Zero C / C++ / OpenSSL / native-system crates**: Never introduce crates requiring `cc`, `bindgen`, OpenSSL, `pkg-config`, or platform-specific native toolchains. Keep builds portable across Linux, macOS, Windows, and Android Termux (ARM64).
- **Avoid extra dev-dependencies**: Use `std` primitives (e.g., RAII temp-dir helpers in `src/tests.rs`) rather than pulling in `tempfile` or `libc`.
- **Scoped `regex` usage**: Keep `regex` compiled lazily via `std::sync::OnceLock` for scoped `.tscn`/`.tres` attribute/property slices. Do **not** replace the stateful `.gd` tokenizer with naive full-file regexes.
- **MSRV 1.80 `Cargo.lock` regeneration**: Whenever `Cargo.toml` dependencies change, regenerate and verify an MSRV-1.80-compatible lockfile (keeping all resolved crates within Rust 1.80 compatibility):
  ```bash
  cargo --config 'resolver.incompatible-rust-versions="fallback"' update
  cargo --config 'resolver.incompatible-rust-versions="fallback"' check
  ```
- **Rust 1.80 language guardrails** — do **NOT** use post-1.80 language or `std` features:
  - No **let-chains** (`if let Some(a) = x && cond` — Rust 1.88+): use nested `if let` or `match`.
  - No **`Option::is_none_or`** (Rust 1.82+): use `map_or(true, ...)` or `match`. (`Option::is_some_and` is Rust 1.70 and safe.)
  - No **`#[expect(...)]`** (Rust 1.81+): use `#[allow(...)]` only when strictly justified.
  - No **`std::io::ErrorKind::NotADirectory`** (Rust 1.83+): check `!meta.is_dir()` explicitly instead.

## Core Invariants

Every change and every new adapter must preserve these invariants:

1. **Strict Determinism**:
   - Use `BTreeMap` / `BTreeSet` for any ordered emission or aggregation; never depend on `HashMap`/`HashSet` iteration order.
   - Normalize all resource IDs and diagnostic `file` fields to forward slashes (`res://...`), preserving spaces and Unicode characters; reject backslashes (`\`) in `res://` references as `DiagnosticCode::InvalidPath` identically on all OSes.
   - Always finish indexing with `ProjectGraph::normalize()` so nodes, edges, and diagnostics are canonically sorted and deduplicated.
   - Emit **zero** timestamps, dates, or absolute host filesystem paths anywhere in `ProjectGraph`, formatted maps, JSON reports, or diagnostics (including `WalkDir` errors and non-UTF-8 filenames, which use deterministic injective relative placeholders).
2. **`ProjectGraph.complete` Coverage Semantics**:
   - `complete` starts `true` and means *every discoverable project file was read and scanned*.
   - Set `complete = false` **only** when indexing coverage is incomplete: `WalkDir` traversal/permission errors, skipped non-UTF-8 files/directories, files exceeding the 10 MiB cap, unreadable files, invalid UTF-8 contents, or unexpected I/O errors during symlink containment checks.
   - Keep `complete = true` for ordinary static analysis findings (malformed config/syntax `ParseWarning`, `BrokenReference`, `InvalidPath`, `PathEscapesRoot`, `InvalidResourceId`, invalid `.tscn` parents/connections, symlink cycle/depth warnings, `OrphanedScript`).
3. **10 MiB Bounded File Reading**:
   - Enforce `MAX_FILE_BYTES = 10 * 1024 * 1024` (10 MiB).
   - Check `fs::metadata(path)?.len() > MAX_FILE_BYTES` upfront **and** bound the read via `Read::take(MAX_FILE_BYTES + 1)` (rejecting `(buf.len() as u64) > MAX_FILE_BYTES`) to handle growing or special files safely.
   - Exact `10 MiB` files are allowed; `10 MiB + 1` bytes or larger emit a single `ParseWarning`, set `complete = false`, and skip the file.
   - `ProjectStats` (`indexed_files`, `raw_bytes`, `raw_chars`) counts only successfully read project files (`project.godot` counted once, plus `.tscn`, `.tres`, `.gd`), excluding ignored directories (`.git`, `.godot`, `.import`, `node_modules`, `target`).
4. **Component-Based Symlink Containment**:
   - Traverse with `WalkDir::new(&canonical_root).follow_links(false)` and skip symlink entries during directory discovery (never double-index internal symlinks or walk external trees).
   - Resolve referenced paths lexically first (rejecting empty/whitespace/NUL/control/`\`/non-`res://`/empty-segment/root paths as `InvalidPath`, and lexical `..` above root as `PathEscapesRoot`).
   - Verify filesystem containment step-by-step with `fs::symlink_metadata` and `fs::read_link`, resolving relative symlinks against the symlink's parent directory (never the project root) and checking `Path::starts_with(&canonical_root)` (component-based, preventing sibling-prefix bypasses like `project-external/` vs `project/`). Guard symlink cycles and `MAX_SYMLINK_DEPTH = 40` with `ParseWarning`.
5. **Strict `AdapterRegistry` Ambiguity Failure**:
   - `AdapterRegistry::detect` runs `detect(root)` across all registered adapters.
   - `0` matches -> bail (`No supported game engine detected at ...`).
   - `1` match -> return that adapter.
   - `>1` matches -> bail (`Ambiguous game engine project at ...: matched multiple adapters (...)`) with sorted adapter names. Never silently pick the first adapter.
6. **CLI Stream & Exit-Code Separation**:
   - `scenemap map --stats` writes heuristic stats exclusively to `stderr` (never `stdout`, preserving valid JSON when combined with `--format json`).
   - `scenemap check` exits using `ProjectGraph::check_exit_code(strict)`: `0` on warnings without `--strict`, `1` on any error (or on any warning when `--strict` is set).
7. **MCP `stdio` Protocol Invariant**:
   - `scenemap mcp` MUST keep `stdout` strictly single-line JSON-RPC 2.0 NDJSON: always serialize responses with `serde_json::to_string` followed by `\n` and `flush()`—never pretty-print, never log or emit non-JSON-RPC output to `stdout`, and never send a response for notifications (messages without an `id`).
   - Keep MCP zero-extra-dependency: implement protocol framing and tool dispatch purely with the existing crates (`std`, `anyhow`, `clap`, `serde`, `serde_json`), adding zero new dependencies to `Cargo.toml`.

## Adding v0.2.0+ Engine Adapters

To add a new engine (e.g., Roblox/Luau via Rojo `default.project.json`, or Minecraft Bedrock packs):

1. Create `src/adapters/<engine>.rs` and implement `crate::adapter::EngineAdapter` (`Send + Sync`):
   - `name(&self) -> &'static str`: stable lowercase engine identifier (e.g., `"roblox"`, `"bedrock"`).
   - `detect(&self, root: &Path) -> bool`: crisp, low-ambiguity root marker check.
   - `index(&self, root: &Path) -> anyhow::Result<ProjectGraph>`: uphold every invariant above (10 MiB bounded read, `follow_links(false)`, ignored dirs, component-based containment, forward-slash relative IDs, accurate `ProjectStats` & `complete`, and final `graph.normalize()`).
2. Export the module and register `Box::new(...)` in `default_registry()` inside `src/adapters/mod.rs`.
3. Reuse existing `NodeKind`, `EdgeKind`, and `DiagnosticCode` variants in `src/graph.rs` where possible; if new variants are required, update `src/formatter.rs` while keeping compact output deterministic and omitting empty sections.
4. Add focused unit/integration tests in `src/tests.rs` covering parsing, broken references, containment, determinism, and `AdapterRegistry` multi-engine ambiguity detection.

## Mandatory Verification Gate

Run all three checks locally before finishing any task or opening a PR:

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

When modifying `Cargo.toml` or `Cargo.lock`, also verify `cargo test --locked` to match CI.
