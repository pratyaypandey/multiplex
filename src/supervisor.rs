//! Subprocess supervision (spec Section 3.1).
//!
//! The supervisor owns each vendor process's stdio and lifecycle. It pumps the
//! child's stdout line-by-line through a [`ProviderAdapter`], normalizes each
//! line into a [`MultiplexEvent`], and pushes it through the [`EventSink`]
//! (append to SQLite, then broadcast). Graceful stop reaches a safe checkpoint
//! by asking the child to terminate (SIGTERM) and only escalating to SIGKILL if
//! it overstays — never interrupting mid-write beyond the vendor's own handling.

use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::io::{AsyncBufReadExt, BufReader};
use tracing::{debug, info, warn};

use crate::contracts::{EventKind, MultiplexEvent};
use crate::providers::{ProviderAdapter, SpawnSpec};
use crate::sink::EventSink;

/// How long a role gets to exit after SIGTERM before we SIGKILL it.
const GRACE: Duration = Duration::from_secs(10);

/// Spawn a role's vendor session and pump its event stream until the process
/// exits (or the caller Ctrl-C's). Returns once the child is reaped.
pub async fn spawn_and_pump(
    adapter: Arc<dyn ProviderAdapter>,
    spec: SpawnSpec,
    sink: EventSink,
) -> Result<()> {
    let role = spec.role.clone();
    let mut cmd = adapter.build_command(&spec);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    info!(role = %role, provider = ?adapter.provider(), "spawning vendor session");
    let mut child = cmd
        .spawn()
        .with_context(|| format!("spawning vendor CLI for role {role}"))?;

    let pid = child.id();
    let stdout = child.stdout.take().context("child stdout missing")?;
    let stderr = child.stderr.take().context("child stderr missing")?;

    // Drain stderr to the log so vendor diagnostics aren't lost.
    let stderr_role = role.clone();
    tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            debug!(role = %stderr_role, "stderr: {line}");
        }
    });

    // The vendor-resumable session id, latched as soon as the stream reveals it.
    let mut session_id = String::new();
    let mut lines = BufReader::new(stdout).lines();
    let mut ctrlc = Box::pin(tokio::signal::ctrl_c());

    loop {
        tokio::select! {
            line = lines.next_line() => match line {
                Ok(Some(line)) => {
                    if let Some(parsed) = adapter.parse_line(&line) {
                        if let Some(sid) = parsed.session_id
                            && !sid.is_empty() {
                                session_id = sid;
                            }
                        let event = MultiplexEvent::new(
                            role.clone(),
                            session_id.clone(),
                            parsed.kind,
                            parsed.payload,
                        );
                        // Feed the quota governor (spec Section 9) before the
                        // event is moved into the sink.
                        let rate_limited = crate::governor::is_rate_limit(&event);
                        let succeeded = event.kind == EventKind::TaskDone;
                        if let Err(e) = sink.emit(event).await {
                            warn!(role = %role, "failed to record event: {e:#}");
                        }
                        if rate_limited {
                            crate::governor::quota().note_rate_limit(&role);
                        } else if succeeded {
                            crate::governor::quota().note_success();
                        }
                    }
                }
                Ok(None) => break, // stdout closed → session finished
                Err(e) => { warn!(role = %role, "stream read error: {e}"); break; }
            },
            _ = &mut ctrlc => {
                info!(role = %role, "interrupt received; stopping session gracefully");
                if let Some(pid) = pid {
                    graceful_stop(pid, &mut child).await;
                }
                break;
            }
        }
    }

    let status = child.wait().await.ok();
    let code = status.and_then(|s| s.code());
    info!(role = %role, ?code, "vendor session ended");
    let ended = MultiplexEvent::new(
        role,
        session_id,
        EventKind::SessionEnded,
        serde_json::json!({ "exit_code": code }),
    );
    let _ = sink.emit(ended).await;
    Ok(())
}

/// Ask the child to terminate, escalating to SIGKILL after [`GRACE`].
async fn graceful_stop(pid: u32, child: &mut tokio::process::Child) {
    send_sigterm(pid);
    match tokio::time::timeout(GRACE, child.wait()).await {
        Ok(_) => {}
        Err(_) => {
            warn!(pid, "session did not exit within grace period; killing");
            let _ = child.start_kill();
        }
    }
}

#[cfg(unix)]
fn send_sigterm(pid: u32) {
    use nix::sys::signal::{Signal, kill};
    use nix::unistd::Pid;
    if let Err(e) = kill(Pid::from_raw(pid as i32), Signal::SIGTERM) {
        warn!(pid, "SIGTERM failed: {e}");
    }
}

#[cfg(not(unix))]
fn send_sigterm(_pid: u32) {
    // Non-unix: rely on kill_on_drop / start_kill.
}
