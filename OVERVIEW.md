# multiplex — build specification

This document specifies a tool called `multiplex`. Hand it to a coding agent to implement. It is written as instructions to that implementer. Read the whole thing before writing code; the ordering in "Build plan" is deliberate.

---

## 1. What this is

`multiplex` is a Rust CLI that supervises AI coding agents. Its center of gravity is a single **orchestrator/executor coding loop** — the thing a developer already lives in — made meaningfully better: worktree-isolated parallel executors, pause/resume, a passive cross-experiment memory (the "campaign ledger"), and an orchestrator that holds real standards instead of rubber-stamping milestones.

On top of that core sit two **optional observers** — a **secretary** (auto-curating dashboard) and a **writer** (turns the campaign into publishable prose) — that are feature-flagged **off by default** and never in the critical path.

### The one test the design must pass

Run `multiplex` on a plain engineering branch with both observers off. The result must be a *better everyday coding experience* than a bare `claude` or `codex` session — not a research platform demanding configuration. If a feature can't justify itself against this everyday-coding test, it belongs in an optional section, not the core.

The observers earn compounding value on a research campaign, but they consume artifacts the core already produces, so the core stands alone.

---

## 2. Non-goals (read this twice)

These are the ways this project fails. Do not do them.

- **Do not reimplement agent loops.** multiplex supervises the vendor CLIs (`claude`, `codex`) as subprocesses and inherits their tools, agent loops, and worktree support. It does not call provider HTTP APIs directly or rebuild the reasoning loop.
- **Do not rebuild Weights & Biases.** Metrics storage, loss curves, and run comparison are solved. Integrate an existing tracker (W&B / Aim / Trackio). The secretary *embeds and aggregates*; it does not reimplement plotting or metric storage.
- **Do not build a remote daemon / cluster orchestrator.** Persistence is delivered by quiesce-and-resume (Section 8), not an always-on server. Local agents do not make progress while paused; that is acceptable and documented.
- **Do not make the kernel configurable.** The producer/consumer split, the normalized event bus, the milestone schema, the artifact-directory contract, and the read-only guarantee on observers are invariant. Config parameterizes roles *on top of* the fixed kernel.
- **Do not over-fan-out executors.** The default executor count is low (2–3). Raw parallelism relocates the bottleneck to the human review queue and makes the coding interface *worse*, not better.
- **Do not over-abstract early.** Build the core hardwired to work for one real project first. Extract the config surface only from what actually varies across two concrete project shapes (see Section 12). A meta-tool that is configurable before it has worked once will grow the wrong knobs.

---

## 3. Architecture

Two layers. The core is always on; the observers are optional and read-only.

```
                        multiplex (Rust supervisor)
                                   |
     ┌────────────── CORE (always on) ──────────────┐
     |                                               |
  Orchestrator ──spawns──> Executors (worktree-isolated)
     |                          |
     |                          └─> Sweep runner ──> Execution backend
     |                                   |            (local GPU / RunPod / Modal / Slurm)
     └──> reads/writes Campaign Ledger <─┘
                                   |
                    Normalized event bus + SQLite state
                                   |
     ┌──────────── OBSERVERS (optional, read-only) ──┐
     |                                               |
   Secretary (dashboard)                    Writer (paper/blog draft)
```

### 3.1 Supervision model

Each **role** is a vendor CLI process the supervisor owns:

- Claude roles run `claude` (interactive for the orchestrator; headless `claude -p` for background roles), configured to connect to multiplex's local MCP server.
- Codex roles run `codex` similarly.

The supervisor owns each process's stdio, lifecycle, restart, and the mapping from process → role → worktree. The user's terminal attaches to the orchestrator; executors, sweeps, and observers run in the background.

### 3.2 Provider-agnostic event normalization

Because Codex and Claude have different harnesses, **observability cannot depend on Claude Code hooks.** The supervisor parses each provider's structured output (`claude --output-format stream-json`, Codex's equivalent JSON stream) through a per-provider **adapter** into one normalized event type:

```
MultiplexEvent {
  id: Ulid,
  ts: DateTime,
  role: Role,                 // orchestrator | executor{n} | sweep | secretary | writer
  session_id: String,         // vendor-resumable session id
  kind: EventKind,            // tool_use | tool_result | message | milestone
                              // | task_started | task_done | approval_request | error
  payload: Json,
}
```

Every event is appended to SQLite and broadcast on an in-process channel (and a WebSocket) that observers subscribe to. This normalized stream is the single bus. Claude Code hooks remain an *optional* deterministic-capture enhancement layered on top for Claude roles, never a requirement.

### 3.3 Local MCP server (the provider-agnostic control surface)

multiplex runs a local MCP server exposing tools to every role (both `claude` and `codex` support MCP). This replaces the Claude-hooks dependency for the things that must work across providers:

- `record_milestone(title, kind, artifact_paths[], assessment)` — a role declares a milestone with structured artifacts and its own read on whether the result is good.
- `request_approval(proposal)` — the orchestrator posts a change/experiment proposal; returns the human decision.
- `ledger_append(entry)` — append a structured campaign-ledger entry.
- `ledger_query(filter)` — retrieve cross-experiment context (this is how the orchestrator keeps campaign memory).
- `campaign_status()` — current roadmap cursor, open PRs, running sweeps, recent decisions.

### 3.4 State

Single SQLite database at `.multiplex/state.db` (events, ledger, roles, sessions, sweeps, approvals). Human-readable mirrors written to `.multiplex/ledger/*.md` and `.multiplex/runs/` so the state is inspectable and git-friendly without opening the DB.

---

## 4. CLI surface

Binary: `multiplex` (install an `mx` alias). Use `clap`. Async runtime: `tokio`.

- `multiplex init` — profile the repo, propose a config, elicit the deltas, persist `.multiplex/config.toml`. Asks the **autonomy ceiling** explicitly (Section 6.3). Idempotent; `--reconfigure` re-elicits.
- `multiplex run [--task <id>|--roadmap]` — start the core loop. Attaches your terminal to the orchestrator. Observers start only if enabled in config.
- `multiplex pause` — quiesce all roles to a safe checkpoint and flush (Section 8).
- `multiplex resume` — rehydrate and re-attach.
- `multiplex status` — one-screen view of roles, sweeps, open PRs, ledger head, quota state. Works without the dashboard.
- `multiplex dash` — open the secretary dashboard (only if the observer is enabled).
- `multiplex ledger [show|export]` — inspect or export the campaign ledger.
- `multiplex attach <role>` — attach the terminal to a background role's session.

Default with no observers and no roadmap: `multiplex run` is just a well-supervised orchestrator session with worktree executors and pause/resume available. That is the everyday-coding baseline.

---

## 5. Config and project profiler

### 5.1 Profiler

`init` runs a **project profiler** that reads a *bounded, prioritized* set of markdown — `README`, `ROADMAP.md`, `CLAUDE.md`, top-level `docs/*.md` — never the whole tree (stale sprawl misleads it). From that it infers project kind (e.g. `ml-training`, `inference-systems`, `app`, `library`), a suggested executor count, and default observer profiles. It **proposes**; it never silently configures. Flow: profile → propose → user confirms/overrides deltas → persist. Subsequent runs read the persisted config.

### 5.2 Config schema (`.multiplex/config.toml`)

```toml
[project]
kind = "ml-training"              # profiler-inferred, user-confirmed
goal = "..."                      # pulled from ROADMAP/README

[models]                          # provider-agnostic; cost-aware defaults
orchestrator = "claude:strong"    # <provider>:<tier>
executor     = "claude:strong"
sweep        = "codex:cheap"
secretary    = "claude:cheap"     # observers default to cheap tiers
writer       = "claude:strong"

[gate]
# default: propose-and-wait for anything touching a protected branch;
# batch-and-stack (produce a PR stack to review) for isolated worktree work
mode = "auto"                     # auto | always-gate | batch

[autonomy]                        # the hard stops the fleet must never cross unattended
never = ["push-to-protected", "merge-pr", "delete-data"]
max_unattended_actions = 40
spend_backoff = true

[executors]
count = 2
isolation = "worktree"

[execution]                       # where sweeps/runs actually run; user-configurable per project
backend = "local"                 # local | runpod | modal | slurm | databricks
tracker = "wandb"                 # wandb | aim | trackio

[observers]
secretary = false                 # OFF by default
writer    = false                 # OFF by default

[secretary]                       # only read when observers.secretary = true
panels   = ["loss_curves", "sample_gallery", "run_compare", "milestone_feed", "approval_console"]
priority = "diverging_runs_first"
refresh  = "on_milestone"

[writer]                          # only read when observers.writer = true
target  = ["paper"]
venue   = "ICLR"
figures = ["reconstruction_gif", "loss_curve", "ablation_table"]

[capture]                         # deterministic artifact producers, project-provided scripts
jobs = []                         # e.g. [{ name="vae_gif", cmd="python scripts/sample.py ..." , on="checkpoint" }]
```

Only `[project]`, `[models]`, `[gate]`, `[autonomy]`, `[executors]`, `[execution]` belong to the core. Everything under `[observers]`, `[secretary]`, `[writer]`, `[capture]` is optional surface with sane defaults.

---

## 6. Core components

### 6.1 Orchestrator

The role the user lives in. Responsibilities:

- Read `ROADMAP.md` (or the given task), pick the next item, and maintain campaign context by querying the ledger — so it reasons about the *series* of experiments, not one run in isolation.
- Spawn worktree-isolated reviewer/executor work, assemble proposals, and route them through the gate (Section 6.2).
- Hold standards via the **acceptance / publishability policy** (Section 6.4) rather than "milestone hit → done."
- Record its decisions and reasoning to the ledger (accept & advance, or reject & propose a revisit/alternative), so context compounds.

This is the piece to make genuinely good even with everything else stripped away. Invest here.

### 6.2 Gate modes

- `auto` (default): propose-and-wait for anything touching a protected branch (main); batch-and-stack for isolated worktree work — the orchestrator runs a batch of independent roadmap items and hands back a **stack of PRs** (via `gh`, PR-per-change, stacks allowed) for review.
- `always-gate`: every executor action affecting the repo waits on the human.
- `batch`: maximize throughput within the autonomy ceiling; gate only at the ceiling.

Approvals route through the MCP `request_approval` tool. If the secretary is on, its dashboard hosts the approval console; if off, approvals surface in the orchestrator terminal. **Approvals must not serialize the fleet** — independent roadmap items proceed while one waits; model the roadmap as a queue, not a single blocking pipeline.

### 6.3 Autonomy ceiling

Asked explicitly at `init`, stored in `[autonomy]`, re-askable. Defines hard stops the fleet may never cross unattended (push to protected, merge, delete, spend backoff, max unattended actions). The governor (Section 9) enforces. Conservative default: never push to protected, never merge, never delete.

### 6.4 Acceptance / publishability policy

The orchestrator evaluates completed work against acceptance criteria drawn from the roadmap item **and** a project-level publishability policy — e.g. "beats baseline by ≥X, reproducible across N seeds, ablation isolates the claimed mechanism." A *hit* milestone can still be *unpublishable* or *not prod-ready*; in that case the orchestrator rejects, records why, and proposes a revisit or an alternative direction. Make the criteria machine-checkable where possible; keep the judgment call (is this the *right* result, not just a passing one) explicit in the prompt and logged to the ledger. This is the "understands the bigger picture" requirement — it is core, not an observer.

### 6.5 Executors

Worktree-isolated (`isolation: worktree`) vendor sessions. Reviewers read; executors implement, run tests, and open PRs via `gh`. Default count 2. Provision per-worktree runtime state (ports, DB names) via a create hook so file isolation isn't undone by runtime-state collisions.

### 6.6 Campaign ledger (load-bearing)

The differentiated value of this tool. An append-only, structured record of the whole campaign: experiments, configs, results, artifact/checkpoint links, roadmap status, and orchestrator decisions ("tried X, didn't beat baseline, revisiting because Y"). Populated **passively** from milestone records, sweep results, PR merges, and orchestrator assessments — not manual logging. Stored in SQLite with a markdown mirror in `.multiplex/ledger/`.

Two consumers: the orchestrator reads it to keep cross-experiment context (making it smarter *now*), and the writer reads it to make the paper nearly write itself (later, and only if enabled). Because the core keeps the ledger regardless, the core earns its keep even when observers are dark.

### 6.7 Sweep runner and execution backends

Not an agent — a dispatcher. Abstract over an `ExecutionBackend` trait with implementations for `local`, `runpod`, `modal`, `slurm`, `databricks`; the user configures/conveys which per project. Each job logs metrics to the configured tracker and drops a `record_milestone` on checkpoint. Do not spawn one agent per run — one runner dispatches N jobs; the bus captures results.

**Capture jobs** are deterministic, project-provided scripts (`[capture]`) triggered on checkpoint milestones — e.g. render VAE reconstructions to a GIF, re-render a loss plot. They *produce* visual artifacts; observers only *select* from them. Keep production deterministic and selection agent-driven; never blur the two.

---

## 7. Observers (optional, off by default, read-only)

Both subscribe to the same normalized event bus + artifact store + tracker the core already produces. Neither has write access to any worktree. Neither is in the critical path.

### 7.1 Secretary

A daemon + local web server rendering a dashboard from a **fixed panel catalog** (Section 10). It does not generate arbitrary UI; it *selects and arranges* catalog panels by salience and binds live data. Curation is **rules-first** (diverged loss → promote; new checkpoint → surface samples; sweep finished → show comparison) with a **debounced** LLM salience pass on top, re-evaluated on milestone or every N seconds — never per frame. Hosts the approval console when `gate.mode` routes there. Runs on a cheap model.

### 7.2 Writer

A headless, milestone-triggered, **batched** consumer. It does **not** live-write the paper (incremental prose accretion produces mush). It continuously maintains a structured evidence ledger + figure bank + section stubs from the campaign ledger and artifacts, and synthesizes coherent prose only in discrete drafting passes on request. Writes exclusively to `paper/`, never to code worktrees. Runs on a strong model.

---

## 8. Pause / resume

`multiplex pause`:
1. Signal every role to reach a safe checkpoint (finish the current tool call; never interrupt mid-write).
2. Capture each vendor session's resumable id.
3. Detach remote jobs (record RunPod/Modal/Slurm handles) — they keep running with the laptop closed.
4. Flush all state to SQLite.

`multiplex resume`:
1. Restart vendor sessions with their resume ids (`claude --resume <id>` / Codex equivalent).
2. Re-attach recorded remote-job handles.
3. Replay ledger context so roles regain campaign memory.

**Honest limitation, documented in `--help`:** while paused, only remote jobs make progress; local agents are frozen. This is the "nice pause for moving between places" behavior, not an always-on server.

---

## 9. Quota governor (cost-awareness under subscriptions)

Subscriptions give no clean token accounting, so the governor manages **concurrency and backoff**, not token budgets:

- Cap concurrent sessions; queue beyond the cap.
- Detect provider rate-limit / usage-limit signals and back off (exponential), pausing **lowest-priority roles first** — secretary before writer before executors before orchestrator.
- `models` per-role tiers are the static cost lever (cheap for secretary/sweep, strong for orchestrator/writer).
- Optional soft actions-per-hour budget tied to the autonomy ceiling.

---

## 10. Panel catalog (build with Claude Design)

A fixed, themed set of dashboard components, each a real HTML/component template with defined data-binding slots. Build these with Claude Design as a coherent set, then the secretary only ever composes from them. Minimum catalog:

- `loss_curves` — multi-run line chart (binds tracker series).
- `sample_gallery` — model-output viewer (binds `.multiplex/runs/*/samples`, GIFs).
- `run_compare` — sortable comparison table (binds sweep results).
- `milestone_feed` — chronological milestone stream (binds events where `kind = milestone`).
- `approval_console` — proposal + approve/reject (binds `request_approval`).
- `campaign_timeline` — ledger view of decisions/revisits (binds the campaign ledger).

Each panel declares its data contract (what slots it binds). The secretary and the design stay in contract because the panel set is fixed; curation is *choosing among good panels by salience*, not emitting UI. This de-risks the auto-curation problem — build the catalog before the curator.

---

## 11. Data contracts

- **Artifact layout:** `.multiplex/runs/<run_id>/{checkpoints,metrics,samples,frames}/`, `.multiplex/ledger/*.md`, `.multiplex/state.db`, `.multiplex/config.toml`.
- **Milestone record:** `{ id, run_id, role, title, kind, ts, artifact_paths[], assessment }`.
- **Ledger entry:** `{ id, ts, kind: experiment|decision|result|revisit, roadmap_item, summary, metrics{}, artifact_refs[], rationale }`.
- **Event schema:** Section 3.2.
- **MCP tools:** Section 3.3.

Freeze these first; every other component reads or writes them. Build a deliberately dumb `status` view that just tails the bus to prove the contract end-to-end before building anything downstream.

---

## 12. Build plan

Build in this order. Do not skip ahead to observers.

- **Phase 0 — spine.** Rust CLI skeleton, one provider adapter (`claude`), subprocess supervision, normalized event bus, SQLite, `status`. Freeze the data contracts (Section 11).
- **Phase 1 — core loop.** Orchestrator + worktree executors + `gh` PR flow + gate modes. This is the everyday-coding baseline; make it good here.
- **Phase 2 — memory + standards.** Campaign ledger (passive population) + acceptance/publishability policy + `ledger` commands.
- **Phase 3 — pause/resume.**
- **Phase 4 — second provider + governor.** Codex adapter, model-per-role, quota governor.
- **Phase 5 — secretary.** Panel catalog (Claude Design) → dashboard → rules-first curation → debounced salience → approval console.
- **Phase 6 — writer.** Evidence ledger → figure bank → drafting passes.

### Guard against overfitting to one paper

The config surface must be *discovered*, not invented. Build Phases 0–2 effectively hardwired for one real project (a generative-vision repo exercises the writer/secretary hardest). Only when you go to point it at a second, structurally different project (a mobile app with no sweeps whose "results" are UI states; an inference repo whose figures are latency curves) do you extract which config keys actually vary. Slots that seemed like they'd vary but don't should be deleted from the schema, not kept "for flexibility." Two concrete instances define the abstraction; the first paper must not.

---

## 13. Anticipated researcher needs (design for these, don't build them yet)

These are foreseeable and should not be designed *against* — leave clean seams, implement later:

- **Cross-repo campaigns.** A research thrust spans multiple repos (model, eval harness, paper). The ledger should key on a campaign id, not a single repo, so this is an extension, not a rewrite.
- **Lit-review / ideation intake.** Organizing prior work and framing is real research time. A future read-only "librarian" observer fits the same bus/ledger pattern; leave the observer interface generic enough to add one.
- **Result provenance for rebuttals.** Reviewers ask "why this number." Every figure/claim in the writer's output should trace to a ledger entry → run_id → commit. Keep that chain intact from Phase 2.
- **Reproducibility export.** `multiplex ledger export` should be able to emit a campaign as a reproducible manifest (configs + commits + seeds + artifacts) — valuable for both papers and prod handoff.
- **Prod-handoff mode.** The same acceptance-policy machinery generalizes from "publishable" to "prod-ready" (SLOs, canary results). It's the same gate with a different policy — don't special-case publishing.

Leave the seams; resist building any of this until the core has served two real projects.
