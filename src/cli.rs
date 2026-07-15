//! CLI surface (spec Section 4). Binary `multiplex` (alias `mx`).

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(
    name = "multiplex",
    bin_name = "multiplex",
    version,
    about = "Supervises AI coding agents — a better everyday orchestrator/executor loop.",
    long_about = "multiplex supervises the vendor CLIs (claude, codex) as subprocesses, normalizes \
                  their event streams onto one bus, and keeps a passive campaign ledger. Optional \
                  read-only observers (secretary dashboard, writer) sit on top, off by default.\n\n\
                  Honest limitation: `pause` freezes local agents; only detached remote jobs make \
                  progress while paused. This is a nice pause for moving between places, not an \
                  always-on server."
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand)]
pub enum Command {
    /// Profile the repo, propose a config, and persist `.multiplex/config.toml`.
    Init {
        /// Re-elicit the config even if one already exists.
        #[arg(long)]
        reconfigure: bool,
    },

    /// Start the core loop. Phase 0: one supervised headless Claude session
    /// wired to the local MCP server, with its events pumped onto the bus.
    Run {
        /// Run a specific roadmap task id.
        #[arg(long)]
        task: Option<String>,
        /// Walk the roadmap instead of a single task.
        #[arg(long)]
        roadmap: bool,
        /// The prompt to hand the orchestrator (Phase 0 scaffold).
        #[arg(long)]
        prompt: Option<String>,
    },

    /// One-screen view of roles, ledger head, and recent events. Works without
    /// the dashboard.
    Status {
        /// Keep tailing the event bus.
        #[arg(short, long)]
        follow: bool,
    },

    /// Quiesce all roles to a safe checkpoint and flush. (Phase 3)
    Pause,

    /// Rehydrate and re-attach. (Phase 3)
    Resume,

    /// Run the MCP control surface standalone so your own `codex`/`claude` can
    /// connect to it (and feed the secretary/writer). multiplex can't adopt an
    /// already-running agent, so (re)start yours pointed at the printed endpoint.
    Serve {
        /// Port for the MCP endpoint (stable, so agent config doesn't churn).
        #[arg(long, default_value_t = 8787)]
        port: u16,
        /// Also start the secretary dashboard and open a browser.
        #[arg(long)]
        dash: bool,
    },

    /// Open the secretary dashboard (only if the observer is enabled). (Phase 5)
    Dash,

    /// Inspect or export the campaign ledger.
    Ledger {
        #[command(subcommand)]
        cmd: LedgerCmd,
    },

    /// Attach the terminal to a background role's session. (Phase 1)
    Attach {
        /// Role label, e.g. `orchestrator` or `executor-1`.
        role: String,
    },

    /// Writer (spec Section 7.2): maintain the evidence ledger + figure bank +
    /// section stubs from the campaign ledger. With `--draft`, run a discrete
    /// drafting pass that synthesizes prose into `paper/`.
    Write {
        /// Run a drafting pass (a strong model synthesizes `paper/draft.md`).
        #[arg(long)]
        draft: bool,
    },
}

#[derive(Subcommand)]
pub enum LedgerCmd {
    /// Print recent ledger entries.
    Show {
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Export the campaign as a reproducible manifest.
    Export,
}
