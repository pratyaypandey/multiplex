//! Pause / resume (spec Section 8).
//!
//! Persistence is delivered by quiesce-and-resume, not an always-on daemon.
//! `pause` signals a live run to a safe checkpoint, captures each role's
//! resumable vendor session id and any detached remote-job handles, and flushes.
//! `resume` replays ledger context and restarts the orchestrator from its
//! session id.
//!
//! Honest limitation (documented in `--help`): while paused, only detached
//! remote jobs make progress — local agents are frozen. This is a nice pause for
//! moving between places, not an always-on server.

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::config::{Config, Provider};
use crate::contracts::Role;
use crate::db::Db;
use crate::paths::Layout;
use crate::providers::claude::mcp_config_json;

/// A role's captured resume state.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoleSession {
    pub role: String,
    pub session_id: String,
}

/// The checkpoint written by `pause` and consumed by `resume`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResumeManifest {
    pub paused_at: DateTime<Utc>,
    pub roles: Vec<RoleSession>,
    /// Detached remote-job handles (RunPod/Modal/Slurm) that keep running while
    /// paused. Empty until the sweep runner lands (Phase 6 seam).
    #[serde(default)]
    pub remote_jobs: Vec<String>,
}

fn run_pid_path(layout: &Layout) -> std::path::PathBuf {
    layout.dot().join("run.pid")
}

fn manifest_path(layout: &Layout) -> std::path::PathBuf {
    layout.dot().join("resume.json")
}

/// Record the live run's pid so `pause` can signal it. Best-effort.
pub fn write_run_pid(layout: &Layout) {
    let _ = std::fs::write(run_pid_path(layout), std::process::id().to_string());
}

/// Clear the run pid on clean exit. Best-effort.
pub fn clear_run_pid(layout: &Layout) {
    let _ = std::fs::remove_file(run_pid_path(layout));
}

fn read_run_pid(layout: &Layout) -> Option<u32> {
    std::fs::read_to_string(run_pid_path(layout))
        .ok()
        .and_then(|s| s.trim().parse().ok())
}

pub async fn pause(layout: &Layout) -> Result<()> {
    let config = Config::load(layout.root())?;
    let db = Db::open(&layout.state_db()).await?;

    // 1. Signal a live run to reach a safe checkpoint (finish the current tool
    //    call; never interrupt mid-write). The supervisor's SIGTERM handler does
    //    the graceful stop.
    if let Some(pid) = read_run_pid(layout) {
        if signal_checkpoint(pid) {
            println!("Signalled run (pid {pid}) to checkpoint.");
        }
    } else {
        println!("No live run detected; capturing the last known session state.");
    }

    // 2. Capture each role's resumable vendor session id.
    let mut roles = Vec::new();
    let mut candidates = vec![Role::Orchestrator];
    for i in 1..=config.executors.count {
        candidates.push(Role::Executor(i));
    }
    for role in candidates {
        if let Some(session_id) = db.latest_session(&role).await? {
            roles.push(RoleSession {
                role: role.to_string(),
                session_id,
            });
        }
    }

    // 3. Write the resume manifest (state is already durable in SQLite).
    let manifest = ResumeManifest {
        paused_at: Utc::now(),
        roles: roles.clone(),
        remote_jobs: Vec::new(),
    };
    std::fs::write(
        manifest_path(layout),
        serde_json::to_string_pretty(&manifest)?,
    )
    .with_context(|| "writing resume manifest")?;
    clear_run_pid(layout);

    if roles.is_empty() {
        println!("Paused. No resumable sessions were found yet.");
    } else {
        println!("Paused. Captured {} resumable session(s):", roles.len());
        for r in &roles {
            println!("  · {} → {}", r.role, r.session_id);
        }
    }
    println!("(Local agents are frozen while paused; only detached remote jobs make progress.)");
    println!("Run `multiplex resume` to rehydrate.");
    Ok(())
}

pub async fn resume(layout: &Layout) -> Result<()> {
    let config = Config::load(layout.root())?;
    let text = std::fs::read_to_string(manifest_path(layout))
        .map_err(|_| anyhow::anyhow!("nothing to resume (no .multiplex/resume.json). Run `multiplex pause` first."))?;
    let manifest: ResumeManifest = serde_json::from_str(&text).context("parsing resume manifest")?;

    // 1. Replay ledger context so roles regain campaign memory.
    let db = Db::open(&layout.state_db()).await?;
    let recent = db.query_ledger(None, 8).await?;
    println!(
        "Resuming (paused {}). Replaying {} recent ledger entr{}:",
        manifest.paused_at.format("%Y-%m-%d %H:%M"),
        recent.len(),
        if recent.len() == 1 { "y" } else { "ies" }
    );
    for e in &recent {
        println!("  · [{}] {}", e.kind, e.summary.chars().take(90).collect::<String>());
    }

    // 2. Re-attach detached remote jobs (none until the sweep runner lands).
    if !manifest.remote_jobs.is_empty() {
        println!("Re-attaching {} remote job(s).", manifest.remote_jobs.len());
    }

    // 3. Restart the orchestrator from its session id.
    let orchestrator = manifest.roles.iter().find(|r| r.role == "orchestrator");
    let Some(orchestrator) = orchestrator else {
        println!("No orchestrator session captured; nothing to re-attach.");
        return Ok(());
    };

    let model = config.model_for(&Role::Orchestrator);
    if model.provider != Provider::Claude {
        anyhow::bail!("resume supports only Claude orchestrators in Phase 3 (Codex in Phase 4).");
    }

    // Bring the MCP control surface back up, then re-attach to the session.
    let bus = crate::bus::Bus::new();
    let sink = crate::sink::EventSink::new(db, bus);
    let server = crate::mcp::serve(sink, layout.ledger_dir()).await?;

    println!("\nRe-attaching orchestrator (session {})…", orchestrator.session_id);
    let status = tokio::process::Command::new("claude")
        .current_dir(layout.root())
        .arg("--resume")
        .arg(&orchestrator.session_id)
        .arg("--mcp-config")
        .arg(mcp_config_json(&server.url, &server.token))
        .arg("--strict-mcp-config")
        .status()
        .await
        .context("resuming orchestrator session")?;
    println!(
        "Orchestrator detached ({}).",
        status.code().map(|c| format!("exit {c}")).unwrap_or_else(|| "signal".into())
    );
    Ok(())
}

/// Send SIGTERM to the run process for a cooperative checkpoint.
#[cfg(unix)]
fn signal_checkpoint(pid: u32) -> bool {
    use nix::sys::signal::{Signal, kill};
    use nix::unistd::Pid;
    kill(Pid::from_raw(pid as i32), Signal::SIGTERM).is_ok()
}

#[cfg(not(unix))]
fn signal_checkpoint(_pid: u32) -> bool {
    false
}
