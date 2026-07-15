//! Frozen data contracts (spec Section 11).
//!
//! Every other component reads or writes these types. They are deliberately
//! stable: the normalized event, the milestone record, and the ledger entry are
//! the kernel's fixed vocabulary. Change them only with a migration.

use std::fmt;
use std::str::FromStr;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value as Json;
use ulid::Ulid;

/// A fresh, time-sortable ULID for "now". (`Ulid::gen` is spelled awkwardly
/// under the 2024 edition because `gen` is a reserved keyword; this wraps the
/// timestamped constructor, which fills the random component itself.)
pub fn new_ulid() -> Ulid {
    Ulid::from_datetime(std::time::SystemTime::now())
}

/// A role is one vendor CLI process the supervisor owns (spec Section 3.1).
///
/// The `Display`/`FromStr` pair is the canonical text form used for the SQLite
/// `role` column and for `multiplex attach <role>`; serde is used inside JSON
/// payloads.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Orchestrator,
    Executor(u32),
    Sweep,
    Secretary,
    Writer,
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Role::Orchestrator => write!(f, "orchestrator"),
            Role::Executor(n) => write!(f, "executor-{n}"),
            Role::Sweep => write!(f, "sweep"),
            Role::Secretary => write!(f, "secretary"),
            Role::Writer => write!(f, "writer"),
        }
    }
}

impl FromStr for Role {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "orchestrator" => Ok(Role::Orchestrator),
            "sweep" => Ok(Role::Sweep),
            "secretary" => Ok(Role::Secretary),
            "writer" => Ok(Role::Writer),
            other => other
                .strip_prefix("executor-")
                .and_then(|n| n.parse().ok())
                .map(Role::Executor)
                .ok_or_else(|| format!("unknown role: {other}")),
        }
    }
}

/// Priority ordering for the quota governor (spec Section 9): lowest-priority
/// roles are shed first. Lower number = shed sooner.
impl Role {
    #[allow(dead_code)] // quota governor — Phase 4
    pub fn shed_priority(&self) -> u8 {
        match self {
            Role::Secretary => 0,
            Role::Writer => 1,
            Role::Sweep => 2,
            Role::Executor(_) => 3,
            Role::Orchestrator => 4,
        }
    }
}

/// The normalized event kind (spec Section 3.2). Provider adapters map each
/// vendor's stream into exactly these; observers never see vendor-specific shapes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    ToolUse,
    ToolResult,
    Message,
    Milestone,
    TaskStarted,
    TaskDone,
    ApprovalRequest,
    Error,
    /// Supervisor lifecycle: a vendor session started (id becomes resumable).
    SessionStarted,
    /// Supervisor lifecycle: a vendor session exited.
    SessionEnded,
}

impl fmt::Display for EventKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Reuse the serde snake_case spelling for the DB text column.
        let s = serde_json::to_value(self)
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_else(|| "message".into());
        f.write_str(&s)
    }
}

/// The single normalized event on the bus (spec Section 3.2).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MultiplexEvent {
    pub id: Ulid,
    pub ts: DateTime<Utc>,
    pub role: Role,
    /// Vendor-resumable session id (Claude `session_id` / Codex `thread_id`).
    pub session_id: String,
    pub kind: EventKind,
    pub payload: Json,
}

impl MultiplexEvent {
    pub fn new(role: Role, session_id: impl Into<String>, kind: EventKind, payload: Json) -> Self {
        Self {
            id: new_ulid(),
            ts: Utc::now(),
            role,
            session_id: session_id.into(),
            kind,
            payload,
        }
    }
}

/// Milestone record (spec Section 11): a role declaring a structured result with
/// its own read on whether it is good. Populated via the MCP `record_milestone`
/// tool and mirrored into the campaign ledger.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Milestone {
    pub id: Ulid,
    pub run_id: String,
    pub role: Role,
    pub title: String,
    pub kind: String,
    pub ts: DateTime<Utc>,
    #[serde(default)]
    pub artifact_paths: Vec<String>,
    pub assessment: String,
}

/// The kinds of campaign-ledger entry (spec Section 11).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LedgerKind {
    Experiment,
    Decision,
    Result,
    Revisit,
}

impl fmt::Display for LedgerKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            LedgerKind::Experiment => "experiment",
            LedgerKind::Decision => "decision",
            LedgerKind::Result => "result",
            LedgerKind::Revisit => "revisit",
        };
        f.write_str(s)
    }
}

impl FromStr for LedgerKind {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "experiment" => Ok(LedgerKind::Experiment),
            "decision" => Ok(LedgerKind::Decision),
            "result" => Ok(LedgerKind::Result),
            "revisit" => Ok(LedgerKind::Revisit),
            other => Err(format!("unknown ledger kind: {other}")),
        }
    }
}

/// Campaign-ledger entry (spec Section 11). The load-bearing record of the whole
/// campaign; populated passively, never by manual logging.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LedgerEntry {
    pub id: Ulid,
    pub ts: DateTime<Utc>,
    pub kind: LedgerKind,
    #[serde(default)]
    pub roadmap_item: Option<String>,
    pub summary: String,
    #[serde(default)]
    pub metrics: Json,
    #[serde(default)]
    pub artifact_refs: Vec<String>,
    #[serde(default)]
    pub rationale: Option<String>,
}

impl LedgerEntry {
    pub fn new(kind: LedgerKind, summary: impl Into<String>) -> Self {
        Self {
            id: new_ulid(),
            ts: Utc::now(),
            kind,
            roadmap_item: None,
            summary: summary.into(),
            metrics: Json::Null,
            artifact_refs: Vec::new(),
            rationale: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn role_roundtrips_through_text() {
        for role in [
            Role::Orchestrator,
            Role::Executor(2),
            Role::Sweep,
            Role::Secretary,
            Role::Writer,
        ] {
            let text = role.to_string();
            assert_eq!(Role::from_str(&text).unwrap(), role);
        }
    }

    #[test]
    fn event_kind_display_matches_serde() {
        assert_eq!(EventKind::ToolUse.to_string(), "tool_use");
        assert_eq!(EventKind::SessionStarted.to_string(), "session_started");
    }

    #[test]
    fn ledger_kind_roundtrips() {
        for kind in [
            LedgerKind::Experiment,
            LedgerKind::Decision,
            LedgerKind::Result,
            LedgerKind::Revisit,
        ] {
            assert_eq!(LedgerKind::from_str(&kind.to_string()).unwrap(), kind);
        }
    }
}
