//! Project profiler (spec Section 5.1).
//!
//! Reads a *bounded, prioritized* set of markdown — README, ROADMAP.md,
//! CLAUDE.md, top-level `docs/*.md` — never the whole tree, because stale sprawl
//! misleads it. From that it infers project kind and a suggested executor count.
//! It *proposes*; `init` presents the deltas and the user confirms.

use std::path::Path;

use crate::config::{
    Acceptance, Autonomy, Capture, Config, Execution, Executors, Gate, Models, Observers, Project,
    Secretary, Writer,
};

/// A profiler proposal. `init` shows this and lets the user override before
/// persisting.
#[derive(Debug, Clone)]
pub struct Profile {
    pub kind: String,
    pub goal: String,
    pub suggested_executors: u32,
    /// Machine-checkable acceptance commands inferred from the build system.
    pub suggested_checks: Vec<String>,
    /// Files the profiler actually read, for transparency in `init` output.
    pub sources: Vec<String>,
}

/// The bounded set of markdown files the profiler is allowed to read.
fn candidate_files(root: &Path) -> Vec<std::path::PathBuf> {
    let mut files = Vec::new();
    for name in ["README.md", "README", "ROADMAP.md", "CLAUDE.md"] {
        let p = root.join(name);
        if p.is_file() {
            files.push(p);
        }
    }
    // top-level docs/*.md only — no recursion into the tree.
    let docs = root.join("docs");
    if docs.is_dir()
        && let Ok(entries) = std::fs::read_dir(&docs)
    {
        let mut md: Vec<_> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e == "md"))
            .collect();
        md.sort();
        files.extend(md);
    }
    // The spec (OVERVIEW.md) is the project's own build spec; include it for
    // self-hosting (multiplex dogfooded on itself).
    let overview = root.join("OVERVIEW.md");
    if overview.is_file() {
        files.push(overview);
    }
    files
}

/// Infer project kind from bounded content. Deliberately simple heuristics; the
/// user confirms, so the profiler only needs to propose a reasonable default.
fn infer_kind(corpus: &str) -> &'static str {
    let c = corpus.to_lowercase();
    let has = |kws: &[&str]| kws.iter().any(|k| c.contains(k));

    if has(&[
        "train",
        "loss curve",
        "checkpoint",
        "ablation",
        "dataset",
        "epoch",
    ]) {
        "ml-training"
    } else if has(&["inference", "latency", "throughput", "serving", "kv cache"]) {
        "inference-systems"
    } else if has(&["crate", "library", "sdk", "public api"]) && !has(&["binary", "cli app"]) {
        "library"
    } else {
        // Default (covers app/frontend/ui/endpoint/server/cli and anything else).
        "app"
    }
}

/// Pull a one-line goal: first non-heading, non-empty line, trimmed.
fn infer_goal(corpus: &str) -> String {
    corpus
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with('#') && !l.starts_with("---"))
        .unwrap_or("")
        .chars()
        .take(200)
        .collect()
}

/// Profile the repo at `root` from bounded markdown.
pub fn profile(root: &Path) -> Profile {
    let files = candidate_files(root);
    let mut corpus = String::new();
    let mut sources = Vec::new();
    for f in &files {
        if let Ok(text) = std::fs::read_to_string(f) {
            // Cap per-file bytes so a giant doc can't dominate inference.
            corpus.push_str(&text.chars().take(20_000).collect::<String>());
            corpus.push('\n');
            if let Ok(rel) = f.strip_prefix(root) {
                sources.push(rel.display().to_string());
            }
        }
    }

    let kind = infer_kind(&corpus).to_string();
    let goal = infer_goal(&corpus);
    // ml-training benefits from a couple parallel executors; keep the default low.
    let suggested_executors = if kind == "ml-training" { 3 } else { 2 };
    let suggested_checks = infer_checks(root);

    Profile {
        kind,
        goal,
        suggested_executors,
        suggested_checks,
        sources,
    }
}

/// Infer machine-checkable acceptance commands from the build system present.
fn infer_checks(root: &Path) -> Vec<String> {
    if root.join("Cargo.toml").is_file() {
        vec!["cargo build".into(), "cargo test".into()]
    } else if root.join("package.json").is_file() {
        vec!["npm test".into()]
    } else if root.join("pyproject.toml").is_file() || root.join("setup.py").is_file() {
        vec!["pytest".into()]
    } else if root.join("go.mod").is_file() {
        vec!["go build ./...".into(), "go test ./...".into()]
    } else {
        Vec::new()
    }
}

/// Build a full default `Config` from a profile. `init` may then apply user
/// deltas on top before persisting.
pub fn config_from_profile(p: &Profile) -> Config {
    Config {
        project: Project {
            kind: p.kind.clone(),
            goal: p.goal.clone(),
        },
        models: Models::default(),
        gate: Gate::default(),
        autonomy: Autonomy::default(),
        executors: Executors {
            count: p.suggested_executors,
            isolation: "worktree".into(),
            create_hook: None,
        },
        execution: Execution::default(),
        acceptance: Acceptance {
            checks: p.suggested_checks.clone(),
            policy: "A change is acceptable when it builds and all tests pass, is minimal and \
                     consistent with surrounding code, and genuinely solves the roadmap item \
                     (not just makes a check green)."
                .into(),
        },
        observers: Observers::default(),
        secretary: Secretary::default(),
        writer: Writer::default(),
        capture: Capture::default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn infers_ml_training() {
        assert_eq!(
            infer_kind("We train a VAE and track the loss curve across each epoch."),
            "ml-training"
        );
    }

    #[test]
    fn infers_app_by_default() {
        assert_eq!(infer_kind("Some prose with no strong signal."), "app");
    }

    #[test]
    fn goal_skips_headings() {
        let goal = infer_goal("# Title\n\nA tool that supervises agents.\n");
        assert_eq!(goal, "A tool that supervises agents.");
    }
}
