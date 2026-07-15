//! `multiplex run` — the core loop entrypoint.
//!
//! Phase 0 scaffold: bring up the local MCP server, spawn one headless Claude
//! orchestrator wired to it, and pump its normalized events onto the bus + into
//! SQLite. This proves the spine end-to-end (spec Section 12, Phase 0). The
//! interactive orchestrator, worktree executors, and gate modes land in Phase 1.

use std::sync::Arc;

use anyhow::Result;
use tracing::info;

use crate::bus::Bus;
use crate::config::{Config, Provider};
use crate::contracts::Role;
use crate::db::Db;
use crate::mcp;
use crate::paths::Layout;
use crate::providers::{McpConnection, ProviderAdapter, SpawnSpec, claude::ClaudeAdapter};
use crate::sink::EventSink;

const DEFAULT_PROMPT: &str = "You are the multiplex orchestrator running a Phase 0 smoke test. \
    First call the `campaign_status` tool. Then call `record_milestone` with title \
    'phase-0 smoke', kind 'checkpoint', and an assessment of whether the multiplex spine is \
    working end-to-end. Keep it to those two tool calls, then stop.";

pub async fn run(
    layout: &Layout,
    task: Option<String>,
    roadmap: bool,
    prompt: Option<String>,
) -> Result<()> {
    let config = Config::load(layout.root())?;

    // Phase 0 supports the Claude orchestrator only.
    let model = config.model_for(&Role::Orchestrator);
    if model.provider != Provider::Claude {
        anyhow::bail!(
            "orchestrator is configured as {model}, but Phase 0 supports only Claude. \
             The Codex adapter lands in Phase 4."
        );
    }
    if roadmap || task.is_some() {
        info!("roadmap/task selection lands in Phase 1; running the orchestrator prompt directly");
    }

    let db = Db::open(&layout.state_db()).await?;
    let bus = Bus::new();
    let sink = EventSink::new(db, bus);

    // Bring up the shared MCP control surface first, so the orchestrator can
    // connect to it on launch.
    let server = mcp::serve(sink.clone(), layout.ledger_dir()).await?;

    let spec = SpawnSpec {
        role: Role::Orchestrator,
        cwd: layout.root().to_path_buf(),
        prompt: prompt.unwrap_or_else(|| DEFAULT_PROMPT.to_string()),
        mcp: McpConnection {
            url: server.url.clone(),
            token: server.token.clone(),
        },
        tier: model.tier,
    };

    let adapter: Arc<dyn ProviderAdapter> = Arc::new(ClaudeAdapter);

    println!(
        "multiplex run — orchestrator ({model}) wired to {}",
        server.url
    );
    println!("Tip: `multiplex status --follow` in another terminal to watch the event bus.\n");

    crate::supervisor::spawn_and_pump(adapter, spec, sink).await?;

    println!(
        "\nOrchestrator session finished. See `multiplex status` and `multiplex ledger show`."
    );
    Ok(())
}
