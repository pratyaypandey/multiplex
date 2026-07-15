//! The secretary observer (spec Section 7.1): a read-only, auto-curating
//! dashboard. It subscribes to the same SQLite state the core already produces
//! and never writes to any worktree. It renders from the fixed panel catalog
//! ([`curation`]) — selecting and arranging by salience, not emitting arbitrary
//! UI.
//!
//! The dashboard visual is deliberately plain: a single self-contained page with
//! defined data-binding slots, ready to be reskinned from the project's design
//! reference. Curation, data contracts, and the live bridge are the load-bearing
//! parts and are independent of the skin.

pub mod curation;

use anyhow::{Context, Result};
use axum::Router;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::response::{Html, IntoResponse};
use axum::routing::get;
use axum::Json;
use serde_json::{Value, json};
use tokio::net::TcpListener;

use crate::contracts::EventKind;
use crate::db::Db;
use crate::paths::Layout;
use curation::{Signals, curate};

#[derive(Clone)]
struct AppState {
    db: Db,
    /// Loaded once; drives the header (project goal, gate mode).
    config: Option<std::sync::Arc<crate::config::Config>>,
}

/// Start the secretary dashboard, print its URL, optionally open a browser, and
/// serve until interrupted.
pub async fn serve(layout: &Layout, open: bool) -> Result<()> {
    let db = Db::open(&layout.state_db()).await?;
    let config = crate::config::Config::load(layout.root())
        .ok()
        .map(std::sync::Arc::new);
    let state = AppState { db, config };

    let app = Router::new()
        .route("/", get(index))
        .route("/api/status", get(api_status))
        .route("/api/overview", get(api_overview))
        .route("/api/panels", get(api_panels))
        .route("/api/milestones", get(api_milestones))
        .route("/api/ledger", get(api_ledger))
        .route("/api/approvals", get(api_approvals))
        // ML panels' data contracts — empty until the sweep runner lands.
        .route("/api/metrics", get(api_empty))
        .route("/api/runs", get(api_empty))
        .route("/api/samples", get(api_empty))
        .route("/ws", get(ws_handler))
        .with_state(state);

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .context("binding secretary dashboard")?;
    let addr = listener.local_addr()?;
    let url = format!("http://{addr}/");
    println!("Secretary dashboard: {url}");
    println!("(read-only; Ctrl-C to stop)");
    if open {
        open_browser(&url);
    }

    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await
        .context("serving secretary dashboard")?;
    Ok(())
}

async fn gather_signals(db: &Db) -> Signals {
    let status = db.status().await.unwrap_or_default();
    let pending_approvals = db
        .recent_events(None, 500)
        .await
        .map(|evs| {
            evs.iter()
                .filter(|e| e.kind == EventKind::ApprovalRequest)
                .count()
        })
        .unwrap_or(0);
    Signals {
        pending_approvals,
        milestones: status.milestone_count.max(0) as usize,
        ledger_entries: status.ledger_count.max(0) as usize,
        ..Default::default()
    }
}

async fn api_status(State(s): State<AppState>) -> Json<Value> {
    let snap = s.db.status().await.unwrap_or_default();
    Json(json!({
        "events": snap.event_count,
        "milestones": snap.milestone_count,
        "ledger": snap.ledger_count,
        "recent_decisions": snap.recent_decisions,
    }))
}

/// Header + status-bar data: project, gate, roles seen recently, ledger head,
/// and the event-bus rate. Binds the chrome around the panels.
async fn api_overview(State(s): State<AppState>) -> Json<Value> {
    let snap = s.db.status().await.unwrap_or_default();
    let events = s.db.recent_events(None, 800).await.unwrap_or_default();

    // Distinct roles seen, with their latest activity.
    let mut roles: Vec<Value> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for e in events.iter().rev() {
        let label = e.role.to_string();
        if seen.contains(&label) {
            continue;
        }
        seen.push(label.clone());
        let active = matches!(
            e.kind,
            EventKind::ToolUse | EventKind::Message | EventKind::TaskStarted
        );
        roles.push(json!({ "role": label, "last": e.kind.to_string(), "active": active }));
    }

    // Event-bus rate: events in the last 60s (approximate liveness).
    let cutoff = chrono::Utc::now() - chrono::Duration::seconds(60);
    let rate = events.iter().filter(|e| e.ts >= cutoff).count();

    let ledger_head = s
        .db
        .query_ledger(None, 1)
        .await
        .ok()
        .and_then(|v| v.into_iter().next())
        .map(|e| e.id.to_string());

    let (goal, kind, gate) = match &s.config {
        Some(c) => (
            c.project.goal.clone(),
            c.project.kind.clone(),
            format!("{:?}", c.gate.mode).to_lowercase(),
        ),
        None => (String::new(), "project".into(), "auto".into()),
    };

    Json(json!({
        "project": kind,
        "goal": goal,
        "gate": gate,
        "counts": {
            "events": snap.event_count,
            "milestones": snap.milestone_count,
            "ledger": snap.ledger_count,
        },
        "roles": roles,
        "ledger_head": ledger_head,
        "event_rate": rate,
    }))
}

async fn api_panels(State(s): State<AppState>) -> Json<Value> {
    let signals = gather_signals(&s.db).await;
    Json(json!(curate(&signals)))
}

async fn api_milestones(State(s): State<AppState>) -> Json<Value> {
    let milestones = s.db.milestones(50).await.unwrap_or_default();
    Json(json!(milestones))
}

async fn api_ledger(State(s): State<AppState>) -> Json<Value> {
    let entries = s.db.query_ledger(None, 50).await.unwrap_or_default();
    Json(json!(entries))
}

async fn api_approvals(State(s): State<AppState>) -> Json<Value> {
    let events = s.db.recent_events(None, 500).await.unwrap_or_default();
    let approvals: Vec<Value> = events
        .into_iter()
        .rev()
        .filter(|e| e.kind == EventKind::ApprovalRequest)
        .map(|e| json!({ "ts": e.ts, "proposal": e.payload }))
        .collect();
    Json(json!(approvals))
}

async fn api_empty() -> Json<Value> {
    Json(json!([]))
}

async fn ws_handler(ws: WebSocketUpgrade, State(s): State<AppState>) -> impl IntoResponse {
    ws.on_upgrade(move |socket| live_feed(socket, s.db))
}

/// Push new events to the browser by tailing the SQLite log by ULID cursor —
/// the same cross-process approach `status --follow` uses.
async fn live_feed(mut socket: WebSocket, db: Db) {
    let mut cursor: Option<String> = db
        .recent_events(None, 1)
        .await
        .ok()
        .and_then(|v| v.last().map(|e| e.id.to_string()));

    loop {
        tokio::time::sleep(std::time::Duration::from_millis(1000)).await;
        let batch = match db.recent_events(cursor.clone(), 200).await {
            Ok(b) => b,
            Err(_) => break,
        };
        for ev in batch {
            cursor = Some(ev.id.to_string());
            let frame = json!({
                "ts": ev.ts,
                "role": ev.role.to_string(),
                "kind": ev.kind.to_string(),
                "payload": ev.payload,
            });
            if socket.send(Message::Text(frame.to_string().into())).await.is_err() {
                return; // client gone
            }
        }
    }
}

async fn index() -> Html<&'static str> {
    Html(DASHBOARD)
}

fn open_browser(url: &str) {
    // Honor a headless override (testing / remote sessions).
    if std::env::var_os("MULTIPLEX_NO_OPEN").is_some() {
        return;
    }
    // macOS `open`; best-effort, never fatal.
    let _ = std::process::Command::new("open").arg(url).spawn();
}

/// The self-contained dashboard. Plain by design — reskin from the project's
/// design reference by replacing the styles and card markup; the `/api/*`
/// contracts and `/ws` feed stay the same.
const DASHBOARD: &str = include_str!("dashboard.html");
