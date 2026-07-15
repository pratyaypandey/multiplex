//! Provider adapters (spec Section 3.2).
//!
//! Observability cannot depend on Claude Code hooks, because Codex has a
//! different harness. Each provider's structured output is parsed through a
//! per-provider adapter into one normalized [`crate::contracts::MultiplexEvent`].
//! The supervisor and observers only ever see the normalized shape.

pub mod claude;
pub mod codex;

use std::path::PathBuf;
use std::sync::Arc;

use serde_json::Value as Json;
use tokio::process::Command;

use crate::config::{Provider, Tier};
use crate::contracts::{EventKind, Role};

/// The adapter for a provider.
pub fn adapter_for(provider: Provider) -> Arc<dyn ProviderAdapter> {
    match provider {
        Provider::Claude => Arc::new(claude::ClaudeAdapter),
        Provider::Codex => Arc::new(codex::CodexAdapter),
    }
}

/// A shared HTTP MCP endpoint both providers connect to (spec Section 3.3).
#[derive(Debug, Clone)]
pub struct McpConnection {
    pub url: String,
    pub token: String,
}

/// Everything an adapter needs to launch a role's vendor session.
#[derive(Debug, Clone)]
pub struct SpawnSpec {
    pub role: Role,
    /// Working directory (the repo root or a worktree).
    pub cwd: PathBuf,
    /// The opening prompt handed to the agent.
    pub prompt: String,
    /// The multiplex MCP server this role should connect to.
    pub mcp: McpConnection,
    /// Cost tier (maps to a `--model` choice per provider; Phase 4).
    #[allow(dead_code)] // per-provider model selection — Phase 4
    pub tier: Tier,
}

/// One parsed unit from a vendor stream. `session_id`, when present, is the
/// vendor-resumable id discovered on this line (Claude `session_id` / Codex
/// `thread_id`); the supervisor latches it.
#[derive(Debug, Clone)]
pub struct ParsedEvent {
    pub session_id: Option<String>,
    pub kind: EventKind,
    pub payload: Json,
}

/// The provider-agnostic contract the supervisor drives.
pub trait ProviderAdapter: Send + Sync {
    fn provider(&self) -> Provider;

    /// Build the (headless) command to spawn this role's session. The adapter
    /// owns all provider-specific flags, including how the shared MCP server is
    /// wired in.
    fn build_command(&self, spec: &SpawnSpec) -> Command;

    /// Parse one line of the vendor's stdout into a normalized event, or `None`
    /// for lines that carry nothing observers need (partial token deltas, etc.).
    fn parse_line(&self, line: &str) -> Option<ParsedEvent>;
}
