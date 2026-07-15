//! `multiplex status` — the deliberately dumb view that tails the bus to prove
//! the data contract end-to-end (spec Section 11).
//!
//! It is cross-process: a separate `status` invocation can't share the running
//! supervisor's in-memory bus, so it tails the shared `state.db` by ULID cursor
//! (ULIDs sort by time). `--follow` polls for new rows.

use std::time::Duration;

use anyhow::Result;

use crate::contracts::{EventKind, MultiplexEvent};
use crate::db::Db;
use crate::paths::Layout;

pub async fn run(layout: &Layout, follow: bool) -> Result<()> {
    let db = Db::open(&layout.state_db()).await?;

    let snap = db.status().await?;
    println!(
        "multiplex — {} events · {} milestones · {} ledger entries",
        snap.event_count, snap.milestone_count, snap.ledger_count
    );
    if !snap.recent_decisions.is_empty() {
        println!("recent decisions:");
        for d in &snap.recent_decisions {
            println!("  · {d}");
        }
    }

    // Best-effort: show the open PR stack (skipped silently if no gh/remote).
    if let Ok(prs) = crate::gh::list_open(layout.root()).await
        && !prs.is_empty()
    {
        println!("open PRs:");
        for pr in &prs {
            let draft = if pr.is_draft { " (draft)" } else { "" };
            println!("  #{} {} [{} ← {}]{draft}", pr.number, pr.title, pr.base, pr.head);
            println!("      {}", pr.url);
        }
    }

    println!("{}", "─".repeat(60));

    let recent = db.recent_events(None, 20).await?;
    let mut cursor = recent.last().map(|e| e.id.to_string());
    for ev in &recent {
        print_event(ev);
    }

    if !follow {
        return Ok(());
    }

    loop {
        tokio::time::sleep(Duration::from_millis(500)).await;
        let batch = db.recent_events(cursor.clone(), 500).await?;
        for ev in &batch {
            print_event(ev);
            cursor = Some(ev.id.to_string());
        }
    }
}

/// One compact line per event: `HH:MM:SS role kind — summary`.
fn print_event(ev: &MultiplexEvent) {
    let time = ev.ts.format("%H:%M:%S");
    println!(
        "{time}  {:<13} {:<15} {}",
        ev.role.to_string(),
        ev.kind.to_string(),
        summarize(ev)
    );
}

/// A short human summary of the payload, tailored per event kind.
fn summarize(ev: &MultiplexEvent) -> String {
    let p = &ev.payload;
    let s = match ev.kind {
        EventKind::ToolUse => p
            .get("name")
            .and_then(|v| v.as_str())
            .map(|n| format!("→ {n}"))
            .unwrap_or_default(),
        EventKind::Milestone => p
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        EventKind::Message => p
            .get("text")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        EventKind::Error => p
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        _ => p
            .get("text")
            .or_else(|| p.get("title"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
    };
    truncate(&s.replace('\n', " "), 80)
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}
