//! Campaign-ledger markdown mirror (spec Section 3.4, 6.6).
//!
//! SQLite is the source of truth; these markdown files make the ledger
//! git-friendly and inspectable without opening the DB. Passive population (from
//! milestones, sweeps, PR merges, orchestrator assessments) is fleshed out in
//! Phase 2; this is the append primitive it builds on.

use std::io::Write;
use std::path::Path;

use anyhow::{Context, Result};

use crate::contracts::{LedgerEntry, Milestone};

/// Append a ledger entry to `<ledger_dir>/campaign.md`.
pub fn append_entry_md(ledger_dir: &Path, e: &LedgerEntry) -> Result<()> {
    std::fs::create_dir_all(ledger_dir)?;
    let path = ledger_dir.join("campaign.md");
    let fresh = !path.exists();

    let mut body = String::new();
    if fresh {
        body.push_str("# Campaign ledger\n\n");
    }
    body.push_str(&format!(
        "## {} · {} · `{}`\n\n",
        e.ts.format("%Y-%m-%d %H:%M"),
        e.kind,
        e.id
    ));
    if let Some(item) = &e.roadmap_item {
        body.push_str(&format!("- **roadmap:** {item}\n"));
    }
    body.push_str(&format!("- **summary:** {}\n", e.summary));
    if let Some(r) = &e.rationale {
        body.push_str(&format!("- **rationale:** {r}\n"));
    }
    if !e.artifact_refs.is_empty() {
        body.push_str(&format!(
            "- **artifacts:** {}\n",
            e.artifact_refs.join(", ")
        ));
    }
    if !e.metrics.is_null() {
        body.push_str(&format!("- **metrics:** `{}`\n", e.metrics));
    }
    body.push('\n');

    append(&path, &body)
}

/// Append a milestone to `<ledger_dir>/milestones.md`.
pub fn append_milestone_md(ledger_dir: &Path, m: &Milestone) -> Result<()> {
    std::fs::create_dir_all(ledger_dir)?;
    let path = ledger_dir.join("milestones.md");
    let fresh = !path.exists();

    let mut body = String::new();
    if fresh {
        body.push_str("# Milestones\n\n");
    }
    body.push_str(&format!(
        "## {} · {} · {}\n\n",
        m.ts.format("%Y-%m-%d %H:%M"),
        m.kind,
        m.title
    ));
    body.push_str(&format!("- **role:** {}\n", m.role));
    body.push_str(&format!("- **run:** {}\n", m.run_id));
    body.push_str(&format!("- **assessment:** {}\n", m.assessment));
    if !m.artifact_paths.is_empty() {
        body.push_str(&format!(
            "- **artifacts:** {}\n",
            m.artifact_paths.join(", ")
        ));
    }
    body.push('\n');

    append(&path, &body)
}

fn append(path: &Path, text: &str) -> Result<()> {
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("appending to {}", path.display()))?;
    f.write_all(text.as_bytes())?;
    Ok(())
}
