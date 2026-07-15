//! Small helpers for driving external CLIs (`git`, `gh`) as one-shot commands.

use std::path::Path;

use anyhow::{Context, Result, bail};
use tokio::process::Command;

/// Run a command in `dir`, returning trimmed stdout. Errors (with stderr) on a
/// non-zero exit.
pub async fn run(program: &str, args: &[&str], dir: &Path) -> Result<String> {
    let output = Command::new(program)
        .args(args)
        .current_dir(dir)
        .output()
        .await
        .with_context(|| format!("spawning `{program}`"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let code = output.status.code().unwrap_or(-1);
        bail!("`{program} {}` failed (exit {code}): {}", args.join(" "), stderr.trim());
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Run a command in `dir`, returning `Ok(true)` on success and `Ok(false)` on a
/// non-zero exit (without treating the failure as an error). Useful for probes.
pub async fn try_run(program: &str, args: &[&str], dir: &Path) -> Result<bool> {
    let status = Command::new(program)
        .args(args)
        .current_dir(dir)
        .status()
        .await
        .with_context(|| format!("spawning `{program}`"))?;
    Ok(status.success())
}
