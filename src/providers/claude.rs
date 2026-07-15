//! Claude Code adapter.
//!
//! Headless roles run `claude -p --output-format stream-json`. The session id is
//! surfaced on every event (first in the `system/init` line), so we *discover*
//! it rather than pin it — no UUID juggling, and it matches how resume works.
//!
//! `--strict-mcp-config` + a single inline http `--mcp-config` entry gives the
//! role a hermetic tool surface: only multiplex's MCP server, nothing from the
//! user's global/project config.

use serde_json::{Value as Json, json};
use tokio::process::Command;

use super::{ParsedEvent, ProviderAdapter, SpawnSpec};
use crate::config::{Provider, Tier};
use crate::contracts::EventKind;

pub struct ClaudeAdapter;

impl ClaudeAdapter {
    /// Cheap tier → the small model; strong tier → the CLI default (unset), so
    /// the everyday orchestrator/executor path keeps whatever the user runs.
    fn model_flag(tier: Tier) -> Option<&'static str> {
        match tier {
            Tier::Cheap => Some("haiku"),
            Tier::Strong => None,
        }
    }
}

/// The inline `--mcp-config` JSON pointing at multiplex's shared HTTP MCP server
/// (spec Section 3.3). Shared by headless roles and the interactive orchestrator.
pub fn mcp_config_json(url: &str, token: &str) -> String {
    json!({
        "mcpServers": {
            "multiplex": {
                "type": "http",
                "url": url,
                "headers": { "Authorization": format!("Bearer {token}") }
            }
        }
    })
    .to_string()
}

impl ProviderAdapter for ClaudeAdapter {
    fn provider(&self) -> Provider {
        Provider::Claude
    }

    fn build_command(&self, spec: &SpawnSpec) -> Command {
        let mut cmd = Command::new("claude");
        cmd.current_dir(&spec.cwd)
            .arg("-p")
            .arg(&spec.prompt)
            .arg("--output-format")
            .arg("stream-json")
            // stream-json in `-p` needs --verbose to emit the full event stream
            // (system/init, per-turn assistant/user, result) rather than only
            // the final result.
            .arg("--verbose")
            .arg("--mcp-config")
            .arg(mcp_config_json(&spec.mcp.url, &spec.mcp.token))
            // Hermetic: ignore all other MCP configurations.
            .arg("--strict-mcp-config")
            // Headless background roles cannot answer interactive permission
            // prompts; the autonomy ceiling + governor are the real guardrails.
            .arg("--dangerously-skip-permissions");
        if let Some(model) = Self::model_flag(spec.tier) {
            cmd.arg("--model").arg(model);
        }
        cmd
    }

    fn parse_line(&self, line: &str) -> Option<ParsedEvent> {
        let v: Json = serde_json::from_str(line.trim()).ok()?;
        let session_id = v
            .get("session_id")
            .and_then(|s| s.as_str())
            .map(str::to_owned);
        let typ = v.get("type").and_then(|t| t.as_str())?;

        let subtype = v.get("subtype").and_then(|s| s.as_str());
        let (kind, payload) = match typ {
            // The `init` line opens the session; the id becomes resumable here.
            // Other `system` subtypes carry nothing observers need.
            "system" if subtype == Some("init") => (
                EventKind::SessionStarted,
                json!({
                    "model": v.get("model"),
                    "mcp_servers": v.get("mcp_servers"),
                }),
            ),
            "system" => return None,

            // Assistant turn: surface the first tool_use as a ToolUse event,
            // otherwise collapse text blocks into a Message.
            "assistant" => {
                let blocks = v
                    .get("message")
                    .and_then(|m| m.get("content"))
                    .and_then(|c| c.as_array());
                match blocks {
                    Some(blocks) => {
                        if let Some(tu) = blocks
                            .iter()
                            .find(|b| b.get("type").and_then(|t| t.as_str()) == Some("tool_use"))
                        {
                            (
                                EventKind::ToolUse,
                                json!({
                                    "name": tu.get("name"),
                                    "input": tu.get("input"),
                                    "tool_use_id": tu.get("id"),
                                }),
                            )
                        } else {
                            let text = blocks
                                .iter()
                                .filter_map(|b| b.get("text").and_then(|t| t.as_str()))
                                .collect::<Vec<_>>()
                                .join(" ");
                            (EventKind::Message, json!({ "text": text }))
                        }
                    }
                    None => (EventKind::Message, json!({ "text": "" })),
                }
            }

            // Tool results come back as a user event.
            "user" => (
                EventKind::ToolResult,
                json!({ "content": v.get("message").and_then(|m| m.get("content")) }),
            ),

            // Terminal event for the turn.
            "result" => {
                let is_error = v.get("is_error").and_then(|b| b.as_bool()).unwrap_or(false);
                let kind = if is_error {
                    EventKind::Error
                } else {
                    EventKind::TaskDone
                };
                (
                    kind,
                    json!({
                        "text": v.get("result"),
                        "message": v.get("result"),
                        "subtype": v.get("subtype"),
                        "num_turns": v.get("num_turns"),
                        "cost_usd": v.get("total_cost_usd"),
                    }),
                )
            }

            // Partial token deltas and anything else: nothing observers need.
            _ => return None,
        };

        Some(ParsedEvent {
            session_id,
            kind,
            payload,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_init_and_result() {
        let a = ClaudeAdapter;
        let init = a
            .parse_line(r#"{"type":"system","subtype":"init","session_id":"s1","model":"claude"}"#)
            .unwrap();
        assert_eq!(init.kind, EventKind::SessionStarted);
        assert_eq!(init.session_id.as_deref(), Some("s1"));

        let res = a
            .parse_line(r#"{"type":"result","subtype":"success","is_error":false,"session_id":"s1","result":"done","num_turns":2}"#)
            .unwrap();
        assert_eq!(res.kind, EventKind::TaskDone);
    }

    #[test]
    fn parses_tool_use() {
        let a = ClaudeAdapter;
        let ev = a
            .parse_line(
                r#"{"type":"assistant","session_id":"s1","message":{"content":[{"type":"tool_use","id":"t1","name":"record_milestone","input":{"title":"x"}}]}}"#,
            )
            .unwrap();
        assert_eq!(ev.kind, EventKind::ToolUse);
        assert_eq!(ev.payload.get("name").unwrap(), "record_milestone");
    }

    #[test]
    fn parses_assistant_text() {
        let a = ClaudeAdapter;
        let ev = a
            .parse_line(
                r#"{"type":"assistant","session_id":"s1","message":{"content":[{"type":"text","text":"hello"}]}}"#,
            )
            .unwrap();
        assert_eq!(ev.kind, EventKind::Message);
        assert_eq!(ev.payload.get("text").unwrap(), "hello");
    }

    #[test]
    fn ignores_unknown_lines() {
        let a = ClaudeAdapter;
        assert!(a.parse_line(r#"{"type":"stream_event"}"#).is_none());
        assert!(a.parse_line("not json").is_none());
    }
}
