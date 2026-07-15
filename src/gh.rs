//! PR operations via the `gh` CLI (spec Section 6.2, 6.5).
//!
//! Executors implement in worktrees; multiplex owns the push and PR creation so
//! those governed actions stay under the autonomy ceiling. Stacking is native:
//! a PR based on another PR's branch instead of the protected base.

use std::path::Path;

use anyhow::Result;
use serde::Deserialize;

use crate::util::{run, try_run};

/// The repo's default (protected) branch, e.g. `main`.
pub async fn default_branch(root: &Path) -> Result<String> {
    run(
        "gh",
        &["repo", "view", "--json", "defaultBranchRef", "-q", ".defaultBranchRef.name"],
        root,
    )
    .await
}

/// Whether a GitHub remote is reachable (so we can degrade gracefully offline /
/// on repos without a remote).
pub async fn has_remote(root: &Path) -> bool {
    try_run("gh", &["repo", "view", "--json", "name"], root)
        .await
        .unwrap_or(false)
}

/// Push `branch` from `worktree` and open a draft PR into `base`. Returns the PR
/// URL. `base` may be another feature branch to stack the PR.
pub async fn open_pr(
    worktree: &Path,
    branch: &str,
    base: &str,
    title: &str,
    body: &str,
    draft: bool,
) -> Result<String> {
    // Push the branch first; `gh pr create` needs it on the remote.
    run("git", &["push", "-u", "origin", branch], worktree).await?;

    let mut args = vec![
        "pr", "create", "-B", base, "-H", branch, "--title", title, "--body", body,
    ];
    if draft {
        args.push("--draft");
    }
    // gh prints the PR URL on success.
    run("gh", &args, worktree).await
}

#[derive(Debug, Clone, Deserialize)]
pub struct PrInfo {
    pub number: u64,
    pub title: String,
    #[serde(rename = "headRefName")]
    pub head: String,
    #[serde(rename = "baseRefName")]
    pub base: String,
    #[serde(rename = "isDraft", default)]
    pub is_draft: bool,
    pub url: String,
}

/// List open PRs authored from this repo (for `status` and stack tracking).
pub async fn list_open(root: &Path) -> Result<Vec<PrInfo>> {
    let out = run(
        "gh",
        &[
            "pr",
            "list",
            "--state",
            "open",
            "--json",
            "number,title,headRefName,baseRefName,isDraft,url",
        ],
        root,
    )
    .await?;
    Ok(serde_json::from_str(&out).unwrap_or_default())
}
