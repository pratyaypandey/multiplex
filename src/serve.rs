//! `multiplex serve` — run the control surface standalone (spec Section 3.3).
//!
//! multiplex supervises the vendor CLIs it *spawns*; it cannot adopt an
//! already-running external agent. The bridge is the MCP control surface: an
//! agent that connects to it and calls `record_milestone` / `ledger_append` /
//! etc. feeds the same SQLite state the observers read. `serve` brings that
//! surface up on a stable port, prints the exact config to point `codex`/`claude`
//! at it, optionally starts the secretary, and stays up so the writer can draft
//! afterward. Read-only w.r.t. your agent — it never drives it.

use anyhow::Result;

use crate::bus::Bus;
use crate::config::Config;
use crate::db::Db;
use crate::mcp;
use crate::paths::Layout;
use crate::providers::claude::mcp_config_json;
use crate::sink::EventSink;

pub async fn run(layout: &Layout, port: u16, dash: bool) -> Result<()> {
    let config = Config::load(layout.root())?;

    let db = Db::open(&layout.state_db()).await?;
    let bus = Bus::new();
    let sink = EventSink::new(db, bus);

    let server = mcp::serve_at(sink.clone(), layout.ledger_dir(), port).await?;
    let base = server.url.trim_end_matches("/mcp");

    println!("multiplex control surface is up.");
    println!("  MCP endpoint : {}", server.url);
    println!();
    println!("Point your agent at it, then (re)start the agent so it loads the server:");
    println!();
    println!("  codex:");
    println!("    codex exec --json -c 'mcp_servers.multiplex.url=\"{}\"' \\", server.url);
    println!("      -c experimental_use_rmcp_client=true \"<your task>\"");
    println!("    # or persist it:  codex mcp add multiplex --url {}", server.url);
    println!();
    println!("  claude:");
    println!("    claude --strict-mcp-config --mcp-config '{}'", mcp_config_json(&server.url, &server.token));
    println!();
    println!("Your agent's record_milestone / ledger_append / campaign_status calls");
    println!("now land here. Watch them with `multiplex status --follow`, and draft");
    println!("from them with `multiplex write --draft`.");
    println!("  health check : {base}/health");

    // Optionally bring up the secretary dashboard alongside the surface.
    if dash || config.observers.secretary {
        let layout = layout.clone();
        tokio::spawn(async move {
            if let Err(e) = crate::observers::secretary::serve(&layout, dash).await {
                tracing::warn!("secretary exited: {e:#}");
            }
        });
    }

    println!("\n(read-only; Ctrl-C to stop)");
    tokio::signal::ctrl_c().await.ok();
    println!("\nStopped.");
    Ok(())
}
