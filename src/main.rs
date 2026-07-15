//! multiplex — a Rust supervisor for AI coding agents (see OVERVIEW.md).

mod acceptance;
mod attach;
mod bus;
mod cli;
mod config;
mod contracts;
mod db;
mod executor;
mod gate;
mod gh;
mod governor;
mod interactive;
mod ledger;
mod mcp;
mod observers;
mod orchestrator;
mod paths;
mod pause;
mod profiler;
mod providers;
mod run;
mod serve;
mod sink;
mod status;
mod supervisor;
mod util;
mod worktree;

use anyhow::Result;
use clap::Parser;

use cli::{Cli, Command, LedgerCmd};
use config::Config;
use db::Db;
use paths::Layout;

#[tokio::main]
async fn main() -> Result<()> {
    // Structured logging to stderr; the event stream itself goes to the bus/DB,
    // not the logger. RUST_LOG controls verbosity.
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("multiplex=info,warn")),
        )
        .with_writer(std::io::stderr)
        .init();

    let cli = Cli::parse();
    let cwd = std::env::current_dir()?;

    match cli.command {
        Command::Init { reconfigure } => cmd_init(&cwd, reconfigure).await,
        Command::Status { follow } => {
            let layout = Layout::discover(&cwd);
            require_initialized(&layout)?;
            status::run(&layout, follow).await
        }
        Command::Ledger { cmd } => cmd_ledger(&cwd, cmd).await,
        Command::Run {
            task,
            roadmap,
            prompt,
        } => {
            let layout = Layout::discover(&cwd);
            require_initialized(&layout)?;
            run::run(&layout, task, roadmap, prompt).await
        }
        Command::Pause => {
            let layout = Layout::discover(&cwd);
            require_initialized(&layout)?;
            pause::pause(&layout).await
        }
        Command::Resume => {
            let layout = Layout::discover(&cwd);
            require_initialized(&layout)?;
            pause::resume(&layout).await
        }
        Command::Serve { port, dash } => {
            let layout = Layout::discover(&cwd);
            require_initialized(&layout)?;
            serve::run(&layout, port, dash).await
        }
        Command::Dash => {
            let layout = Layout::discover(&cwd);
            require_initialized(&layout)?;
            observers::secretary::serve(&layout, true).await
        }
        Command::Attach { role } => {
            let layout = Layout::discover(&cwd);
            require_initialized(&layout)?;
            attach::run(&layout, &role).await
        }
        Command::Write { draft } => {
            let layout = Layout::discover(&cwd);
            require_initialized(&layout)?;
            let config = Config::load(layout.root())?;
            if draft {
                observers::writer::draft(&layout, &config).await
            } else {
                let ev = observers::writer::maintain(&layout, &config).await?;
                println!(
                    "Maintained paper/ — {} claim(s), {} figure(s), {} section stub(s).",
                    ev.claims.len(),
                    ev.figures.len(),
                    5
                );
                Ok(())
            }
        }
    }
}

/// `init` — profile the repo, propose a config, persist it. Idempotent.
async fn cmd_init(root: &std::path::Path, reconfigure: bool) -> Result<()> {
    let layout = Layout::new(root);

    if Config::exists(root) && !reconfigure {
        println!(
            "Already initialized at {}. Re-run with --reconfigure to re-elicit.",
            layout.config().display()
        );
        return Ok(());
    }

    let profile = profiler::profile(root);
    println!("Profiled {} from:", root.display());
    if profile.sources.is_empty() {
        println!("  (no README/ROADMAP/CLAUDE.md/docs found — using defaults)");
    } else {
        for s in &profile.sources {
            println!("  · {s}");
        }
    }

    let config = profiler::config_from_profile(&profile);
    println!("\nProposed config:");
    println!("  project.kind      = {}", config.project.kind);
    if !config.project.goal.is_empty() {
        println!("  project.goal      = {}", config.project.goal);
    }
    println!("  executors.count   = {}", config.executors.count);
    println!("  gate.mode         = {:?}", config.gate.mode);
    println!(
        "  autonomy.never    = [{}]",
        config.autonomy.never.join(", ")
    );
    println!("  observers         = secretary:off writer:off");

    layout.ensure_skeleton()?;
    config.save(root)?;
    // Materialize the state DB + schema now so `status` works immediately.
    Db::open(&layout.state_db()).await?;

    println!("\nWrote {}", layout.config().display());
    println!("Initialized {}/", layout.dot().display());
    Ok(())
}

/// `ledger show|export`.
async fn cmd_ledger(root: &std::path::Path, cmd: LedgerCmd) -> Result<()> {
    let layout = Layout::discover(root);
    require_initialized(&layout)?;
    let db = Db::open(&layout.state_db()).await?;

    match cmd {
        LedgerCmd::Show { limit } => {
            let entries = db.query_ledger(None, limit).await?;
            if entries.is_empty() {
                println!("(campaign ledger is empty)");
            }
            for e in entries {
                let item = e.roadmap_item.as_deref().unwrap_or("-");
                println!(
                    "{}  {:<10} [{}] {}",
                    e.ts.format("%Y-%m-%d %H:%M"),
                    e.kind.to_string(),
                    item,
                    e.summary
                );
                if let Some(r) = &e.rationale {
                    println!("            ↳ {r}");
                }
            }
            Ok(())
        }
        LedgerCmd::Export => {
            // A reproducible manifest (spec Section 13): config snapshot + repo
            // HEAD commit + every ledger entry + milestones. Ledger entries carry
            // their own commit/checks in `metrics`, so a claim traces to a ledger
            // entry to a run/commit — the provenance chain stays intact.
            let entries = db.query_ledger(None, usize::MAX).await?;
            let milestones = db.milestones(usize::MAX).await?;
            let config = Config::load(layout.root()).ok();
            let head = crate::util::run("git", &["rev-parse", "HEAD"], layout.root())
                .await
                .ok();
            let manifest = serde_json::json!({
                "campaign": {
                    "repo": layout.root().display().to_string(),
                    "head_commit": head,
                    "exported_entries": entries.len(),
                },
                "config": config,
                "ledger": entries,
                "milestones": milestones,
            });
            println!("{}", serde_json::to_string_pretty(&manifest)?);
            Ok(())
        }
    }
}

fn require_initialized(layout: &Layout) -> Result<()> {
    if !layout.dot().is_dir() {
        anyhow::bail!(
            "not a multiplex project (no .multiplex/ found). Run `multiplex init` first."
        );
    }
    Ok(())
}
