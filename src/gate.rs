//! Gate modes (spec Section 6.2).
//!
//! The gate decides whether a proposed action proceeds unattended or waits on a
//! human. It composes `gate.mode` with the governor's hard stops:
//!
//! - `auto`   — isolated worktree work batches-and-stacks (proceed); anything
//!   touching the protected branch is gated. Governor blocks the never-list.
//! - `always-gate` — every repo-affecting action waits on the human.
//! - `batch`  — maximize throughput; gate only at the ceiling (governor).
//!
//! Approvals must not serialize the fleet: this returns a per-item decision so
//! independent roadmap items proceed while one waits.

use crate::config::GateMode;
use crate::governor::{Action, Governor};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Proceed unattended.
    Proceed,
    /// Hold for a human, with the reason.
    Gate(String),
}

/// Evaluate a proposed `action`. `isolated` is true for worktree-local work that
/// only ever lands as a reviewable PR (never a direct protected-branch change).
pub fn evaluate(
    mode: GateMode,
    governor: &Governor,
    action: &Action,
    isolated: bool,
) -> Decision {
    // The autonomy ceiling is absolute regardless of mode.
    if let Err(reason) = governor.check(action) {
        return Decision::Gate(reason);
    }

    match mode {
        GateMode::AlwaysGate => Decision::Gate("always-gate: human review required".into()),
        GateMode::Batch => Decision::Proceed,
        GateMode::Auto => {
            if isolated {
                Decision::Proceed
            } else {
                Decision::Gate("auto: change touches the protected branch".into())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Autonomy;

    fn gov() -> Governor {
        Governor::new(&Autonomy::default())
    }

    #[test]
    fn auto_proceeds_on_isolated_pr() {
        assert_eq!(
            evaluate(GateMode::Auto, &gov(), &Action::OpenPr, true),
            Decision::Proceed
        );
    }

    #[test]
    fn always_gate_holds_even_isolated_work() {
        assert!(matches!(
            evaluate(GateMode::AlwaysGate, &gov(), &Action::OpenPr, true),
            Decision::Gate(_)
        ));
    }

    #[test]
    fn ceiling_gates_regardless_of_mode() {
        // batch is the most permissive mode, yet the ceiling still blocks.
        assert!(matches!(
            evaluate(GateMode::Batch, &gov(), &Action::PushToProtected, false),
            Decision::Gate(_)
        ));
    }
}
