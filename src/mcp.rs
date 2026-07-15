//! The local MCP server (spec Section 3.3): the provider-agnostic control
//! surface. Both `claude` and `codex` connect to this one shared HTTP endpoint,
//! so the things that must work across providers (milestones, approvals, the
//! campaign ledger) do not depend on Claude Code hooks.
//!
//! It exposes the five kernel tools and is mounted into the same axum app that
//! will later host the WebSocket bus and the dashboard (spec Section 3.2).

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use anyhow::{Context, Result};
use axum::Router;
use axum::routing::get;
use chrono::Utc;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CallToolResult, ContentBlock, ErrorData, Implementation, ServerCapabilities, ServerInfo,
};
use rmcp::transport::StreamableHttpService;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::{ServerHandler, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tracing::{info, warn};

use crate::contracts::{
    EventKind, LedgerEntry, LedgerKind, Milestone, MultiplexEvent, Role, new_ulid,
};
use crate::executor::ExecutorPool;
use crate::ledger;
use crate::sink::EventSink;

/// A slot the executor pool is installed into after the server binds (the pool
/// needs the server's own URL to spawn executors that connect back). `None` in
/// modes without fan-out (headless smoke, roadmap loop drives executors itself).
pub type PoolSlot = Arc<OnceLock<ExecutorPool>>;

/// A running MCP server: the URL/token roles connect with, plus the serving task.
pub struct McpServer {
    pub url: String,
    pub token: String,
    /// Install an [`ExecutorPool`] here (once) to enable `spawn_executor`.
    pub pool: PoolSlot,
    #[allow(dead_code)] // kept alive for the lifetime of `run`; aborted on drop
    handle: JoinHandle<()>,
}

/// Start the MCP server on an ephemeral localhost port and return once bound.
pub async fn serve(sink: EventSink, ledger_dir: PathBuf) -> Result<McpServer> {
    serve_at(sink, ledger_dir, 0).await
}

/// Start the MCP server on a specific localhost `port` (0 = ephemeral). A fixed
/// port gives a stable URL that external agents can be configured against.
pub async fn serve_at(sink: EventSink, ledger_dir: PathBuf, port: u16) -> Result<McpServer> {
    // Localhost-only; the bearer token is generated and threaded to roles so the
    // wire format is correct. Server-side verification is a Phase-later seam.
    let token = new_ulid().to_string();
    let pool: PoolSlot = Arc::new(OnceLock::new());

    let factory_sink = sink.clone();
    let factory_ledger = ledger_dir.clone();
    let factory_pool = pool.clone();
    let service = StreamableHttpService::new(
        move || {
            Ok(MultiplexMcp::new(
                factory_sink.clone(),
                factory_ledger.clone(),
                factory_pool.clone(),
            ))
        },
        Arc::new(LocalSessionManager::default()),
        Default::default(),
    );

    let app = Router::new()
        .route("/health", get(|| async { "ok" }))
        .nest_service("/mcp", service);

    let listener = TcpListener::bind(("127.0.0.1", port))
        .await
        .with_context(|| format!("binding MCP server on port {port}"))?;
    let addr = listener.local_addr()?;
    let handle = tokio::spawn(async move {
        if let Err(e) = axum::serve(listener, app).await {
            warn!("MCP server exited: {e}");
        }
    });

    let url = format!("http://{addr}/mcp");
    info!(%url, "MCP server listening");
    Ok(McpServer {
        url,
        token,
        pool,
        handle,
    })
}

/// The MCP tool handler. Cloned per session by the streamable-http service, so
/// it holds only cheap, cloneable handles.
#[derive(Clone)]
pub struct MultiplexMcp {
    sink: EventSink,
    ledger_dir: PathBuf,
    pool: PoolSlot,
}

impl MultiplexMcp {
    pub fn new(sink: EventSink, ledger_dir: PathBuf, pool: PoolSlot) -> Self {
        Self {
            sink,
            ledger_dir,
            pool,
        }
    }

    fn role_or_default(role: &Option<String>) -> Role {
        role.as_deref()
            .and_then(|r| r.parse().ok())
            .unwrap_or(Role::Orchestrator)
    }
}

fn ok(msg: impl Into<String>) -> CallToolResult {
    CallToolResult::success(vec![ContentBlock::text(msg)])
}

fn internal(e: anyhow::Error) -> ErrorData {
    ErrorData::internal_error(e.to_string(), None)
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RecordMilestoneArgs {
    /// Short milestone title.
    pub title: String,
    /// Milestone kind, e.g. `checkpoint`, `feature`, `experiment`.
    pub kind: String,
    /// Paths to artifacts this milestone produced.
    #[serde(default)]
    pub artifact_paths: Vec<String>,
    /// The role's own read on whether the result is good.
    pub assessment: String,
    /// Optional run id these artifacts belong to (defaults to `default`).
    #[serde(default)]
    pub run_id: Option<String>,
    /// Optional role label, e.g. `executor-1` (defaults to `orchestrator`).
    #[serde(default)]
    pub role: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct LedgerAppendArgs {
    /// One of: experiment | decision | result | revisit.
    pub kind: String,
    /// One-line summary of what happened.
    pub summary: String,
    #[serde(default)]
    pub roadmap_item: Option<String>,
    /// Why — the reasoning to compound into campaign memory.
    #[serde(default)]
    pub rationale: Option<String>,
    #[serde(default)]
    pub artifact_refs: Vec<String>,
    /// Optional structured metrics object.
    #[serde(default)]
    pub metrics: serde_json::Value,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct LedgerQueryArgs {
    /// Optional kind filter: experiment | decision | result | revisit.
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RequestApprovalArgs {
    /// The change/experiment proposal to gate.
    pub proposal: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SpawnExecutorArgs {
    /// The task for the executor to implement in its own worktree.
    pub task: String,
}

#[tool_router]
impl MultiplexMcp {
    /// A role declares a milestone with structured artifacts and its own read on
    /// whether the result is good. Seeds the campaign ledger passively.
    #[tool(
        description = "Record a milestone: a structured result with artifact paths and your own \
                          assessment of whether it's good. Seeds the campaign ledger."
    )]
    async fn record_milestone(
        &self,
        Parameters(a): Parameters<RecordMilestoneArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let role = Self::role_or_default(&a.role);
        let milestone = Milestone {
            id: new_ulid(),
            run_id: a.run_id.unwrap_or_else(|| "default".into()),
            role: role.clone(),
            title: a.title.clone(),
            kind: a.kind.clone(),
            ts: Utc::now(),
            artifact_paths: a.artifact_paths.clone(),
            assessment: a.assessment.clone(),
        };
        self.sink
            .db()
            .append_milestone(milestone.clone())
            .await
            .map_err(internal)?;
        ledger::append_milestone_md(&self.ledger_dir, &milestone).map_err(internal)?;

        // Surface the milestone on the bus so `status`/observers see it.
        let event = MultiplexEvent::new(
            role,
            "mcp",
            EventKind::Milestone,
            json!({
                "title": milestone.title,
                "kind": milestone.kind,
                "assessment": milestone.assessment,
                "artifact_paths": milestone.artifact_paths,
                "run_id": milestone.run_id,
            }),
        );
        self.sink.emit(event).await.map_err(internal)?;

        // Passive population: a milestone implies a ledger `result` entry.
        let mut entry = LedgerEntry::new(
            LedgerKind::Result,
            format!("{}: {}", milestone.title, milestone.assessment),
        );
        entry.artifact_refs = milestone.artifact_paths.clone();
        self.sink
            .db()
            .append_ledger(entry.clone())
            .await
            .map_err(internal)?;
        ledger::append_entry_md(&self.ledger_dir, &entry).map_err(internal)?;

        Ok(ok(format!("recorded milestone `{}`", milestone.title)))
    }

    /// Append a structured campaign-ledger entry.
    #[tool(
        description = "Append a structured campaign-ledger entry (experiment | decision | result \
                          | revisit) with a summary and rationale, to compound cross-experiment memory."
    )]
    async fn ledger_append(
        &self,
        Parameters(a): Parameters<LedgerAppendArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let kind: LedgerKind = a
            .kind
            .parse()
            .map_err(|e: String| ErrorData::invalid_params(e, None))?;
        let mut entry = LedgerEntry::new(kind, a.summary);
        entry.roadmap_item = a.roadmap_item;
        entry.rationale = a.rationale;
        entry.artifact_refs = a.artifact_refs;
        entry.metrics = a.metrics;
        self.sink
            .db()
            .append_ledger(entry.clone())
            .await
            .map_err(internal)?;
        ledger::append_entry_md(&self.ledger_dir, &entry).map_err(internal)?;
        Ok(ok(format!("appended ledger entry `{}`", entry.id)))
    }

    /// Retrieve cross-experiment context from the campaign ledger.
    #[tool(
        description = "Query the campaign ledger for cross-experiment context. Optionally filter \
                          by kind. Returns entries as JSON."
    )]
    async fn ledger_query(
        &self,
        Parameters(a): Parameters<LedgerQueryArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let kind = match a.kind.as_deref() {
            Some(k) => Some(
                k.parse()
                    .map_err(|e: String| ErrorData::invalid_params(e, None))?,
            ),
            None => None,
        };
        let entries = self
            .sink
            .db()
            .query_ledger(kind, a.limit.unwrap_or(50))
            .await
            .map_err(internal)?;
        let json = serde_json::to_string_pretty(&entries).map_err(|e| internal(e.into()))?;
        Ok(ok(json))
    }

    /// Current roadmap cursor, running work, and recent decisions.
    #[tool(
        description = "Get campaign status: event/milestone/ledger counts and recent decisions."
    )]
    async fn campaign_status(&self) -> Result<CallToolResult, ErrorData> {
        let s = self.sink.db().status().await.map_err(internal)?;
        let mut out = format!(
            "events: {}\nmilestones: {}\nledger entries: {}\n",
            s.event_count, s.milestone_count, s.ledger_count
        );
        if !s.recent_decisions.is_empty() {
            out.push_str("recent decisions:\n");
            for d in s.recent_decisions {
                out.push_str(&format!("  - {d}\n"));
            }
        }
        Ok(ok(out))
    }

    /// Post a proposal for human approval.
    #[tool(
        description = "Post a change/experiment proposal for human approval and get the decision."
    )]
    async fn request_approval(
        &self,
        Parameters(a): Parameters<RequestApprovalArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        // Phase 0 stub: surface the proposal on the bus and auto-approve so the
        // caller isn't blocked. Real gate routing (terminal / dashboard console)
        // lands in Phase 1 (spec Section 6.2).
        let event = MultiplexEvent::new(
            Role::Orchestrator,
            "mcp",
            EventKind::ApprovalRequest,
            json!({ "proposal": a.proposal }),
        );
        self.sink.emit(event).await.map_err(internal)?;
        Ok(ok(
            "approved (Phase 0 stub — human gate routing lands in Phase 1)",
        ))
    }

    /// Fan out a worktree-isolated executor to implement a task and open a draft PR.
    #[tool(description = "Spawn a worktree-isolated executor to implement a task. It runs in the \
                          background: edits + tests + commits in its own worktree, then multiplex \
                          gates and opens a draft PR. Returns the executor's label.")]
    async fn spawn_executor(
        &self,
        Parameters(a): Parameters<SpawnExecutorArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        match self.pool.get() {
            Some(pool) => {
                let label = pool.spawn(a.task.clone());
                Ok(ok(format!(
                    "launched {label} for task: {}. Track it with executor_status / campaign_status.",
                    a.task.chars().take(80).collect::<String>()
                )))
            }
            None => Err(ErrorData::internal_error(
                "executors are not available in this run mode".to_string(),
                None,
            )),
        }
    }

    /// Recent executor outcomes (from the ledger).
    #[tool(description = "Report recent executor outcomes: the latest accept/revisit decisions from \
                          the campaign ledger.")]
    async fn executor_status(&self) -> Result<CallToolResult, ErrorData> {
        let entries = self
            .sink
            .db()
            .query_ledger(None, 10)
            .await
            .map_err(internal)?;
        if entries.is_empty() {
            return Ok(ok("no executor outcomes yet"));
        }
        let mut out = String::new();
        for e in entries {
            out.push_str(&format!("[{}] {}\n", e.kind, e.summary));
        }
        Ok(ok(out))
    }
}

#[tool_handler]
impl ServerHandler for MultiplexMcp {
    fn get_info(&self) -> ServerInfo {
        ServerInfo::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::from_build_env())
            .with_instructions(
                "multiplex control surface. Use record_milestone to declare structured results, \
                 ledger_append/ledger_query to keep and read campaign memory, campaign_status for \
                 the current picture, and request_approval to gate changes.",
            )
    }
}
