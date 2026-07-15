//! Acceptance / publishability policy (spec Section 6.4).
//!
//! The orchestrator holds standards rather than rubber-stamping a milestone. A
//! change that an executor *thinks* is done is judged against machine-checkable
//! criteria (build/test/lint commands run in its worktree) plus a project-level
//! publishability policy. A hit that fails the bar is rejected, the reason is
//! recorded, and the orchestrator proposes a revisit — this is core, not an
//! observer.

use std::path::Path;

use tokio::process::Command;

use crate::config::Acceptance;

/// The result of one machine-checkable command.
#[derive(Debug, Clone)]
pub struct CheckResult {
    pub cmd: String,
    pub passed: bool,
    /// Tail of combined stdout/stderr (for the rejection rationale).
    pub output: String,
}

/// The verdict for a produced change.
#[derive(Debug, Clone)]
pub struct AcceptanceOutcome {
    pub passed: bool,
    pub checks: Vec<CheckResult>,
    /// The worktree HEAD at evaluation time — the provenance anchor.
    pub commit: Option<String>,
}

impl AcceptanceOutcome {
    /// Names of the checks that failed.
    pub fn failing(&self) -> Vec<&str> {
        self.checks
            .iter()
            .filter(|c| !c.passed)
            .map(|c| c.cmd.as_str())
            .collect()
    }

    /// A compact summary of check outcomes for logging.
    pub fn summary(&self) -> String {
        if self.checks.is_empty() {
            return "no machine checks configured".into();
        }
        self.checks
            .iter()
            .map(|c| format!("{} {}", if c.passed { "✓" } else { "✗" }, c.cmd))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// Run the machine-checkable acceptance criteria in `worktree`. With no
/// configured checks the change is accepted on the executor's own assessment
/// (the judgment call still lives in the executor prompt and is logged).
pub async fn evaluate(worktree: &Path, policy: &Acceptance) -> AcceptanceOutcome {
    let mut checks = Vec::new();
    let mut passed = true;

    for cmd in &policy.checks {
        let out = Command::new("sh")
            .arg("-c")
            .arg(cmd)
            .current_dir(worktree)
            .output()
            .await;
        let (ok, output) = match out {
            Ok(o) => {
                let mut combined = String::from_utf8_lossy(&o.stdout).into_owned();
                combined.push_str(&String::from_utf8_lossy(&o.stderr));
                (o.status.success(), tail(&combined, 600))
            }
            Err(e) => (false, e.to_string()),
        };
        if !ok {
            passed = false;
        }
        checks.push(CheckResult {
            cmd: cmd.clone(),
            passed: ok,
            output,
        });
    }

    let commit = crate::util::run("git", &["rev-parse", "HEAD"], worktree)
        .await
        .ok();

    AcceptanceOutcome {
        passed,
        checks,
        commit,
    }
}

fn tail(s: &str, max: usize) -> String {
    let s = s.trim();
    if s.len() <= max {
        s.to_string()
    } else {
        format!("…{}", &s[s.len() - max..])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn passes_all_green_and_fails_on_red() {
        let dir = std::env::temp_dir();

        let green = Acceptance {
            checks: vec!["true".into()],
            policy: String::new(),
        };
        assert!(evaluate(&dir, &green).await.passed);

        let mixed = Acceptance {
            checks: vec!["true".into(), "false".into()],
            policy: String::new(),
        };
        let outcome = evaluate(&dir, &mixed).await;
        assert!(!outcome.passed);
        assert_eq!(outcome.failing(), vec!["false"]);
    }

    #[tokio::test]
    async fn no_checks_accepts() {
        let outcome = evaluate(&std::env::temp_dir(), &Acceptance::default()).await;
        assert!(outcome.passed);
        assert!(outcome.summary().contains("no machine checks"));
    }
}
