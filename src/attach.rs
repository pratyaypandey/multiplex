//! `multiplex attach <role>` (spec Section 4).
//!
//! Re-attach the terminal to a background role's most recent vendor session by
//! resuming it. Phase 1 supports Claude roles (`claude --resume <id>`); Codex
//! resume lands with its adapter in Phase 4.

use std::str::FromStr;

use anyhow::{Context, Result};
use tokio::process::Command;

use crate::contracts::Role;
use crate::db::Db;
use crate::paths::Layout;

pub async fn run(layout: &Layout, role_label: &str) -> Result<()> {
    let role = Role::from_str(role_label)
        .map_err(|e| anyhow::anyhow!("{e} (try `orchestrator` or `executor-1`)"))?;

    let db = Db::open(&layout.state_db()).await?;
    let session = db.latest_session(&role).await?.ok_or_else(|| {
        anyhow::anyhow!("no recorded session for `{role}` yet — run it first with `multiplex run`")
    })?;

    // Executors live in their own worktree; orchestrator in the repo root.
    let cwd = match role {
        Role::Executor(n) => layout.worktree(n),
        _ => layout.root().to_path_buf(),
    };
    let cwd = if cwd.exists() { cwd } else { layout.root().to_path_buf() };

    println!("Attaching to {role} (session {session})…");
    let status = Command::new("claude")
        .current_dir(&cwd)
        .arg("--resume")
        .arg(&session)
        .status()
        .await
        .context("resuming vendor session")?;
    println!(
        "Detached from {role} ({}).",
        status.code().map(|c| format!("exit {c}")).unwrap_or_else(|| "signal".into())
    );
    Ok(())
}
