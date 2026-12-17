use crate::adapters::default_registry;
use crate::formatter;
use anyhow::{bail, Context, Result};
use clap::ValueEnum;
use serde_json::{json, Map, Value};
use std::io::{BufRead, Write};
use std::path::Path;

const SUPPORTED_PROTOCOL_VERSIONS: &[&str] =
    &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
const DEFAULT_PROTOCOL_VERSION: &str = "2025-03-26";

const SERVER_INSTRUCTIONS: &str = "Use scenemap_map first to map project architecture, scenemap_inspect to check incoming/outgoing dependencies before editing a file, and scenemap_check after edits to catch broken references.";

const ERR_PARSE: i64 = -32700;
const ERR_INVALID_REQUEST: i64 = -32600;
const ERR_METHOD_NOT_FOUND: i64 = -32601;
const ERR_INVALID_PARAMS: i64 = -32602;

/// Target AI client for `scenemap mcp --print-config <CLIENT>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum McpClient {
    Claude,
    Codex,
    Cursor,
    Agy,
    Opencode,
    Generic,
}

/// Renders copy-pasteable MCP setup instructions and configuration for the requested client.
pub fn render_client_config(client: McpClient) -> String {
    match client {
        McpClient::Claude => concat!(
            "# Claude Code CLI:\n",
            "claude mcp add scenemap -- scenemap mcp\n",
            "\n",
            "# Or add to .mcp.json:\n",
            "{\n",
            "  \"mcpServers\": {\n",
            "    \"scenemap\": {\n",
            "      \"command\": \"scenemap\",\n",
            "      \"args\": [\"mcp\"]\n",
            "    }\n",
            "  }\n",
            "}\n",
        )
        .to_string(),
        McpClient::Codex => concat!(
            "# OpenAI Codex CLI:\n",
            "codex mcp add scenemap -- scenemap mcp\n",
            "\n",
            "# Or add to ~/.codex/config.toml:\n",
            "[mcp_servers.scenemap]\n",
            "command = \"scenemap\"\n",
            "args = [\"mcp\"]\n",
        )
        .to_string(),
        McpClient::Cursor => concat!(
            "# Add to .cursor/mcp.json:\n",
            "{\n",
            "  \"mcpServers\": {\n",
            "    \"scenemap\": {\n",
            "      \"command\": \"scenemap\",\n",
            "      \"args\": [\"mcp\"]\n",
            "    }\n",
            "  }\n",
            "}\n",
        )
        .to_string(),
        McpClient::Agy => concat!(
            "# Add to Antigravity mcp_config.json:\n",
            "{\n",
            "  \"mcpServers\": {\n",
            "    \"scenemap\": {\n",
            "      \"command\": \"scenemap\",\n",
            "      \"args\": [\"mcp\"]\n",
            "    }\n",
            "  }\n",
            "}\n",
        )
        .to_string(),
        McpClient::Opencode => concat!(
            "# Add to opencode.json:\n",
            "{\n",
            "  \"$schema\": \"https://opencode.ai/config.json\",\n",
            "  \"mcp\": {\n",
            "    \"scenemap\": {\n",
            "      \"type\": \"local\",\n",
            "      \"command\": [\"scenemap\", \"mcp\"],\n",
            "      \"enabled\": true\n",
            "    }\n",
            "  }\n",
            "}\n",
        )
        .to_string(),
        McpClient::Generic => concat!(
            "{\n",
            "  \"mcpServers\": {\n",
            "    \"scenemap\": {\n",
            "      \"command\": \"scenemap\",\n",
            "      \"args\": [\"mcp\"]\n",
            "    }\n",
            "  }\n",
            "}\n",
        )
        .to_string(),
    }
}

/// Runs the universal stdio MCP server using single-line JSON-RPC 2.0 NDJSON framing.
pub fn serve_stdio<R: BufRead, W: Write>(mut reader: R, mut writer: W) -> Result<()> {
    let mut line = String::new();
    loop {
        line.clear();
        let bytes_read = reader
            .read_line(&mut line)
            .context("Failed to read JSON-RPC line from stdin")?;
        if bytes_read == 0 {
            break;
        }

        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let parsed: Value = match serde_json::from_str(trimmed) {
            Ok(val) => val,
            Err(err) => {
                let resp = jsonrpc_error(Value::Null, ERR_PARSE, format!("Parse error: {err}"));
                write_json_line(&mut writer, &resp)?;
                continue;
            }
        };

        let obj = match parsed.as_object() {
            Some(map) => map,
            None => {
                let resp = jsonrpc_error(
                    Value::Null,
                    ERR_INVALID_REQUEST,
                    "Invalid Request: expected JSON object".to_string(),
                );
                write_json_line(&mut writer, &resp)?;
                continue;
            }
        };

        let id = obj.get("id").cloned();
        let valid_version = obj.get("jsonrpc").and_then(Value::as_str) == Some("2.0");
        let method = obj
            .get("method")
            .and_then(Value::as_str)
            .filter(|m| !m.is_empty());

        let method = match (valid_version, method) {
            (true, Some(m)) => m,
            _ => {
                if let Some(req_id) = id {
                    let resp = jsonrpc_error(
                        req_id,
                        ERR_INVALID_REQUEST,
                        "Invalid Request: requires jsonrpc \"2.0\" and non-empty string method"
                            .to_string(),
                    );
                    write_json_line(&mut writer, &resp)?;
                }
                continue;
            }
        };

        // JSON-RPC notifications have no "id" field and must never receive a response.
        let req_id = match id {
            Some(id_val) => id_val,
            None => continue,
        };

        let params = obj.get("params");
        let response = dispatch_request(req_id, method, params);
        write_json_line(&mut writer, &response)?;
    }

    Ok(())
}

fn dispatch_request(id: Value, method: &str, params: Option<&Value>) -> Value {
    match method {
        "initialize" => handle_initialize(id, params),
        "ping" => jsonrpc_result(id, json!({})),
        "tools/list" => jsonrpc_result(id, build_tools_list()),
        "tools/call" => handle_tools_call(id, params),
        _ => jsonrpc_error(
            id,
            ERR_METHOD_NOT_FOUND,
            format!("Method not found: {method}"),
        ),
    }
}

fn handle_initialize(id: Value, params: Option<&Value>) -> Value {
    let requested = params
        .and_then(Value::as_object)
        .and_then(|p| p.get("protocolVersion"))
        .and_then(Value::as_str);

    let negotiated = match requested {
        Some(ver) if SUPPORTED_PROTOCOL_VERSIONS.contains(&ver) => ver,
        _ => DEFAULT_PROTOCOL_VERSION,
    };

    jsonrpc_result(
        id,
        json!({
            "protocolVersion": negotiated,
            "capabilities": {
                "tools": {}
            },
            "serverInfo": {
                "name": "scenemap",
                "version": env!("CARGO_PKG_VERSION")
            },
            "instructions": SERVER_INSTRUCTIONS
        }),
    )
}

fn build_tools_list() -> Value {
    let read_only_annotations = json!({
        "readOnlyHint": true,
        "destructiveHint": false,
        "idempotentHint": true,
        "openWorldHint": false
    });

    json!({
        "tools": [
            {
                "name": "scenemap_map",
                "description": "Index a game project statically and return a deterministic architecture and dependency map.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "Path to the game project directory (defaults to '.').",
                            "default": "."
                        },
                        "format": {
                            "type": "string",
                            "enum": ["compact", "json"],
                            "description": "Output format: 'compact' or 'json' (defaults to 'compact').",
                            "default": "compact"
                        },
                        "include_stats": {
                            "type": "boolean",
                            "description": "Append heuristic token reduction summary to compact output (defaults to true).",
                            "default": true
                        }
                    },
                    "additionalProperties": false
                },
                "annotations": read_only_annotations
            },
            {
                "name": "scenemap_check",
                "description": "Validate game project references and return deterministic static analysis diagnostics.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "Path to the game project directory (defaults to '.').",
                            "default": "."
                        },
                        "format": {
                            "type": "string",
                            "enum": ["text", "json"],
                            "description": "Output format: 'text' or 'json' (defaults to 'text').",
                            "default": "text"
                        }
                    },
                    "additionalProperties": false
                },
                "annotations": read_only_annotations
            },
            {
                "name": "scenemap_inspect",
                "description": "Inspect incoming reverse dependencies, outgoing references, scene structure, and diagnostics for a single scene, script, resource, scene node, or autoload.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "Path to the game project directory (defaults to '.').",
                            "default": "."
                        },
                        "target": {
                            "type": "string",
                            "description": "Target resource or autoload to inspect (accepts 'res://...', relative paths like 'player/player.gd', or 'autoload::Name')."
                        }
                    },
                    "required": ["target"],
                    "additionalProperties": false
                },
                "annotations": read_only_annotations
            }
        ]
    })
}

fn handle_tools_call(id: Value, params: Option<&Value>) -> Value {
    let params_obj = match params.and_then(Value::as_object) {
        Some(obj) => obj,
        None => {
            return jsonrpc_error(
                id,
                ERR_INVALID_PARAMS,
                "Invalid params: expected object with 'name'".to_string(),
            );
        }
    };

    let tool_name = match params_obj
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        Some(name) => name,
        None => {
            return jsonrpc_error(
                id,
                ERR_INVALID_PARAMS,
                "Invalid params: missing or empty string 'name'".to_string(),
            );
        }
    };

    let empty_args = Map::new();
    let args = match params_obj.get("arguments") {
        None | Some(Value::Null) => &empty_args,
        Some(Value::Object(map)) => map,
        Some(_) => {
            return jsonrpc_error(
                id,
                ERR_INVALID_PARAMS,
                "Invalid params: 'arguments' must be a JSON object".to_string(),
            );
        }
    };

    let outcome = match tool_name {
        "scenemap_map" => run_tool_map(args),
        "scenemap_check" => run_tool_check(args),
        "scenemap_inspect" => run_tool_inspect(args),
        _ => {
            return jsonrpc_error(id, ERR_INVALID_PARAMS, format!("Unknown tool: {tool_name}"));
        }
    };

    match outcome {
        Ok(text) => jsonrpc_result(
            id,
            json!({
                "content": [{ "type": "text", "text": text }],
                "isError": false
            }),
        ),
        Err(err) => jsonrpc_result(
            id,
            json!({
                "content": [{ "type": "text", "text": format!("Error: {err:#}") }],
                "isError": true
            }),
        ),
    }
}

fn run_tool_map(args: &Map<String, Value>) -> Result<String> {
    reject_unknown_args(args, &["path", "format", "include_stats"])?;
    let path = extract_optional_string(args, "path", ".")?;
    let format = extract_optional_string(args, "format", "compact")?;
    let include_stats = extract_optional_bool(args, "include_stats", true)?;

    let graph = default_registry().index(Path::new(&path))?;
    match format.as_str() {
        "compact" => {
            let mut rendered = formatter::format_compact(&graph);
            if include_stats {
                let est = formatter::compute_token_estimate(&graph.stats, &rendered);
                let summary = formatter::format_stats_summary(&est);
                rendered.push_str("\n---\n");
                rendered.push_str(&summary);
            }
            Ok(rendered)
        }
        "json" => formatter::format_json(&graph),
        other => bail!("Invalid 'format' argument '{other}': expected 'compact' or 'json'."),
    }
}

fn run_tool_check(args: &Map<String, Value>) -> Result<String> {
    reject_unknown_args(args, &["path", "format"])?;
    let path = extract_optional_string(args, "path", ".")?;
    let format = extract_optional_string(args, "format", "text")?;

    let graph = default_registry().index(Path::new(&path))?;
    match format.as_str() {
        "text" => Ok(formatter::format_diagnostics_text(&graph)),
        "json" => formatter::format_diagnostics_json(&graph),
        other => bail!("Invalid 'format' argument '{other}': expected 'text' or 'json'."),
    }
}

fn run_tool_inspect(args: &Map<String, Value>) -> Result<String> {
    reject_unknown_args(args, &["path", "target"])?;
    let path = extract_optional_string(args, "path", ".")?;
    let target = match args.get("target") {
        Some(Value::String(s)) => s.as_str(),
        Some(_) => bail!("Invalid 'target' argument: expected a string."),
        None => bail!("Missing required 'target' argument."),
    };

    let graph = default_registry().index(Path::new(&path))?;
    formatter::format_inspect(&graph, target)
}

fn reject_unknown_args(args: &Map<String, Value>, allowed: &[&str]) -> Result<()> {
    for key in args.keys() {
        if !allowed.contains(&key.as_str()) {
            bail!("Unknown argument '{key}'.");
        }
    }
    Ok(())
}

fn extract_optional_string(args: &Map<String, Value>, key: &str, default: &str) -> Result<String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(default.to_string()),
        Some(Value::String(s)) => Ok(s.clone()),
        Some(_) => bail!("Invalid '{key}' argument: expected a string."),
    }
}

fn extract_optional_bool(args: &Map<String, Value>, key: &str, default: bool) -> Result<bool> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => bail!("Invalid '{key}' argument: expected a boolean."),
    }
}

fn jsonrpc_result(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
    })
}

fn jsonrpc_error(id: Value, code: i64, message: String) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message
        }
    })
}

fn write_json_line<W: Write>(writer: &mut W, value: &Value) -> Result<()> {
    let serialized =
        serde_json::to_string(value).context("Failed to serialize JSON-RPC message")?;
    writer.write_all(serialized.as_bytes())?;
    writer.write_all(b"\n")?;
    writer.flush()?;
    Ok(())
}
