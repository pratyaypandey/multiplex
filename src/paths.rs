//! The `.multiplex/` artifact-directory contract (spec Section 11). This layout
//! is invariant; every component reads or writes relative to it.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// Resolves paths under a project `root`.
#[derive(Debug, Clone)]
pub struct Layout {
    root: PathBuf,
}

impl Layout {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// Discover the project root by walking up from `start` looking for an
    /// existing `.multiplex/` dir; falls back to `start` itself.
    pub fn discover(start: &Path) -> Self {
        let mut cur = Some(start);
        while let Some(dir) = cur {
            if dir.join(".multiplex").is_dir() {
                return Layout::new(dir);
            }
            cur = dir.parent();
        }
        Layout::new(start)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn dot(&self) -> PathBuf {
        self.root.join(".multiplex")
    }

    pub fn state_db(&self) -> PathBuf {
        self.dot().join("state.db")
    }

    pub fn config(&self) -> PathBuf {
        self.dot().join("config.toml")
    }

    pub fn ledger_dir(&self) -> PathBuf {
        self.dot().join("ledger")
    }

    pub fn runs_dir(&self) -> PathBuf {
        self.dot().join("runs")
    }

    #[allow(dead_code)] // sweep/run artifacts — Phase 2/4
    pub fn run_dir(&self, run_id: &str) -> PathBuf {
        self.runs_dir().join(run_id)
    }

    pub fn worktrees_dir(&self) -> PathBuf {
        self.dot().join("worktrees")
    }

    /// The writer's output tree (spec Section 7.2). Lives at the repo root, not
    /// under `.multiplex/`, so a paper is a first-class, git-tracked deliverable.
    pub fn paper_dir(&self) -> PathBuf {
        self.root.join("paper")
    }

    #[allow(dead_code)] // worktree executors — Phase 1
    pub fn worktree(&self, n: u32) -> PathBuf {
        self.worktrees_dir().join(format!("exec-{n}"))
    }

    /// Create the base `.multiplex/` skeleton (idempotent).
    pub fn ensure_skeleton(&self) -> Result<()> {
        for dir in [
            self.dot(),
            self.ledger_dir(),
            self.runs_dir(),
            self.worktrees_dir(),
        ] {
            std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        Ok(())
    }

    /// Create the per-run artifact subdirectories (spec Section 11).
    #[allow(dead_code)] // sweep/run artifacts — Phase 2/4
    pub fn ensure_run(&self, run_id: &str) -> Result<PathBuf> {
        let base = self.run_dir(run_id);
        for sub in ["checkpoints", "metrics", "samples", "frames"] {
            std::fs::create_dir_all(base.join(sub))?;
        }
        Ok(base)
    }
}
