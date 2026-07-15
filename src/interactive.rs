//! Interactive orchestrator session (spec Section 4, 6.1).
//!
//! `multiplex run` with no roadmap is "just a well-supervised orchestrator
//! session": a real interactive `claude` attached to your terminal, wired to
//! multiplex's MCP control surface so you get campaign memory (ledger),
//! milestones, and — via `spawn_executor` — worktree-isolated executors that
//! open PRs, all while the core keeps the ledger and status behind the scenes.
//!
//! In this mode multiplex does not parse the orchestrator's stream (it owns the
//! TUI); observability for the orchestrator comes through the MCP tools it
//! calls. That is exactly why the control surface is provider-agnostic and
//! hook-independent (spec Section 3.3).

use anyhow::{Context, Result};
use tokio::process::Command;

use crate::config::{Config, Provider};
use crate::contracts::Role;
use crate::mcp::McpServer;
use crate::paths::Layout;
use crate::providers::claude::mcp_config_json;

pub async fn run_interactive(layout: &Layout, config: &Config, server: &McpServer) -> Result<()> {
    let model = config.model_for(&Role::Orchestrator);
    if model.provider != Provider::Claude {
        anyhow::bail!(
            "interactive orchestrator supports only Claude in Phase 1 (Codex lands in Phase 4)."
        );
    }

    println!("multiplex — interactive orchestrator ({model})");
    println!(
        "MCP tools available: spawn_executor, record_milestone, ledger_append, ledger_query, \
         campaign_status, request_approval."
    );
    println!("Executors run in worktrees and open draft PRs; the ledger and status update in the");
    println!("background. Exit the session (Ctrl-D) to stop multiplex.\n");

    // Interactive `claude` inherits the terminal's stdio (tokio's default), so
    // the user drives it directly. No --dangerously-skip-permissions: the human
    // is in the loop and approves tool calls.
    let status = Command::new("claude")
        .current_dir(layout.root())
        .arg("--mcp-config")
        .arg(mcp_config_json(&server.url, &server.token))
        .arg("--strict-mcp-config")
        .status()
        .await
        .context("launching interactive claude orchestrator")?;

    println!(
        "\nOrchestrator session ended ({}). See `multiplex status` and `multiplex ledger show`.",
        status.code().map(|c| format!("exit {c}")).unwrap_or_else(|| "signal".into())
    );
    Ok(())
}
