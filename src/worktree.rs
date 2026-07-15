//! Git worktree lifecycle for isolated executors (spec Section 6.5).
//!
//! Each executor gets its own checkout on its own branch under
//! `.multiplex/worktrees/exec-<n>`, so parallel executors never touch each
//! other's files. A create-hook provisions per-worktree runtime state (ports, DB
//! names) so runtime collisions don't undo the file isolation.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::util::run;

/// A live worktree bound to a branch.
#[derive(Debug, Clone)]
pub struct Worktree {
    pub path: PathBuf,
    pub branch: String,
    pub index: u32,
}

/// Create a fresh worktree for executor `index` on a new `branch` based on
/// `base`. Removes any stale worktree at the same path first (idempotent).
pub async fn create(
    root: &Path,
    index: u32,
    branch: &str,
    base: &str,
    create_hook: Option<&str>,
) -> Result<Worktree> {
    let path = root
        .join(".multiplex")
        .join("worktrees")
        .join(format!("exec-{index}"));

    if path.exists() {
        remove(root, &path).await.ok();
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let path_str = path.to_string_lossy().to_string();
    // If the branch already exists, reset it onto base; otherwise create it.
    let branch_exists = run(
        "git",
        &["show-ref", "--verify", "--quiet", &format!("refs/heads/{branch}")],
        root,
    )
    .await
    .is_ok();
    let flag = if branch_exists { "-B" } else { "-b" };
    run(
        "git",
        &["worktree", "add", flag, branch, &path_str, base],
        root,
    )
    .await
    .with_context(|| format!("creating worktree exec-{index} on {branch}"))?;

    if let Some(hook) = create_hook {
        run_create_hook(&path, index, hook).await?;
    }

    Ok(Worktree {
        path,
        branch: branch.to_string(),
        index,
    })
}

/// Run the per-worktree create hook (spec Section 6.5) with runtime-state env.
async fn run_create_hook(worktree: &Path, index: u32, hook: &str) -> Result<()> {
    // A deterministic per-executor port avoids collisions between worktrees.
    let port = 49000 + index;
    let status = tokio::process::Command::new("sh")
        .arg("-c")
        .arg(hook)
        .current_dir(worktree)
        .env("MULTIPLEX_EXEC_INDEX", index.to_string())
        .env("MULTIPLEX_PORT", port.to_string())
        .env("MULTIPLEX_WORKTREE", worktree)
        .status()
        .await
        .context("running executor create hook")?;
    anyhow::ensure!(status.success(), "create hook failed for exec-{index}");
    Ok(())
}

/// Remove a worktree (force, so uncommitted changes don't block cleanup).
pub async fn remove(root: &Path, path: &Path) -> Result<()> {
    let path_str = path.to_string_lossy().to_string();
    run("git", &["worktree", "remove", "--force", &path_str], root).await?;
    Ok(())
}

/// List worktree paths registered with git (porcelain).
#[allow(dead_code)] // used by cleanup/status — Phase 3
pub async fn list(root: &Path) -> Result<Vec<String>> {
    let out = run("git", &["worktree", "list", "--porcelain"], root).await?;
    Ok(out
        .lines()
        .filter_map(|l| l.strip_prefix("worktree "))
        .map(str::to_string)
        .collect())
}
