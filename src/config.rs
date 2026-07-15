//! Config schema (spec Section 5.2) and the `.multiplex/config.toml` contract.
//!
//! Only `[project]`, `[models]`, `[gate]`, `[autonomy]`, `[executors]`,
//! `[execution]` belong to the core. Everything under `[observers]`,
//! `[secretary]`, `[writer]`, `[capture]` is optional surface with sane defaults
//! and is only read when the relevant observer is enabled.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// The provider behind a role. Both are supervised vendor CLIs (spec Section 2:
/// never call provider HTTP APIs directly).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    Claude,
    Codex,
}

/// A cost tier. The static cost lever (spec Section 9): cheap for
/// secretary/sweep, strong for orchestrator/writer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Tier {
    Cheap,
    Strong,
}

/// A `<provider>:<tier>` model reference, e.g. `claude:strong`. Kept as a parsed
/// pair so the supervisor can map it to concrete CLI flags per provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelRef {
    pub provider: Provider,
    pub tier: Tier,
}

impl ModelRef {
    pub fn new(provider: Provider, tier: Tier) -> Self {
        Self { provider, tier }
    }
}

impl std::fmt::Display for ModelRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let p = match self.provider {
            Provider::Claude => "claude",
            Provider::Codex => "codex",
        };
        let t = match self.tier {
            Tier::Cheap => "cheap",
            Tier::Strong => "strong",
        };
        write!(f, "{p}:{t}")
    }
}

impl std::str::FromStr for ModelRef {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (p, t) = s
            .split_once(':')
            .ok_or_else(|| format!("model ref must be `provider:tier`, got `{s}`"))?;
        let provider = match p {
            "claude" => Provider::Claude,
            "codex" => Provider::Codex,
            other => return Err(format!("unknown provider `{other}`")),
        };
        let tier = match t {
            "cheap" => Tier::Cheap,
            "strong" => Tier::Strong,
            other => return Err(format!("unknown tier `{other}`")),
        };
        Ok(ModelRef { provider, tier })
    }
}

// ModelRef serializes as its `provider:tier` string form in TOML.
impl Serialize for ModelRef {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for ModelRef {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Project {
    /// Profiler-inferred, user-confirmed project kind.
    pub kind: String,
    /// Pulled from ROADMAP/README.
    #[serde(default)]
    pub goal: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Models {
    pub orchestrator: ModelRef,
    pub executor: ModelRef,
    pub sweep: ModelRef,
    pub secretary: ModelRef,
    pub writer: ModelRef,
}

impl Default for Models {
    fn default() -> Self {
        // Cost-aware defaults (spec Section 5.2): observers cheap, core strong.
        Self {
            orchestrator: ModelRef::new(Provider::Claude, Tier::Strong),
            executor: ModelRef::new(Provider::Claude, Tier::Strong),
            sweep: ModelRef::new(Provider::Codex, Tier::Cheap),
            secretary: ModelRef::new(Provider::Claude, Tier::Cheap),
            writer: ModelRef::new(Provider::Claude, Tier::Strong),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GateMode {
    /// Propose-and-wait for protected-branch work; batch-and-stack isolated work.
    Auto,
    /// Every repo-affecting action waits on the human.
    AlwaysGate,
    /// Maximize throughput within the autonomy ceiling; gate only at the ceiling.
    Batch,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Gate {
    pub mode: GateMode,
}

impl Default for Gate {
    fn default() -> Self {
        Self {
            mode: GateMode::Auto,
        }
    }
}

/// The autonomy ceiling (spec Section 6.3): hard stops the fleet may never cross
/// unattended. Conservative defaults.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Autonomy {
    pub never: Vec<String>,
    pub max_unattended_actions: u32,
    pub spend_backoff: bool,
}

impl Default for Autonomy {
    fn default() -> Self {
        Self {
            never: vec![
                "push-to-protected".into(),
                "merge-pr".into(),
                "delete-data".into(),
            ],
            max_unattended_actions: 40,
            spend_backoff: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Executors {
    /// Default is low on purpose (spec Section 2: do not over-fan-out).
    pub count: u32,
    pub isolation: String,
    /// Optional per-worktree create hook (spec Section 6.5): a shell command run
    /// after a worktree is created, with `MULTIPLEX_EXEC_INDEX`, `MULTIPLEX_PORT`,
    /// and `MULTIPLEX_WORKTREE` in its environment, so runtime-state collisions
    /// (ports, DB names) don't undo file isolation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub create_hook: Option<String>,
}

impl Default for Executors {
    fn default() -> Self {
        Self {
            count: 2,
            isolation: "worktree".into(),
            create_hook: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Execution {
    /// local | runpod | modal | slurm | databricks.
    pub backend: String,
    /// wandb | aim | trackio.
    pub tracker: String,
}

impl Default for Execution {
    fn default() -> Self {
        Self {
            backend: "local".into(),
            tracker: "wandb".into(),
        }
    }
}

/// The acceptance / publishability policy (spec Section 6.4). Core, not an
/// observer: the orchestrator holds standards rather than rubber-stamping a
/// milestone. `checks` are machine-checkable commands run in the executor's
/// worktree; `policy` is the prose standard used in the judgment call and logged.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Acceptance {
    /// Shell commands that must succeed for a change to be acceptable,
    /// e.g. `["cargo build", "cargo test"]`. Empty = no machine checks.
    #[serde(default)]
    pub checks: Vec<String>,
    /// Project-level publishability / prod-readiness standard (prose). A *hit*
    /// milestone can still be unpublishable; this is the bar it's judged against.
    #[serde(default)]
    pub policy: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Observers {
    #[serde(default)]
    pub secretary: bool,
    #[serde(default)]
    pub writer: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Secretary {
    #[serde(default = "default_panels")]
    pub panels: Vec<String>,
    #[serde(default = "default_priority")]
    pub priority: String,
    #[serde(default = "default_refresh")]
    pub refresh: String,
}

fn default_panels() -> Vec<String> {
    vec![
        "loss_curves".into(),
        "sample_gallery".into(),
        "run_compare".into(),
        "milestone_feed".into(),
        "approval_console".into(),
    ]
}
fn default_priority() -> String {
    "diverging_runs_first".into()
}
fn default_refresh() -> String {
    "on_milestone".into()
}

impl Default for Secretary {
    fn default() -> Self {
        Self {
            panels: default_panels(),
            priority: default_priority(),
            refresh: default_refresh(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Writer {
    #[serde(default)]
    pub target: Vec<String>,
    #[serde(default)]
    pub venue: String,
    #[serde(default)]
    pub figures: Vec<String>,
}

/// A deterministic, project-provided capture job (spec Section 6.7).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CaptureJob {
    pub name: String,
    pub cmd: String,
    /// Trigger, e.g. "checkpoint".
    pub on: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Capture {
    #[serde(default)]
    pub jobs: Vec<CaptureJob>,
}

/// The full `.multiplex/config.toml` document.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    pub project: Project,
    #[serde(default)]
    pub models: Models,
    #[serde(default)]
    pub gate: Gate,
    #[serde(default)]
    pub autonomy: Autonomy,
    #[serde(default)]
    pub executors: Executors,
    #[serde(default)]
    pub execution: Execution,
    #[serde(default)]
    pub acceptance: Acceptance,
    #[serde(default)]
    pub observers: Observers,
    #[serde(default)]
    pub secretary: Secretary,
    #[serde(default)]
    pub writer: Writer,
    #[serde(default)]
    pub capture: Capture,
}

impl Config {
    /// Load `.multiplex/config.toml` under `root`.
    pub fn load(root: &Path) -> Result<Config> {
        let path = Self::path(root);
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("reading config at {}", path.display()))?;
        toml::from_str(&text).with_context(|| format!("parsing config at {}", path.display()))
    }

    /// Persist to `.multiplex/config.toml` under `root`.
    pub fn save(&self, root: &Path) -> Result<()> {
        let path = Self::path(root);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let text = toml::to_string_pretty(self).context("serializing config")?;
        std::fs::write(&path, text).with_context(|| format!("writing config to {}", path.display()))
    }

    pub fn path(root: &Path) -> PathBuf {
        root.join(".multiplex").join("config.toml")
    }

    pub fn exists(root: &Path) -> bool {
        Self::path(root).exists()
    }

    /// The model ref for a given role kind, honoring `[models]`.
    pub fn model_for(&self, role: &crate::contracts::Role) -> ModelRef {
        use crate::contracts::Role;
        match role {
            Role::Orchestrator => self.models.orchestrator,
            Role::Executor(_) => self.models.executor,
            Role::Sweep => self.models.sweep,
            Role::Secretary => self.models.secretary,
            Role::Writer => self.models.writer,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_ref_roundtrips() {
        let m: ModelRef = "codex:cheap".parse().unwrap();
        assert_eq!(m.provider, Provider::Codex);
        assert_eq!(m.tier, Tier::Cheap);
        assert_eq!(m.to_string(), "codex:cheap");
    }

    #[test]
    fn config_roundtrips_through_toml() {
        let cfg = Config {
            project: Project {
                kind: "app".into(),
                goal: "test".into(),
            },
            models: Models::default(),
            gate: Gate::default(),
            autonomy: Autonomy::default(),
            executors: Executors::default(),
            execution: Execution::default(),
            acceptance: Acceptance::default(),
            observers: Observers::default(),
            secretary: Secretary::default(),
            writer: Writer::default(),
            capture: Capture::default(),
        };
        let text = toml::to_string_pretty(&cfg).unwrap();
        let back: Config = toml::from_str(&text).unwrap();
        assert_eq!(back.project.kind, "app");
        assert_eq!(back.models.orchestrator.to_string(), "claude:strong");
        assert!(!back.observers.secretary);
    }
}
