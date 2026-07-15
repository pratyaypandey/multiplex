//! The governor (spec Section 6.3, 9).
//!
//! Phase 1 implements the hard-stop half: enforce the autonomy ceiling so the
//! fleet never crosses a `never` line unattended (push to protected, merge,
//! delete). Concurrency caps and rate-limit backoff (the Section 9 half) land in
//! Phase 4.

use std::sync::{Arc, Mutex, OnceLock};

use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::{Duration, Instant};
use tracing::warn;

use crate::config::Autonomy;
use crate::contracts::{EventKind, MultiplexEvent, Role};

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

// ── Quota governor (spec Section 9) ─────────────────────────────────────────
//
// Subscriptions give no clean token accounting, so the governor manages
// concurrency and backoff, not token budgets: cap concurrent sessions, and on a
// rate-limit signal back off exponentially. Lowest-priority roles are shed
// first — the orchestrator (interactive, highest priority) is never pool-spawned,
// so backing off new executor spawns sheds them before the orchestrator.

const BACKOFF_BASE: Duration = Duration::from_secs(5);
const BACKOFF_MAX: Duration = Duration::from_secs(300);

struct Backoff {
    until: Option<Instant>,
    consecutive: u32,
}

/// Manages concurrency and rate-limit backoff for the fleet.
pub struct QuotaGovernor {
    sem: Arc<Semaphore>,
    backoff: Mutex<Backoff>,
}

impl QuotaGovernor {
    fn new(max_concurrent: usize) -> Self {
        Self {
            sem: Arc::new(Semaphore::new(max_concurrent.max(1))),
            backoff: Mutex::new(Backoff {
                until: None,
                consecutive: 0,
            }),
        }
    }

    /// Acquire a concurrency slot; queues beyond the cap.
    pub async fn acquire(&self) -> OwnedSemaphorePermit {
        self.sem
            .clone()
            .acquire_owned()
            .await
            .expect("quota semaphore closed")
    }

    /// Block until any active backoff clears.
    pub async fn wait_if_backing_off(&self) {
        let until = self.backoff.lock().unwrap().until;
        if let Some(t) = until
            && t > Instant::now()
        {
            warn!("quota backoff active; waiting {:?}", t - Instant::now());
            tokio::time::sleep_until(t).await;
        }
    }

    /// Record a rate-limit signal for `role` and extend the exponential backoff.
    pub fn note_rate_limit(&self, role: &Role) {
        let mut b = self.backoff.lock().unwrap();
        b.consecutive = b.consecutive.saturating_add(1);
        let mult = 2u32.saturating_pow(b.consecutive - 1);
        let delay = (BACKOFF_BASE * mult).min(BACKOFF_MAX);
        b.until = Some(Instant::now() + delay);
        warn!(role = %role, "rate limit detected; backing off {delay:?}");
    }

    /// A successful turn clears the backoff.
    pub fn note_success(&self) {
        let mut b = self.backoff.lock().unwrap();
        b.consecutive = 0;
        b.until = None;
    }
}

static QUOTA: OnceLock<Arc<QuotaGovernor>> = OnceLock::new();

/// Initialize the process-wide quota governor with a concurrency cap.
pub fn init_quota(max_concurrent: usize) {
    let _ = QUOTA.set(Arc::new(QuotaGovernor::new(max_concurrent)));
}

/// The process-wide quota governor (initialized on first use if `init_quota`
/// wasn't called).
pub fn quota() -> Arc<QuotaGovernor> {
    QUOTA
        .get_or_init(|| Arc::new(QuotaGovernor::new(4)))
        .clone()
}

/// Heuristic: does this event look like a provider rate-limit / usage-limit?
/// Neither vendor documents a dedicated signal, so we match the error payload.
pub fn is_rate_limit(event: &MultiplexEvent) -> bool {
    if event.kind != EventKind::Error {
        return false;
    }
    let hay = event.payload.to_string().to_lowercase();
    [
        "rate limit",
        "rate_limit",
        "429",
        "overloaded",
        "usage limit",
        "usage_limit",
        "quota",
    ]
    .iter()
    .any(|k| hay.contains(k))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contracts::new_ulid;
    use chrono::Utc;

    fn err_event(msg: &str) -> MultiplexEvent {
        MultiplexEvent {
            id: new_ulid(),
            ts: Utc::now(),
            role: Role::Executor(1),
            session_id: "s".into(),
            kind: EventKind::Error,
            payload: serde_json::json!({ "message": msg }),
        }
    }

    #[test]
    fn detects_rate_limit_errors() {
        assert!(is_rate_limit(&err_event("HTTP 429 rate limit exceeded")));
        assert!(is_rate_limit(&err_event("model overloaded, try later")));
        assert!(!is_rate_limit(&err_event("compile error: missing semicolon")));
    }

    #[test]
    fn non_error_events_are_never_rate_limits() {
        let mut ev = err_event("429");
        ev.kind = EventKind::Message;
        assert!(!is_rate_limit(&ev));
    }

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
