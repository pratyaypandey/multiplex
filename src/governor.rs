//! The governor (spec Section 6.3, 9).
//!
//! Phase 1 implements the hard-stop half: enforce the autonomy ceiling so the
//! fleet never crosses a `never` line unattended (push to protected, merge,
//! delete). Concurrency caps and rate-limit backoff (the Section 9 half) land in
//! Phase 4.

use crate::config::Autonomy;

/// A governed action the fleet might attempt. Merge/delete/push detection is
/// wired into the executor/pause paths in Phase 3/4; the ceiling vocabulary is
/// defined here now so those paths only add call sites.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)]
pub enum Action {
    /// Push directly to the protected/default branch.
    PushToProtected,
    /// Merge a pull request.
    MergePr,
    /// Delete data (branches with unmerged work, files, remote refs).
    DeleteData,
    /// Push a feature branch + open a PR (isolated worktree work).
    OpenPr,
}

impl Action {
    /// The autonomy `never` label this action maps to, if any.
    fn never_label(&self) -> Option<&'static str> {
        match self {
            Action::PushToProtected => Some("push-to-protected"),
            Action::MergePr => Some("merge-pr"),
            Action::DeleteData => Some("delete-data"),
            Action::OpenPr => None, // isolated work is always allowed
        }
    }
}

/// Enforces the autonomy ceiling.
#[derive(Debug, Clone)]
pub struct Governor {
    never: Vec<String>,
}

impl Governor {
    pub fn new(autonomy: &Autonomy) -> Self {
        Self {
            never: autonomy.never.clone(),
        }
    }

    /// `Ok(())` if the action is permitted unattended, `Err(reason)` if it
    /// crosses the ceiling and must be gated to a human.
    pub fn check(&self, action: &Action) -> Result<(), String> {
        if let Some(label) = action.never_label()
            && self.never.iter().any(|n| n == label)
        {
            return Err(format!(
                "blocked by autonomy ceiling: `{label}` is on the never-list"
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_never_list_actions() {
        let gov = Governor::new(&Autonomy::default());
        assert!(gov.check(&Action::PushToProtected).is_err());
        assert!(gov.check(&Action::MergePr).is_err());
        assert!(gov.check(&Action::DeleteData).is_err());
        // Isolated worktree work is always allowed.
        assert!(gov.check(&Action::OpenPr).is_ok());
    }

    #[test]
    fn allows_when_not_on_never_list() {
        let autonomy = Autonomy {
            never: vec![],
            ..Autonomy::default()
        };
        let gov = Governor::new(&autonomy);
        assert!(gov.check(&Action::PushToProtected).is_ok());
    }
}
