//! Gateway configuration types.
//!
//! All `*Config` structs that make up the top-level [`GatewayConfig`] tree
//! plus their `Default` impls and serde defaults. Extracted from
//! `gateway/mod.rs` so the control-plane file isn't dominated by data
//! definitions.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::agent::AgentConfig;
use crate::channels::ChannelType;
use crate::mcp::McpSettings;
use crate::security::pairing::DmPolicy;

/// Gateway configuration
///
/// `#[serde(default)]` is load-bearing, not cosmetic: several call sites parse
/// a `config.toml` written by hand or by an older build straight into this
/// type, and without it any file missing a single field fails to deserialize.
/// The failure mode was the worst kind — the daemon logged a warning and
/// carried on with `GatewayConfig::default()`, so *every* setting in the file
/// was silently discarded, not just the missing one.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct GatewayConfig {
    /// Host to bind to
    pub host: String,
    /// Port for gateway control plane (serves API + WebSocket + SPA)
    pub port: u16,
    /// Default agent configuration
    pub default_agent: AgentConfig,
    /// Channel configurations
    pub channels: HashMap<String, ChannelConfig>,
    /// Vector memory configuration
    #[serde(default)]
    pub vector_memory: VectorMemoryConfig,
    /// Plugin system configuration
    #[serde(default)]
    pub plugins: PluginConfig,
    /// Hot reload configuration
    #[serde(default)]
    pub hot_reload: HotReloadConfig,
    /// ACP (Agent Control Plane) configuration
    #[serde(default)]
    pub acp: AcpConfig,
    /// Cron scheduler configuration
    #[serde(default)]
    pub cron: CronConfig,
    /// Skill lifecycle configuration
    #[serde(default)]
    pub skills: SkillsConfig,
    /// Heartbeat scheduler configuration
    #[serde(default)]
    pub heartbeat: crate::heartbeat::HeartbeatConfig,
    /// Security configuration
    #[serde(default)]
    pub security: SecurityConfig,
    /// Syscity Cloud integration (§2.7; feature `cloud`)
    #[cfg(feature = "cloud")]
    #[serde(default)]
    pub cloud: crate::cloud::config::CloudConfig,
    /// Storage adapter configuration
    #[serde(default)]
    pub storage: StorageConfig,
    /// LLM Provider configurations (provider name -> config)
    #[serde(default)]
    pub providers: HashMap<String, crate::model_router::ProviderConfig>,
    /// Default model name (e.g., "claude-3-sonnet-20240229", "qwen3.5-plus")
    #[serde(default = "default_model")]
    pub model: String,
    /// Model provider (e.g., "anthropic", "openai")
    #[serde(default = "default_model_provider")]
    pub model_provider: String,
    /// Per-agent model binding (agent_id -> concrete model ID). Sessions
    /// inherit this when they have no explicit model pin; empty map = global
    /// default.
    #[serde(default)]
    pub agent_models: HashMap<String, String>,
    /// Per-role auxiliary model IDs (role -> concrete model ID), e.g.
    /// `session_title = "claude-haiku-5-5"`. The role names are the constants
    /// in [`crate::model_router::roles`]. A role with no entry uses `model`,
    /// so an unconfigured deployment is unchanged.
    #[serde(default)]
    pub model_roles: HashMap<String, String>,
    /// Per-agent parameter overrides (agent_id -> overrides). A named agent's
    /// effective runtime config is its personality-derived base config with
    /// these fields layered on top. The default agent has no entry — it is
    /// configured directly through `default_agent`.
    #[serde(default)]
    pub agent_overrides: HashMap<String, AgentOverrides>,
    /// MCP server configurations (auto-connected on startup)
    #[serde(default)]
    pub mcp: McpSettings,
    /// Live spend and action-rate guard for LLM calls.
    #[serde(default)]
    pub cost_guard: CostGuardConfig,
    /// Workspace directory for file operations.
    /// All relative paths are resolved against this directory.
    /// When `workspace_only` is true, file operations are restricted to this
    /// directory.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_dir: Option<std::path::PathBuf>,
    /// When true, restrict file operations to `workspace_dir`.
    #[serde(default)]
    pub workspace_only: bool,
    /// Browser configuration (bridge, profiles, pool)
    #[cfg(feature = "browser")]
    #[serde(default)]
    pub browser: crate::config::BrowserConfig,
    /// Computer / desktop automation configuration
    #[serde(default)]
    pub computer: crate::config::ComputerConfig,
    /// Dream scheduler configuration for background memory consolidation.
    ///
    /// This is the same shape as `[memory.dreaming]`; both are read (see
    /// [`GatewayConfig::effective_dreaming`]). `[dreaming]` at the top level is
    /// the original key and stays supported.
    #[serde(default)]
    pub dreaming: crate::config::MemoryDreamingConfig,
    /// Memory subsystem configuration (`[memory]`, `[memory.tier]`,
    /// `[memory.multimodal]`, `[memory.effectiveness]`, `[memory.dreaming]`).
    ///
    /// The gateway used to drop this section on the floor: `Config` (the CLI
    /// type) has it, `GatewayConfig` did not, and without
    /// `deny_unknown_fields` the TOML parsed fine and the operator's
    /// `[memory.tier] enabled = true` looked applied while nothing read it.
    /// `Option` rather than a defaulted value on purpose: its presence is the
    /// only way to tell "the operator wrote a `[memory]` section" from "the
    /// defaults applied", which is what startup uses to warn that the tier
    /// section does not switch on a tiered store (see
    /// `docs/modules/memory.md`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory: Option<crate::config::MemoryConfig>,
    /// Standing orders configuration (persistent background agent programs)
    #[serde(default)]
    pub standing_orders: crate::standing_orders::config::StandingOrderConfig,
    /// Capability set configuration (profile, scope, enabled sets)
    #[serde(default)]
    pub capabilities: crate::config::CapabilitiesConfig,
    /// Web search provider configuration.
    #[serde(default)]
    pub search: SearchConfig,
    /// Quality gate configuration for pre-release gating.
    #[serde(default)]
    pub quality_gate: crate::gateway::quality_gate::QualityGateConfig,
    /// Knowledge Base configuration for auto-ingest and watcher.
    #[serde(default)]
    pub knowledge_base: KnowledgeBaseConfig,
    /// Observability retention configuration for per-turn records.
    #[serde(default)]
    pub observe: ObserveConfig,
    /// Online update configuration (self-update via GitHub Releases).
    #[serde(default)]
    pub update: UpdateConfig,
    /// Harness self-tuning configuration (§十二: 可反馈/可复盘/可调参/护栏).
    #[serde(default)]
    pub eval: EvalConfig,
    /// TUI client preferences (appearance). Persisted here so the client can
    /// restore its theme on next launch and share it across machines.
    #[serde(default)]
    pub tui: TuiConfig,
    /// Claude-Code-style tool permissions: default mode, the bypass flag,
    /// and allow/deny/ask rules. The registry's gate consults this before
    /// every tool call; `permissions.*` config arms and the session mode
    /// override update the shared runtime live.
    #[serde(default)]
    pub permissions: crate::tools::PermissionsConfig,
}

/// Which palette the TUI should render with. `Auto` asks the terminal (an
/// OSC 11 query) and falls back to dark when no answer comes back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemeSetting {
    Dark,
    Light,
    #[default]
    Auto,
}

/// Client-facing TUI preferences, persisted in gateway config.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TuiConfig {
    /// The theme setting the TUI resolves at startup.
    pub theme: ThemeSetting,
    /// Ring the terminal when a prompt blocks the turn (an approval or an
    /// `ask`). On by default because the cost of missing one is a turn that
    /// waits forever, but a terminal that does not know `OSC 777` has only the
    /// bell left, so this is the switch for "stop making that noise".
    pub notify: bool,
}

impl Default for TuiConfig {
    fn default() -> Self {
        Self {
            theme: ThemeSetting::Auto,
            notify: true,
        }
    }
}

/// Harness self-tuning configuration.
///
/// Gates the background scalar optimizer that hot-updates the default agent's
/// scalar parameters (§十二 可调参). New fields added here must default to
/// disabled so existing configs never start tuning unexpectedly.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EvalConfig {
    /// Scalar optimizer that probes and hot-updates default-agent scalars.
    #[serde(default)]
    pub optimizer: ScalarOptimizerConfig,
    /// 回归集治理：难度分层 + 覆盖标签加权进套件（§八）。
    #[serde(default)]
    pub badcase_governance: BadcaseGovernanceConfig,
    /// 人工复核固定抽样率（§三）。
    #[serde(default)]
    pub human_review: HumanReviewConfig,
    /// 在线质量监控：高风险命中 → LLM Judge 深评（§八）。
    #[serde(default)]
    pub online_monitoring: OnlineMonitoringConfig,
    /// 压缩质量量化指标与门槛（§三）。
    #[serde(default)]
    pub compression_quality: CompressionQualityConfig,
    /// 结构提议器（工具描述 / prompt / SOP 改版候选，§十二 ⑤）。
    #[serde(default)]
    pub proposer: StructuralProposerConfig,
    /// 生产流量在线采样打分（§…）：持久化线上 turn 样本供后续打分/压缩门禁/
    /// feedback 聚合/影子回放流水线读取。
    #[serde(default)]
    pub sampling: OnlineSamplingConfig,
}

/// Configuration for the background scalar optimizer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScalarOptimizerConfig {
    /// Master switch. When false, `eval.optimizer.run` reports `disabled` and
    /// the scheduler does not start.
    #[serde(default)]
    pub enabled: bool,
    /// Scheduling cadence between runs ("30m", "1h", "manual" = never).
    #[serde(default = "default_optimizer_cadence")]
    pub cadence: String,
    /// Maximum number of scalar candidates applied per run.
    #[serde(default = "default_optimizer_max_steps")]
    pub max_steps: u32,
    /// Perturbation delta for continuous scalars (temperature ± delta).
    #[serde(default = "default_optimizer_delta")]
    pub delta: f64,
    /// Allowed temperature range for probe candidates (安全区域锁定).
    #[serde(default = "default_optimizer_temp_bounds")]
    pub temperature_bounds: [f64; 2],
    /// Guardrails between candidate generation and application (§十二 护栏).
    #[serde(default)]
    pub guardrails: OptimizerGuardrailConfig,
    /// 统计判定：候选过治理后回归套件跑 harness + bootstrap，仅 Improved 出
    /// patch（§十二 ⑤⑥ 纪律）。关闭时回退到 guardrails 闸门行为。
    #[serde(default)]
    pub verdict: OptimizerVerdictConfig,
}

impl Default for ScalarOptimizerConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            cadence: default_optimizer_cadence(),
            max_steps: default_optimizer_max_steps(),
            delta: default_optimizer_delta(),
            temperature_bounds: default_optimizer_temp_bounds(),
            guardrails: OptimizerGuardrailConfig::default(),
            verdict: OptimizerVerdictConfig::default(),
        }
    }
}

/// Guardrail configuration for the scalar optimizer (§十二 护栏).
///
/// All fields default to safe/no-op values so existing configs never start
/// gating unexpectedly.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OptimizerGuardrailConfig {
    /// Master switch. When false the optimizer applies candidates with only
    /// the search-space fence (Phase 3 behavior).
    #[serde(default)]
    pub enabled: bool,
    /// Minimum shadow-eval pass rate a candidate must clear (used by the
    /// EvalHarness-based shadow evaluator; `0.0` disables the floor).
    #[serde(default = "default_guardrail_min_pass_rate")]
    pub min_shadow_pass_rate: f64,
    /// Circuit breaker: pause auto-apply after this many consecutive gate
    /// failures / rollbacks.
    #[serde(default = "default_guardrail_max_failures")]
    pub max_consecutive_failures: u32,
    /// Cooldown before an open breaker re-arms (seconds).
    #[serde(default = "default_guardrail_cooldown_secs")]
    pub cooldown_secs: u64,
    /// Reject candidates when the global cost guard has exceeded its budget.
    #[serde(default = "default_guardrail_cost_enabled")]
    pub cost_guard_enabled: bool,
    /// Reject when the recent down-vote ratio exceeds this (online signal).
    #[serde(default = "default_guardrail_max_down_ratio")]
    pub max_down_ratio: f64,
    /// Minimum number of votes required before the down-ratio gate fires.
    #[serde(default = "default_guardrail_min_votes")]
    pub min_votes: u32,
    /// Reject when this many `online:risk` badcases accumulate in the window.
    #[serde(default = "default_guardrail_max_online_risks")]
    pub max_online_risks: u32,
    /// Online-signal observation window (hours).
    #[serde(default = "default_guardrail_window_hours")]
    pub window_hours: u64,
}

impl Default for OptimizerGuardrailConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            min_shadow_pass_rate: default_guardrail_min_pass_rate(),
            max_consecutive_failures: default_guardrail_max_failures(),
            cooldown_secs: default_guardrail_cooldown_secs(),
            cost_guard_enabled: default_guardrail_cost_enabled(),
            max_down_ratio: default_guardrail_max_down_ratio(),
            min_votes: default_guardrail_min_votes(),
            max_online_risks: default_guardrail_max_online_risks(),
            window_hours: default_guardrail_window_hours(),
        }
    }
}

fn default_guardrail_min_pass_rate() -> f64 {
    0.7
}

fn default_guardrail_max_failures() -> u32 {
    2
}

fn default_guardrail_cooldown_secs() -> u64 {
    300
}

fn default_guardrail_cost_enabled() -> bool {
    true
}

fn default_guardrail_max_down_ratio() -> f64 {
    0.5
}

fn default_guardrail_min_votes() -> u32 {
    10
}

fn default_guardrail_max_online_risks() -> u32 {
    3
}

fn default_guardrail_window_hours() -> u64 {
    24
}

/// 标量优化器的统计判定（§十二 ⑤⑥ 纪律）。
///
/// 开启后，候选会经治理后回归套件跑 harness（多 trial）+ `compare_versions`
/// bootstrap 判定，**仅 `Improved` 出 patch**；关闭（默认）时回退到 guardrails
/// 闸门行为（启发式候选 + 三闸守护）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OptimizerVerdictConfig {
    /// 统计判定主开关。
    #[serde(default)]
    pub enabled: bool,
    /// 治理后回归套件 id（如 `"badcases"`）。`None` = 不跑 harness（回退闸门）。
    #[serde(default)]
    pub suite: Option<String>,
    /// 每任务 trial 数（bootstrap 需要 ≥2）。
    #[serde(default = "default_verdict_trials")]
    pub trials: usize,
    /// bootstrap 重采样次数。
    #[serde(default = "default_verdict_iterations")]
    pub bootstrap_iterations: usize,
    /// 置信水平（默认 0.95）。
    #[serde(default = "default_verdict_confidence")]
    pub confidence_level: f64,
    /// 线上回放 shadow 判定（§十二 ⑧ · N=1）：开启后候选经采样真实 turn 回放 +
    /// bootstrap 判定，仅 `Improved` 出 patch（优先于 `suite` harness 判定）。
    /// 默认关。
    #[serde(default)]
    pub replay_shadow: bool,
}

impl Default for OptimizerVerdictConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            suite: None,
            trials: default_verdict_trials(),
            bootstrap_iterations: default_verdict_iterations(),
            confidence_level: default_verdict_confidence(),
            replay_shadow: false,
        }
    }
}

fn default_verdict_trials() -> usize {
    2
}

fn default_verdict_iterations() -> usize {
    1000
}

fn default_verdict_confidence() -> f64 {
    0.95
}

/// 结构提议器配置（§十二 ⑤：工具描述 / prompt / SOP 改版）。
///
/// 开启 `verdict_enabled` 后，候选经 harness + bootstrap verdict，仅 `Improved`
/// 采纳；关闭时回退到确定性启发 `judge`。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StructuralProposerConfig {
    /// 统计判定开关：候选跑 harness + bootstrap verdict。
    #[serde(default)]
    pub verdict_enabled: bool,
    /// 回归套件 id。
    #[serde(default)]
    pub suite: Option<String>,
    #[serde(default = "default_verdict_trials")]
    pub trials: usize,
    #[serde(default = "default_verdict_iterations")]
    pub bootstrap_iterations: usize,
    #[serde(default = "default_verdict_confidence")]
    pub confidence_level: f64,
    /// 单次提议候选上限（cap）。
    #[serde(default = "default_proposer_max_candidates")]
    pub max_candidates: usize,
}

impl Default for StructuralProposerConfig {
    fn default() -> Self {
        Self {
            verdict_enabled: false,
            suite: None,
            trials: default_verdict_trials(),
            bootstrap_iterations: default_verdict_iterations(),
            confidence_level: default_verdict_confidence(),
            max_candidates: default_proposer_max_candidates(),
        }
    }
}

fn default_proposer_max_candidates() -> usize {
    4
}

/// 回归集治理：难度分层 + 覆盖标签加权（§八）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BadcaseGovernanceConfig {
    /// 难度标签 → trial 数乘子（如 `{"hard": 2.0, "medium": 1.5}`）。
    /// 命中的 badcase 按乘子放大其 trial 数（加权进套件）。
    #[serde(default)]
    pub difficulty_weights: HashMap<String, f64>,
    /// 未命中难度标签的默认权重。
    #[serde(default = "default_governance_default_weight")]
    pub default_weight: f64,
}

impl Default for BadcaseGovernanceConfig {
    fn default() -> Self {
        Self {
            difficulty_weights: HashMap::new(),
            default_weight: default_governance_default_weight(),
        }
    }
}

fn default_governance_default_weight() -> f64 {
    1.0
}

/// 人工复核固定抽样率（§三）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HumanReviewConfig {
    /// 固定抽样率 (0.0–1.0)。`Some(rate)` 时普通 case 也按 `rate` 抽样送人工
    /// 复核；`None`（默认）维持只兜低置信/冲突。
    #[serde(default)]
    pub sampling_rate: Option<f64>,
}

/// 在线质量监控（§八 在线质量监控）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OnlineMonitoringConfig {
    /// 高风险命中 → 触发 LLM Judge 深评。
    #[serde(default)]
    pub enabled: bool,
    /// 单 turn 命中风险数 ≥ 该值触发 LLM Judge。
    #[serde(default = "default_monitoring_risk_threshold")]
    pub llm_judge_risk_threshold: usize,
    /// Judge 模型覆盖（默认用 critic 模型）。
    #[serde(default)]
    pub judge_model: Option<String>,
}

impl Default for OnlineMonitoringConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            llm_judge_risk_threshold: default_monitoring_risk_threshold(),
            judge_model: None,
        }
    }
}

fn default_monitoring_risk_threshold() -> usize {
    2
}

/// 压缩质量量化（§三）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompressionQualityConfig {
    /// 记录压缩质量指标到 CompressionObservation。
    #[serde(default)]
    pub enabled: bool,
    /// token 保留率低于该值时标记质量告警（0.0 = 关闭告警）。
    #[serde(default = "default_compression_min_retention")]
    pub min_retention_ratio: f64,
}

impl Default for CompressionQualityConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            min_retention_ratio: default_compression_min_retention(),
        }
    }
}

fn default_compression_min_retention() -> f64 {
    0.5
}

/// 生产流量在线采样（§…）。
///
/// Persists a sampled subset of completed production turns to the
/// `turn_samples` store for the scoring / compression-gate / feedback
/// aggregation / shadow-replay pipelines. New fields added here must default
/// to disabled so existing configs never start writing samples unexpectedly.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OnlineSamplingConfig {
    /// Master switch. When false (default), no production turns are sampled.
    #[serde(default)]
    pub enabled: bool,
    /// Fraction of completed turns to keep in `[0.0, 1.0]`. `0.0` samples
    /// every turn (when `enabled`); a value in `(0.0, 1.0)` keeps roughly that
    /// fraction via a cheap deterministic per-turn skip.
    #[serde(default)]
    pub sample_rate: f64,
}

impl Default for OnlineSamplingConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            sample_rate: 0.0,
        }
    }
}

fn default_optimizer_cadence() -> String {
    "manual".to_string()
}

fn default_optimizer_max_steps() -> u32 {
    1
}

fn default_optimizer_delta() -> f64 {
    0.1
}

fn default_optimizer_temp_bounds() -> [f64; 2] {
    [0.0, 1.5]
}

/// Online update (self-update) configuration.
///
/// Controls whether the daemon checks for new releases and applies them via
/// `syscity update` / the web update flow. Set `enabled = false` to disable
/// the update endpoints entirely; `auto_check = false` disables the
/// background check at daemon startup (manual checks still work).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct UpdateConfig {
    /// Master switch for online updates.
    pub enabled: bool,
    /// Check for new releases in the background at daemon startup.
    pub auto_check: bool,
}

impl Default for UpdateConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            auto_check: true,
        }
    }
}

/// Observability (per-turn records) retention configuration.
///
/// Backs the daemon-startup sweep that prunes old turn JSON files and SQLite
/// metric rows (`llm_calls` / `tool_call_metrics` / `turn_outcomes`). Manual
/// `syscity observe prune --older-than` overrides this for a one-off run.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ObserveConfig {
    /// Keep turn records for this many days. Records older than this are
    /// pruned at daemon startup. `0` disables auto-cleanup.
    pub retention_days: u32,
    /// Fraction of turns whose *record* is written, in `[0.0, 1.0]`.
    ///
    /// `1.0` (the default) records every turn — the behaviour before this
    /// knob existed. A value in `(0.0, 1.0)` keeps roughly that fraction via a
    /// cheap deterministic per-turn-id hash, so a high-traffic deployment can
    /// bound disk use without turning observability off. `0.0` records none.
    pub sample_rate: f64,
    /// Whether to persist the untruncated `full.json` trace per turn.
    ///
    /// The bounded `summary.json` is always written; `full.json` is the
    /// append-only, untruncated request/response trace that is the raw
    /// material for offline improvement — and the part that grows without
    /// bound. `true` (the default) keeps it, matching prior behaviour. Set
    /// `false` to keep only the summary metrics and bound per-turn disk use.
    pub full_trace: bool,
}

impl Default for ObserveConfig {
    fn default() -> Self {
        Self {
            retention_days: 30,
            sample_rate: 1.0,
            full_trace: true,
        }
    }
}

impl ObserveConfig {
    /// Whether the turn identified by `turn_id` should have its record
    /// written, per [`Self::sample_rate`].
    ///
    /// Deterministic on the turn id, so replaying the same turn id makes the
    /// same decision (unlike `rand`, which would record a different subset on
    /// a retry). Rate `<= 0.0` keeps nothing; `>= 1.0` keeps everything.
    pub fn keeps_turn(&self, turn_id: &str) -> bool {
        crate::observe::keep_turn(turn_id, self.sample_rate)
    }
}

/// Per-agent parameter overrides layered on top of an agent's base config.
///
/// `None` fields mean "inherit the base value" (personality-derived for named
/// agents, `default_agent` for the default agent). All fields are optional so
/// an agent may override only the parameters it cares about.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentOverrides {
    /// Default temperature for completions.
    pub temperature: Option<f32>,
    /// Maximum tokens per completion.
    pub max_tokens: Option<u32>,
    /// Hard cap on conversation turns kept in context.
    pub max_turns: Option<usize>,
    /// How many of one round's proposed tool calls the engine executes.
    ///
    /// A per-round breadth cap, not a concurrency limit — see
    /// [`AgentConfig::max_tools_per_round`](crate::agent::AgentConfig).
    pub max_tools_per_round: Option<usize>,
    /// Restrict file operations to the agent's workspace directory.
    pub workspace_only: Option<bool>,
    /// Overrides the personality-derived system prompt when set.
    pub system_prompt: Option<String>,
    /// Maximum context window size (in tokens).
    pub max_context_tokens: Option<usize>,
    /// Tools this agent may use, when the deployment narrows them.
    ///
    /// See [`AgentConfig::allowed_tools`]: `None` leaves the registry's
    /// ordinary gates in charge, `Some` is an allowlist enforced both at
    /// schema time and per call. Set this per agent so one employee's agent
    /// cannot reach another's tools:
    ///
    /// ```toml
    /// [agent_overrides."agent-zhangsan"]
    /// allowed_tools = ["file_read", "file_write", "web_search", "memory"]
    /// ```
    pub allowed_tools: Option<Vec<String>>,
    /// This agent's own daily LLM spend cap, in cents.
    ///
    /// The gateway-wide `[cost_guard]` is one budget for the whole process: on
    /// a server hosting one agent per employee, one person's runaway loop
    /// exhausts it and *every* agent is refused. This is that person's fair
    /// share instead. `0` (or unset) means "no per-agent cap — the gateway-wide
    /// one still applies".
    pub daily_limit_cents: Option<u64>,
    /// This agent's own provider-calls-per-hour cap.
    ///
    /// See [`AgentOverrides::daily_limit_cents`]. `0` (or unset) means no
    /// per-agent cap.
    pub hourly_action_limit: Option<u64>,
    /// This agent's own narrowing of the gateway `[permissions]` posture.
    ///
    /// See [`AgentConfig::permissions`](crate::agent::AgentConfig): a stricter
    /// mode plus extra `deny`/`ask` rules. Narrow-only — no `allow` — so an
    /// agent's own config cannot loosen what the operator set.
    ///
    /// ```toml
    /// [agent_overrides."agent-zhangsan".permissions]
    /// mode = "plan"
    /// deny = ["shell:rm -rf*"]
    /// ```
    pub permissions: Option<crate::tools::AgentPermissions>,
    /// Who may *use* this agent, by the user id their channel established.
    ///
    /// Use authorization, not authentication: it decides which messages reach
    /// this agent, after the channel has already decided who the sender is.
    /// Unset (or containing `"*"`) means anyone who can reach the gateway may
    /// use the agent — the behaviour before this existed.
    ///
    /// ```toml
    /// [agent_overrides."agent-zhangsan"]
    /// allowed_users = ["zhangsan"]
    /// ```
    ///
    /// The id must match what the channel reports: a Telegram numeric user id,
    /// an iMessage handle, or `"shared"` / `"tailscale"` for the gateway's own
    /// single-identity modes. Under `shared_token` every caller resolves to
    /// `"shared"`, so a per-agent list there cannot distinguish people — use
    /// device pairing or channel ids if that matters.
    pub allowed_users: Option<Vec<String>>,
    /// The user this agent belongs to, when it is one person's assistant.
    ///
    /// Descriptive, not authoritative: `allowed_users` decides who may *use*
    /// the agent, and this only records who it is *for*, so a client can group
    /// "my agents" apart from the team's. Unset means a shared/team agent.
    ///
    /// ```toml
    /// [agent_overrides."agent-zhangsan"]
    /// owner = "zhangsan"
    /// ```
    ///
    /// Set automatically by `agents.create` to the caller's principal; an
    /// operator writing this by hand is doing the same thing expressly.
    pub owner: Option<String>,
}

impl AgentOverrides {
    /// True when no field is overridden.
    pub fn is_empty(&self) -> bool {
        self.temperature.is_none()
            && self.max_tokens.is_none()
            && self.max_turns.is_none()
            && self.max_tools_per_round.is_none()
            && self.workspace_only.is_none()
            && self.system_prompt.is_none()
            && self.max_context_tokens.is_none()
            && self.allowed_tools.is_none()
            && self.daily_limit_cents.is_none()
            && self.hourly_action_limit.is_none()
            && self.permissions.is_none()
            && self.allowed_users.is_none()
            && self.owner.is_none()
    }

    /// Overlay every non-`None` field onto a base `AgentConfig`.
    pub fn apply_to(&self, cfg: &mut AgentConfig) {
        if let Some(v) = self.temperature {
            cfg.temperature = v;
        }
        if let Some(v) = self.max_tokens {
            cfg.max_tokens = v;
        }
        if let Some(v) = self.max_turns {
            cfg.max_turns = Some(v);
        }
        if let Some(v) = self.max_tools_per_round {
            cfg.max_tools_per_round = v;
        }
        if let Some(v) = self.workspace_only {
            cfg.workspace_only = v;
        }
        if let Some(v) = self.system_prompt.clone() {
            cfg.system_prompt = v;
        }
        if let Some(v) = self.max_context_tokens {
            cfg.max_context_tokens = v;
        }
        if let Some(v) = &self.allowed_tools {
            cfg.allowed_tools = Some(v.clone());
        }
        if let Some(v) = &self.permissions {
            cfg.permissions = Some(v.clone());
        }
        if let Some(v) = &self.owner {
            cfg.owner = Some(v.clone());
        }
    }
}

/// Knowledge Base auto-ingest configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct KnowledgeBaseConfig {
    /// Auto-ingest stale/new KB documents on daemon startup.
    pub auto_ingest_on_startup: bool,
    /// Max concurrency for ingestion (default: 2).
    pub max_concurrent_ingests: usize,
}

impl Default for KnowledgeBaseConfig {
    fn default() -> Self {
        Self {
            auto_ingest_on_startup: false,
            max_concurrent_ingests: 2,
        }
    }
}

/// Parse a `config.set agent_overrides.<id>.permissions` value.
///
/// Shape: `{ "mode": "plan", "deny": ["shell:rm*"], "ask": ["web_fetch"] }`,
/// every key optional. Kept apart from the big match arm so it is unit-testable
/// on its own — this is the one arm whose whole job is refusing a bad value
/// (a misparsed narrowing would silently widen an agent's surface).
fn parse_agent_permissions(
    value: &serde_json::Value,
) -> std::result::Result<crate::tools::AgentPermissions, String> {
    let obj = value
        .as_object()
        .ok_or_else(|| "permissions must be an object".to_string())?;
    let string_list = |key: &str| -> std::result::Result<Vec<String>, String> {
        match obj.get(key) {
            None | Some(serde_json::Value::Null) => Ok(Vec::new()),
            Some(serde_json::Value::Array(items)) => items
                .iter()
                .map(|item| {
                    item.as_str()
                        .map(str::to_string)
                        .ok_or_else(|| format!("permissions.{key} must be an array of strings"))
                })
                .collect(),
            Some(_) => Err(format!("permissions.{key} must be an array of strings")),
        }
    };
    let mode = match obj.get("mode") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(s)) => Some(
            crate::tools::PermissionMode::parse(s)
                .ok_or_else(|| format!("unknown permissions.mode: '{s}'"))?,
        ),
        Some(_) => return Err("permissions.mode must be a string".to_string()),
    };
    Ok(crate::tools::AgentPermissions {
        mode,
        deny: string_list("deny")?,
        ask: string_list("ask")?,
    })
}

/// Default search provider name
fn default_search_provider() -> String {
    "duckduckgo".to_string()
}

/// Default provider API keys map
fn default_search_keys() -> std::collections::HashMap<String, String> {
    std::collections::HashMap::new()
}

/// Default ordered list of search providers for fallback.
fn default_search_providers() -> Vec<String> {
    vec![default_search_provider()]
}

/// Web search provider configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SearchConfig {
    /// Legacy single search provider name.
    /// Use `providers` for fallback ordering.
    #[serde(default = "default_search_provider")]
    pub provider: String,
    /// Ordered list of search providers to try.
    /// When empty, falls back to `[provider]`.
    #[serde(default = "default_search_providers")]
    pub providers: Vec<String>,
    /// Legacy single API key field.
    #[serde(default)]
    pub api_key: String,
    /// Per-provider API keys. Allows configuring multiple providers at once.
    /// The active provider uses the key from `keys[provider]` or falls back to
    /// `api_key`.
    #[serde(default = "default_search_keys")]
    pub keys: std::collections::HashMap<String, String>,
}

impl SearchConfig {
    /// Return the ordered list of provider names to try.
    /// Prefers `providers`; when empty, uses `[provider]`.
    pub fn provider_list(&self) -> Vec<String> {
        if self.providers.is_empty() {
            vec![self.provider.clone()]
        } else {
            self.providers.clone()
        }
    }

    /// Get the API key for a given provider name.
    /// Prefers `keys[provider]`, then the legacy `api_key`.
    pub fn api_key_for(&self, provider: &str) -> Option<String> {
        self.keys
            .get(provider)
            .cloned()
            .filter(|k| !k.is_empty())
            .or_else(|| self.api_key.clone().into())
            .filter(|k| !k.is_empty())
    }

    /// Resolve the configured provider list into provider instances.
    ///
    /// Unknown names are skipped with a warning; an empty result falls back
    /// to DuckDuckGo so the search tool is never left provider-less.
    pub fn to_providers(&self) -> Vec<crate::tools::web::SearchProvider> {
        self.to_providers_with_model_key(None)
    }

    /// [`Self::to_providers`], plus a fallback key for the DeepSeek search
    /// provider.
    ///
    /// DeepSeek's Search API is authenticated by the same key as its chat
    /// models, so a deployment already running DeepSeek has a working search
    /// backend without configuring `[search]` a second time. The key cannot be
    /// read here — it lives on the provider config, possibly behind a secret
    /// store reference — so the caller resolves it and passes it in. When it
    /// is absent the provider is dropped rather than added keyless, which
    /// would turn a missing credential into a doomed round-trip on every
    /// search.
    pub fn to_providers_with_model_key(
        &self,
        deepseek_key: Option<&str>,
    ) -> Vec<crate::tools::web::SearchProvider> {
        let mut providers: Vec<crate::tools::web::SearchProvider> = self
            .provider_list()
            .iter()
            .filter_map(|name| {
                let key = self.api_key_for(name).or_else(|| {
                    (name == "deepseek").then(|| deepseek_key.unwrap_or_default().to_string())
                });
                match crate::tools::web::SearchProvider::from_config_name(name, key) {
                    Some(p) => Some(p),
                    None => {
                        tracing::warn!("Unknown search provider '{}', skipping", name);
                        None
                    }
                }
            })
            .collect();
        if providers.is_empty() {
            providers.push(crate::tools::web::SearchProvider::DuckDuckGo);
        }
        providers
    }
}

impl Default for SearchConfig {
    fn default() -> Self {
        Self {
            provider: default_search_provider(),
            providers: default_search_providers(),
            api_key: String::new(),
            keys: default_search_keys(),
        }
    }
}

/// The model a gateway uses when the configuration does not name one.
///
/// Delegates to [`crate::providers::DEFAULT_MODEL`] so there is one answer to
/// "what does a fresh install run" — see that constant.
fn default_model() -> String {
    crate::providers::DEFAULT_MODEL.to_string()
}

fn default_model_provider() -> String {
    crate::providers::DEFAULT_MODEL_PROVIDER.to_string()
}

/// Embedding provider type
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[derive(Default)]
pub enum EmbeddingProviderType {
    /// OpenAI API (requires API key)
    #[default]
    OpenAi,
    /// Local GGUF model (direct loading, no external service)
    LocalGguf,
}

/// Vector memory configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VectorMemoryConfig {
    /// Enable vector memory / semantic search
    pub enabled: bool,
    /// Embedding provider type
    pub provider: EmbeddingProviderType,
    /// Embedding provider API key (e.g., OpenAI)
    pub embedding_api_key: Option<String>,
    /// Embedding model to use (for API providers)
    pub embedding_model: String,
    /// Embedding dimension
    pub embedding_dimension: usize,
    /// API base URL (for Azure, etc.)
    pub api_base_url: Option<String>,
    /// Local GGUF model path (for local-embeddings feature)
    pub local_model_path: Option<String>,
    /// Query transformer configuration (HyDE, etc.)
    #[serde(default)]
    pub query_transformer: QueryTransformerConfig,
    /// Cross-encoder reranker configuration
    #[serde(default)]
    pub reranker: RerankerConfig,
    /// Context-window-aware memory budgeting
    #[serde(default)]
    pub context_window: MemoryContextWindowConfig,
    /// Multi-Query expansion configuration
    #[serde(default)]
    pub multi_query: MultiQueryConfig,
    /// Embedding hyper-parameters (chunking / batching). Configurable so the
    /// harness can tune retrieval quality at runtime without code changes.
    #[serde(default)]
    pub embedding: EmbeddingParams,
}

impl Default for VectorMemoryConfig {
    fn default() -> Self {
        Self {
            enabled: false, // Disabled by default to avoid blocking on model download
            provider: EmbeddingProviderType::LocalGguf,
            embedding_api_key: None,
            embedding_model: "text-embedding-3-small".to_string(),
            embedding_dimension: 1536,
            api_base_url: None,
            local_model_path: Some(
                "hf:unsloth/embedding-gemma-2b-GGUF/embedding-gemma-2b-Q4_K_M.gguf".to_string(),
            ),
            query_transformer: QueryTransformerConfig::default(),
            reranker: RerankerConfig::default(),
            context_window: MemoryContextWindowConfig::default(),
            multi_query: MultiQueryConfig::default(),
            embedding: EmbeddingParams::default(),
        }
    }
}

/// Embedding hyper-parameters used by the vector-memory / knowledge-base
/// chunking pipeline.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EmbeddingParams {
    /// Maximum chunk size for text splitting.
    #[serde(default = "default_embedding_chunk_size")]
    pub chunk_size: usize,
    /// Chunk overlap for sliding window (only used when `chunk_strategy` is
    /// `Fixed`).
    #[serde(default = "default_embedding_chunk_overlap")]
    pub chunk_overlap: usize,
    /// Batch size for embedding generation.
    #[serde(default = "default_embedding_batch_size")]
    pub batch_size: usize,
    /// Chunking strategy (defaults to the rag default: recursive 512).
    #[serde(default)]
    pub chunk_strategy: crate::rag::ChunkStrategy,
}

fn default_embedding_chunk_size() -> usize {
    512
}
fn default_embedding_chunk_overlap() -> usize {
    50
}
fn default_embedding_batch_size() -> usize {
    32
}

impl Default for EmbeddingParams {
    fn default() -> Self {
        Self {
            chunk_size: default_embedding_chunk_size(),
            chunk_overlap: default_embedding_chunk_overlap(),
            batch_size: default_embedding_batch_size(),
            chunk_strategy: crate::rag::ChunkStrategy::default(),
        }
    }
}

/// Query transformer configuration.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct QueryTransformerConfig {
    /// Enable HyDE (Hypothetical Document Embeddings) using the default LLM.
    pub enable_hyde: bool,
    /// Optional model override for HyDE generation.
    pub hyde_model: Option<String>,
}

/// Multi-Query expansion configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MultiQueryConfig {
    /// Enable Multi-Query expansion.
    #[serde(default)]
    pub enabled: bool,
    /// Number of LLM-generated sub-queries (not counting the original query).
    #[serde(default = "default_multi_query_variations")]
    pub num_variations: usize,
    /// Provider name for the expansion LLM (a key under `[providers.*]`).
    /// Pin an explicit direct/cheap provider here: unset falls back to the
    /// router's *first registered* provider, which is nondeterministic and
    /// may be a metered one (e.g. cloud), silently billing credits per turn.
    #[serde(default)]
    pub provider: Option<String>,
    /// Model override for the expansion LLM. Unset → the provider's
    /// configured default model.
    #[serde(default)]
    pub model: Option<String>,
}

fn default_multi_query_variations() -> usize {
    3
}

impl Default for MultiQueryConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            num_variations: 3,
            provider: None,
            model: None,
        }
    }
}

/// Cross-encoder reranker configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RerankerConfig {
    /// Enable cross-encoder reranking.
    pub enabled: bool,
    /// Cohere Rerank API key.
    pub api_key: Option<String>,
    /// Model name (e.g. "rerank-english-v3.0").
    pub model: String,
    /// Max results to return after reranking.
    pub top_k: usize,
}

impl Default for RerankerConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            api_key: None,
            model: "rerank-english-v3.0".to_string(),
            top_k: 10,
        }
    }
}

/// Context-window-aware memory budgeting configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryContextWindowConfig {
    /// Enable token-budget-aware memory filtering.
    pub enabled: bool,
    /// Maximum total tokens the LLM context can hold.
    pub max_tokens: usize,
    /// Tokens reserved for the LLM's response generation.
    pub reserved_for_response: usize,
    /// Minimum number of memories to retain, even if over budget.
    pub min_chunks: usize,
}

impl Default for MemoryContextWindowConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            max_tokens: 128_000,
            reserved_for_response: 4_096,
            min_chunks: 1,
        }
    }
}

/// Plugin system configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginConfig {
    /// Enable plugin system
    pub enabled: bool,
    /// Auto-load plugins on startup
    pub auto_load: bool,
    /// Plugin directory path (None = default)
    pub plugin_dir: Option<String>,
    /// Refuse to load a plugin whose manifest carries no signature.
    ///
    /// Off by default: signing is optional, and a signature only proves the
    /// manifest is unmodified — a plugin can sign itself with a key it just
    /// generated. Turn this on to require one anyway.
    #[serde(default)]
    pub require_signed: bool,
    /// When non-empty, a signed plugin loads only if its `signer_public_key`
    /// (base64, as written by `plugins.sign`) is one of these.
    #[serde(default)]
    pub trusted_signers: Vec<String>,
}

impl Default for PluginConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            auto_load: true,
            plugin_dir: None,
            require_signed: false,
            trusted_signers: Vec::new(),
        }
    }
}

impl PluginConfig {
    /// The signature policy these settings describe.
    pub fn signature_policy(&self) -> crate::plugins::verification::SignaturePolicy {
        crate::plugins::verification::SignaturePolicy {
            require_signed: self.require_signed,
            trusted_signers: self.trusted_signers.clone(),
        }
    }
}

/// Hot reload configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HotReloadConfig {
    /// Enable hot reload for configuration
    pub enabled: bool,
    /// Watch config files for changes
    pub watch_config: bool,
    /// Watch agent files for changes
    pub watch_agents: bool,
    /// Watch plugin files for changes
    pub watch_plugins: bool,
    /// Debounce duration in seconds
    pub debounce_seconds: u64,
}

impl Default for HotReloadConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            watch_config: true,
            watch_agents: true,
            watch_plugins: true,
            debounce_seconds: 2,
        }
    }
}

/// ACP (Agent Control Plane) configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AcpConfig {
    /// Enable subagent spawning
    pub enabled: bool,
    /// Maximum concurrent subagents
    pub max_subagents: usize,
    /// Default subagent timeout in seconds
    pub default_timeout_seconds: u64,
    /// Maximum iterations per ACP session execution
    #[serde(default = "default_max_iterations")]
    pub max_iterations: usize,
}

fn default_max_iterations() -> usize {
    100
}

impl Default for AcpConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_subagents: 10,
            default_timeout_seconds: 300,
            max_iterations: default_max_iterations(),
        }
    }
}

/// Cron scheduler configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CronConfig {
    /// Enable cron scheduler
    pub enabled: bool,
    /// Check interval in seconds
    pub check_interval_seconds: u64,
}

impl Default for CronConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            check_interval_seconds: 60,
        }
    }
}

/// Skill lifecycle configuration — currently the curator that archives
/// agent-authored skills nobody uses.
///
/// On by default, and archive-only: a skill the agent wrote and nobody has
/// activated for `curator_archive_after_days` moves to `skills/.archive/`,
/// where `syscity skill restore` puts it back. Skills the operator placed by
/// hand and skills installed from the catalog are never touched — see
/// `skills::curator`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillsConfig {
    /// Run the periodic curator pass.
    #[serde(default = "default_true")]
    pub curator_enabled: bool,
    /// How often it looks, in seconds.
    #[serde(default = "default_curator_interval_seconds")]
    pub curator_interval_seconds: u64,
    /// Days without an activation before an agent-authored skill is archived.
    #[serde(default = "default_curator_archive_after_days")]
    pub curator_archive_after_days: i64,
    /// Ask before the agent writes into the skills directory.
    ///
    /// Off by default: writes run without a prompt, and `/learn` would stop and
    /// wait every time. On, each write inside the skills directory suspends the
    /// turn on the approval queue, so an operator sees a skill before it starts
    /// loading in every future session.
    #[serde(default)]
    pub write_approval: bool,
}

fn default_true() -> bool {
    true
}

fn default_curator_interval_seconds() -> u64 {
    6 * 60 * 60
}

fn default_curator_archive_after_days() -> i64 {
    30
}

impl Default for SkillsConfig {
    fn default() -> Self {
        Self {
            curator_enabled: default_true(),
            curator_interval_seconds: default_curator_interval_seconds(),
            curator_archive_after_days: default_curator_archive_after_days(),
            write_approval: false,
        }
    }
}

impl SkillsConfig {
    /// The curator settings this config describes.
    pub fn curator(&self) -> crate::skills::curator::CuratorConfig {
        crate::skills::curator::CuratorConfig {
            enabled: self.curator_enabled,
            interval_seconds: self.curator_interval_seconds,
            archive_after_days: self.curator_archive_after_days,
        }
    }
}

/// Cost guard configuration — live spend and action-rate tracking.
///
/// Set `daily_limit_cents` and/or `hourly_action_limit` to non-zero values to
/// enable limits. Zero means unlimited (default).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CostGuardConfig {
    /// Maximum daily LLM spend in cents (0 = unlimited).
    /// Example: 500 = $5.00/day cap.
    #[serde(default)]
    pub daily_limit_cents: u64,
    /// Maximum provider calls per hour across all agents (0 = unlimited).
    #[serde(default)]
    pub hourly_action_limit: u64,
}

/// Credential source precedence for tokens, API keys, and passwords.
///
/// Controls which source wins when both environment variables and the
/// configuration file supply the same credential.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum CredentialPrecedence {
    /// Environment variables take precedence over the config file.
    #[default]
    EnvFirst,
    /// The config file takes precedence over environment variables.
    ConfigFirst,
}

/// One place a command may be sent to, as a deployment declares it.
///
/// Tagged so the TOML reads as what it is:
///
/// ```toml
/// [security.execution_backends.build]
/// type = "docker"
/// image = "rust:1.85"
///
/// [security.execution_backends.staging]
/// type = "ssh"
/// host = "build.example"
/// user = "deploy"
/// ```
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ExecutionBackendConfig {
    /// A container. The fence becomes the container's mounts, so the container
    /// is the enforcement point instead of the local kernel.
    Docker {
        /// The image to run in. Required: it decides what the command can even
        /// see.
        image: String,
        /// Extra `docker run` flags, for a deployment that needs them.
        #[serde(default)]
        extra_args: Vec<String>,
    },
    /// A host reached over SSH. It cannot honour a fence at all, so a fenced
    /// request sent here is refused rather than run unfenced.
    Ssh {
        /// The host to connect to.
        host: String,
        /// The user to connect as, when it is not the client's default.
        #[serde(default)]
        user: Option<String>,
        /// The port to connect on.
        #[serde(default = "default_ssh_port")]
        port: u16,
        /// A private key to authenticate with.
        #[serde(default)]
        key_path: Option<String>,
        /// Extra `ssh` flags.
        #[serde(default)]
        extra_args: Vec<String>,
    },
}

fn default_ssh_port() -> u16 {
    22
}

impl From<&ExecutionBackendConfig> for crate::tools::process_runner::ExecutionBackend {
    fn from(config: &ExecutionBackendConfig) -> Self {
        use crate::tools::process_runner::remote::{DockerBackend, SshBackend};

        match config {
            ExecutionBackendConfig::Docker { image, extra_args } => {
                crate::tools::process_runner::ExecutionBackend::Docker(DockerBackend {
                    image: image.clone(),
                    extra_args: extra_args.clone(),
                })
            }
            ExecutionBackendConfig::Ssh {
                host,
                user,
                port,
                key_path,
                extra_args,
            } => crate::tools::process_runner::ExecutionBackend::Ssh(SshBackend {
                host: host.clone(),
                user: user.clone(),
                port: *port,
                key_path: key_path.clone(),
                extra_args: extra_args.clone(),
            }),
        }
    }
}

/// TLS / WSS boundary for remote gateway access.
///
/// Local loopback deployments need neither setting. Any non-loopback bind
/// requires native TLS (`cert_path` + `key_path`) because plaintext HTTP/WS
/// from remote clients exposes the bearer token and the whole control plane.
/// A deployment that terminates TLS in a reverse proxy (Caddy, nginx,
/// Cloudflare Tunnel) instead keeps the gateway on loopback and sets
/// `behind_tls_proxy = true`; requests then must carry
/// `X-Forwarded-Proto: https` and are refused otherwise.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct TlsConfig {
    /// PEM certificate chain for the native TLS listener.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cert_path: Option<std::path::PathBuf>,
    /// PEM private key (PKCS#8, PKCS#1 or SEC1) matching `cert_path`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_path: Option<std::path::PathBuf>,
    /// TLS is terminated by a reverse proxy in front of a loopback bind.
    #[serde(default)]
    pub behind_tls_proxy: bool,
}

impl TlsConfig {
    /// Whether a native cert/key pair was requested.
    pub fn native_enabled(&self) -> bool {
        self.cert_path.is_some() || self.key_path.is_some()
    }

    /// Validate the TLS configuration shape without reading files.
    pub fn validate(&self) -> Result<(), String> {
        match (&self.cert_path, &self.key_path) {
            (None, None) => {}
            (Some(cert), Some(key)) => {
                if cert.as_os_str().is_empty() || key.as_os_str().is_empty() {
                    return Err("cert_path and key_path must not be empty".to_string());
                }
                if self.behind_tls_proxy {
                    return Err("set either cert_path/key_path (native TLS listener) or \
                         behind_tls_proxy = true, not both"
                        .to_string());
                }
            }
            _ => {
                return Err(
                    "native TLS needs both cert_path and key_path (PEM certificate chain and \
                     private key)"
                        .to_string(),
                );
            }
        }
        Ok(())
    }
}

/// Security configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SecurityConfig {
    /// Enable security features (auth, rate limiting, security headers)
    pub enabled: bool,
    /// Require authentication for API access
    pub auth_required: bool,
    /// Require pairing for new users
    pub pairing_required: bool,
    /// Authentication mode
    #[serde(default)]
    pub auth_mode: crate::gateway::protocol::AuthMode,
    /// Shared secret token for simple authentication
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shared_token: Option<String>,
    /// Tokens that reach exactly one agent, keyed by an operator-chosen label.
    ///
    /// A `shared_token` says "you may use this gateway" and resolves to the
    /// literal principal `"shared"`, so every holder is the same person. An
    /// entry here says "you are *this person*, and you may use *this agent*":
    /// the token authenticates as `principal`, the connection carries a
    /// `bound_agent` that every agent-selecting surface enforces, and the
    /// method surface narrows to what a single-agent client needs
    /// ([`crate::gateway::ws::bound`]).
    ///
    /// This is what lets a Desktop app on someone's own machine be configured
    /// with a remote gateway and one agent's credential, and be unable to reach
    /// anything else — including the operator's config, plugins and other
    /// agents.
    ///
    /// ```toml
    /// [security.agent_tokens.alice]
    /// token = "…"
    /// principal = "alice"
    /// agent_id = "secretary-alice"
    /// scopes = ["chat", "read"]            # the default
    /// ```
    #[serde(default)]
    pub agent_tokens: HashMap<String, AgentTokenEntry>,

    // ── Scope entitlements ───────────────────────────────────────────────
    //
    // What each credential is *worth*. A connection's granted scopes are the
    // intersection of these with whatever the client asks for, so a client can
    // narrow its access but never widen it (`protocol::resolve_scopes`). Keep
    // the sets here rather than in code: granting `admin` to an unauthenticated
    // local client has to be a visible decision in the config, not a default
    // buried in a match arm.
    /// Scopes granted to anonymous clients when `auth_mode = "none"`.
    ///
    /// Deliberately excludes `admin`: the local-only mode still runs a runtime
    /// that executes shell commands and drives the desktop, so "reachable on
    /// loopback" is not a reason to hand over the control plane.
    #[serde(default = "default_local_scopes")]
    pub local_scopes: Vec<String>,
    /// Scopes granted to a client presenting `shared_token`.
    #[serde(default = "default_shared_token_scopes")]
    pub shared_token_scopes: Vec<String>,
    /// Scopes granted to a paired device (`auth_mode = "device"`).
    ///
    /// Named per-deployment rather than per-device; a device-scoped entitlement
    /// recorded at pairing time is the natural follow-up.
    #[serde(default = "default_device_scopes")]
    pub device_scopes: Vec<String>,
    /// Browser origins allowed to open a WebSocket to `/ws`, in addition to the
    /// gateway's own origins and the desktop (Tauri) ones.
    ///
    /// A browser always sends `Origin` on a WebSocket upgrade; a non-browser
    /// client (CLI, TUI) sends none. Only Origins listed here — or the built-ins
    /// — are accepted, which is what stops a web page the user visits from
    /// driving the local runtime.
    #[serde(default)]
    pub allowed_ws_origins: Vec<String>,
    /// Allow `auth_mode = "none"` on a non-loopback bind.
    ///
    /// Off by default: an unauthenticated listener on a reachable interface is
    /// almost never what someone means, and the failure is silent otherwise.
    #[serde(default)]
    pub allow_non_loopback_without_auth: bool,
    /// TLS/WSS boundary for remote clients. See [`TlsConfig`].
    #[serde(default)]
    pub tls: TlsConfig,

    /// Cap on simultaneous WebSocket connections to `/ws`.
    ///
    /// Better to refuse a new connection than to let one more socket claim a
    /// slot forever. Before this existed there was no bound at all.
    #[serde(default = "default_max_ws_connections")]
    pub max_ws_connections: usize,

    /// Rate limiting configuration
    pub rate_limit: RateLimitConfig,
    /// Enable security headers
    pub security_headers: bool,

    /// CORS configuration
    #[serde(default)]
    pub cors: crate::gateway::auth::CorsConfig,
    /// CSP configuration
    #[serde(default)]
    pub csp: crate::gateway::auth::CspConfig,
    /// Mention gating configuration
    #[serde(default)]
    pub mention_gating: crate::security::mention_gate::MentionGatingConfig,
    /// Allowed Tailscale tailnets (empty = any tailnet allowed when
    /// auth_mode=tailscale)
    #[serde(default)]
    pub allowed_tailnets: Vec<String>,
    /// Trusted proxy IPs for X-Forwarded-For header resolution
    #[serde(default)]
    pub trusted_proxies: Vec<std::net::IpAddr>,
    /// Tailscale whois cache TTL in seconds (default 300)
    #[serde(default = "default_tailscale_ttl")]
    pub tailscale_auth_ttl_secs: u64,
    /// Trusted proxy authentication configuration.
    #[serde(default)]
    pub trusted_proxy: crate::security::trusted_proxy::TrustedProxyConfig,
    /// Credential source precedence for tokens, API keys, and passwords.
    #[serde(default)]
    pub credential_precedence: CredentialPrecedence,

    /// Deny outbound network to fenced command tools (`shell`, `code_exec`,
    /// `process`) instead of only fencing their writes.
    ///
    /// Off by default: `curl`, `git fetch`, package installs and every other
    /// networked command are ordinary work, and turning the network off by
    /// default would break them rather than protect anything the user did
    /// not ask to protect. When on, the kernel fence grows a network clause
    /// per platform — Seatbelt `(deny network*)` on macOS, a seccomp socket
    /// filter on Linux, and no AppContainer network capability SIDs on
    /// Windows. Nothing about this is per-call: it is a posture for every
    /// fenced command in the deployment.
    #[serde(default)]
    pub fence_network: bool,
    /// Let the browser tool navigate to private and loopback addresses
    /// (`http://localhost:3000`, a dev server on the LAN).
    ///
    /// Off by default, because the browser tool now runs the same SSRF policy
    /// `web_fetch` has always run — private ranges are what an SSRF is *for*.
    /// On, the policy becomes permissive, which is what a deployment driving
    /// its own dev server needs; the scheme rule is unaffected, so `file:`
    /// stays refused either way.
    #[serde(default)]
    pub browser_allow_private: bool,

    /// Install the built-in shell-safety policy hook
    /// (`src/tools/shell_safety.rs`) in the gateway's tool registry.
    ///
    /// Off by default, and it is a real change when on: a recognised-safe
    /// binary stops prompting, an unrecognised one asks (or not — see
    /// `shell_safety_unknown_binary`), a known-risky one asks, and a
    /// dangerous pattern (`rm -rf /`, fork bombs) is refused outright. With
    /// it off, `shell` behaves exactly as it did before.
    ///
    /// Gateway-wide, read once at startup: unlike `fence_network` this is not
    /// carried per agent, and it cannot be changed at runtime.
    #[serde(default)]
    pub shell_safety: bool,

    /// What shell-safety does with a command whose first token is not a known
    /// binary. Only read when `shell_safety` is on.
    ///
    /// `ask` (the default) treats it as high-risk and requests approval —
    /// right for a deployment whose toolchain is in the built-in list, noisy
    /// for one that lives in `terraform`/`uv`/`just`. `allow` clears it.
    #[serde(default)]
    pub shell_safety_unknown_binary: crate::tools::shell_safety::UnknownBinaryPosture,

    /// Install the registry-level sandbox interceptor
    /// (`src/tools/sandbox_interceptor.rs`) with its built-in rule set.
    ///
    /// Off by default, and blunt when on: the default set blocks `rm` and
    /// `dd` as bare names (so `rm -rf ./build` inside the workspace is
    /// refused, not only `rm -rf /`), blocks the credential paths
    /// (`~/.ssh`, `/etc`, `/proc`, the Windows system dirs), and flags
    /// arguments containing `api_key`/`password`/`secret`/`token` for
    /// approval — which fails closed to a refusal when nobody can answer.
    /// There is no config surface for tuning it yet.
    #[serde(default)]
    pub sandbox_interceptor: bool,

    /// Let a second model review every call that reaches human approval
    /// (`[security] guardian`).
    ///
    /// Off by default: it costs one model call per approval-worthy tool call.
    /// On, the reviewer may **refuse** a call — which denies it without asking
    /// anyone — and may add its reason to the approval a human sees. It can
    /// never approve a call in the human's place: the gate's rule is that a
    /// call needing approval is denied when nobody is there to grant it, and a
    /// model that could grant it would be a wider hole than this closes.
    #[serde(default)]
    pub guardian: bool,

    /// The model the guardian reviews with. `None` uses the default provider's
    /// own default, which is what an operator who configured no review model
    /// would expect. A cheap, fast model is the right choice: this sits inside
    /// a tool call that is already waiting for a person.
    #[serde(default)]
    pub guardian_model: Option<String>,
    /// Whether the Linux runner builds a namespace view (read-only root,
    /// private `/tmp`, working trees re-bound on top) around fenced command
    /// tools, in addition to the Landlock write rules.
    ///
    /// `auto` (default) builds the view when the kernel allows unprivileged
    /// user namespaces and degrades with a `warn!` when it does not — a
    /// container or hardened sysctl is an environment fact, not an attack.
    /// `off` never builds it (Landlock and seccomp still apply); `require`
    /// refuses to run a fenced command the view cannot be built for. Applies
    /// to Linux only; macOS (Seatbelt) and Windows (AppContainer) already
    /// confine their own views. Changing this only affects agents spawned
    /// afterwards.
    #[serde(default)]
    pub fence_namespaces: crate::tools::process_runner::NamespacePosture,
    /// Named places a command may be sent to instead of this machine.
    ///
    /// The agent selects one **by name**, never by image or host, so a
    /// deployment decides what is reachable and a tool call only decides which
    /// of those to use. A request that names none runs locally, where the kernel
    /// enforces the write fence; the two that can be named answer for the fence
    /// differently, and `docs/modules/tools.md` says how.
    ///
    /// This lives under `[security]` because *where a command runs decides who
    /// enforces the fence* — a `docker` backend translates it onto container
    /// mounts and an `ssh` backend refuses a fenced request outright, so
    /// declaring one is a security decision rather than a deployment detail.
    /// Changing this only affects agents spawned afterwards.
    #[serde(default)]
    pub execution_backends: HashMap<String, ExecutionBackendConfig>,
}

fn default_tailscale_ttl() -> u64 {
    300
}

/// One agent-scoped credential, declared under `[security.agent_tokens.<label>]`.
///
/// The label is only for the operator's own bookkeeping and for log lines; what
/// the credential is worth comes entirely from these fields. See
/// [`SecurityConfig::agent_tokens`] for what an entry does.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct AgentTokenEntry {
    /// The credential itself.
    ///
    /// Not `Option`: an entry with no token would authenticate nobody and is
    /// almost certainly one field left unwritten, so a missing token is a
    /// config error the loader reports rather than a silently inert entry.
    /// Prefer `SYSCITY_AGENT_TOKEN_<LABEL>` over writing it here — a token in a
    /// file is a token in every backup and every `git add -A`.
    pub token: String,
    /// The principal this credential *is* — the name the router compares
    /// against `[agent_overrides.<agent>] allowed_users`.
    ///
    /// Empty means "use the label", which is the common case: the table key is
    /// already the person's name.
    #[serde(default)]
    pub principal: String,
    /// The one agent this credential may reach.
    ///
    /// Required. An empty agent would make the credential a weaker
    /// `shared_token` — authenticated, scoped, and free to reach every agent —
    /// which is not what an operator writing this table means.
    pub agent_id: String,
    /// What the credential is worth, subject to the same narrowing as every
    /// other credential (`protocol::resolve_scopes`).
    ///
    /// Defaults to [`default_agent_token_scopes`] — `chat`, `read` and
    /// `write`: no `admin`, no `pairing`. A person's Desktop needs to open and
    /// manage its own sessions, and the agent-bound method surface refuses
    /// every deployment-wide write regardless of scope, so `write` here means
    /// "the caller's own conversations". An operator who wants less says so
    /// explicitly (`scopes = ["chat", "read"]`).
    #[serde(default = "default_agent_token_scopes")]
    pub scopes: Vec<String>,
    /// Optional expiry as an RFC 3339 timestamp (e.g. `2030-01-01T00:00:00Z`).
    ///
    /// Absent means no expiry, matching tokens written before this field
    /// existed. A malformed value is refused at config validation and fails
    /// closed (expired) at authentication, never open. An expired entry stays
    /// in the table so the token still cannot fall through to a broader
    /// credential with the same string.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
}

impl Default for AgentTokenEntry {
    fn default() -> Self {
        Self {
            token: String::new(),
            principal: String::new(),
            agent_id: String::new(),
            scopes: default_agent_token_scopes(),
            expires_at: None,
        }
    }
}

impl AgentTokenEntry {
    /// The parsed expiry, if configured. `Err` means the configured value is
    /// not a valid RFC 3339 timestamp and is treated as expired.
    pub fn expiry(&self) -> Result<Option<chrono::DateTime<chrono::Utc>>, String> {
        let Some(raw) = self.expires_at.as_deref().map(str::trim) else {
            return Ok(None);
        };
        if raw.is_empty() {
            return Ok(None);
        }
        chrono::DateTime::parse_from_rfc3339(raw)
            .map(|dt| Some(dt.with_timezone(&chrono::Utc)))
            .map_err(|e| format!("invalid RFC 3339 expires_at {raw:?}: {e}"))
    }

    /// Whether the credential may authenticate at `now`. Fails closed when
    /// the expiry cannot be parsed; an expiry exactly at `now` is expired.
    pub fn is_active_at(&self, now: chrono::DateTime<chrono::Utc>) -> bool {
        match self.expiry() {
            Ok(None) => true,
            Ok(Some(expires)) => now < expires,
            Err(_) => false,
        }
    }

    /// The principal name to authenticate as: the declared one, or the table
    /// label when it was left empty.
    pub fn principal_or_label(&self, label: &str) -> String {
        if self.principal.trim().is_empty() {
            label.to_string()
        } else {
            self.principal.trim().to_string()
        }
    }
}

/// Rate limiting configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
// A partial table in the config file must fill the rest from the defaults
// rather than fail the whole parse — the outer `#[serde(default)]` only
// covers *absent* fields, not a present-but-incomplete nested table.
#[serde(default)]
pub struct RateLimitConfig {
    /// Enable rate limiting
    pub enabled: bool,
    /// Maximum requests per window (legacy token bucket)
    pub capacity: u32,
    /// Refill rate (tokens per second) (legacy token bucket)
    pub refill_rate: f64,
    /// Use multi-tier sliding window rate limiting instead of token bucket
    #[serde(default)]
    pub multi_tier: bool,
    /// Global tier: overall API rate limit
    #[serde(default)]
    pub global: TierConfig,
    /// Per-authenticated-user rate limit
    #[serde(default)]
    pub per_user: TierConfig,
    /// Per-IP rate limit (for anonymous requests)
    #[serde(default)]
    pub per_ip: TierConfig,
    /// Per-endpoint rate limit
    #[serde(default)]
    pub per_endpoint: TierConfig,
    /// Shared-secret authentication scope rate limit.
    #[serde(default)]
    pub shared_secret: TierConfig,
    /// Device-token authentication scope rate limit.
    #[serde(default)]
    pub device_token: TierConfig,
    /// Webhook/hook authentication scope rate limit.
    #[serde(default)]
    pub hook_auth: TierConfig,
    /// Control-plane write operation rate limit.
    #[serde(default)]
    pub control_plane_write: TierConfig,
    /// Lockout configuration for repeated failures.
    #[serde(default)]
    pub lockout: crate::security::sliding_window::LockoutConfig,
    /// Skip rate limiting for loopback addresses.
    #[serde(default)]
    pub loopback_exempt: bool,
}

/// Single tier configuration for multi-tier rate limiting
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TierConfig {
    /// Enable this tier
    pub enabled: bool,
    /// Maximum requests per window
    pub capacity: u32,
    /// Window size in seconds
    pub window_secs: u64,
}

impl Default for TierConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            capacity: 100,
            window_secs: 60,
        }
    }
}

/// Scopes an anonymous local client gets when `auth_mode = "none"`.
///
/// Chatting, reading and the write-side it needs (sessions, config, files) —
/// but not `admin`, which is what made the old behaviour a privilege
/// escalation rather than a convenience.
pub fn default_local_scopes() -> Vec<String> {
    vec![
        crate::gateway::protocol::SCOPE_CHAT.to_string(),
        crate::gateway::protocol::SCOPE_READ.to_string(),
        crate::gateway::protocol::SCOPE_WRITE.to_string(),
        // `pairing` grants no method of its own; it decides which connections
        // receive `device.pair.requested` — the event carrying a pairing code.
        // A local client is the operator, so it keeps seeing them; narrowing
        // this away is how an operator hides pairing codes from a client.
        crate::gateway::protocol::SCOPE_PAIRING.to_string(),
    ]
}

/// Scopes a client presenting `shared_token` gets: the same read-mostly pair a
/// client gets by default.
pub fn default_shared_token_scopes() -> Vec<String> {
    vec![
        crate::gateway::protocol::SCOPE_CHAT.to_string(),
        crate::gateway::protocol::SCOPE_READ.to_string(),
        // See `default_local_scopes`: without `pairing` a token-authenticated
        // client would stop receiving device pairing codes, which is a UX
        // regression rather than a hardening win.
        crate::gateway::protocol::SCOPE_PAIRING.to_string(),
    ]
}

/// Scopes a paired device gets — the mobile and desktop apps need the write
/// side to open sessions and drive tools.
pub fn default_device_scopes() -> Vec<String> {
    default_local_scopes()
}

/// Scopes an agent token is worth when its entry names none.
///
/// `chat` and `read` are what a conversation needs; `write` is what opening a
/// session and managing it needs, and the runtime supports none of them
/// without it. `write` looks dangerous on a token whose holder is not the
/// operator — and on an *unbound* credential it would be, since it reaches
/// `config.set`, `agents.update`, `plugins.*` and `computer.run`. An agent
/// token cannot be unbound (`agent_id` is required), and the agent-bound
/// method surface (`ws::bound::ALLOWED`) refuses every one of those methods
/// before a scope is consulted for it. The only write-scoped methods left are
/// the caller's own conversations, which is exactly what a person's Desktop
/// is for.
///
/// The scope still narrows: an operator who wants a token that can read and
/// talk but not open or change sessions writes `scopes = ["chat", "read"]`.
pub fn default_agent_token_scopes() -> Vec<String> {
    vec![
        crate::gateway::protocol::SCOPE_CHAT.to_string(),
        crate::gateway::protocol::SCOPE_READ.to_string(),
        crate::gateway::protocol::SCOPE_WRITE.to_string(),
    ]
}

/// Default cap on simultaneous WebSocket connections.
pub fn default_max_ws_connections() -> usize {
    256
}

impl Default for SecurityConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            auth_required: false,
            pairing_required: false,
            auth_mode: crate::gateway::protocol::AuthMode::None,
            shared_token: None,
            agent_tokens: HashMap::new(),
            local_scopes: default_local_scopes(),
            shared_token_scopes: default_shared_token_scopes(),
            device_scopes: default_device_scopes(),
            allowed_ws_origins: Vec::new(),
            allow_non_loopback_without_auth: false,
            tls: TlsConfig::default(),
            max_ws_connections: default_max_ws_connections(),
            rate_limit: RateLimitConfig::default(),
            security_headers: true,
            cors: crate::gateway::auth::CorsConfig::default(),
            csp: crate::gateway::auth::CspConfig::default(),
            mention_gating: crate::security::mention_gate::MentionGatingConfig::default(),
            allowed_tailnets: Vec::new(),
            trusted_proxies: Vec::new(),
            tailscale_auth_ttl_secs: 300,
            trusted_proxy: crate::security::trusted_proxy::TrustedProxyConfig::default(),
            credential_precedence: CredentialPrecedence::default(),
            fence_network: false,
            fence_namespaces: crate::tools::process_runner::NamespacePosture::Auto,
            execution_backends: HashMap::new(),
            browser_allow_private: false,
            shell_safety: false,
            shell_safety_unknown_binary: crate::tools::shell_safety::UnknownBinaryPosture::Ask,
            sandbox_interceptor: false,
            guardian: false,
            guardian_model: None,
        }
    }
}

impl SecurityConfig {
    /// The agent token entry `presented` matches, if any.
    ///
    /// Compared in constant time per entry, like
    /// [`crate::gateway::middleware::shared_token_matches`] — a token compare
    /// that returns early on the first differing byte leaks the length of the
    /// shared prefix to anyone who can time the handshake.
    ///
    /// The scan is over the whole table regardless of where the match is, so
    /// the number of entries compared does not depend on which one matched. An
    /// empty configured token never matches: that shape is a config mistake,
    /// and treating `"" == ""` as a credential would hand the agent to anyone
    /// who sends an empty token.
    pub fn agent_token_match(&self, presented: &str) -> Option<(&str, &AgentTokenEntry)> {
        use subtle::ConstantTimeEq;
        if presented.is_empty() {
            return None;
        }
        let candidate = presented.as_bytes();
        let mut found: Option<(&str, &AgentTokenEntry)> = None;
        for (label, entry) in &self.agent_tokens {
            if entry.token.is_empty() {
                continue;
            }
            // Lengths are fixed by the token itself and are not secret; the
            // comparison over the bytes is what is constant-time.
            let matches: bool = entry.token.as_bytes().ct_eq(candidate).into();
            if matches {
                // No early return on a match: the work done must not depend on
                // which entry matched.
                found = Some((label.as_str(), entry));
            }
        }
        found
    }
}

impl Default for RateLimitConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            capacity: 100,
            refill_rate: 10.0,
            multi_tier: true,
            global: TierConfig {
                enabled: true,
                capacity: 1000,
                window_secs: 60,
            },
            per_user: TierConfig {
                enabled: true,
                capacity: 100,
                window_secs: 60,
            },
            per_ip: TierConfig {
                enabled: true,
                capacity: 30,
                window_secs: 60,
            },
            per_endpoint: TierConfig {
                enabled: false,
                capacity: 50,
                window_secs: 60,
            },
            shared_secret: TierConfig {
                enabled: true,
                capacity: 200,
                window_secs: 60,
            },
            device_token: TierConfig {
                enabled: true,
                capacity: 60,
                window_secs: 60,
            },
            hook_auth: TierConfig {
                enabled: true,
                capacity: 300,
                window_secs: 60,
            },
            control_plane_write: TierConfig {
                enabled: true,
                capacity: 20,
                window_secs: 60,
            },
            lockout: crate::security::sliding_window::LockoutConfig::default(),
            loopback_exempt: true,
        }
    }
}

/// Storage adapter configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StorageConfig {
    /// Storage type: "memory", "file", "sqlite"
    pub storage_type: String,
    /// Base path for file/SQLite storage
    pub base_path: Option<String>,
    /// SQLite database URL (if using sqlite)
    pub database_url: Option<String>,
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            storage_type: "sqlite".to_string(),
            base_path: None,
            database_url: None,
        }
    }
}

impl Default for GatewayConfig {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".to_string(),
            port: 18080,
            default_agent: AgentConfig::default(),
            channels: HashMap::new(),
            vector_memory: VectorMemoryConfig::default(),
            plugins: PluginConfig::default(),
            hot_reload: HotReloadConfig::default(),
            acp: AcpConfig::default(),
            cron: CronConfig::default(),
            skills: SkillsConfig::default(),
            heartbeat: crate::heartbeat::HeartbeatConfig::default(),
            security: SecurityConfig::default(),
            #[cfg(feature = "cloud")]
            cloud: crate::cloud::config::CloudConfig::default(),
            storage: StorageConfig::default(),
            providers: HashMap::new(),
            model: default_model(),
            model_provider: default_model_provider(),
            agent_models: HashMap::new(),
            model_roles: HashMap::new(),
            agent_overrides: HashMap::new(),
            mcp: McpSettings::default(),
            cost_guard: CostGuardConfig::default(),
            workspace_dir: None,
            workspace_only: true,
            #[cfg(feature = "browser")]
            browser: crate::config::BrowserConfig::default(),
            computer: crate::config::ComputerConfig::default(),
            dreaming: crate::config::MemoryDreamingConfig::default(),
            memory: None,
            standing_orders: crate::standing_orders::config::StandingOrderConfig::default(),
            capabilities: crate::config::CapabilitiesConfig::default(),
            search: SearchConfig::default(),
            quality_gate: crate::gateway::quality_gate::QualityGateConfig::default(),
            knowledge_base: KnowledgeBaseConfig::default(),
            observe: ObserveConfig::default(),
            update: UpdateConfig::default(),
            eval: EvalConfig::default(),
            tui: TuiConfig::default(),
            permissions: crate::tools::PermissionsConfig::default(),
        }
    }
}

/// Channel-specific configuration
///
/// `credentials` and `enabled` default so a channel table can be written
/// sparsely, matching how [`ChannelConfig::new`] fills them in. `channel_type`
/// stays required — a channel entry that does not name its type is a mistake
/// that should fail, not silently become something.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChannelConfig {
    /// Channel type
    pub channel_type: ChannelType,
    /// Whether channel is enabled
    #[serde(default = "default_channel_enabled")]
    pub enabled: bool,
    /// Channel-specific credentials/tokens
    #[serde(default)]
    pub credentials: HashMap<String, String>,
    /// DM policy: open, pairing, or allowlist
    #[serde(default)]
    pub dm_policy: DmPolicy,
    /// Require explicit mention in group chats (ignored for DMs)
    #[serde(default)]
    pub require_mention: bool,
    /// Allowlist of users/numbers (for allowlist policy)
    #[serde(default)]
    pub allow_from: Vec<String>,
    /// Blocklist of users/numbers
    #[serde(default)]
    pub block_from: Vec<String>,
    /// Agent ID to route to (None = default)
    pub agent_id: Option<String>,
    /// Per-user agent assignments for this channel instance.
    ///
    /// This is what makes one bot serve several people, each with their own
    /// agent:
    ///
    /// ```toml
    /// [channels.company_wecom]
    /// channel_type = "wecom"
    /// [channels.company_wecom.users]
    /// "zhangsan" = "agent-zhangsan"
    /// "lisi"     = "agent-lisi"
    /// ```
    ///
    /// A user not listed here falls back to `agent_id`, then to the global
    /// default. Bindings are seeded into the router at startup and the router
    /// keeps any learned during the run, so a user who is moved here takes
    /// effect on restart, which is when the config is re-read anyway.
    #[serde(default, skip_serializing_if = "std::collections::HashMap::is_empty")]
    pub users: HashMap<String, String>,
}

/// Channels default to enabled, matching what `ChannelConfig::new` sets.
pub fn default_channel_enabled() -> bool {
    true
}

impl ChannelConfig {
    /// Create a new channel config with open policy (default).
    pub fn new(channel_type: ChannelType) -> Self {
        Self {
            channel_type,
            enabled: true,
            credentials: HashMap::new(),
            dm_policy: DmPolicy::Open,
            require_mention: false,
            allow_from: Vec::new(),
            block_from: Vec::new(),
            agent_id: None,
            users: HashMap::new(),
        }
    }

    /// Set the DM policy.
    pub fn with_dm_policy(mut self, policy: DmPolicy) -> Self {
        self.dm_policy = policy;
        self
    }

    /// Set the allowlist.
    pub fn with_allow_from(mut self, allow_from: Vec<String>) -> Self {
        self.allow_from = allow_from;
        self
    }

    /// Check if a user is in the allowlist.
    pub fn is_in_allowlist(&self, user_id: &str) -> bool {
        self.allow_from.iter().any(|a| a == user_id)
    }

    /// Check if a user is blocked.
    pub fn is_blocked(&self, user_id: &str) -> bool {
        self.block_from.iter().any(|b| b == user_id)
    }
}

// ── Hot-reload snapshot/diff ─────────────────────────────────────────────────

/// Snapshot of hot-reloadable configuration values used to compute diffs
/// across reloads.
#[derive(Debug, Clone, Serialize)]
pub struct ConfigSnapshot {
    /// Timestamp when the snapshot was taken
    pub timestamp: String,
    /// The hot-reloadable field values keyed by dotted path (e.g.
    /// "providers.openai.base_url")
    pub fields: HashMap<String, serde_json::Value>,
}

/// A single configuration field change detected during hot reload.
#[derive(Debug, Clone, Serialize)]
pub struct ConfigChange {
    /// Dotted path of the changed field (e.g. "model", "providers.openai")
    pub path: String,
    /// Previous value (absent for newly added fields)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub old_value: Option<serde_json::Value>,
    /// New value (absent for removed fields)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new_value: Option<serde_json::Value>,
}

/// Recursively rebuild a JSON value with object keys sorted, so a hash over it
/// is independent of `HashMap` iteration order. Defensive: `serde_json`'s
/// default `Map` is already a `BTreeMap`, but this survives a future
/// `preserve_order` unification.
fn canonicalize_json(value: &serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => {
            let mut pairs: Vec<(String, serde_json::Value)> = map
                .iter()
                .map(|(k, v)| (k.clone(), canonicalize_json(v)))
                .collect();
            pairs.sort_by(|a, b| a.0.cmp(&b.0));
            serde_json::Value::Object(pairs.into_iter().collect())
        }
        serde_json::Value::Array(arr) => {
            serde_json::Value::Array(arr.iter().map(canonicalize_json).collect())
        }
        other => other.clone(),
    }
}

/// Canonical SHA-256 (hex) of a config JSON value. The canonical form makes
/// the hash stable across `HashMap` insertion orders, so two equal configs
/// always hash equal — the basis for optimistic-locking revisions.
pub(crate) fn config_json_hash(value: &serde_json::Value) -> String {
    use sha2::{Digest, Sha256};

    let canonical = canonicalize_json(value);
    let digest = Sha256::digest(canonical.to_string().as_bytes());
    hex::encode(digest)
}

/// Current revision of the whole `GatewayConfig` — the same fingerprint the
/// gateway tool reports as `hash`, so both write surfaces agree on CAS.
///
/// Synchronous and lock-free: callers hold a read/write guard, and computing
/// the hash must not `.await` (respects `await_holding_lock` deny).
pub(crate) fn config_revision(config: &GatewayConfig) -> String {
    // All GatewayConfig fields implement Serialize; this cannot fail.
    #[allow(clippy::expect_used)]
    let value = serde_json::to_value(config).expect("GatewayConfig serialization cannot fail");
    config_json_hash(&value)
}

impl GatewayConfig {
    /// The dream configuration in effect.
    ///
    /// `[memory.dreaming]` and the top-level `[dreaming]` are the same shape
    /// and both historically name the dream scheduler. Read the grouped key
    /// when the operator set it, otherwise the flat one — never a silent
    /// merge, so a file that names the scheduler in one place is not overridden
    /// by a default in the other.
    pub fn effective_dreaming(&self) -> &crate::config::MemoryDreamingConfig {
        match &self.memory {
            Some(memory) if memory.dreaming != crate::config::MemoryDreamingConfig::default() => {
                &memory.dreaming
            }
            _ => &self.dreaming,
        }
    }

    /// The multimodal storage configuration in effect (defaults when the
    /// operator wrote no `[memory.multimodal]` section).
    ///
    /// Converts the `[memory.multimodal]` shape (`modalities` as strings) into
    /// the runtime [`crate::memory::multimodal::MemoryMultimodalConfig`], the
    /// same way the section's own `Serialize` would round-trip it. An unknown
    /// modality name falls back to the runtime default (both modalities)
    /// rather than dropping the single unrecognised one, so a typo cannot
    /// silently disable a modality the operator meant to keep.
    pub fn effective_multimodal(&self) -> crate::memory::multimodal::MemoryMultimodalConfig {
        use crate::memory::multimodal::MemoryMultimodalModality;
        let Some(cfg) = self.memory.as_ref().map(|m| &m.multimodal) else {
            return Default::default();
        };
        let mut modalities = Vec::with_capacity(cfg.modalities.len());
        for name in &cfg.modalities {
            match name.trim().to_ascii_lowercase().as_str() {
                "image" | "images" => modalities.push(MemoryMultimodalModality::Image),
                "audio" => modalities.push(MemoryMultimodalModality::Audio),
                // Default to both rather than guess: a typo must not silently
                // disable a modality the operator meant to keep.
                _ => {
                    return Default::default();
                }
            }
        }
        crate::memory::multimodal::MemoryMultimodalConfig {
            enabled: cfg.enabled,
            modalities,
            max_file_bytes: cfg.max_file_bytes,
        }
    }

    /// Validate the parts of the gateway configuration that would otherwise
    /// fail confusingly at runtime.
    ///
    /// The daemon parses `config.toml` straight into `GatewayConfig` and never
    /// builds a [`crate::config::Config`], so `Config::validate` (where the
    /// remote-control protocol check lives) never ran on the gateway path.
    /// This is the gateway's equivalent: reject a config the gateway cannot
    /// honour instead of warning and carrying on.
    pub fn validate(&self) -> crate::Result<()> {
        let invalid = |key: &str, message: String| -> crate::Result<()> {
            Err(crate::error::SyscityError::Config(crate::error::ConfigError::InvalidValue {
                key: key.to_string(),
                message,
            }))
        };

        if self.port == 0 {
            return invalid("port", "Port cannot be 0".to_string());
        }

        // Only SSH has an implementation (`RemoteProtocol` has no VNC/RDP
        // variant). The adapter used to rewrite `vnc`/`rdp` to SSH without a
        // word, so the daemon looked configured and never connected.
        if let Some(protocol) = self.computer.remote_control.host.as_ref().map(|_| {
            self.computer
                .remote_control
                .protocol
                .trim()
                .to_ascii_lowercase()
        }) {
            if protocol != "ssh" {
                return invalid(
                    "computer.remote_control.protocol",
                    format!(
                        "Unsupported protocol `{}`. Only \"ssh\" is implemented; VNC and RDP \
                         remote control do not exist in this build.",
                        self.computer.remote_control.protocol
                    ),
                );
            }
        }
        if self.computer.remote_control.host.is_some() && self.computer.remote_control.port == 0 {
            return invalid(
                "computer.remote_control.port",
                "Remote control port cannot be 0".to_string(),
            );
        }

        // Headless is an explicit opt-in isolation target (private Xvfb on
        // Linux). When enabled its display settings must be usable, otherwise
        // the failure would surface only when the adapter is built.
        if self.computer.headless.enabled {
            let headless = &self.computer.headless;
            if headless.display.trim().is_empty() {
                return invalid(
                    "computer.headless.display",
                    "Headless display must not be empty (for example \":99\")".to_string(),
                );
            }
            if syscity_computer::headless::parse_display_number(&headless.display).is_none() {
                return invalid(
                    "computer.headless.display",
                    "Headless display must be :<display number> (for example \":99\")".to_string(),
                );
            }
            if headless.width == 0 || headless.height == 0 {
                return invalid(
                    "computer.headless.width",
                    "Headless display width and height must be greater than 0".to_string(),
                );
            }
            if !syscity_computer::headless::SUPPORTED_XVFB_DEPTHS.contains(&headless.depth) {
                return invalid(
                    "computer.headless.depth",
                    "Headless display depth must be 24 or 32".to_string(),
                );
            }
        }

        Ok(())
    }

    /// Find the provider name that owns a concrete model ID, if any.
    pub fn provider_for_model(&self, model_id: &str) -> Option<&str> {
        self.providers
            .iter()
            .find(|(_, cfg)| cfg.supports_model(model_id))
            .map(|(name, _)| name.as_str())
    }

    /// Merge the persisted per-agent overrides for `agent_id` into `base` in
    /// place. `base` is the agent's personality-derived config (named agents)
    /// or `default_agent` (default agent); agents with no override entry are
    /// left untouched.
    pub fn apply_agent_overrides(&self, agent_id: &str, base: &mut AgentConfig) {
        if let Some(overrides) = self.agent_overrides.get(agent_id) {
            overrides.apply_to(base);
        }
    }

    /// `(daily_cents, hourly_actions)` per-agent caps for `agent_id`.
    ///
    /// `(0, 0)` when the agent has no entry or leaves both unset, which the
    /// guard reads as "no per-agent cap". These do not live on
    /// [`AgentConfig`]: the budget belongs to the process-wide guard, not to
    /// the agent's own description, and an agent that never runs should not
    /// carry a counter.
    pub fn agent_cost_limits(&self, agent_id: &str) -> (u64, u64) {
        match self.agent_overrides.get(agent_id) {
            Some(o) => (o.daily_limit_cents.unwrap_or(0), o.hourly_action_limit.unwrap_or(0)),
            None => (0, 0),
        }
    }

    /// Every `agent_overrides` entry that sets a cost cap.
    pub fn per_agent_cost_limits(&self) -> Vec<(String, u64, u64)> {
        self.agent_overrides
            .iter()
            .filter_map(|(id, o)| {
                if o.daily_limit_cents.is_none() && o.hourly_action_limit.is_none() {
                    return None;
                }
                Some((
                    id.clone(),
                    o.daily_limit_cents.unwrap_or(0),
                    o.hourly_action_limit.unwrap_or(0),
                ))
            })
            .collect()
    }

    /// Every `agent_overrides` entry that restricts who may use the agent.
    ///
    /// Mirrors [`Self::per_agent_cost_limits`]: the router is seeded from this
    /// at startup so a configured list holds before anyone has sent a message.
    pub fn per_agent_allowed_users(&self) -> Vec<(String, Vec<String>)> {
        self.agent_overrides
            .iter()
            .filter_map(|(id, o)| {
                let list = o.allowed_users.as_ref().filter(|l| !l.is_empty())?;
                Some((id.clone(), list.clone()))
            })
            .collect()
    }

    /// Apply a single per-agent override field from a `config.set` JSON value.
    ///
    /// `field` is the final path segment (e.g. `"temperature"`). A `Null`
    /// value (or an empty string for `system_prompt`) clears the override so
    /// the agent falls back to its base value. Returns `Ok(true)` when the
    /// stored override changed.
    pub fn apply_agent_override_field(
        &mut self,
        agent_id: &str,
        field: &str,
        value: &serde_json::Value,
    ) -> crate::Result<bool> {
        use crate::error::ConfigError;
        let invalid = |msg: String| ConfigError::InvalidValue {
            key: format!("agent_overrides.{}.{}", agent_id, field),
            message: msg,
        };

        // A `permissions` value is parsed *before* the override entry exists:
        // the arm below is the one whose whole job is refusing a bad value, and
        // a refusal must not leave a phantom empty agent behind. (The numeric
        // fields reuse `entry().or_default()` for a cheap hot path and are
        // dropped by the empty-entry cleanup at the end on their error path.)
        let parsed_permissions = if field == "permissions" && !value.is_null() {
            Some(parse_agent_permissions(value).map_err(invalid)?)
        } else {
            None
        };

        // `allowed_users` is parsed up front for the same reason: a refused
        // value must not leave a phantom empty entry behind, and the `?` inside
        // the arm below would return past the empty-entry cleanup.
        let parsed_allowed_users = if field == "allowed_users" && !value.is_null() {
            Some(
                value
                    .as_array()
                    .ok_or_else(|| invalid("allowed_users must be an array of strings".into()))?
                    .iter()
                    .map(|item| {
                        item.as_str().map(str::to_string).ok_or_else(|| {
                            invalid("allowed_users must be an array of strings".into())
                        })
                    })
                    .collect::<std::result::Result<Vec<String>, ConfigError>>()?,
            )
        } else {
            None
        };

        // `owner` is parsed up front for the same reason: a refused value must
        // not leave a phantom empty entry behind, and the `?` inside the arm
        // below would return past the empty-entry cleanup.
        let parsed_owner = if field == "owner" && !value.is_null() {
            let raw = value
                .as_str()
                .ok_or_else(|| invalid("owner must be a string".into()))?;
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        } else {
            None
        };

        let overrides = self
            .agent_overrides
            .entry(agent_id.to_string())
            .or_default();
        let changed = match field {
            "temperature" => {
                if value.is_null() {
                    let c = overrides.temperature.is_some();
                    overrides.temperature = None;
                    c
                } else {
                    let v = value
                        .as_f64()
                        .map(|f| f as f32)
                        .ok_or_else(|| invalid("temperature must be a number".into()))?;
                    let c = overrides.temperature != Some(v);
                    overrides.temperature = Some(v);
                    c
                }
            }
            "max_tokens" => {
                if value.is_null() {
                    let c = overrides.max_tokens.is_some();
                    overrides.max_tokens = None;
                    c
                } else {
                    let v = value
                        .as_u64()
                        .and_then(|n| u32::try_from(n).ok())
                        .ok_or_else(|| {
                            invalid("max_tokens must be a non-negative integer".into())
                        })?;
                    let c = overrides.max_tokens != Some(v);
                    overrides.max_tokens = Some(v);
                    c
                }
            }
            "max_turns" => {
                if value.is_null() {
                    let c = overrides.max_turns.is_some();
                    overrides.max_turns = None;
                    c
                } else {
                    let v = value
                        .as_u64()
                        .and_then(|n| usize::try_from(n).ok())
                        .ok_or_else(|| {
                            invalid("max_turns must be a non-negative integer".into())
                        })?;
                    let c = overrides.max_turns != Some(v);
                    overrides.max_turns = Some(v);
                    c
                }
            }
            "max_tools_per_round" => {
                if value.is_null() {
                    let c = overrides.max_tools_per_round.is_some();
                    overrides.max_tools_per_round = None;
                    c
                } else {
                    let v = value
                        .as_u64()
                        .and_then(|n| usize::try_from(n).ok())
                        .ok_or_else(|| {
                            invalid("max_tools_per_round must be a non-negative integer".into())
                        })?;
                    let c = overrides.max_tools_per_round != Some(v);
                    overrides.max_tools_per_round = Some(v);
                    c
                }
            }
            "workspace_only" => {
                if value.is_null() {
                    let c = overrides.workspace_only.is_some();
                    overrides.workspace_only = None;
                    c
                } else {
                    let v = value
                        .as_bool()
                        .ok_or_else(|| invalid("workspace_only must be a boolean".into()))?;
                    let c = overrides.workspace_only != Some(v);
                    overrides.workspace_only = Some(v);
                    c
                }
            }
            "system_prompt" => {
                // Empty string means "inherit the personality prompt".
                if value.is_null() || value.as_str().is_none_or(|s| s.is_empty()) {
                    let c = overrides.system_prompt.is_some();
                    overrides.system_prompt = None;
                    c
                } else {
                    let v = value
                        .as_str()
                        .ok_or_else(|| invalid("system_prompt must be a string".into()))?
                        .to_string();
                    let c = overrides.system_prompt != Some(v.clone());
                    overrides.system_prompt = Some(v);
                    c
                }
            }
            "max_context_tokens" => {
                if value.is_null() {
                    let c = overrides.max_context_tokens.is_some();
                    overrides.max_context_tokens = None;
                    c
                } else {
                    let v = value
                        .as_u64()
                        .and_then(|n| usize::try_from(n).ok())
                        .ok_or_else(|| {
                            invalid("max_context_tokens must be a non-negative integer".into())
                        })?;
                    let c = overrides.max_context_tokens != Some(v);
                    overrides.max_context_tokens = Some(v);
                    c
                }
            }
            "allowed_tools" => {
                // Null or `[]` clears the allowlist, restoring the registry's
                // ordinary gates. An empty list is far likelier to be a caller
                // clearing the field than an intentional full lockout.
                if value.is_null() {
                    let c = overrides.allowed_tools.is_some();
                    overrides.allowed_tools = None;
                    c
                } else {
                    let v: Vec<String> = value
                        .as_array()
                        .ok_or_else(|| invalid("allowed_tools must be an array of strings".into()))?
                        .iter()
                        .map(|item| {
                            item.as_str().map(str::to_string).ok_or_else(|| {
                                invalid("allowed_tools must be an array of strings".into())
                            })
                        })
                        .collect::<std::result::Result<Vec<String>, ConfigError>>()?;
                    if v.is_empty() {
                        let c = overrides.allowed_tools.is_some();
                        overrides.allowed_tools = None;
                        c
                    } else {
                        let c = overrides.allowed_tools.as_ref() != Some(&v);
                        overrides.allowed_tools = Some(v);
                        c
                    }
                }
            }
            "daily_limit_cents" => {
                if value.is_null() {
                    let c = overrides.daily_limit_cents.is_some();
                    overrides.daily_limit_cents = None;
                    c
                } else {
                    let v = value.as_u64().ok_or_else(|| {
                        invalid("daily_limit_cents must be a non-negative integer".into())
                    })?;
                    let c = overrides.daily_limit_cents != Some(v);
                    overrides.daily_limit_cents = Some(v);
                    c
                }
            }
            "hourly_action_limit" => {
                if value.is_null() {
                    let c = overrides.hourly_action_limit.is_some();
                    overrides.hourly_action_limit = None;
                    c
                } else {
                    let v = value.as_u64().ok_or_else(|| {
                        invalid("hourly_action_limit must be a non-negative integer".into())
                    })?;
                    let c = overrides.hourly_action_limit != Some(v);
                    overrides.hourly_action_limit = Some(v);
                    c
                }
            }
            "permissions" => {
                // Null clears the narrowing and restores the gateway posture.
                // A `mode` that fails to parse is refused rather than silently
                // treated as "inherit" — a typo in a narrowing must not widen
                // the agent's surface. Parsed up front, so a refusal never
                // creates the entry.
                if value.is_null() {
                    let c = overrides.permissions.is_some();
                    overrides.permissions = None;
                    c
                } else {
                    let v = match parsed_permissions {
                        Some(v) => v,
                        // Unreachable: parsed up front for exactly this
                        // non-null branch. Refused rather than panicked.
                        None => {
                            return Err(crate::SyscityError::Config(invalid(
                                "permissions must be an object".into(),
                            )))
                        }
                    };
                    let c = overrides.permissions.as_ref() != Some(&v);
                    overrides.permissions = Some(v);
                    c
                }
            }
            "allowed_users" => {
                // Null or `[]` lifts the restriction — the agent becomes
                // usable by anyone who can reach the gateway, as before this
                // existed. `["*"]` says the same thing explicitly. An empty
                // list is far likelier to be a caller clearing the field than
                // an intentional lockout, and the two would be indistinguishable
                // in `config.get`.
                if value.is_null() {
                    let c = overrides.allowed_users.is_some();
                    overrides.allowed_users = None;
                    c
                } else {
                    // Parsed and validated before the entry existed; this is
                    // only the store step.
                    let v = match parsed_allowed_users {
                        Some(v) => v,
                        // Unreachable: parsed up front for this branch.
                        None => {
                            return Err(crate::SyscityError::Config(invalid(
                                "allowed_users must be an array of strings".into(),
                            )))
                        }
                    };
                    if v.is_empty() {
                        let c = overrides.allowed_users.is_some();
                        overrides.allowed_users = None;
                        c
                    } else {
                        let c = overrides.allowed_users.as_ref() != Some(&v);
                        overrides.allowed_users = Some(v);
                        c
                    }
                }
            }
            "owner" => {
                // Null (or an empty/whitespace string) means "shared agent",
                // which is what an absent owner already means. Storing the
                // empty string instead would make `config.get` report an owner
                // that matches no user id.
                //
                // Anything else that is not a string was refused up front.
                let c = overrides.owner != parsed_owner;
                overrides.owner = parsed_owner;
                c
            }
            other => {
                return Err(crate::SyscityError::Config(ConfigError::InvalidValue {
                    key: format!("agent_overrides.{}.{}", agent_id, other),
                    message: format!("Unknown agent parameter field: {}", other),
                }))
            }
        };

        // Drop empty override entries so they stop appearing in config.get and
        // don't linger as empty TOML tables. Applies even when this call made
        // no change — a clear on an already-empty agent would otherwise
        // re-create an empty entry via `entry().or_default()` above.
        if overrides.is_empty() {
            self.agent_overrides.remove(agent_id);
        }
        Ok(changed)
    }

    /// Remove all overrides for an agent (full reset to base config).
    pub fn clear_agent_overrides(&mut self, agent_id: &str) {
        self.agent_overrides.remove(agent_id);
    }

    /// Capture a snapshot of all hot-reloadable fields.
    pub fn snapshot(&self) -> ConfigSnapshot {
        let mut fields = HashMap::new();

        let json = serde_json::to_value(self).unwrap_or_default();
        let obj = json.as_object().cloned().unwrap_or_default();

        // Only capture fields that are actually hot-reloadable
        let reloadable_keys = [
            "security",
            "providers",
            "mcp",
            "hot_reload",
            "cost_guard",
            "capabilities",
            "computer",
            "workspace_dir",
            "workspace_only",
            "model",
            "model_provider",
            "dreaming",
            "standing_orders",
            "cron",
            "browser",
        ];

        for key in &reloadable_keys {
            if let Some(val) = obj.get(*key) {
                if !val.is_null() {
                    fields.insert(key.to_string(), val.clone());
                }
            }
        }

        ConfigSnapshot {
            timestamp: chrono::Utc::now().to_rfc3339(),
            fields,
        }
    }

    /// Compute the list of field-level changes between a previous snapshot
    /// and the current configuration.
    pub fn diff_since(&self, old: &ConfigSnapshot) -> Vec<ConfigChange> {
        let current = self.snapshot();
        let mut changes = Vec::new();

        let all_keys: std::collections::BTreeSet<&String> =
            old.fields.keys().chain(current.fields.keys()).collect();

        for key in all_keys {
            let old_val = old.fields.get(key);
            let new_val = current.fields.get(key);

            match (old_val, new_val) {
                (Some(a), Some(b)) if a == b => continue,
                (Some(_), Some(b)) => {
                    changes.push(ConfigChange {
                        path: key.clone(),
                        old_value: old_val.cloned(),
                        new_value: Some(b.clone()),
                    });
                }
                (Some(a), None) => {
                    changes.push(ConfigChange {
                        path: key.clone(),
                        old_value: Some(a.clone()),
                        new_value: None,
                    });
                }
                (None, Some(b)) => {
                    changes.push(ConfigChange {
                        path: key.clone(),
                        old_value: None,
                        new_value: Some(b.clone()),
                    });
                }
                (None, None) => {}
            }
        }

        changes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `[memory]` section used to parse and vanish: `Config` has the field,
    /// `GatewayConfig` did not, and without `deny_unknown_fields` the TOML was
    /// accepted while nothing read it. The section is now carried, and the
    /// runtime views (`effective_dreaming`, `effective_multimodal`) read it.
    #[test]
    fn memory_section_is_parsed_and_read() {
        let toml_str = r#"
[memory.dreaming]
enabled = false
frequency = "0 4 * * *"

[memory.multimodal]
enabled = false
modalities = ["image"]
max_file_bytes = 4096
"#;
        let config: GatewayConfig = toml::from_str(toml_str).expect("parse [memory]");
        let memory = config.memory.as_ref().expect("[memory] must be carried");
        assert!(!memory.dreaming.enabled);

        // The grouped key wins over the flat one when it was set.
        assert!(!config.effective_dreaming().enabled);
        assert_eq!(config.effective_dreaming().frequency, "0 4 * * *");

        let mm = config.effective_multimodal();
        assert!(!mm.enabled);
        assert_eq!(mm.max_file_bytes, 4096);
    }

    /// With no `[memory]` section the flat `[dreaming]` key is still the one
    /// the scheduler reads — the grouped key must not shadow it with defaults.
    #[test]
    fn flat_dreaming_key_still_applies_without_a_memory_section() {
        let config: GatewayConfig =
            toml::from_str("[dreaming]\nenabled = false\n").expect("parse [dreaming]");
        assert!(config.memory.is_none());
        assert!(!config.effective_dreaming().enabled);
    }

    fn remote_config(protocol: &str) -> GatewayConfig {
        let mut config = GatewayConfig::default();
        config.computer.remote_control.host = Some("example.test".to_string());
        config.computer.remote_control.protocol = protocol.to_string();
        config
    }

    /// The daemon parses straight into `GatewayConfig` and never runs
    /// `Config::validate`, so an unsupported remote protocol survived startup
    /// and failed at adapter construction. Now it is refused before the
    /// listener exists.
    #[test]
    fn validate_refuses_unimplemented_remote_protocols() {
        for protocol in ["vnc", "rdp", "VNC"] {
            let err = remote_config(protocol)
                .validate()
                .expect_err("non-SSH protocol must be refused");
            assert!(
                err.to_string().contains("Only \"ssh\""),
                "error should name the only supported protocol: {err}"
            );
        }
        // SSH, and the default when no remote host is configured, validate.
        remote_config("ssh").validate().expect("ssh is implemented");
        GatewayConfig::default()
            .validate()
            .expect("default config is valid");
    }

    #[test]
    fn validate_refuses_a_zero_port() {
        let mut config = GatewayConfig::default();
        config.port = 0;
        assert!(config.validate().is_err(), "port 0 must be refused");
    }

    #[test]
    fn validate_refuses_unusable_enabled_headless_settings() {
        let mut config = GatewayConfig::default();
        config.computer.headless.enabled = true;
        config
            .validate()
            .expect("default headless settings are valid");

        config.computer.headless.display = "   ".to_string();
        let err = config.validate().expect_err("empty headless display");
        assert!(err.to_string().contains("computer.headless.display"), "{err}");
        config.computer.headless.display = "99".to_string();
        let err = config.validate().expect_err("malformed headless display");
        assert!(err.to_string().contains("computer.headless.display"), "{err}");
        config.computer.headless.display = ":99".to_string();

        config.computer.headless.width = 0;
        let err = config.validate().expect_err("zero width");
        assert!(err.to_string().contains("computer.headless.width"), "{err}");
        config.computer.headless.width = 1920;

        config.computer.headless.height = 0;
        let err = config.validate().expect_err("zero height");
        assert!(err.to_string().contains("computer.headless.width"), "{err}");
        config.computer.headless.height = 1080;

        for depth in [0u8, 16, 33] {
            config.computer.headless.depth = depth;
            let err = config.validate().expect_err("invalid depth");
            assert!(err.to_string().contains("computer.headless.depth"), "{err}");
        }
        config.computer.headless.depth = 32;
        config
            .validate()
            .expect("32-bit headless depth is supported");
    }

    /// Regression: the auto-generated default config written by the desktop
    /// shell (and mobile hosts) must round-trip through the TOML parser. A
    /// hand-written template drifted out of sync with GatewayConfig's schema
    /// (missing `security.rate_limit`, `[model]` as a table instead of flat
    /// keys) and silently fell back to defaults on the next start.
    #[test]
    fn default_config_round_trips() {
        let toml_str =
            toml::to_string_pretty(&GatewayConfig::default()).expect("serialize default config");
        // The serialized form must use the flat model keys, not a [model] table.
        assert!(toml_str.contains("\nmodel = "), "flat model key missing");
        assert!(!toml_str.contains("\n[model]\n"), "[model] table should not exist");
        // And the security section must carry the required rate_limit table.
        assert!(
            toml_str.contains("[security.rate_limit]"),
            "security.rate_limit missing from default config"
        );

        // A hand-written file with a handful of keys must load those keys and
        // default the rest — not fail and take the whole file with it.
        let partial = r#"
host = "0.0.0.0"
port = 12345
model = "some-model"

[security]
auth_mode = "token"
shared_token = "abc"
"#;
        let parsed: GatewayConfig =
            toml::from_str(partial).expect("a partial config must deserialize");
        assert_eq!(parsed.host, "0.0.0.0");
        assert_eq!(parsed.port, 12345);
        assert_eq!(parsed.model, "some-model", "specified fields win");
        assert_eq!(parsed.security.auth_mode, crate::gateway::protocol::AuthMode::Token);
        assert_eq!(parsed.security.shared_token.as_deref(), Some("abc"));
        // Everything the file did not mention keeps its default.
        assert_eq!(parsed.model_provider, default_model_provider());
        assert_eq!(parsed.security.local_scopes, default_local_scopes());
        assert!(parsed.security.allowed_ws_origins.is_empty());

        // A genuinely malformed file must still be rejected, so the new
        // leniency does not turn typos into silent defaults.
        assert!(toml::from_str::<GatewayConfig>("port = \"not a number\"").is_err());

        // The same for the security sub-tables: a partial `[security.cors]`
        // must fill the rest from defaults, not fail the whole parse (which
        // would silently revert every other setting to its default).
        let partial_security = "[security.cors]\nallow_credentials = true\n";
        let parsed: GatewayConfig =
            toml::from_str(partial_security).expect("a partial cors table must deserialize");
        assert!(parsed.security.cors.allow_credentials);
        assert_eq!(
            parsed.security.cors.allowed_origins,
            vec!["*".to_string()],
            "unspecified fields come from the default"
        );

        // A channel table can be sparse: the type must not require an entry to
        // spell out `credentials` and `enabled` (they default like
        // `ChannelConfig::new` fills them) — but it MUST name its type.
        let sparse_channel = "[channels.telegram]\nchannel_type = \"telegram\"\n";
        let parsed: GatewayConfig =
            toml::from_str(sparse_channel).expect("a sparse channel table must deserialize");
        let telegram = parsed
            .channels
            .get("telegram")
            .expect("the telegram channel is present");
        assert!(telegram.enabled, "enabled defaults on like ChannelConfig::new");
        assert!(telegram.credentials.is_empty(), "credentials default to empty");

        // A channel entry without a type is still rejected — guessing would
        // silently misroute messages.
        assert!(toml::from_str::<GatewayConfig>("[channels.ghost]\nenabled = true\n").is_err());

        let parsed: GatewayConfig =
            toml::from_str(&toml_str).expect("default config must re-parse");
        assert_eq!(parsed.model, default_model());
        assert_eq!(parsed.model_provider, default_model_provider());
        assert_eq!(parsed.security.auth_mode, crate::gateway::protocol::AuthMode::None);
        assert!(!parsed.security.auth_required);
        assert_eq!(parsed.host, "127.0.0.1");
        assert_eq!(parsed.port, 18080);
    }

    /// `[model_roles]` parses into `model_roles`, and an absent table leaves
    /// the map empty (every role then falls back to the default model).
    #[test]
    fn model_roles_parse_and_default_to_empty() {
        let parsed: GatewayConfig = toml::from_str(
            "[model_roles]\nsession_title = \"claude-haiku-5-5\"\ncompaction = \"claude-haiku-5-5\"\n",
        )
        .expect("parse [model_roles]");
        assert_eq!(
            parsed.model_roles.get("session_title").map(String::as_str),
            Some("claude-haiku-5-5")
        );
        assert_eq!(parsed.model_roles.len(), 2);

        // Absent table → empty map, so role lookup falls back to the default.
        let default: GatewayConfig = toml::from_str("port = 18080\n").unwrap_or_default();
        assert!(default.model_roles.is_empty());
    }

    /// `[observe]` defaults to recording every turn with the full trace, so
    /// existing deployments are unchanged; the sampling knob is deterministic
    /// on the turn id.
    #[test]
    fn observe_config_defaults_and_sampling() {
        let d = ObserveConfig::default();
        assert_eq!(d.retention_days, 30);
        assert_eq!(d.sample_rate, 1.0);
        assert!(d.full_trace);

        // Rate 1.0 keeps everything; rate 0.0 keeps nothing.
        let keep_all = ObserveConfig {
            sample_rate: 1.0,
            ..ObserveConfig::default()
        };
        assert!(keep_all.keeps_turn("any-turn"));
        let keep_none = ObserveConfig {
            sample_rate: 0.0,
            ..ObserveConfig::default()
        };
        assert!(!keep_none.keeps_turn("any-turn"));

        // A mid rate is deterministic: the same id always gets the same answer.
        let half = ObserveConfig {
            sample_rate: 0.5,
            ..ObserveConfig::default()
        };
        assert_eq!(half.keeps_turn("turn-x"), half.keeps_turn("turn-x"));
    }

    /// A provider table may set `cache_ttl`; absent, it is `None` (five-minute
    /// default at the provider).
    #[test]
    fn provider_cache_ttl_parses_and_defaults_to_none() {
        let cfg: GatewayConfig = toml::from_str(
            "[providers.anthropic]\nprovider_type = \"anthropic\"\nmodels = [\"claude\"]\ncache_ttl = \"1h\"\n",
        )
        .expect("parse provider with cache_ttl");
        assert_eq!(cfg.providers["anthropic"].cache_ttl.as_deref(), Some("1h"));

        let cfg: GatewayConfig = toml::from_str(
            "[providers.anthropic]\nprovider_type = \"anthropic\"\nmodels = [\"claude\"]\n",
        )
        .expect("parse provider without cache_ttl");
        assert_eq!(cfg.providers["anthropic"].cache_ttl, None);
    }

    /// `[security] fence_namespaces` parses all three postures, defaults to
    /// `auto` when the key is absent, and rejects unknown spellings — a
    /// typo'd posture silently meaning "off" would be a fence with a hole.
    #[test]
    fn fence_namespaces_posture_parses_and_defaults() {
        assert_eq!(
            SecurityConfig::default().fence_namespaces,
            crate::tools::NamespacePosture::Auto,
            "the default posture is auto"
        );
        for (text, expected) in [
            ("auto", crate::tools::NamespacePosture::Auto),
            ("off", crate::tools::NamespacePosture::Off),
            ("require", crate::tools::NamespacePosture::Require),
        ] {
            let toml_str = format!("[security]\nfence_namespaces = \"{text}\"\n");
            let parsed: GatewayConfig = toml::from_str(&toml_str).expect(text);
            assert_eq!(parsed.security.fence_namespaces, expected, "posture {text}");
        }
        assert!(
            toml::from_str::<GatewayConfig>("[security]\nfence_namespaces = \"yes\"\n").is_err(),
            "an unknown posture must fail the parse, not fall back"
        );
    }

    /// The two opt-in policy hooks default to off — an upgrade must not start
    /// refusing commands — and the shell-safety posture defaults to `ask`,
    /// which is what the hook did before it was configurable.
    /// The guardian is off unless asked for, and its model defaults to the
    /// provider's own — an operator who configured no review model gets one
    /// rather than a broken feature.
    #[test]
    fn the_guardian_defaults_to_off_with_no_model() {
        let default = SecurityConfig::default();
        assert!(!default.guardian, "reviewing costs a model call; it is opt-in");
        assert!(default.guardian_model.is_none());

        let parsed: GatewayConfig =
            toml::from_str("[security]\nguardian = true\nguardian_model = \"cheap\"\n")
                .expect("parses");
        assert!(parsed.security.guardian);
        assert_eq!(parsed.security.guardian_model.as_deref(), Some("cheap"));
    }

    #[test]
    fn the_policy_hooks_default_to_off_and_the_posture_to_ask() {
        let default = SecurityConfig::default();
        assert!(!default.shell_safety, "off unless asked for");
        assert!(!default.sandbox_interceptor, "off unless asked for");
        assert_eq!(
            default.shell_safety_unknown_binary,
            crate::tools::shell_safety::UnknownBinaryPosture::Ask
        );

        let parsed: GatewayConfig = toml::from_str(
            "[security]\nshell_safety = true\nsandbox_interceptor = true\n\
             shell_safety_unknown_binary = \"allow\"\n",
        )
        .expect("both knobs parse");
        assert!(parsed.security.shell_safety);
        assert!(parsed.security.sandbox_interceptor);
        assert_eq!(
            parsed.security.shell_safety_unknown_binary,
            crate::tools::shell_safety::UnknownBinaryPosture::Allow
        );

        // A typo'd posture is a parse error, not a silent fallback: "alow"
        // quietly meaning "ask" would be a fence nobody meant to configure.
        assert!(toml::from_str::<GatewayConfig>(
            "[security]\nshell_safety_unknown_binary = \"alow\"\n"
        )
        .is_err());
    }

    #[test]
    fn provider_for_model_finds_owning_provider() {
        let mut config = GatewayConfig::default();
        config.providers.insert(
            "deepseek".to_string(),
            crate::model_router::ProviderConfig {
                provider_type: crate::model_router::ProviderType::OpenAi,
                models: vec!["deepseek-chat".to_string(), "deepseek-reasoner".to_string()],
                default_model: "deepseek-chat".to_string(),
                api_key: String::new().into(),
                api_keys: Vec::new(),
                auth_profile: None,
                oauth: None,
                base_url: None,
                timeout: std::time::Duration::from_secs(30),
                max_retries: 3,
                retry_delay_ms: 1000,
                cache_ttl: None,
            },
        );
        assert_eq!(config.provider_for_model("deepseek-chat"), Some("deepseek"));
        assert_eq!(config.provider_for_model("deepseek-reasoner"), Some("deepseek"));
        assert_eq!(config.provider_for_model("gpt-4o"), None);
    }

    // ── agent_overrides ───────────────────────────────────────────────────────

    #[test]
    fn apply_agent_overrides_merges_non_none_fields() {
        let mut config = GatewayConfig::default();
        config.agent_overrides.insert(
            "coder".to_string(),
            AgentOverrides {
                temperature: Some(0.2),
                max_tokens: Some(4096),
                system_prompt: Some("You are a code reviewer".to_string()),
                ..Default::default()
            },
        );

        let mut base = AgentConfig::default();
        config.apply_agent_overrides("coder", &mut base);

        assert_eq!(base.temperature, 0.2);
        assert_eq!(base.max_tokens, 4096);
        assert_eq!(base.system_prompt, "You are a code reviewer");
        // Unset fields keep the base value.
        assert_eq!(base.max_tools_per_round, AgentConfig::default().max_tools_per_round);
    }

    #[test]
    fn apply_agent_overrides_no_entry_is_noop() {
        let config = GatewayConfig::default();
        let mut base = AgentConfig::default();
        config.apply_agent_overrides("ghost", &mut base);
        assert_eq!(base.temperature, AgentConfig::default().temperature);
    }

    #[test]
    fn apply_agent_override_field_roundtrip() {
        let mut config = GatewayConfig::default();

        assert!(config
            .apply_agent_override_field("coder", "temperature", &serde_json::json!(0.5))
            .unwrap());
        assert_eq!(config.agent_overrides.get("coder").unwrap().temperature, Some(0.5));

        // Same value again → no change.
        assert!(!config
            .apply_agent_override_field("coder", "temperature", &serde_json::json!(0.5))
            .unwrap());

        // null clears the field; the now-empty entry is dropped.
        assert!(config
            .apply_agent_override_field("coder", "temperature", &serde_json::Value::Null)
            .unwrap());
        assert!(!config.agent_overrides.contains_key("coder"));
    }

    #[test]
    fn apply_agent_override_field_empty_prompt_clears() {
        let mut config = GatewayConfig::default();
        config
            .apply_agent_override_field("coder", "system_prompt", &serde_json::json!("hi"))
            .unwrap();
        assert_eq!(
            config
                .agent_overrides
                .get("coder")
                .unwrap()
                .system_prompt
                .as_deref(),
            Some("hi")
        );
        config
            .apply_agent_override_field("coder", "system_prompt", &serde_json::json!(""))
            .unwrap();
        // Clearing the only override drops the whole entry.
        assert!(!config.agent_overrides.contains_key("coder"));
    }

    #[test]
    fn apply_agent_override_field_rejects_unknown_field() {
        let mut config = GatewayConfig::default();
        let res = config.apply_agent_override_field("coder", "bogus", &serde_json::json!(1));
        assert!(res.is_err());
    }

    #[test]
    fn allowed_tools_override_reaches_the_agent_config() {
        let mut config = GatewayConfig::default();
        assert!(config
            .apply_agent_override_field(
                "zhangsan",
                "allowed_tools",
                &serde_json::json!(["file_read", "web_search"])
            )
            .unwrap());

        let mut base = AgentConfig::default();
        assert!(base.allowed_tools.is_none());
        config.apply_agent_overrides("zhangsan", &mut base);
        assert_eq!(
            base.allowed_tools.as_deref(),
            Some(&["file_read".to_string(), "web_search".to_string()][..])
        );
    }

    #[test]
    fn allowed_tools_override_empty_or_null_clears() {
        let mut config = GatewayConfig::default();
        config
            .apply_agent_override_field("zhangsan", "allowed_tools", &serde_json::json!(["a"]))
            .unwrap();
        assert!(config
            .apply_agent_override_field("zhangsan", "allowed_tools", &serde_json::json!([]))
            .unwrap());
        // An empty list is a caller clearing the field, not an intentional
        // lockout — and it drops the now-empty override entry.
        assert!(!config.agent_overrides.contains_key("zhangsan"));
    }

    #[test]
    fn allowed_tools_override_rejects_non_array() {
        let mut config = GatewayConfig::default();
        assert!(config
            .apply_agent_override_field("zhangsan", "allowed_tools", &serde_json::json!("shell"))
            .is_err());
        assert!(config
            .apply_agent_override_field("zhangsan", "allowed_tools", &serde_json::json!([1]))
            .is_err());
    }

    #[test]
    fn clear_agent_overrides_resets_whole_agent() {
        let mut config = GatewayConfig::default();
        config
            .apply_agent_override_field("coder", "max_tokens", &serde_json::json!(512))
            .unwrap();
        assert!(config.agent_overrides.contains_key("coder"));
        config.clear_agent_overrides("coder");
        assert!(!config.agent_overrides.contains_key("coder"));
    }

    // ── Per-agent permission narrowing ──────────────────────────────────────

    #[test]
    fn permissions_override_reaches_the_agent_config() {
        let mut config = GatewayConfig::default();
        assert!(config
            .apply_agent_override_field(
                "zhangsan",
                "permissions",
                &serde_json::json!({ "mode": "plan", "deny": ["shell:rm -rf*"] })
            )
            .unwrap());

        let mut base = AgentConfig::default();
        assert!(base.permissions.is_none());
        config.apply_agent_overrides("zhangsan", &mut base);
        let perms = base.permissions.expect("the narrowing reached the agent");
        assert_eq!(perms.mode, Some(crate::tools::PermissionMode::Plan));
        assert_eq!(perms.deny, vec!["shell:rm -rf*".to_string()]);
        assert!(perms.ask.is_empty());
    }

    #[test]
    fn allowed_users_override_round_trips_and_clears() {
        let mut config = GatewayConfig::default();
        assert!(config
            .apply_agent_override_field(
                "zhangsan",
                "allowed_users",
                &serde_json::json!(["zhangsan", "u-42"])
            )
            .unwrap());
        assert_eq!(
            config
                .agent_overrides
                .get("zhangsan")
                .unwrap()
                .allowed_users,
            Some(vec!["zhangsan".to_string(), "u-42".to_string()])
        );
        assert_eq!(
            config.per_agent_allowed_users(),
            vec![("zhangsan".to_string(), vec!["zhangsan".to_string(), "u-42".to_string()])]
        );

        // Same list again is no change; a different one is.
        assert!(!config
            .apply_agent_override_field(
                "zhangsan",
                "allowed_users",
                &serde_json::json!(["zhangsan", "u-42"])
            )
            .unwrap());
        assert!(config
            .apply_agent_override_field("zhangsan", "allowed_users", &serde_json::json!(["u-42"]))
            .unwrap());

        // `[]` and null both lift the restriction, and the entry is dropped
        // rather than lingering as an empty table.
        assert!(config
            .apply_agent_override_field("zhangsan", "allowed_users", &serde_json::json!([]))
            .unwrap());
        assert!(!config.agent_overrides.contains_key("zhangsan"));
        assert!(config.per_agent_allowed_users().is_empty());

        config
            .apply_agent_override_field("lisi", "allowed_users", &serde_json::json!(["u-7"]))
            .unwrap();
        assert!(config
            .apply_agent_override_field("lisi", "allowed_users", &serde_json::Value::Null)
            .unwrap());
        assert!(!config.agent_overrides.contains_key("lisi"));
    }

    /// A malformed list is refused, not silently treated as "unrestricted" —
    /// a typo must not open an agent to everyone.
    #[test]
    fn allowed_users_override_rejects_junk() {
        let mut config = GatewayConfig::default();
        for bad in [
            serde_json::json!("zhangsan"),
            serde_json::json!(42),
            serde_json::json!([1, 2]),
            serde_json::json!({ "who": "zhangsan" }),
        ] {
            assert!(
                config
                    .apply_agent_override_field("zhangsan", "allowed_users", &bad)
                    .is_err(),
                "{bad} must be refused"
            );
            assert!(
                !config.agent_overrides.contains_key("zhangsan"),
                "a refused value must not leave an entry behind ({bad})"
            );
        }
    }

    /// An agent with no `allowed_users` never appears in the seed list, so the
    /// router keeps treating it as unrestricted.
    #[test]
    fn per_agent_allowed_users_skips_unrestricted_and_empty_listings() {
        let mut config = GatewayConfig::default();
        config
            .agent_overrides
            .entry("free".to_string())
            .or_default();
        config
            .apply_agent_override_field("empty", "allowed_users", &serde_json::json!(["x"]))
            .unwrap();
        config
            .agent_overrides
            .get_mut("empty")
            .unwrap()
            .allowed_users = Some(Vec::new());

        assert!(config.per_agent_allowed_users().is_empty());
    }

    /// `owner` is stored, trimmed, and cleared like every other override — and
    /// clearing it must drop the entry, so `config.get` cannot report a shared
    /// agent as owned.
    #[test]
    fn owner_override_round_trips_and_clears() {
        let mut config = GatewayConfig::default();
        assert!(config
            .apply_agent_override_field("zhangsan", "owner", &serde_json::json!("zhangsan"))
            .unwrap());
        assert_eq!(
            config
                .agent_overrides
                .get("zhangsan")
                .unwrap()
                .owner
                .as_deref(),
            Some("zhangsan")
        );

        // Same value → no change; whitespace is trimmed before comparison.
        assert!(!config
            .apply_agent_override_field("zhangsan", "owner", &serde_json::json!("zhangsan"))
            .unwrap());
        assert!(!config
            .apply_agent_override_field("zhangsan", "owner", &serde_json::json!("  zhangsan  "))
            .unwrap());

        // Null and the empty/whitespace string all mean "shared agent", and
        // they drop the entry rather than leaving an empty table behind.
        for clear in [
            serde_json::Value::Null,
            serde_json::json!(""),
            serde_json::json!("   "),
        ] {
            config
                .apply_agent_override_field("zhangsan", "owner", &serde_json::json!("zhangsan"))
                .unwrap();
            config
                .apply_agent_override_field("zhangsan", "owner", &clear)
                .unwrap();
            assert!(
                !config.agent_overrides.contains_key("zhangsan"),
                "{clear} must clear the entry"
            );
        }
    }

    /// A non-string `owner` is refused outright. Quietly treating `42` as
    /// "shared" would let a typo silently detach an agent from its owner.
    #[test]
    fn owner_override_rejects_non_strings() {
        let mut config = GatewayConfig::default();
        for bad in [
            serde_json::json!(42),
            serde_json::json!(["zhangsan"]),
            serde_json::json!({}),
        ] {
            assert!(
                config
                    .apply_agent_override_field("zhangsan", "owner", &bad)
                    .is_err(),
                "{bad} must be refused"
            );
            assert!(!config.agent_overrides.contains_key("zhangsan"));
        }
    }

    /// The override reaches the effective config through `apply_to`, which is
    /// the only path from TOML to a running agent.
    #[test]
    fn owner_override_reaches_the_agent_config() {
        let mut config = GatewayConfig::default();
        config
            .apply_agent_override_field("zhangsan", "owner", &serde_json::json!("zhangsan"))
            .unwrap();
        let mut cfg = AgentConfig::default();
        assert_eq!(cfg.owner, None, "the base config has no owner");
        config.apply_agent_overrides("zhangsan", &mut cfg);
        assert_eq!(cfg.owner.as_deref(), Some("zhangsan"));
    }

    /// A `[agent_overrides.x]` table that sets only `owner` must survive
    /// `is_empty()` — otherwise it would be dropped as an empty table and the
    /// ownership would vanish on the next read.
    #[test]
    fn owner_alone_keeps_an_override_entry() {
        let mut config = GatewayConfig::default();
        config
            .apply_agent_override_field("zhangsan", "owner", &serde_json::json!("zhangsan"))
            .unwrap();
        assert!(config.agent_overrides.contains_key("zhangsan"));
        assert!(!config.agent_overrides.get("zhangsan").unwrap().is_empty());
    }

    /// A narrowing is narrow-only, so it must not be possible to write an
    /// `allow` through this path — the field is not read, and a value that
    /// carries one still produces no allow list.
    #[test]
    fn permissions_override_has_no_allow() {
        let mut config = GatewayConfig::default();
        config
            .apply_agent_override_field(
                "zhangsan",
                "permissions",
                &serde_json::json!({ "allow": ["shell:rm*"] }),
            )
            .unwrap();
        let agent = config
            .agent_overrides
            .get("zhangsan")
            .expect("stored")
            .permissions
            .clone()
            .expect("parsed");
        assert!(agent.is_empty(), "an allow-only value narrows nothing: {agent:?}");
    }

    #[test]
    fn permissions_override_null_clears() {
        let mut config = GatewayConfig::default();
        config
            .apply_agent_override_field(
                "zhangsan",
                "permissions",
                &serde_json::json!({ "mode": "plan" }),
            )
            .unwrap();
        assert!(config
            .apply_agent_override_field("zhangsan", "permissions", &serde_json::json!(null))
            .unwrap());
        assert!(!config.agent_overrides.contains_key("zhangsan"));
    }

    /// A bad mode must be refused, not silently treated as "inherit": a typo in
    /// a narrowing that widens the agent's surface is the failure this guards.
    #[test]
    fn permissions_override_rejects_junk() {
        let mut config = GatewayConfig::default();
        assert!(config
            .apply_agent_override_field(
                "zhangsan",
                "permissions",
                &serde_json::json!({ "mode": "neon" })
            )
            .is_err());
        assert!(config
            .apply_agent_override_field(
                "zhangsan",
                "permissions",
                &serde_json::json!({ "deny": "shell" })
            )
            .is_err());
        assert!(config
            .apply_agent_override_field("zhangsan", "permissions", &serde_json::json!("plan"))
            .is_err());
        assert!(config.agent_overrides.is_empty(), "nothing was stored");
    }

    #[test]
    fn agent_overrides_serialize_roundtrip() {
        let mut config = GatewayConfig::default();
        config
            .apply_agent_override_field("coder", "max_context_tokens", &serde_json::json!(8192))
            .unwrap();

        let toml_str = toml::to_string_pretty(&config).unwrap();
        let parsed: GatewayConfig = toml::from_str(&toml_str).unwrap();
        assert_eq!(
            parsed
                .agent_overrides
                .get("coder")
                .unwrap()
                .max_context_tokens,
            Some(8192)
        );
    }

    /// `tui.theme` survives a full serialization round-trip, and a config file
    /// written before the field existed still parses (defaults to `Auto`).
    #[test]
    fn tui_theme_roundtrips_and_defaults_for_old_files() {
        let mut config = GatewayConfig::default();
        config.tui.theme = ThemeSetting::Light;
        let toml_str = toml::to_string_pretty(&config).unwrap();
        let parsed: GatewayConfig = toml::from_str(&toml_str).unwrap();
        assert_eq!(parsed.tui.theme, ThemeSetting::Light);

        // A bare `[tui]` (say, an old file someone half-edited) is fine too.
        let from_scratch: GatewayConfig = toml::from_str("[tui]\n").unwrap();
        assert_eq!(from_scratch.tui.theme, ThemeSetting::Auto);

        // An unknown value name is a hard parse error, not a silent default.
        let bad = toml::from_str::<GatewayConfig>("[tui]\ntheme = \"neon\"\n");
        assert!(bad.is_err());
    }

    /// `tui.notify` defaults to **on**, including for a config written before
    /// the key existed — the failure it guards against is a turn waiting
    /// silently for an answer, so silence must be the opt-in.
    #[test]
    fn tui_notify_defaults_on_and_is_opt_out() {
        let mut config = GatewayConfig::default();
        config.tui.notify = false;
        let toml_str = toml::to_string_pretty(&config).unwrap();
        assert!(
            !toml::from_str::<GatewayConfig>(&toml_str)
                .unwrap()
                .tui
                .notify
        );

        let old: GatewayConfig = toml::from_str("[tui]\ntheme = \"dark\"\n").unwrap();
        assert!(old.tui.notify, "an older config keeps notifications");
        assert_eq!(old.tui.theme, ThemeSetting::Dark);

        let bare: GatewayConfig = toml::from_str("[tui]\n").unwrap();
        assert!(bare.tui.notify);

        let off: GatewayConfig = toml::from_str("[tui]\nnotify = false\n").unwrap();
        assert!(!off.tui.notify);
        assert_eq!(off.tui.theme, ThemeSetting::Auto, "the neighbour still defaults");
    }

    /// Build two configs with identical content but HashMaps populated in
    /// different insertion orders (channels, search keys, agent models). Their
    /// revisions must be identical — the CAS fingerprint cannot depend on
    /// HashMap iteration order.
    #[test]
    fn config_revision_stable_across_insertion_order() {
        let mut a = GatewayConfig::default();
        for (name, ty) in [("a", "telegram"), ("b", "slack"), ("c", "discord")] {
            let mut ch = ChannelConfig::new(match ty {
                "telegram" => crate::channels::ChannelType::Telegram,
                "slack" => crate::channels::ChannelType::Slack,
                _ => crate::channels::ChannelType::Discord,
            });
            ch.agent_id = Some(name.to_string());
            a.channels.insert(name.to_string(), ch);
        }
        a.search.keys.insert("k1".into(), "v1".into());
        a.search.keys.insert("k2".into(), "v2".into());
        a.agent_models.insert("m1".into(), "gpt-4o".into());
        a.agent_models.insert("m2".into(), "claude".into());

        let mut b = GatewayConfig::default();
        for (name, ty) in [("c", "discord"), ("b", "slack"), ("a", "telegram")] {
            let mut ch = ChannelConfig::new(match ty {
                "telegram" => crate::channels::ChannelType::Telegram,
                "slack" => crate::channels::ChannelType::Slack,
                _ => crate::channels::ChannelType::Discord,
            });
            ch.agent_id = Some(name.to_string());
            b.channels.insert(name.to_string(), ch);
        }
        b.search.keys.insert("k2".into(), "v2".into());
        b.search.keys.insert("k1".into(), "v1".into());
        b.agent_models.insert("m2".into(), "claude".into());
        b.agent_models.insert("m1".into(), "gpt-4o".into());

        assert_eq!(config_revision(&a), config_revision(&b));
    }

    #[test]
    fn config_revision_changes_when_config_changes() {
        let mut config = GatewayConfig::default();
        let before = config_revision(&config);
        config.default_agent.temperature = 0.5;
        let after = config_revision(&config);
        assert_ne!(before, after);
    }

    #[test]
    fn config_revision_matches_config_json_hash() {
        let config = GatewayConfig::default();
        let value = serde_json::to_value(&config).unwrap();
        assert_eq!(config_revision(&config), config_json_hash(&value));
    }

    /// `[security.agent_tokens.<label>]` parses, and the three ways a token can
    /// be wrong (empty presented, empty configured, absent) all yield no
    /// credential — an empty token must never be treated as a match, or the
    /// agent would be open to anyone who sends nothing.
    #[test]
    fn agent_token_match_finds_the_entry_and_nothing_else() {
        let mut config = GatewayConfig::default();
        config.security.agent_tokens.insert(
            "alice".into(),
            AgentTokenEntry {
                token: "tok-alice".into(),
                principal: String::new(),
                agent_id: "alpha".into(),
                scopes: default_agent_token_scopes(),
                expires_at: None,
            },
        );
        config.security.agent_tokens.insert(
            "bob".into(),
            AgentTokenEntry {
                token: String::new(),
                principal: "robert".into(),
                agent_id: "beta".into(),
                scopes: default_agent_token_scopes(),
                expires_at: None,
            },
        );

        let (label, entry) = config
            .security
            .agent_token_match("tok-alice")
            .expect("the configured token matches");
        assert_eq!(label, "alice");
        assert_eq!(entry.agent_id, "alpha");
        assert_eq!(entry.principal_or_label(label), "alice", "an empty principal is the label");

        assert!(
            config.security.agent_token_match("tok-bob").is_none(),
            "an entry with an empty configured token authenticates nobody"
        );
        assert!(
            config.security.agent_token_match("").is_none(),
            "an empty presented token never matches, even against an empty entry"
        );
        assert!(config.security.agent_token_match("tok-alice ").is_none(), "no trimming");
        assert!(config.security.agent_token_match("tok-ali").is_none(), "no prefix match");
    }

    /// A sparse `[security.agent_tokens.<label>]` table must fill `principal`
    /// and `scopes` from their defaults, and an entry must round-trip through
    /// TOML — the operator writes this table by hand.
    #[test]
    fn agent_token_entry_parses_sparse_and_round_trips() {
        let parsed: GatewayConfig = toml::from_str(
            r#"
[security]
auth_mode = "token"

[security.agent_tokens.alice]
token = "tok"
agent_id = "alpha"
"#,
        )
        .expect("a sparse agent token table must deserialize");

        let entry = parsed
            .security
            .agent_tokens
            .get("alice")
            .expect("the entry is present");
        assert_eq!(entry.token, "tok");
        assert_eq!(entry.agent_id, "alpha");
        assert_eq!(entry.principal, "", "principal defaults to empty = use the label");
        assert_eq!(entry.scopes, default_agent_token_scopes());
        assert!(
            entry
                .scopes
                .contains(&crate::gateway::protocol::SCOPE_WRITE.to_string()),
            "sessions.create is write-scoped; without write a token holder could not \
             open a session at all"
        );
        assert!(!entry
            .scopes
            .contains(&crate::gateway::protocol::SCOPE_ADMIN.to_string()));
        assert!(!entry
            .scopes
            .contains(&crate::gateway::protocol::SCOPE_PAIRING.to_string()));
    }
}
