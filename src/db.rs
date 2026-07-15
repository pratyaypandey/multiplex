//! SQLite state (spec Section 3.4, Section 11).
//!
//! A single writer owns the `rusqlite::Connection` on a dedicated OS thread and
//! serves commands over a channel. This sidesteps rusqlite being synchronous
//! while keeping the "one append-only writer" invariant: the event stream is
//! totally ordered and there is never write contention. Readers (the dashboard,
//! `status`) open their own read-only connections against the WAL.

use std::path::Path;
use std::str::FromStr;

use anyhow::{Context, Result, anyhow};
use chrono::{DateTime, Utc};
use rusqlite::Connection;
use tokio::sync::{mpsc, oneshot};
use ulid::Ulid;

use crate::contracts::{LedgerEntry, LedgerKind, Milestone, MultiplexEvent, Role};

/// Migrations applied in order; the index+1 is the target `user_version`.
/// Append-only: never edit a shipped migration, add a new one.
const MIGRATIONS: &[&str] = &[
    // v1 — the frozen kernel schema (spec Section 11).
    r#"
    CREATE TABLE events (
        id         TEXT PRIMARY KEY,
        ts         TEXT NOT NULL,
        role       TEXT NOT NULL,
        session_id TEXT NOT NULL,
        kind       TEXT NOT NULL,
        payload    TEXT NOT NULL
    );
    CREATE INDEX idx_events_kind ON events(kind);

    CREATE TABLE roles (
        name       TEXT PRIMARY KEY,
        provider   TEXT NOT NULL,
        tier       TEXT NOT NULL,
        worktree   TEXT,
        session_id TEXT,
        pid        INTEGER,
        status     TEXT NOT NULL
    );

    CREATE TABLE sessions (
        role              TEXT NOT NULL,
        provider          TEXT NOT NULL,
        vendor_session_id TEXT NOT NULL,
        started_at        TEXT NOT NULL,
        resumable         INTEGER NOT NULL
    );

    CREATE TABLE milestones (
        id             TEXT PRIMARY KEY,
        run_id         TEXT NOT NULL,
        role           TEXT NOT NULL,
        title          TEXT NOT NULL,
        kind           TEXT NOT NULL,
        ts             TEXT NOT NULL,
        artifact_paths TEXT NOT NULL,
        assessment     TEXT NOT NULL
    );

    CREATE TABLE ledger (
        id            TEXT PRIMARY KEY,
        ts            TEXT NOT NULL,
        kind          TEXT NOT NULL,
        roadmap_item  TEXT,
        summary       TEXT NOT NULL,
        metrics       TEXT NOT NULL,
        artifact_refs TEXT NOT NULL,
        rationale     TEXT
    );

    CREATE TABLE sweeps (
        id          TEXT PRIMARY KEY,
        backend     TEXT NOT NULL,
        status      TEXT NOT NULL,
        config      TEXT NOT NULL,
        tracker_ref TEXT,
        started_at  TEXT NOT NULL
    );

    CREATE TABLE approvals (
        id         TEXT PRIMARY KEY,
        proposal   TEXT NOT NULL,
        status     TEXT NOT NULL,
        decided_by TEXT,
        decided_at TEXT
    );
    "#,
];

/// A one-screen snapshot for `status` / the MCP `campaign_status` tool.
#[derive(Debug, Clone, Default)]
pub struct StatusSnapshot {
    pub event_count: i64,
    pub milestone_count: i64,
    pub ledger_count: i64,
    pub recent_decisions: Vec<String>,
}

type Ack<T> = oneshot::Sender<Result<T>>;

enum Cmd {
    AppendEvent(Box<MultiplexEvent>, Ack<()>),
    AppendMilestone(Box<Milestone>, Ack<()>),
    AppendLedger(Box<LedgerEntry>, Ack<()>),
    QueryLedger {
        kind: Option<LedgerKind>,
        limit: usize,
        ack: Ack<Vec<LedgerEntry>>,
    },
    RecentEvents {
        after: Option<String>,
        limit: usize,
        ack: Ack<Vec<MultiplexEvent>>,
    },
    LatestSession {
        role: String,
        ack: Ack<Option<String>>,
    },
    Milestones {
        limit: usize,
        ack: Ack<Vec<Milestone>>,
    },
    Status(Ack<StatusSnapshot>),
}

/// A cloneable handle to the SQLite writer.
#[derive(Clone)]
pub struct Db {
    tx: mpsc::Sender<Cmd>,
}

impl Db {
    /// Open (creating if missing) the state DB at `path` and spawn its writer
    /// thread. Returns once migrations have applied.
    pub async fn open(path: &Path) -> Result<Db> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let path = path.to_path_buf();
        let (tx, mut rx) = mpsc::channel::<Cmd>(1024);
        let (ready_tx, ready_rx) = oneshot::channel::<Result<()>>();

        std::thread::Builder::new()
            .name("multiplex-db".into())
            .spawn(move || {
                let conn = match open_conn(&path) {
                    Ok(c) => c,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                let _ = ready_tx.send(Ok(()));
                while let Some(cmd) = rx.blocking_recv() {
                    handle(&conn, cmd);
                }
            })
            .context("spawning db writer thread")?;

        ready_rx.await.context("db writer thread died")??;
        Ok(Db { tx })
    }

    async fn send<T>(&self, make: impl FnOnce(Ack<T>) -> Cmd) -> Result<T> {
        let (ack, rx) = oneshot::channel();
        self.tx
            .send(make(ack))
            .await
            .map_err(|_| anyhow!("db writer is gone"))?;
        rx.await.map_err(|_| anyhow!("db writer dropped ack"))?
    }

    pub async fn append_event(&self, event: MultiplexEvent) -> Result<()> {
        self.send(|ack| Cmd::AppendEvent(Box::new(event), ack))
            .await
    }

    pub async fn append_milestone(&self, m: Milestone) -> Result<()> {
        self.send(|ack| Cmd::AppendMilestone(Box::new(m), ack))
            .await
    }

    pub async fn append_ledger(&self, e: LedgerEntry) -> Result<()> {
        self.send(|ack| Cmd::AppendLedger(Box::new(e), ack)).await
    }

    pub async fn query_ledger(
        &self,
        kind: Option<LedgerKind>,
        limit: usize,
    ) -> Result<Vec<LedgerEntry>> {
        self.send(|ack| Cmd::QueryLedger { kind, limit, ack }).await
    }

    /// Events with `id > after` (ascending), or the most recent `limit`
    /// (returned ascending) when `after` is `None`. ULIDs sort by time, so id
    /// order is time order — this is the cursor `status --follow` tails on.
    pub async fn recent_events(
        &self,
        after: Option<String>,
        limit: usize,
    ) -> Result<Vec<MultiplexEvent>> {
        self.send(|ack| Cmd::RecentEvents { after, limit, ack })
            .await
    }

    pub async fn status(&self) -> Result<StatusSnapshot> {
        self.send(Cmd::Status).await
    }

    /// The most recent non-empty vendor session id seen for `role`, for resume.
    pub async fn latest_session(&self, role: &Role) -> Result<Option<String>> {
        let role = role.to_string();
        self.send(|ack| Cmd::LatestSession { role, ack }).await
    }

    /// All milestones (newest first), for the reproducible export manifest.
    pub async fn milestones(&self, limit: usize) -> Result<Vec<Milestone>> {
        self.send(|ack| Cmd::Milestones { limit, ack }).await
    }
}

fn open_conn(path: &Path) -> Result<Connection> {
    let conn = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "busy_timeout", 5000)?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    migrate(&conn)?;
    Ok(conn)
}

fn migrate(conn: &Connection) -> Result<()> {
    let mut version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    for (i, sql) in MIGRATIONS.iter().enumerate() {
        let target = (i + 1) as i64;
        if version < target {
            conn.execute_batch(sql)
                .with_context(|| format!("applying migration v{target}"))?;
            conn.pragma_update(None, "user_version", target)?;
            version = target;
        }
    }
    Ok(())
}

fn handle(conn: &Connection, cmd: Cmd) {
    match cmd {
        Cmd::AppendEvent(ev, ack) => {
            let _ = ack.send(insert_event(conn, &ev));
        }
        Cmd::AppendMilestone(m, ack) => {
            let _ = ack.send(insert_milestone(conn, &m));
        }
        Cmd::AppendLedger(e, ack) => {
            let _ = ack.send(insert_ledger(conn, &e));
        }
        Cmd::QueryLedger { kind, limit, ack } => {
            let _ = ack.send(select_ledger(conn, kind, limit));
        }
        Cmd::RecentEvents { after, limit, ack } => {
            let _ = ack.send(select_events(conn, after, limit));
        }
        Cmd::LatestSession { role, ack } => {
            let _ = ack.send(select_latest_session(conn, &role));
        }
        Cmd::Milestones { limit, ack } => {
            let _ = ack.send(select_milestones(conn, limit));
        }
        Cmd::Status(ack) => {
            let _ = ack.send(select_status(conn));
        }
    }
}

fn select_milestones(conn: &Connection, limit: usize) -> Result<Vec<Milestone>> {
    let mkerr = |e: String| rusqlite::Error::InvalidColumnName(e);
    let mut stmt = conn.prepare(
        "SELECT id, run_id, role, title, kind, ts, artifact_paths, assessment
         FROM milestones ORDER BY id DESC LIMIT ?1",
    )?;
    let rows = stmt.query_map(rusqlite::params![limit as i64], |row| {
        let id: String = row.get(0)?;
        let ts: String = row.get(5)?;
        let role: String = row.get(2)?;
        let paths: String = row.get(6)?;
        Ok(Milestone {
            id: Ulid::from_string(&id).map_err(|e| mkerr(e.to_string()))?,
            run_id: row.get(1)?,
            role: Role::from_str(&role).map_err(mkerr)?,
            title: row.get(3)?,
            kind: row.get(4)?,
            ts: parse_ts(&ts).map_err(|e| mkerr(e.to_string()))?,
            artifact_paths: serde_json::from_str(&paths).map_err(|e| mkerr(e.to_string()))?,
            assessment: row.get(7)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

fn select_latest_session(conn: &Connection, role: &str) -> Result<Option<String>> {
    let mut stmt = conn.prepare(
        "SELECT session_id FROM events
         WHERE role = ?1 AND session_id <> '' AND session_id <> 'mcp'
         ORDER BY id DESC LIMIT 1",
    )?;
    let mut rows = stmt.query(rusqlite::params![role])?;
    match rows.next()? {
        Some(row) => Ok(Some(row.get(0)?)),
        None => Ok(None),
    }
}

fn insert_event(conn: &Connection, ev: &MultiplexEvent) -> Result<()> {
    conn.execute(
        "INSERT OR IGNORE INTO events (id, ts, role, session_id, kind, payload)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        rusqlite::params![
            ev.id.to_string(),
            ev.ts.to_rfc3339(),
            ev.role.to_string(),
            ev.session_id,
            ev.kind.to_string(),
            serde_json::to_string(&ev.payload)?,
        ],
    )?;
    Ok(())
}

fn insert_milestone(conn: &Connection, m: &Milestone) -> Result<()> {
    conn.execute(
        "INSERT OR IGNORE INTO milestones
         (id, run_id, role, title, kind, ts, artifact_paths, assessment)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        rusqlite::params![
            m.id.to_string(),
            m.run_id,
            m.role.to_string(),
            m.title,
            m.kind,
            m.ts.to_rfc3339(),
            serde_json::to_string(&m.artifact_paths)?,
            m.assessment,
        ],
    )?;
    Ok(())
}

fn insert_ledger(conn: &Connection, e: &LedgerEntry) -> Result<()> {
    conn.execute(
        "INSERT OR IGNORE INTO ledger
         (id, ts, kind, roadmap_item, summary, metrics, artifact_refs, rationale)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        rusqlite::params![
            e.id.to_string(),
            e.ts.to_rfc3339(),
            e.kind.to_string(),
            e.roadmap_item,
            e.summary,
            serde_json::to_string(&e.metrics)?,
            serde_json::to_string(&e.artifact_refs)?,
            e.rationale,
        ],
    )?;
    Ok(())
}

fn parse_ts(s: &str) -> Result<DateTime<Utc>> {
    Ok(DateTime::parse_from_rfc3339(s)?.with_timezone(&Utc))
}

fn row_to_event(row: &rusqlite::Row<'_>) -> rusqlite::Result<MultiplexEvent> {
    let id: String = row.get(0)?;
    let ts: String = row.get(1)?;
    let role: String = row.get(2)?;
    let session_id: String = row.get(3)?;
    let kind: String = row.get(4)?;
    let payload: String = row.get(5)?;
    // Malformed rows are a programming error (we wrote them); map to a rusqlite
    // error so the query fails loudly rather than silently skipping.
    let mkerr = |e: String| rusqlite::Error::InvalidColumnName(e);
    Ok(MultiplexEvent {
        id: Ulid::from_string(&id).map_err(|e| mkerr(e.to_string()))?,
        ts: parse_ts(&ts).map_err(|e| mkerr(e.to_string()))?,
        role: Role::from_str(&role).map_err(mkerr)?,
        session_id,
        kind: serde_json::from_value(serde_json::Value::String(kind))
            .map_err(|e| mkerr(e.to_string()))?,
        payload: serde_json::from_str(&payload).map_err(|e| mkerr(e.to_string()))?,
    })
}

fn select_events(
    conn: &Connection,
    after: Option<String>,
    limit: usize,
) -> Result<Vec<MultiplexEvent>> {
    let limit = limit as i64;
    let events = match after {
        Some(cursor) => {
            let mut stmt = conn.prepare(
                "SELECT id, ts, role, session_id, kind, payload
                 FROM events WHERE id > ?1 ORDER BY id ASC LIMIT ?2",
            )?;
            let rows = stmt.query_map(rusqlite::params![cursor, limit], row_to_event)?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        }
        None => {
            let mut stmt = conn.prepare(
                "SELECT id, ts, role, session_id, kind, payload
                 FROM events ORDER BY id DESC LIMIT ?1",
            )?;
            let rows = stmt.query_map(rusqlite::params![limit], row_to_event)?;
            let mut v = rows.collect::<rusqlite::Result<Vec<_>>>()?;
            v.reverse(); // return ascending
            v
        }
    };
    Ok(events)
}

fn select_ledger(
    conn: &Connection,
    kind: Option<LedgerKind>,
    limit: usize,
) -> Result<Vec<LedgerEntry>> {
    let map = |row: &rusqlite::Row<'_>| -> rusqlite::Result<LedgerEntry> {
        let mkerr = |e: String| rusqlite::Error::InvalidColumnName(e);
        let id: String = row.get(0)?;
        let ts: String = row.get(1)?;
        let kind: String = row.get(2)?;
        let metrics: String = row.get(5)?;
        let refs: String = row.get(6)?;
        Ok(LedgerEntry {
            id: Ulid::from_string(&id).map_err(|e| mkerr(e.to_string()))?,
            ts: parse_ts(&ts).map_err(|e| mkerr(e.to_string()))?,
            kind: LedgerKind::from_str(&kind).map_err(mkerr)?,
            roadmap_item: row.get(3)?,
            summary: row.get(4)?,
            metrics: serde_json::from_str(&metrics).map_err(|e| mkerr(e.to_string()))?,
            artifact_refs: serde_json::from_str(&refs).map_err(|e| mkerr(e.to_string()))?,
            rationale: row.get(7)?,
        })
    };

    let limit = limit as i64;
    let entries = match kind {
        Some(k) => {
            let mut stmt = conn.prepare(
                "SELECT id, ts, kind, roadmap_item, summary, metrics, artifact_refs, rationale
                 FROM ledger WHERE kind = ?1 ORDER BY id DESC LIMIT ?2",
            )?;
            stmt.query_map(rusqlite::params![k.to_string(), limit], map)?
                .collect::<rusqlite::Result<Vec<_>>>()?
        }
        None => {
            let mut stmt = conn.prepare(
                "SELECT id, ts, kind, roadmap_item, summary, metrics, artifact_refs, rationale
                 FROM ledger ORDER BY id DESC LIMIT ?1",
            )?;
            stmt.query_map(rusqlite::params![limit], map)?
                .collect::<rusqlite::Result<Vec<_>>>()?
        }
    };
    Ok(entries)
}

fn select_status(conn: &Connection) -> Result<StatusSnapshot> {
    let count = |table: &str| -> Result<i64> {
        Ok(conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))?)
    };
    let mut stmt = conn.prepare(
        "SELECT summary FROM ledger WHERE kind IN ('decision','revisit')
         ORDER BY id DESC LIMIT 5",
    )?;
    let recent_decisions = stmt
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(StatusSnapshot {
        event_count: count("events")?,
        milestone_count: count("milestones")?,
        ledger_count: count("ledger")?,
        recent_decisions,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contracts::EventKind;
    use serde_json::json;

    #[tokio::test]
    async fn append_and_tail_events() {
        let dir = std::env::temp_dir().join(format!("mplex-db-{}", crate::contracts::new_ulid()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open(&dir.join("state.db")).await.unwrap();

        let ev = MultiplexEvent::new(
            Role::Orchestrator,
            "sess-1",
            EventKind::Message,
            json!({"text": "hi"}),
        );
        db.append_event(ev.clone()).await.unwrap();

        let got = db.recent_events(None, 10).await.unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].id, ev.id);

        // cursor tail returns nothing past the last id
        let none = db.recent_events(Some(ev.id.to_string()), 10).await.unwrap();
        assert!(none.is_empty());

        let snap = db.status().await.unwrap();
        assert_eq!(snap.event_count, 1);

        std::fs::remove_dir_all(&dir).ok();
    }
}
