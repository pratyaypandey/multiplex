//! The writer observer (spec Section 7.2).
//!
//! A headless, milestone-triggered, batched consumer. It does *not* live-write
//! the paper (incremental prose accretion produces mush). Instead it
//! continuously maintains a structured **evidence ledger**, **figure bank**, and
//! **section stubs** from the campaign ledger and artifacts, and synthesizes
//! coherent prose only in discrete drafting passes on request. It writes
//! exclusively to `paper/`, never to a code worktree, and runs on a strong model.
//!
//! Every claim carries provenance (ledger entry → commit → artifacts), so a
//! figure or number in the draft traces back to the campaign (spec Section 13).

use anyhow::{Context, Result};
use serde::Serialize;
use tracing::info;

use crate::config::Config;
use crate::contracts::Role;
use crate::db::Db;
use crate::paths::Layout;
use crate::providers::{McpConnection, SpawnSpec, adapter_for};

/// A structured evidence item derived from a campaign-ledger entry.
#[derive(Debug, Clone, Serialize)]
pub struct Claim {
    pub id: String,
    pub kind: String,
    pub summary: String,
    pub rationale: Option<String>,
    pub metrics: serde_json::Value,
    /// Provenance: the commit the claim is anchored to (if any).
    pub commit: Option<String>,
    pub artifacts: Vec<String>,
}

/// A figure-bank entry: an artifact that could become a figure, with its source.
#[derive(Debug, Clone, Serialize)]
pub struct Figure {
    pub path: String,
    pub source_milestone: String,
    pub run_id: String,
    pub exists: bool,
}

/// The maintained evidence ledger (written to `paper/evidence.json`).
#[derive(Debug, Clone, Serialize)]
pub struct Evidence {
    pub project: String,
    pub goal: String,
    pub head_commit: Option<String>,
    pub venue: String,
    pub claims: Vec<Claim>,
    pub figures: Vec<Figure>,
}

const SECTIONS: &[(&str, &str, &[&str])] = &[
    ("00-abstract", "Abstract", &[]),
    ("01-introduction", "Introduction", &["decision"]),
    ("02-method", "Method", &["decision", "experiment"]),
    ("03-results", "Results", &["result", "experiment"]),
    ("04-discussion", "Discussion", &["revisit", "decision"]),
];

/// Maintain the structured evidence ledger, figure bank, and section stubs.
/// Deterministic — no prose synthesis. Safe to run on every milestone.
pub async fn maintain(layout: &Layout, config: &Config) -> Result<Evidence> {
    let db = Db::open(&layout.state_db()).await?;
    let paper = layout.paper_dir();
    std::fs::create_dir_all(paper.join("sections"))?;
    std::fs::create_dir_all(paper.join("figures"))?;

    let head_commit = crate::util::run("git", &["rev-parse", "HEAD"], layout.root())
        .await
        .ok();

    // Claims from the campaign ledger, with provenance pulled from metrics.
    let entries = db.query_ledger(None, usize::MAX).await?;
    let claims: Vec<Claim> = entries
        .into_iter()
        .map(|e| {
            let commit = e
                .metrics
                .get("commit")
                .and_then(|v| v.as_str())
                .map(str::to_owned);
            Claim {
                id: e.id.to_string(),
                kind: e.kind.to_string(),
                summary: e.summary,
                rationale: e.rationale,
                metrics: e.metrics,
                commit,
                artifacts: e.artifact_refs,
            }
        })
        .collect();

    // Figure bank from milestone artifacts.
    let milestones = db.milestones(usize::MAX).await?;
    let mut figures = Vec::new();
    for m in &milestones {
        for path in &m.artifact_paths {
            let abs = layout.root().join(path);
            figures.push(Figure {
                path: path.clone(),
                source_milestone: m.title.clone(),
                run_id: m.run_id.clone(),
                exists: abs.exists(),
            });
        }
    }

    let evidence = Evidence {
        project: config.project.kind.clone(),
        goal: config.project.goal.clone(),
        head_commit,
        venue: if config.writer.venue.is_empty() {
            "unspecified".into()
        } else {
            config.writer.venue.clone()
        },
        claims,
        figures,
    };

    // Write the evidence ledger + figure manifest.
    std::fs::write(
        paper.join("evidence.json"),
        serde_json::to_string_pretty(&evidence)?,
    )
    .context("writing paper/evidence.json")?;
    std::fs::write(
        paper.join("figures").join("manifest.json"),
        serde_json::to_string_pretty(&evidence.figures)?,
    )?;

    // Section stubs, each seeded with pointers to the relevant claims.
    write_section_stubs(&paper, &evidence)?;

    info!(
        claims = evidence.claims.len(),
        figures = evidence.figures.len(),
        "writer: evidence maintained"
    );
    Ok(evidence)
}

fn write_section_stubs(paper: &std::path::Path, evidence: &Evidence) -> Result<()> {
    let sections = paper.join("sections");
    for (slug, title, kinds) in SECTIONS {
        let mut body = format!("# {title}\n\n<!-- stub — filled by `multiplex write --draft` -->\n\n");
        if slug == &"00-abstract" {
            body.push_str(&format!(
                "Campaign: **{}**. Goal: {}\n\n",
                evidence.project,
                if evidence.goal.is_empty() { "—" } else { &evidence.goal }
            ));
        }
        let relevant: Vec<&Claim> = evidence
            .claims
            .iter()
            .filter(|c| kinds.is_empty() || kinds.contains(&c.kind.as_str()))
            .collect();
        if !relevant.is_empty() {
            body.push_str("## Evidence pointers\n\n");
            for c in relevant.iter().take(12) {
                let prov = c
                    .commit
                    .as_deref()
                    .map(|s| format!(" `{}`", &s[..s.len().min(8)]))
                    .unwrap_or_default();
                body.push_str(&format!(
                    "- [{}] {}{}\n",
                    c.kind,
                    c.summary.chars().take(140).collect::<String>(),
                    prov
                ));
            }
            body.push('\n');
        }
        std::fs::write(sections.join(format!("{slug}.md")), body)?;
    }
    Ok(())
}

const DRAFT_PROMPT: &str = "You are the multiplex writer. Read `evidence.json` (the structured \
    evidence ledger with provenance), every file under `sections/` (section stubs seeded with \
    evidence pointers), and `figures/manifest.json` (the figure bank). Synthesize a single coherent \
    paper draft and write it to `draft.md` in this directory. Rules: (1) write ONLY `draft.md` — do \
    not modify any other file or anything outside this directory; (2) every quantitative claim must \
    trace to an evidence entry — cite it inline as `[<id-prefix>]` and never invent results; (3) if \
    the evidence is thin, say so plainly in a Limitations note rather than padding. Produce the draft, \
    then stop.";

/// Run a discrete drafting pass: maintain evidence, then have a strong model
/// synthesize `paper/draft.md`. Scoped to `paper/` — it never touches code.
pub async fn draft(layout: &Layout, config: &Config) -> Result<()> {
    let evidence = maintain(layout, config).await?;
    println!(
        "writer: {} claim(s), {} figure(s) maintained under paper/.",
        evidence.claims.len(),
        evidence.figures.len()
    );

    let model = config.model_for(&Role::Writer);
    println!("Drafting pass — writer ({model}) synthesizing paper/draft.md …\n");

    // Bring up the MCP surface so the writer can record a milestone on finish.
    let db = Db::open(&layout.state_db()).await?;
    let bus = crate::bus::Bus::new();
    let sink = crate::sink::EventSink::new(db, bus);
    let server = crate::mcp::serve(sink.clone(), layout.ledger_dir()).await?;

    let spec = SpawnSpec {
        role: Role::Writer,
        // Scope the session to paper/ so its file writes can't reach code.
        cwd: layout.paper_dir(),
        prompt: DRAFT_PROMPT.to_string(),
        mcp: McpConnection {
            url: server.url.clone(),
            token: server.token.clone(),
        },
        tier: model.tier,
    };
    crate::supervisor::spawn_and_pump(adapter_for(model.provider), spec, sink).await?;

    let draft = layout.paper_dir().join("draft.md");
    if draft.exists() {
        println!("\nDraft written: {}", draft.display());
    } else {
        println!("\nDrafting pass finished (no draft.md produced — evidence may be too thin).");
    }
    Ok(())
}
