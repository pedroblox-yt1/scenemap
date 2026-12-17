mod adapter;
mod adapters;
mod formatter;
mod graph;
mod mcp;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use std::fs::File;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Debug, Parser)]
#[command(
    name = "scenemap",
    version,
    about = "Fast, deterministic, offline-first CLI that indexes game projects into AI-optimized dependency maps and detects broken references."
)]
pub(crate) struct Cli {
    #[command(subcommand)]
    pub(crate) command: Commands,
}

#[derive(Debug, Subcommand)]
pub(crate) enum Commands {
    /// Generate a deterministic architecture and dependency map for a game project.
    Map {
        /// Path to the game project directory.
        #[arg(default_value = ".")]
        path: PathBuf,

        /// Output format for the generated project map.
        #[arg(long, value_enum, default_value_t = MapFormat::Compact)]
        format: MapFormat,

        /// Print heuristic token reduction statistics to stderr.
        #[arg(long)]
        stats: bool,

        /// Write the generated map to a file instead of stdout.
        #[arg(long, value_name = "FILE")]
        out: Option<PathBuf>,
    },
    /// Validate project references and emit diagnostics.
    Check {
        /// Path to the game project directory.
        #[arg(default_value = ".")]
        path: PathBuf,

        /// Output format for diagnostics.
        #[arg(long, value_enum, default_value_t = CheckFormat::Text)]
        format: CheckFormat,

        /// Exit with status code 1 if any error or warning diagnostic is present.
        #[arg(long)]
        strict: bool,
    },
    /// Run the stdio Model Context Protocol (MCP) server or print client setup config.
    Mcp {
        /// Print copy-pasteable MCP configuration for a specific AI client instead of starting the server.
        #[arg(long, value_enum)]
        print_config: Option<mcp::McpClient>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum MapFormat {
    Compact,
    Json,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum CheckFormat {
    Text,
    Json,
}

pub(crate) fn run_cli(cli: Cli, stdout: &mut dyn Write, stderr: &mut dyn Write) -> Result<i32> {
    let registry = adapters::default_registry();

    match cli.command {
        Commands::Map {
            path,
            format,
            stats,
            out,
        } => {
            let graph = registry.index(&path)?;
            let rendered = match format {
                MapFormat::Compact => formatter::format_compact(&graph),
                MapFormat::Json => formatter::format_json(&graph)?,
            };

            if let Some(out_path) = out {
                let mut file = File::create(&out_path).with_context(|| {
                    format!("Failed to create output file {}", out_path.display())
                })?;
                write_with_newline(&mut file, &rendered).with_context(|| {
                    format!("Failed to write map output to {}", out_path.display())
                })?;
                file.flush().with_context(|| {
                    format!("Failed to flush output file {}", out_path.display())
                })?;
            } else {
                write_with_newline(stdout, &rendered)
                    .context("Failed to write map output to stdout")?;
            }

            if stats {
                let estimate = formatter::compute_token_estimate(&graph.stats, &rendered);
                let summary = formatter::format_stats_summary(&estimate);
                write_with_newline(stderr, &summary)
                    .context("Failed to write stats summary to stderr")?;
            }

            Ok(0)
        }
        Commands::Check {
            path,
            format,
            strict,
        } => {
            let graph = registry.index(&path)?;
            let rendered = match format {
                CheckFormat::Text => formatter::format_diagnostics_text(&graph),
                CheckFormat::Json => formatter::format_diagnostics_json(&graph)?,
            };
            write_with_newline(stdout, &rendered)
                .context("Failed to write diagnostics output to stdout")?;
            Ok(graph.check_exit_code(strict))
        }
        Commands::Mcp { print_config } => {
            if let Some(client) = print_config {
                let config = mcp::render_client_config(client);
                write_with_newline(stdout, &config)
                    .context("Failed to write MCP client configuration to stdout")?;
            } else {
                let stdin = io::stdin();
                mcp::serve_stdio(stdin.lock(), stdout)?;
            }
            Ok(0)
        }
    }
}

fn write_with_newline(writer: &mut dyn Write, content: &str) -> io::Result<()> {
    writer.write_all(content.as_bytes())?;
    if !content.ends_with('\n') {
        writer.write_all(b"\n")?;
    }
    Ok(())
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let mut stdout = io::stdout().lock();
    let mut stderr = io::stderr().lock();

    let exit_code = match run_cli(cli, &mut stdout, &mut stderr) {
        Ok(code) => {
            let code_u8 = u8::try_from(code).unwrap_or(1);
            ExitCode::from(code_u8)
        }
        Err(err) => {
            let _ = writeln!(stderr, "Error: {err:#}");
            ExitCode::from(1)
        }
    };

    let _ = stdout.flush();
    let _ = stderr.flush();
    exit_code
}

#[cfg(test)]
mod tests;
