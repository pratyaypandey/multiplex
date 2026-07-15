//! The orchestrator (spec Section 6.1).
//!
//! Phase 1 autonomous mode: read the roadmap, pick pending items, fan out
//! worktree-isolated executors (up to the configured count), gate each result,
//! open a stack of draft PRs for the ones that pass, and record every decision
//! to the campaign ledger so context compounds. Independent items proceed in
//! parallel — approvals never serialize the fleet (spec Section 6.2).

use anyhow::Result;
use tokio::task::JoinSet;
use tracing::{info, warn};

use crate::acceptance::{self, AcceptanceOutcome};
use crate::contracts::{EventKind, LedgerEntry, LedgerKind, MultiplexEvent, Role};
use crate::executor::{self, ExecutorCtx, Produced};
use crate::gate::{self, Decision};
use crate::governor::{Action, Governor};
use crate::{gh, ledger};

/// A parsed roadmap checkbox item.
#[derive(Debug, Clone)]
pub struct RoadmapItem {
    pub text: String,
    pub done: bool,
}

/// Parse `ROADMAP.md` checkbox items (`- [ ]` / `- [x]`).
pub fn parse_roadmap(root: &std::path::Path) -> Vec<RoadmapItem> {
    let path = root.join("ROADMAP.md");
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|l| {
            let l = l.trim_start();
            let rest = l.strip_prefix("- [").or_else(|| l.strip_prefix("* ["))?;
            let done = rest.starts_with('x') || rest.starts_with('X');
            let item = rest.get(1..)?.strip_prefix("] ")?.trim().to_string();
            (!item.is_empty()).then_some(RoadmapItem { text: item, done })
        })
        .collect()
}

/// The gate/governor context for turning produced branches into PRs.
pub struct GateCtx {
    pub governor: Governor,
    pub mode: crate::config::GateMode,
    pub base: String,
    pub has_remote: bool,
}

impl GateCtx {
    /// Resolve the base branch and remote availability for `ctx`.
    pub async fn resolve(ctx: &ExecutorCtx) -> Self {
        let root = ctx.layout.root();
        let has_remote = gh::has_remote(root).await;
        let base = if has_remote {
            gh::default_branch(root).await.unwrap_or_else(|_| "main".into())
        } else {
            crate::util::run("git", &["rev-parse", "--abbrev-ref", "HEAD"], root)
                .await
                .unwrap_or_else(|_| "main".into())
        };
        Self {
            governor: Governor::new(&ctx.config.autonomy),
            mode: ctx.config.gate.mode,
            base,
            has_remote,
        }
    }
}

/// Run the roadmap loop. `task`, when set, runs that single item instead of the
/// roadmap.
pub async fn run_roadmap(ctx: ExecutorCtx, task: Option<String>) -> Result<()> {
    let root = ctx.layout.root().to_path_buf();
    let gate_ctx = GateCtx::resolve(&ctx).await;

    // Assemble the work list.
    let items: Vec<String> = match task {
        Some(t) => vec![t],
        None => {
            let pending: Vec<_> = parse_roadmap(&root)
                .into_iter()
                .filter(|i| !i.done)
                .map(|i| i.text)
                .collect();
            if pending.is_empty() {
                println!("No pending items in ROADMAP.md (add `- [ ] ...` lines, or pass --task).");
                return Ok(());
            }
            pending
        }
    };

    let batch = ctx.config.executors.count.max(1) as usize;
    let selected: Vec<String> = items.into_iter().take(batch).collect();
    println!(
        "Orchestrating {} item(s) on base `{}` with up to {} executor(s):",
        selected.len(),
        gate_ctx.base,
        ctx.config.executors.count
    );
    for (i, t) in selected.iter().enumerate() {
        println!("  {}. {t}", i + 1);
    }

    // Fan out executors in parallel — the roadmap is a queue, not a pipeline.
    let mut set: JoinSet<Result<Produced>> = JoinSet::new();
    for (i, task) in selected.into_iter().enumerate() {
        let index = (i + 1) as u32;
        let ctx = ctx.clone();
        let base = gate_ctx.base.clone();
        set.spawn(async move { executor::produce(&ctx, index, &task, &base).await });
    }

    let mut produced = Vec::new();
    while let Some(res) = set.join_next().await {
        match res {
            Ok(Ok(p)) => produced.push(p),
            Ok(Err(e)) => warn!("executor failed: {e:#}"),
            Err(e) => warn!("executor task panicked: {e}"),
        }
    }

    // Gate each result and open the PR stack for those that pass.
    let mut opened = 0usize;
    for p in &produced {
        if process_produced(&ctx, &gate_ctx, p).await.is_some() {
            opened += 1;
        }
    }

    println!(
        "\nDone: {} PR(s) opened, {} item(s) processed. See `multiplex ledger show`.",
        opened,
        produced.len()
    );
    Ok(())
}

/// Gate one produced branch and, if it passes, open a draft PR. Records the
/// decision to the ledger either way. Returns the PR URL when one is opened.
pub async fn process_produced(
    ctx: &ExecutorCtx,
    g: &GateCtx,
    p: &Produced,
) -> Option<String> {
    if !p.changed {
        record_decision(
            ctx,
            LedgerKind::Revisit,
            &p.task,
            format!("exec-{} produced no changes; nothing to review", p.index),
            Some("executor made no commits beyond the base branch".into()),
            None,
        )
        .await;
        return None;
    }

    // Acceptance / publishability standard (spec Section 6.4): hold the bar
    // before proposing the change. A hit that fails the criteria is rejected.
    let outcome = acceptance::evaluate(&p.worktree_path, &ctx.config.acceptance).await;
    if !outcome.passed {
        println!(
            "  ✗ exec-{} rejected: acceptance failed ({})",
            p.index,
            outcome.failing().join(", ")
        );
        record_result(
            ctx,
            LedgerKind::Revisit,
            &p.task,
            format!("reject: acceptance failed — {}", outcome.summary()),
            Some(format!(
                "does not meet the publishability policy: {}",
                ctx.config.acceptance.policy
            )),
            &outcome,
        )
        .await;
        return None;
    }
    record_result(
        ctx,
        LedgerKind::Experiment,
        &p.task,
        format!("acceptance passed: {}", outcome.summary()),
        None,
        &outcome,
    )
    .await;

    match gate::evaluate(g.mode, &g.governor, &Action::OpenPr, true) {
        Decision::Proceed if g.has_remote => {
            match gh::open_pr(
                &p.worktree_path,
                &p.branch,
                &g.base,
                &pr_title(&p.task),
                &pr_body(p),
                true,
            )
            .await
            {
                Ok(url) => {
                    println!("  ✔ exec-{} → {url}", p.index);
                    record_decision(
                        ctx,
                        LedgerKind::Decision,
                        &p.task,
                        format!("accept & advance: opened draft PR {url}"),
                        Some("isolated worktree work; batch-and-stack under gate=auto".into()),
                        Some(url.clone()),
                    )
                    .await;
                    Some(url)
                }
                Err(e) => {
                    warn!(index = p.index, "opening PR failed: {e:#}");
                    record_decision(
                        ctx,
                        LedgerKind::Revisit,
                        &p.task,
                        format!("exec-{} committed to `{}` but PR creation failed", p.index, p.branch),
                        Some(format!("{e:#}")),
                        None,
                    )
                    .await;
                    None
                }
            }
        }
        Decision::Proceed => {
            println!("  ✔ exec-{} committed to `{}` (no remote; open a PR manually)", p.index, p.branch);
            record_decision(
                ctx,
                LedgerKind::Decision,
                &p.task,
                format!("accept & advance: branch `{}` ready (no GitHub remote)", p.branch),
                None,
                None,
            )
            .await;
            None
        }
        Decision::Gate(reason) => {
            println!("  ⏸ exec-{} gated: {reason} (branch `{}`)", p.index, p.branch);
            emit_approval_request(ctx, &p.task, &reason).await;
            record_decision(
                ctx,
                LedgerKind::Revisit,
                &p.task,
                format!("gated: {reason}; branch `{}` awaits human review", p.branch),
                Some(reason),
                None,
            )
            .await;
            None
        }
    }
}

fn pr_title(task: &str) -> String {
    let t: String = task.lines().next().unwrap_or(task).chars().take(72).collect();
    format!("[multiplex] {t}")
}

fn pr_body(p: &Produced) -> String {
    format!(
        "Automated by a multiplex executor (exec-{}).\n\n**Task:** {}\n\n_Draft — review before merge. \
         multiplex never merges or pushes to a protected branch unattended._",
        p.index, p.task
    )
}

async fn record_decision(
    ctx: &ExecutorCtx,
    kind: LedgerKind,
    roadmap_item: &str,
    summary: String,
    rationale: Option<String>,
    artifact: Option<String>,
) {
    let mut entry = LedgerEntry::new(kind, summary);
    entry.roadmap_item = Some(roadmap_item.chars().take(120).collect());
    entry.rationale = rationale;
    if let Some(a) = artifact {
        entry.artifact_refs = vec![a];
    }
    if let Err(e) = ctx.sink.db().append_ledger(entry.clone()).await {
        warn!("failed to record ledger decision: {e:#}");
        return;
    }
    if let Err(e) = ledger::append_entry_md(&ctx.layout.ledger_dir(), &entry) {
        warn!("failed to mirror ledger entry: {e:#}");
    }
}

/// Record an acceptance outcome, anchoring the commit + check results in the
/// entry's metrics so the provenance chain (claim → ledger → run/commit) holds.
async fn record_result(
    ctx: &ExecutorCtx,
    kind: LedgerKind,
    roadmap_item: &str,
    summary: String,
    rationale: Option<String>,
    outcome: &AcceptanceOutcome,
) {
    let mut entry = LedgerEntry::new(kind, summary);
    entry.roadmap_item = Some(roadmap_item.chars().take(120).collect());
    entry.rationale = rationale;
    entry.metrics = serde_json::json!({
        "commit": outcome.commit,
        "checks": outcome.checks.iter()
            .map(|c| serde_json::json!({
                "cmd": c.cmd,
                "passed": c.passed,
                // Keep the output only for failures, to diagnose the rejection.
                "output": if c.passed { None } else { Some(&c.output) },
            }))
            .collect::<Vec<_>>(),
    });
    if let Some(c) = &outcome.commit {
        entry.artifact_refs = vec![format!("commit:{c}")];
    }
    if let Err(e) = ctx.sink.db().append_ledger(entry.clone()).await {
        warn!("failed to record acceptance result: {e:#}");
        return;
    }
    if let Err(e) = ledger::append_entry_md(&ctx.layout.ledger_dir(), &entry) {
        warn!("failed to mirror acceptance result: {e:#}");
    }
}

async fn emit_approval_request(ctx: &ExecutorCtx, task: &str, reason: &str) {
    let event = MultiplexEvent::new(
        Role::Orchestrator,
        "orchestrator",
        EventKind::ApprovalRequest,
        serde_json::json!({ "proposal": task, "reason": reason }),
    );
    let _ = ctx.sink.emit(event).await;
    info!("approval requested: {reason}");
}
