//! Codex CLI adapter.
//!
//! Codex has a different harness than Claude, so observability can't lean on
//! Claude Code hooks — the whole point of the normalized bus (spec Section 3.2).
//! Headless roles run `codex exec --json`, which emits a JSONL event stream and
//! is per-invocation (one turn per process). The persistence-model difference
//! from Claude's long-lived session lives entirely behind this adapter; the
//! supervisor spawns-and-pumps-to-exit either way.
//!
//! The shared HTTP MCP server is wired in with `-c mcp_servers.*` overrides, so
//! Codex reaches the exact same control surface as Claude.

use serde_json::{Value as Json, json};
use tokio::process::Command;

use super::{ParsedEvent, ProviderAdapter, SpawnSpec};
use crate::config::{Provider, Tier};
use crate::contracts::EventKind;

pub struct CodexAdapter;

impl CodexAdapter {
    /// Cheap tier → a smaller model; strong tier → the CLI default (unset). Codex
    /// model ids vary by account, so we only downshift for cost, never force a
    /// specific strong model.
    fn model_flag(tier: Tier) -> Option<&'static str> {
        match tier {
            Tier::Cheap => Some("gpt-5-mini"),
            Tier::Strong => None,
        }
    }
}

impl ProviderAdapter for CodexAdapter {
    fn provider(&self) -> Provider {
        Provider::Codex
    }

    fn build_command(&self, spec: &SpawnSpec) -> Command {
        let mut cmd = Command::new("codex");
        cmd.current_dir(&spec.cwd)
            .arg("exec")
            .arg("--json")
            // Headless background roles cannot answer approval prompts; the
            // autonomy ceiling + governor are the real guardrails.
            .arg("--dangerously-bypass-approvals-and-sandbox")
            // Point Codex at multiplex's shared HTTP MCP server via config
            // overrides (values are parsed as TOML, hence the quoting).
            .arg("-c")
            .arg(format!("mcp_servers.multiplex.url=\"{}\"", spec.mcp.url))
            // Some Codex builds require the rmcp client for streamable-HTTP MCP.
            .arg("-c")
            .arg("experimental_use_rmcp_client=true");
        if let Some(model) = Self::model_flag(spec.tier) {
            cmd.arg("-m").arg(model);
        }
        // The prompt is the trailing positional argument.
        cmd.arg(&spec.prompt);
        cmd
    }

    fn parse_line(&self, line: &str) -> Option<ParsedEvent> {
        let v: Json = serde_json::from_str(line.trim()).ok()?;
        let typ = v.get("type").and_then(|t| t.as_str())?;

        let (session_id, kind, payload) = match typ {
            // Opens the thread; thread_id is the resumable id.
            "thread.started" => (
                v.get("thread_id").and_then(|s| s.as_str()).map(str::to_owned),
                EventKind::SessionStarted,
                json!({ "thread_id": v.get("thread_id") }),
            ),

            // A completed item is where the observable work shows up.
            "item.completed" => {
                let item = v.get("item")?;
                let itype = item.get("type").and_then(|t| t.as_str())?;
                match itype {
                    "assistant_message" | "agent_message" => (
                        None,
                        EventKind::Message,
                        json!({ "text": item.get("text").or_else(|| item.get("message")) }),
                    ),
                    "command_execution" => (
                        None,
                        EventKind::ToolUse,
                        json!({
                            "name": "command",
                            "input": item.get("command"),
                            "exit_code": item.get("exit_code"),
                        }),
                    ),
                    "mcp_tool_call" => (
                        None,
                        EventKind::ToolUse,
                        json!({
                            "name": item.get("tool").or_else(|| item.get("name")),
                            "input": item.get("arguments").or_else(|| item.get("input")),
                        }),
                    ),
                    "file_change" => (
                        None,
                        EventKind::ToolUse,
                        json!({ "name": "edit", "input": item.get("changes").or_else(|| item.get("path")) }),
                    ),
                    // reasoning, web_search, todo_list, etc.: nothing observers need.
                    _ => return None,
                }
            }

            // Terminal events for the turn.
            "turn.completed" => (
                None,
                EventKind::TaskDone,
                json!({ "usage": v.get("usage") }),
            ),
            "turn.failed" => (
                None,
                EventKind::Error,
                json!({ "message": error_message(&v), "error": v.get("error") }),
            ),
            "error" => (
                None,
                EventKind::Error,
                json!({ "message": error_message(&v) }),
            ),

            _ => return None,
        };

        Some(ParsedEvent {
            session_id,
            kind,
            payload,
        })
    }
}

/// Pull a human-readable message out of a codex error/turn.failed event.
fn error_message(v: &Json) -> String {
    v.get("error")
        .and_then(|e| e.get("message").or(Some(e)))
        .and_then(|m| m.as_str())
        .or_else(|| v.get("message").and_then(|m| m.as_str()))
        .unwrap_or("codex error")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_thread_started() {
        let a = CodexAdapter;
        let ev = a
            .parse_line(r#"{"type":"thread.started","thread_id":"0199a2-abc"}"#)
            .unwrap();
        assert_eq!(ev.kind, EventKind::SessionStarted);
        assert_eq!(ev.session_id.as_deref(), Some("0199a2-abc"));
    }

    #[test]
    fn parses_mcp_tool_call_and_completion() {
        let a = CodexAdapter;
        let tool = a
            .parse_line(
                r#"{"type":"item.completed","item":{"id":"i1","type":"mcp_tool_call","tool":"record_milestone"}}"#,
            )
            .unwrap();
        assert_eq!(tool.kind, EventKind::ToolUse);
        assert_eq!(tool.payload.get("name").unwrap(), "record_milestone");

        let done = a
            .parse_line(r#"{"type":"turn.completed","usage":{"input_tokens":10}}"#)
            .unwrap();
        assert_eq!(done.kind, EventKind::TaskDone);
    }

    #[test]
    fn maps_failures_to_error() {
        let a = CodexAdapter;
        let ev = a
            .parse_line(r#"{"type":"turn.failed","error":{"message":"rate limit reached"}}"#)
            .unwrap();
        assert_eq!(ev.kind, EventKind::Error);
        assert_eq!(ev.payload.get("message").unwrap(), "rate limit reached");
    }

    #[test]
    fn ignores_reasoning_and_partials() {
        let a = CodexAdapter;
        assert!(a.parse_line(r#"{"type":"turn.started"}"#).is_none());
        assert!(
            a.parse_line(r#"{"type":"item.completed","item":{"type":"reasoning"}}"#)
                .is_none()
        );
    }
}
