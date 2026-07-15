//! `multiplex run` — the core loop entrypoint (spec Section 4, 6.1).
//!
//! Brings up shared infrastructure (SQLite, the event bus, the local MCP
//! control surface) once, then dispatches:
//!   * `--roadmap` / `--task` → the autonomous orchestrator loop (fan out
//!     worktree executors, gate, open a PR stack).
//!   * `--prompt` → a single headless orchestrator turn (Phase 0 smoke).
//!   * no args → an interactive orchestrator session (Phase 1, `run_interactive`).

use anyhow::Result;

use crate::bus::Bus;
use crate::config::Config;
use crate::contracts::Role;
use crate::db::Db;
use crate::executor::ExecutorCtx;
use crate::interactive;
use crate::mcp;
use crate::orchestrator;
use crate::paths::Layout;
use crate::providers::{McpConnection, SpawnSpec, adapter_for};
use crate::sink::EventSink;

const SMOKE_PROMPT: &str = "You are the multiplex orchestrator running a Phase 0 smoke test. \
    First call the `campaign_status` tool. Then call `record_milestone` with title \
    'phase-0 smoke', kind 'checkpoint', and an assessment of whether the multiplex spine is \
    working end-to-end. Keep it to those two tool calls, then stop.";

pub async fn run(
    layout: &Layout,
    task: Option<String>,
    roadmap: bool,
    prompt: Option<String>,
) -> Result<()> {
    // Record this run's pid so `multiplex pause` can signal it to checkpoint.
    crate::pause::write_run_pid(layout);
    let result = run_inner(layout, task, roadmap, prompt).await;
    crate::pause::clear_run_pid(layout);
    result
}

async fn run_inner(
    layout: &Layout,
    task: Option<String>,
    roadmap: bool,
    prompt: Option<String>,
) -> Result<()> {
    let config = Config::load(layout.root())?;

    // Cap concurrent sessions across the fleet (spec Section 9).
    crate::governor::init_quota(config.executors.count as usize + 1);

    let db = Db::open(&layout.state_db()).await?;
    let bus = Bus::new();
    let sink = EventSink::new(db, bus);

    // The shared MCP control surface both the orchestrator and executors connect to.
    let server = mcp::serve(sink.clone(), layout.ledger_dir()).await?;
    let mcp_conn = McpConnection {
        url: server.url.clone(),
        token: server.token.clone(),
    };

    // Observers start only if enabled in config (spec Section 4); read-only and
    // never in the critical path.
    if config.observers.secretary {
        let layout = layout.clone();
        tokio::spawn(async move {
            if let Err(e) = crate::observers::secretary::serve(&layout, false).await {
                tracing::warn!("secretary exited: {e:#}");
            }
        });
    }

    // Autonomous orchestrator loop.
    if roadmap || task.is_some() {
        let writer_on = config.observers.writer;
        let ctx = ExecutorCtx {
            layout: layout.clone(),
            config: config.clone(),
            sink,
            mcp: mcp_conn,
        };
        let result = orchestrator::run_roadmap(ctx, task).await;
        // Writer maintenance is milestone-triggered and batched: refresh the
        // evidence ledger once the batch settles, never per-frame.
        if writer_on {
            let _ = crate::observers::writer::maintain(layout, &config).await;
        }
        return result;
    }

    // Single headless orchestrator turn (smoke / scripted).
    if let Some(prompt) = prompt {
        return single_orchestrator_turn(layout, &config, &sink, &mcp_conn, prompt).await;
    }

    // Interactive orchestrator session: install the executor pool so the
    // orchestrator's `spawn_executor` tool can fan out worktree executors.
    let ctx = ExecutorCtx {
        layout: layout.clone(),
        config: config.clone(),
        sink,
        mcp: mcp_conn,
    };
    let pool = crate::executor::ExecutorPool::new(ctx).await;
    let _ = server.pool.set(pool);
    interactive::run_interactive(layout, &config, &server).await
}

/// One headless orchestrator turn against a fixed prompt (used for smoke tests
/// and scripted runs).
async fn single_orchestrator_turn(
    layout: &Layout,
    config: &Config,
    sink: &EventSink,
    mcp: &McpConnection,
    prompt: String,
) -> Result<()> {
    let model = config.model_for(&Role::Orchestrator);
    let spec = SpawnSpec {
        role: Role::Orchestrator,
        cwd: layout.root().to_path_buf(),
        prompt: if prompt.is_empty() {
            SMOKE_PROMPT.to_string()
        } else {
            prompt
        },
        mcp: mcp.clone(),
        tier: model.tier,
    };

    println!("multiplex run — orchestrator ({model}) wired to {}", mcp.url);
    println!("Tip: `multiplex status --follow` in another terminal to watch the event bus.\n");
    crate::supervisor::spawn_and_pump(adapter_for(model.provider), spec, sink.clone()).await?;
    println!("\nOrchestrator session finished. See `multiplex status` and `multiplex ledger show`.");
    Ok(())
}
