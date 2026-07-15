//! Worktree-isolated executors (spec Section 6.5).
//!
//! An executor implements one roadmap item in its own worktree: it runs a
//! headless vendor session (which edits + tests + commits locally), then
//! multiplex takes over the governed steps. Producing a *branch* is the
//! executor's job; pushing it and opening the PR is the orchestrator's, so those
//! actions stay under the autonomy ceiling.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use anyhow::{Context, Result};
use tokio::sync::Semaphore;
use tracing::{info, warn};

use crate::config::Config;
use crate::contracts::Role;
use crate::providers::{McpConnection, SpawnSpec, adapter_for};
use crate::sink::EventSink;
use crate::util::run;
use crate::{paths::Layout, worktree};

/// Shared context an executor needs to run.
#[derive(Clone)]
pub struct ExecutorCtx {
    pub layout: Layout,
    pub config: Config,
    pub sink: EventSink,
    pub mcp: McpConnection,
}

/// The branch an executor produced, and whether it changed anything.
#[derive(Debug, Clone)]
pub struct Produced {
    pub index: u32,
    pub task: String,
    pub branch: String,
    pub worktree_path: std::path::PathBuf,
    pub changed: bool,
}

const EXECUTOR_PROMPT: &str = "You are a multiplex executor working in an isolated git worktree. \
    Implement the following task fully: run any relevant tests, then commit your work with \
    `git add -A && git commit -m \"<concise message>\"`. Do NOT push, open a PR, merge, or touch \
    any branch other than the current one — multiplex handles that. When done, call the \
    `record_milestone` MCP tool with a short assessment of whether the change is correct and \
    complete. TASK: ";

/// Produce a branch for `task` in executor `index`'s worktree, based on `base`.
pub async fn produce(
    ctx: &ExecutorCtx,
    index: u32,
    task: &str,
    base: &str,
) -> Result<Produced> {
    // Respect the quota governor: wait out any rate-limit backoff and take a
    // concurrency slot for the whole session (spec Section 9).
    let gov = crate::governor::quota();
    gov.wait_if_backing_off().await;
    let _permit = gov.acquire().await;

    let model = ctx.config.model_for(&Role::Executor(index));
    let branch = branch_name(index, task);
    let wt = worktree::create(
        ctx.layout.root(),
        index,
        &branch,
        base,
        ctx.config.executors.create_hook.as_deref(),
    )
    .await
    .with_context(|| format!("provisioning worktree for exec-{index}"))?;

    info!(index, branch = %branch, "executor starting");

    let spec = SpawnSpec {
        role: Role::Executor(index),
        cwd: wt.path.clone(),
        prompt: format!("{EXECUTOR_PROMPT}{task}"),
        mcp: ctx.mcp.clone(),
        tier: model.tier,
    };
    crate::supervisor::spawn_and_pump(adapter_for(model.provider), spec, ctx.sink.clone()).await?;

    // The agent should have committed; capture anything it left uncommitted so a
    // half-finished change still becomes a reviewable branch.
    commit_leftovers(&wt.path, task).await?;
    let changed = has_commits_beyond(&wt.path, base).await.unwrap_or(false);

    if !changed {
        warn!(index = wt.index, "executor produced no commits beyond {base}");
    }

    Ok(Produced {
        index: wt.index,
        task: task.to_string(),
        branch: wt.branch,
        worktree_path: wt.path,
        changed,
    })
}

/// Commit any uncommitted changes the agent left behind.
async fn commit_leftovers(worktree: &std::path::Path, task: &str) -> Result<()> {
    let status = run("git", &["status", "--porcelain"], worktree).await?;
    if status.trim().is_empty() {
        return Ok(());
    }
    run("git", &["add", "-A"], worktree).await?;
    let msg = format!("{} (multiplex executor: uncommitted remainder)", first_line(task));
    run("git", &["commit", "-m", &msg], worktree).await?;
    Ok(())
}

/// Whether the worktree HEAD has commits `base` doesn't.
async fn has_commits_beyond(worktree: &std::path::Path, base: &str) -> Result<bool> {
    let count = run(
        "git",
        &["rev-list", "--count", &format!("{base}..HEAD")],
        worktree,
    )
    .await?;
    Ok(count.trim().parse::<u64>().unwrap_or(0) > 0)
}

/// A stable, filesystem/branch-safe name: `multiplex/exec-<index>-<slug>`.
fn branch_name(index: u32, task: &str) -> String {
    let slug: String = task
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' })
        .collect::<String>()
        .split('-')
        .filter(|s| !s.is_empty())
        .take(6)
        .collect::<Vec<_>>()
        .join("-");
    let slug = if slug.is_empty() { "task".into() } else { slug };
    format!("multiplex/exec-{index}-{slug}")
}

fn first_line(s: &str) -> String {
    s.lines().next().unwrap_or("").chars().take(72).collect()
}

/// A background pool that launches executors on demand — the engine behind the
/// interactive orchestrator's `spawn_executor` MCP tool. Concurrency is capped
/// at the configured executor count so fan-out never relocates the bottleneck
/// to the human review queue (spec Section 2).
pub struct ExecutorPool {
    ctx: ExecutorCtx,
    gate: Arc<crate::orchestrator::GateCtx>,
    next_index: AtomicU32,
    limit: Arc<Semaphore>,
}

impl ExecutorPool {
    pub async fn new(ctx: ExecutorCtx) -> Self {
        let gate = Arc::new(crate::orchestrator::GateCtx::resolve(&ctx).await);
        let cap = ctx.config.executors.count.max(1) as usize;
        Self {
            ctx,
            gate,
            next_index: AtomicU32::new(1),
            limit: Arc::new(Semaphore::new(cap)),
        }
    }

    /// Launch a background executor for `task`; returns its label immediately.
    /// The work (worktree → agent → commit → gate → draft PR → ledger) runs
    /// asynchronously and surfaces on the bus and in the ledger.
    pub fn spawn(&self, task: String) -> String {
        let index = self.next_index.fetch_add(1, Ordering::SeqCst);
        let label = Role::Executor(index).to_string();
        let ctx = self.ctx.clone();
        let gate = self.gate.clone();
        let limit = self.limit.clone();
        tokio::spawn(async move {
            let _permit = limit.acquire().await; // cap concurrency
            match produce(&ctx, index, &task, &gate.base).await {
                Ok(p) => {
                    crate::orchestrator::process_produced(&ctx, &gate, &p).await;
                }
                Err(e) => warn!(index, "pool executor failed: {e:#}"),
            }
        });
        label
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugifies_branch_name() {
        let b = branch_name(1, "Add a /health endpoint to the server!");
        assert_eq!(b, "multiplex/exec-1-add-a-health-endpoint-to-the");
    }

    #[test]
    fn empty_task_gets_placeholder() {
        assert_eq!(branch_name(2, "!!!"), "multiplex/exec-2-task");
    }
}
