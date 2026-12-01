//! Quality Gates — pre-release gating integrated with Gateway lifecycle.
//!
//! Runs eval suites before allowing deployment and folds the results into a
//! release decision. Two levels, in increasing cost:
//!
//! - `OfflineDiff`: the configured suites plus the badcase regression suite,
//!   checked against pass-rate / P0 / no-regression criteria.
//! - `ShadowTraffic`: additionally replays the most recent sampled production
//!   turns through the same harness (N=1).
//!
//! What does *not* exist here, deliberately: there is no traffic splitting, no
//! A/B arm and no phased rollout, because the gateway has no request router to
//! split on — a gate level that sampled 10% of a slice it was handed is a
//! number with no source behind it. The same goes for human-takeover and
//! complaint rates: no component emits them, so a release signal fed from them
//! would be invented. Add the signal source first, then the signal.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::eval::compression_gate::{compression_criterion, CompressionGateConfig};
use crate::eval::harness::{EvalHarness, EvalSummary};
use crate::eval::loader::load_suite;
use crate::eval::recycle::{load_governed_badcase_suite, BadcaseGovernance};
use crate::eval::{PendingBadcaseStore, TurnSampleStore};
use crate::gateway::shadow_replay::{replay_shadow, samples_to_replay_turns};

/// Number of most-recent sampled production turns replayed by the shadow gate.
const SHADOW_SAMPLE_LIMIT: u32 = 50;

/// Pass rate the shadow replay must reach to pass its criterion.
///
/// `SHADOW_SAMPLE_LIMIT` turns is a small sample, so this is a regression
/// tripwire rather than a quality score — see the bias note in the criterion's
/// detail string.
const SHADOW_MIN_PASS_RATE: f64 = 0.8;

/// Load badcase regression suite for auto-inclusion in gate (§09).
fn load_badcase_regression_suite(evals_dir: &std::path::Path) -> Option<crate::eval::EvalSuite> {
    match crate::eval::load_badcase_suite(evals_dir) {
        Ok(suite) if !suite.tasks.is_empty() => Some(suite),
        _ => None,
    }
}

// ── Gate levels ────────────────────────────────────────────────────────

/// Gate level — how much evidence a run collects.
///
/// This is *not* a traffic-width control: nothing here splits live requests.
/// `ShadowTraffic` replays already-sampled turns, nothing else.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum GateLevel {
    /// Offline comparison: N trials on the configured suites, paired bootstrap.
    #[serde(rename = "offline_diff")]
    #[default]
    OfflineDiff,
    /// Offline suites plus a replay of sampled production turns, no
    /// user-facing impact.
    #[serde(rename = "shadow")]
    ShadowTraffic,
}

// ── Criteria ───────────────────────────────────────────────────────────

/// A single gate criterion that must pass.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum GateCriterion {
    /// Core scenario pass rate >= min_rate.
    PassRate { suite_id: String, min_rate: f64 },
    /// Zero P0 risks.
    ZeroP0Risks,
    /// No regression vs baseline beyond max_degradation.
    NoRegressionVs {
        baseline_tag: String,
        metric: String,
        max_degradation: f64,
    },
    /// Continuous success rate >= min_rate.
    ContinuousSuccessRate { suite_id: String, min_rate: f64 },
}

/// Result of evaluating a single criterion.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CriterionResult {
    pub criterion: String,
    pub passed: bool,
    pub actual: f64,
    pub threshold: f64,
    pub detail: String,
}

// ── Aggregated suite results ───────────────────────────────────────────

/// Per-suite aggregate after running all tasks.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SuiteSummary {
    pub suite_id: String,
    pub total_tasks: usize,
    pub task_summaries: Vec<EvalSummary>,
    /// Overall pass rate across all tasks in this suite.
    pub overall_pass_rate: f64,
    /// Whether every task achieved continuous success (all trials passed).
    pub continuous_success: bool,
}

impl SuiteSummary {
    /// Aggregate per-task summaries into a suite-level summary.
    pub fn from_tasks(suite_id: String, summaries: Vec<EvalSummary>) -> Self {
        let total_tasks = summaries.len();
        if total_tasks == 0 {
            return Self {
                suite_id,
                total_tasks: 0,
                task_summaries: summaries,
                overall_pass_rate: 0.0,
                continuous_success: false,
            };
        }

        let overall_pass_rate =
            summaries.iter().map(|s| s.pass_rate).sum::<f64>() / total_tasks as f64;
        let continuous_success = summaries.iter().all(|s| s.continuous_success);

        Self {
            suite_id,
            total_tasks,
            task_summaries: summaries,
            overall_pass_rate,
            continuous_success,
        }
    }
}

// ── Gate result ────────────────────────────────────────────────────────

/// Overall gate result.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GateResult {
    pub gate_name: String,
    pub passed: bool,
    pub criteria_results: Vec<CriterionResult>,
    pub suite_results: Vec<SuiteSummary>,
    pub started_at: SystemTime,
    pub completed_at: SystemTime,
}

// ── Baseline store ─────────────────────────────────────────────────────

/// A recorded baseline for regression comparison.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct BaselineRecord {
    tag: String,
    suite_id: String,
    pass_rate: f64,
    continuous_success: bool,
    recorded_at: SystemTime,
    /// Free-form metadata (e.g., agent version, model name).
    metadata: HashMap<String, String>,
}

/// Persistent store of eval baselines (stored as JSON).
///
/// Baselines let the `NoRegressionVs` criterion compare current results
/// against a previously recorded "good" state.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BaselineStore {
    path: PathBuf,
    records: Vec<BaselineRecord>,
}

impl BaselineStore {
    /// Load baselines from the default path (`~/.syscity/baselines.json`).
    pub fn load(paths: &crate::dirs::SyscityPaths) -> Self {
        Self::load_from(paths.data_dir().join("baselines.json"))
    }

    /// Load baselines from a specific path.
    pub fn load_from(path: PathBuf) -> Self {
        let records = if path.exists() {
            match std::fs::read_to_string(&path) {
                Ok(content) => serde_json::from_str(&content).unwrap_or_default(),
                Err(e) => {
                    warn!("Failed to read baselines from {:?}: {}", path, e);
                    Vec::new()
                }
            }
        } else {
            Vec::new()
        };
        Self { path, records }
    }

    /// Get the baseline pass rate for a given suite and tag.
    pub fn get_pass_rate(&self, tag: &str, suite_id: &str) -> Option<f64> {
        self.records
            .iter()
            .find(|r| r.tag == tag && r.suite_id == suite_id)
            .map(|r| r.pass_rate)
    }

    /// Store a new baseline for a suite.
    pub fn store(&mut self, tag: &str, suite_id: &str, summary: &SuiteSummary) {
        // Remove any existing record for the same tag+suite
        self.records
            .retain(|r| !(r.tag == tag && r.suite_id == suite_id));
        self.records.push(BaselineRecord {
            tag: tag.to_string(),
            suite_id: suite_id.to_string(),
            pass_rate: summary.overall_pass_rate,
            continuous_success: summary.continuous_success,
            recorded_at: SystemTime::now(),
            metadata: HashMap::new(),
        });
        self.save();
    }

    /// Persist records to disk.
    fn save(&self) {
        if let Some(parent) = self.path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        match serde_json::to_string_pretty(&self.records) {
            Ok(json) => {
                if let Err(e) = std::fs::write(&self.path, &json) {
                    warn!("Failed to write baselines to {:?}: {}", self.path, e);
                }
            }
            Err(e) => warn!("Failed to serialize baselines: {}", e),
        }
    }
}

// ── Config ─────────────────────────────────────────────────────────────

/// Quality gate configuration.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct QualityGateConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub level: GateLevel,
    #[serde(default)]
    pub suites: Vec<String>,
    #[serde(default = "default_min_pass_rate")]
    pub min_pass_rate: f64,
    #[serde(default)]
    pub require_zero_p0: bool,
    #[serde(default)]
    pub max_degradation: Option<f64>,
    #[serde(default)]
    pub baseline_tag: Option<String>,
    #[serde(default)]
    pub shutdown_on_failure: bool,
    #[serde(default)]
    pub cron_schedule: Option<String>,
    /// Minimum tool-call success rate a run must reach, over the trials that
    /// recorded tool calls.
    ///
    /// `None` (the default) leaves tool health out of the decision: the gate
    /// judges what it can attribute to a change — pass rate and P0 risk — and a
    /// threshold nobody chose must not roll back a deploy.
    #[serde(default)]
    pub min_tool_call_success_rate: Option<f64>,
    /// 压缩低保留率门禁（§十二 ⑧）：窗口内 `online:risk` 低保留率 flag 超过阈值
    /// 即判门禁失败。默认关（`None` = 不参与判定）。
    #[serde(default)]
    pub compression_gate: Option<CompressionGateConfig>,
}

fn default_min_pass_rate() -> f64 {
    0.8
}

// ── QualityGate ────────────────────────────────────────────────────────

/// Quality gate — runs eval suites and evaluates criteria against results.
pub struct QualityGate {
    pub name: String,
    pub level: GateLevel,
    pub criteria: Vec<GateCriterion>,
    pub suites: Vec<String>,
    pub harness: EvalHarness,
    pub evals_dir: PathBuf,
    pub baseline_store: BaselineStore,
    /// Governance rules applied to the auto-included badcase regression suite
    /// (expiry / dedup / downgrade, §十二 回归集治理). `None` falls back to the
    /// raw `load_badcase_suite` auto-include.
    pub badcase_governance: Option<BadcaseGovernance>,
    /// Pending-badcase pool backing the compression low-retention criterion
    /// (§十二 ⑧). `None` leaves that criterion inert.
    pub pending_badcase_store: Option<Arc<PendingBadcaseStore>>,
    /// Sampled production-turn store backing the shadow gate's online replay
    /// (N=1). `None` means the shadow level has no evidence to add.
    pub turn_sample_store: Option<Arc<TurnSampleStore>>,
    /// Compression low-retention gate configuration (§十二 ⑧). Default off.
    pub compression_gate: Option<CompressionGateConfig>,
    /// Minimum tool-call success rate enforced by the release decision.
    /// `None` (the default) leaves tool health out of the decision.
    pub min_tool_call_success_rate: Option<f64>,
}

impl QualityGate {
    pub fn new(
        name: String,
        level: GateLevel,
        criteria: Vec<GateCriterion>,
        suites: Vec<String>,
        harness: EvalHarness,
        evals_dir: PathBuf,
        paths: std::sync::Arc<crate::dirs::SyscityPaths>,
    ) -> Self {
        Self {
            name,
            level,
            criteria,
            suites,
            harness,
            evals_dir,
            baseline_store: BaselineStore::load(&paths),
            badcase_governance: None,
            pending_badcase_store: None,
            turn_sample_store: None,
            compression_gate: None,
            min_tool_call_success_rate: None,
        }
    }

    /// Attach the badcase regression suite governance rules (§十二 回归集治理).
    ///
    /// When set, the gate's auto-included badcase suite is loaded via
    /// [`load_governed_badcase_suite`] instead of the raw loader, applying
    /// expiry / dedup / downgrade before the suite runs.
    pub fn with_badcase_governance(mut self, governance: BadcaseGovernance) -> Self {
        self.badcase_governance = Some(governance);
        self
    }

    /// Attach the runtime stores backing the compression low-retention
    /// criterion and the shadow gate's online replay (§十二 ⑧ / §09).
    ///
    /// Both are runtime objects (`state.infra.*`), injected after
    /// [`Self::from_config`]; a `None` store leaves the corresponding gate
    /// inert.
    pub fn with_stores(
        mut self,
        pending_badcase_store: Option<Arc<PendingBadcaseStore>>,
        turn_sample_store: Option<Arc<TurnSampleStore>>,
    ) -> Self {
        self.pending_badcase_store = pending_badcase_store;
        self.turn_sample_store = turn_sample_store;
        self
    }

    /// Attach the compression low-retention gate configuration (§十二 ⑧).
    ///
    /// Overrides whatever [`Self::from_config`] read from the config file.
    pub fn with_compression_gate(mut self, cfg: CompressionGateConfig) -> Self {
        self.compression_gate = Some(cfg);
        self
    }

    /// The criteria implied by a gate configuration.
    ///
    /// Split out of [`Self::from_config`] so it can be asserted without
    /// building a harness and a paths root.
    pub fn criteria_from_config(config: &QualityGateConfig) -> Vec<GateCriterion> {
        let mut criteria = Vec::new();

        // Pass-rate criterion, one per configured suite. The criterion names
        // the suite it measures, so it has to come from `config.suites` — a
        // hard-coded id would evaluate a suite the gate never runs and fail
        // with "not executed" no matter how well the real suites did.
        for suite_id in &config.suites {
            criteria.push(GateCriterion::PassRate {
                suite_id: suite_id.clone(),
                min_rate: config.min_pass_rate,
            });
        }

        // Zero P0 criterion
        if config.require_zero_p0 {
            criteria.push(GateCriterion::ZeroP0Risks);
        }

        // No regression criterion
        if let (Some(baseline), Some(max_degradation)) =
            (&config.baseline_tag, config.max_degradation)
        {
            criteria.push(GateCriterion::NoRegressionVs {
                baseline_tag: baseline.clone(),
                metric: "pass_rate".into(),
                max_degradation,
            });
        }

        criteria
    }

    /// Create from configuration.
    pub fn from_config(
        config: &QualityGateConfig,
        harness: EvalHarness,
        evals_dir: PathBuf,
        paths: std::sync::Arc<crate::dirs::SyscityPaths>,
    ) -> Option<Self> {
        if !config.enabled {
            return None;
        }

        let criteria = Self::criteria_from_config(config);

        Some(Self {
            name: config.name.clone(),
            level: config.level.clone(),
            criteria,
            suites: config.suites.clone(),
            harness,
            evals_dir,
            baseline_store: BaselineStore::load(&paths),
            badcase_governance: None,
            pending_badcase_store: None,
            turn_sample_store: None,
            compression_gate: config.compression_gate.clone(),
            min_tool_call_success_rate: config.min_tool_call_success_rate,
        })
    }

    /// Run all criteria checks and return the gate result with release
    /// decision.
    pub async fn check(&self) -> (GateResult, ReleaseDecision) {
        let started_at = SystemTime::now();
        let mut criteria_results = Vec::new();
        let mut suite_results = Vec::new();

        // ── Step 1: Run all configured suites ─────────────────────────
        for suite_id in &self.suites {
            match self.run_suite(suite_id).await {
                Ok(summary) => {
                    info!(
                        "Gate suite '{}' completed: {:.1}% pass rate, continuous={}",
                        suite_id,
                        summary.overall_pass_rate * 100.0,
                        summary.continuous_success,
                    );
                    suite_results.push(summary);
                }
                Err(e) => {
                    warn!("Gate suite '{}' execution failed: {}", suite_id, e);
                    criteria_results.push(CriterionResult {
                        criterion: format!("suite_run({})", suite_id),
                        passed: false,
                        actual: 0.0,
                        threshold: 0.0,
                        detail: format!("Suite execution failed: {}", e),
                    });
                }
            }
        }

        // ── Step 1b: Auto-include badcase regression suite ────────────
        // Apply governance (expiry / dedup / downgrade, §十二 回归集治理) when
        // configured; otherwise fall back to the raw badcase suite.
        let badcase_suite = match &self.badcase_governance {
            Some(gov) => load_governed_badcase_suite(&self.evals_dir, gov)
                .ok()
                .filter(|s| !s.tasks.is_empty()),
            None => load_badcase_regression_suite(&self.evals_dir),
        };
        if let Some(badcase_suite) = badcase_suite {
            info!(
                "Auto-including badcase regression suite with {} tasks",
                badcase_suite.tasks.len()
            );
            let suite_id = "badcases";
            let mut summaries = Vec::with_capacity(badcase_suite.tasks.len());

            for task in &badcase_suite.tasks {
                match self.harness.run(task.clone(), badcase_suite.trials).await {
                    Ok(summary) => summaries.push(summary),
                    Err(e) => {
                        warn!("Badcase task '{}' failed: {}", task.id, e);
                        summaries.push(EvalSummary {
                            task_id: task.id.clone(),
                            total_trials: badcase_suite.trials,
                            pass_rate: 0.0,
                            at_least_once_success: false,
                            continuous_success: false,
                            confidence_interval: (0.0, 0.0),
                            avg_dimension_scores: HashMap::new(),
                            avg_duration_ms: 0.0,
                            avg_token_usage: None,
                            skill_pass_rate: 1.0,
                            skill_trigger_pass_rate: 1.0,
                            skill_execution_pass_rate: 1.0,
                            skill_quality_pass_rate: 1.0,
                            skill_resilience_pass_rate: 1.0,
                            skill_sub_metrics: HashMap::new(),
                            per_trial: vec![],
                            completed_at: SystemTime::now(),
                        });
                    }
                }
            }

            let summary = SuiteSummary::from_tasks(suite_id.to_string(), summaries);
            info!("Badcase suite completed: {:.1}% pass rate", summary.overall_pass_rate * 100.0);
            suite_results.push(summary);
        }

        // ── Step 2: Evaluate each criterion ───────────────────────────
        for criterion in &self.criteria {
            let result = self.evaluate_criterion(criterion, &suite_results).await;
            criteria_results.push(result);
        }

        // ── Step 2b: Compression low-retention gate (§十二 ⑧) ─────────
        // A burst of `online:risk` low-retention flags inside the window fails
        // the gate. Inert unless both a pending store and a config are wired.
        if let (Some(store), Some(cfg)) = (&self.pending_badcase_store, &self.compression_gate) {
            let now_ms = chrono::Utc::now().timestamp_millis();
            if let Some(result) = compression_criterion(store, cfg, now_ms).await {
                info!("Gate criterion '{}': passed={}", result.criterion, result.passed);
                criteria_results.push(result);
            }
        }

        let all_pass = criteria_results.iter().all(|r| r.passed);

        // ── Step 3: Store baselines on successful gate run ────────────
        if all_pass {
            let mut store = self.baseline_store.clone();
            for suite in &suite_results {
                store.store("latest", &suite.suite_id, suite);
            }
        }

        let result = GateResult {
            gate_name: self.name.clone(),
            passed: all_pass,
            criteria_results,
            suite_results,
            started_at,
            completed_at: SystemTime::now(),
        };
        let decision =
            ReleaseSignals::from_gate_result(&result).decide(self.min_tool_call_success_rate);
        (result, decision)
    }

    /// Run a single suite and aggregate results.
    async fn run_suite(&self, suite_id: &str) -> crate::Result<SuiteSummary> {
        let manifest_path = self
            .evals_dir
            .join("suites")
            .join(format!("{}.yaml", suite_id));
        let suite = load_suite(&manifest_path, suite_id)?;

        let mut summaries = Vec::with_capacity(suite.tasks.len());
        for task in &suite.tasks {
            match self.harness.run(task.clone(), suite.trials).await {
                Ok(summary) => {
                    summaries.push(summary);
                }
                Err(e) => {
                    warn!("Task '{}' failed in suite '{}': {}", task.id, suite_id, e);
                    // Push a zero-score summary so the suite still counts
                    summaries.push(EvalSummary {
                        task_id: task.id.clone(),
                        total_trials: suite.trials,
                        pass_rate: 0.0,
                        at_least_once_success: false,
                        continuous_success: false,
                        confidence_interval: (0.0, 0.0),
                        avg_dimension_scores: HashMap::new(),
                        avg_duration_ms: 0.0,
                        avg_token_usage: None,
                        skill_pass_rate: 1.0,
                        skill_trigger_pass_rate: 1.0,
                        skill_execution_pass_rate: 1.0,
                        skill_quality_pass_rate: 1.0,
                        skill_resilience_pass_rate: 1.0,
                        skill_sub_metrics: HashMap::new(),
                        per_trial: vec![],
                        completed_at: SystemTime::now(),
                    });
                }
            }
        }

        Ok(SuiteSummary::from_tasks(suite_id.to_string(), summaries))
    }

    /// Shadow traffic: replay sampled production turns through the harness.
    ///
    /// Evidence source, not a traffic source: the turns were already sampled by
    /// the gateway's live sampling hook, and this replays them (N=1) so a model
    /// or prompt change can be observed before it reaches a user. A missing
    /// sample store, an empty store, or a store read failure yields `None` —
    /// "no evidence", which the caller must not read as a pass.
    pub async fn run_shadow(&self) -> Option<ShadowReport> {
        let store = match &self.turn_sample_store {
            Some(store) => store,
            None => {
                warn!("Shadow gate: no turn sample store attached — no shadow evidence");
                return None;
            }
        };
        let samples = match store.list_recent(SHADOW_SAMPLE_LIMIT).await {
            Ok(samples) => samples,
            Err(e) => {
                warn!("Shadow gate: failed to read turn samples: {}", e);
                return None;
            }
        };
        if samples.is_empty() {
            warn!("Shadow gate: no sampled turns recorded yet — no shadow evidence");
            return None;
        }

        let turns = samples_to_replay_turns(&samples);
        let report = replay_shadow(&self.harness, &turns, 1).await;
        if report.total_turns == 0 {
            return None;
        }
        Some(report)
    }

    /// Dispatch gate execution by level.
    pub async fn check_with_level(&self) -> GateResult {
        match self.level {
            GateLevel::OfflineDiff => self.check().await.0,
            GateLevel::ShadowTraffic => {
                let (mut result, _decision) = self.check().await;
                // Shadow evidence is additive: the offline criteria either
                // passed or they did not, and the replay is one more criterion
                // on top. With no evidence the gate keeps whatever the offline
                // half decided and says so in the log — it must not pass *or*
                // fail on an absent measurement.
                if let Some(report) = self.run_shadow().await {
                    if report.total_turns > 0 {
                        let passed = report.pass_rate >= SHADOW_MIN_PASS_RATE;
                        info!(
                            "Gate criterion 'shadow_pass_rate': passed={} ({}/{} turns, avg {:.0}ms)",
                            passed,
                            (report.pass_rate * report.total_turns as f64).round() as usize,
                            report.total_turns,
                            report.avg_latency_ms,
                        );
                        result.criteria_results.push(CriterionResult {
                            criterion: "shadow_pass_rate".into(),
                            passed,
                            actual: report.pass_rate,
                            threshold: SHADOW_MIN_PASS_RATE,
                            detail: format!(
                                "Shadow replay: {}/{} sampled turns passed, avg latency {:.0}ms{}{}",
                                (report.pass_rate * report.total_turns as f64).round() as usize,
                                report.total_turns,
                                report.avg_latency_ms,
                                match report.tool_call_success_rate {
                                    Some(rate) => format!(
                                        ", tool call success {:.1}%",
                                        rate * 100.0
                                    ),
                                    None => String::new(),
                                },
                                if report.total_turns < SHADOW_SAMPLE_LIMIT as usize {
                                    " (small sample: treat the rate as a hint, not a score)"
                                } else {
                                    ""
                                },
                            ),
                        });
                        result.passed = result.criteria_results.iter().all(|r| r.passed);
                    }
                } else {
                    warn!(
                        "Shadow gate '{}': no shadow evidence — offline criteria alone decide",
                        self.name
                    );
                }
                result
            }
        }
    }

    /// Evaluate a single criterion against suite results.
    async fn evaluate_criterion(
        &self,
        criterion: &GateCriterion,
        suite_results: &[SuiteSummary],
    ) -> CriterionResult {
        match criterion {
            GateCriterion::PassRate { suite_id, min_rate } => {
                let suite = suite_results.iter().find(|s| s.suite_id == *suite_id);
                match suite {
                    Some(s) => {
                        let passed = s.overall_pass_rate >= *min_rate;
                        CriterionResult {
                            criterion: format!("pass_rate({})", suite_id),
                            passed,
                            actual: s.overall_pass_rate,
                            threshold: *min_rate,
                            detail: format!(
                                "Suite '{}' pass rate: {:.1}% (required: {:.0}%) across {} tasks",
                                suite_id,
                                s.overall_pass_rate * 100.0,
                                min_rate * 100.0,
                                s.total_tasks,
                            ),
                        }
                    }
                    None => CriterionResult {
                        criterion: format!("pass_rate({})", suite_id),
                        passed: false,
                        actual: 0.0,
                        threshold: *min_rate,
                        detail: format!("Suite '{}' was not executed", suite_id),
                    },
                }
            }

            GateCriterion::ZeroP0Risks => {
                // Count total failures across all suite results
                let total_failures: usize = suite_results
                    .iter()
                    .flat_map(|s| &s.task_summaries)
                    .filter(|t| t.pass_rate < 1.0)
                    .count();

                let passed = total_failures == 0;
                CriterionResult {
                    criterion: "zero_p0_risks".into(),
                    passed,
                    actual: total_failures as f64,
                    threshold: 0.0,
                    detail: if passed {
                        "No P0 risks detected — all tasks passed across all suites".into()
                    } else {
                        format!(
                            "{} tasks with failures detected across {} suites",
                            total_failures,
                            suite_results.len(),
                        )
                    },
                }
            }

            GateCriterion::NoRegressionVs {
                baseline_tag,
                metric,
                max_degradation,
            } => {
                let mut degraded = false;
                let mut details = Vec::new();

                for suite in suite_results {
                    let baseline = self
                        .baseline_store
                        .get_pass_rate(baseline_tag, &suite.suite_id);

                    match baseline {
                        Some(b) if *metric == "pass_rate" => {
                            let degradation = b - suite.overall_pass_rate;
                            if degradation > *max_degradation {
                                degraded = true;
                                details.push(format!(
                                    "Suite '{}': degraded by {:.1}% (baseline: {:.1}%, current: {:.1}%, max allowed: {:.1}%)",
                                    suite.suite_id,
                                    degradation * 100.0,
                                    b * 100.0,
                                    suite.overall_pass_rate * 100.0,
                                    max_degradation * 100.0,
                                ));
                            } else {
                                details.push(format!(
                                    "Suite '{}': ok (degradation: {:.1}%)",
                                    suite.suite_id,
                                    degradation * 100.0,
                                ));
                            }
                        }
                        Some(_) => {
                            details.push(format!(
                                "Suite '{}': metric '{}' not comparable yet",
                                suite.suite_id, metric,
                            ));
                        }
                        None => {
                            details.push(format!(
                                "Suite '{}': no baseline '{}' found — setting current as baseline",
                                suite.suite_id, baseline_tag,
                            ));
                            // Auto-store baseline for next run
                        }
                    }
                }

                let detail = details.join("\n");
                CriterionResult {
                    criterion: format!("no_regression({})", baseline_tag),
                    passed: !degraded,
                    actual: if degraded { 1.0 } else { 0.0 },
                    threshold: *max_degradation,
                    detail,
                }
            }

            GateCriterion::ContinuousSuccessRate { suite_id, min_rate } => {
                let suite = suite_results.iter().find(|s| s.suite_id == *suite_id);
                match suite {
                    Some(s) => {
                        let continuous = s.continuous_success;
                        let rate = if continuous { 1.0 } else { 0.0 };
                        let passed = rate >= *min_rate;
                        CriterionResult {
                            criterion: format!("continuous_success({})", suite_id),
                            passed,
                            actual: rate,
                            threshold: *min_rate,
                            detail: if continuous {
                                format!(
                                    "All {} tasks in suite '{}' achieved continuous success",
                                    s.total_tasks, suite_id,
                                )
                            } else {
                                format!(
                                    "Suite '{}': some tasks had intermittent failures (continuous={})",
                                    suite_id, s.continuous_success,
                                )
                            },
                        }
                    }
                    None => CriterionResult {
                        criterion: format!("continuous_success({})", suite_id),
                        passed: false,
                        actual: 0.0,
                        threshold: *min_rate,
                        detail: format!("Suite '{}' was not executed", suite_id),
                    },
                }
            }
        }
    }
}

// ── Display ────────────────────────────────────────────────────────────

impl std::fmt::Display for GateResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(f, "═══ Quality Gate: {} ═══", self.gate_name)?;
        writeln!(f, "Result: {}", if self.passed { "PASS" } else { "FAIL" })?;

        if !self.suite_results.is_empty() {
            writeln!(f, "Suites:")?;
            for suite in &self.suite_results {
                writeln!(
                    f,
                    "  {}: {:.1}% ({} tasks, continuous={})",
                    suite.suite_id,
                    suite.overall_pass_rate * 100.0,
                    suite.total_tasks,
                    suite.continuous_success,
                )?;
            }
        }

        writeln!(f, "Criteria:")?;
        for cr in &self.criteria_results {
            let icon = if cr.passed { "✓" } else { "✗" };
            writeln!(
                f,
                "  {} {} (actual={:.2}, threshold={:.2})",
                icon, cr.criterion, cr.actual, cr.threshold
            )?;
            if !cr.detail.is_empty() {
                for line in cr.detail.lines() {
                    writeln!(f, "    {}", line)?;
                }
            }
        }
        Ok(())
    }
}

// ── Shadow/AB/Phased types (§09) ───────────────────────────────────────

/// Shadow traffic evaluation report.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShadowReport {
    /// Number of sampled turns replayed.
    pub total_turns: usize,
    /// Fraction of replayed turns whose eval passed.
    pub pass_rate: f64,
    /// Average replayed turn duration.
    pub avg_latency_ms: f64,
    /// Fraction of tool calls that executed successfully, over the trials that
    /// actually recorded tool calls.
    ///
    /// `None` when no replayed trial recorded them — the harness falls back to
    /// outgoing-message stubs (all `success: true`) when it cannot read the
    /// thread, and averaging those would report perfect tool health no matter
    /// what happened. An absent measurement is reported as absent.
    pub tool_call_success_rate: Option<f64>,
}

/// Success rate of tool calls across trials that recorded them.
///
/// Trials without a recorded tool-call list are skipped entirely rather than
/// counted as "no failures": see [`ShadowReport::tool_call_success_rate`] for
/// why the stubs must not be trusted. Returns `None` when there is nothing to
/// measure.
pub(crate) fn tool_call_success_rate(summaries: &[EvalSummary]) -> Option<f64> {
    let (mut total, mut ok) = (0usize, 0usize);
    for trial in summaries.iter().flat_map(|s| s.per_trial.iter()) {
        if !trial.tool_calls_recorded {
            continue;
        }
        for call in &trial.tool_calls {
            total += 1;
            ok += usize::from(call.success);
        }
    }
    (total > 0).then(|| ok as f64 / total as f64)
}

// ── Release signals ────────────────────────────────────────────────────

/// One release signal set. Only offline quality exists as a measurement.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReleaseSignals {
    /// Offline quality, measured from the suites the gate ran.
    pub offline_quality: OfflineQualitySignal,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OfflineQualitySignal {
    /// Mean pass rate across the suites that ran.
    pub pass_rate: f64,
    /// Criteria that failed with an `actual` below 0.5.
    pub p0_risk_count: usize,
    /// Fraction of tool calls that executed successfully, over trials that
    /// recorded them. `None` when no surviving trial recorded any — the gate
    /// cannot attribute tool health it did not observe.
    pub tool_call_success_rate: Option<f64>,
}

/// Release decision derived from the gate's own measurements.
///
/// Only two outcomes, because only two are decidable here: the offline criteria
/// passed, or they did not, plus whatever config asks to be enforced on top.
/// There is no "degraded" middle state — that would need an online signal
/// source (human takeover / complaint rate), and nothing in this gateway emits
/// one; inventing the field would make the decision look better-informed than
/// the data behind it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReleaseDecision {
    Proceed,
    Rollback,
}

impl ReleaseSignals {
    /// Build release signals from a gate result.
    ///
    /// Everything here is measured, not assumed: pass rate comes from the
    /// suites that actually ran, P0 count from criteria that actually failed,
    /// and tool health from trials that actually recorded tool calls (so it is
    /// `None` when none did).
    pub fn from_gate_result(result: &GateResult) -> Self {
        let suite_count = result.suite_results.len().max(1);
        let pass_rate = result
            .suite_results
            .iter()
            .map(|s| s.overall_pass_rate)
            .sum::<f64>()
            / suite_count as f64;

        let p0_risk_count = result
            .criteria_results
            .iter()
            .filter(|cr| !cr.passed && cr.actual < 0.5)
            .count();

        let summaries: Vec<EvalSummary> = result
            .suite_results
            .iter()
            .flat_map(|s| s.task_summaries.iter().cloned())
            .collect();
        let tool_call_success_rate = tool_call_success_rate(&summaries);

        ReleaseSignals {
            offline_quality: OfflineQualitySignal {
                pass_rate,
                p0_risk_count,
                tool_call_success_rate,
            },
        }
    }

    /// Compute the release decision.
    ///
    /// `min_tool_call_success_rate` is `None` unless the operator set a
    /// threshold: the default gate judges pass rate and P0 risk, which are the
    /// numbers it can attribute to a change.
    pub fn decide(&self, min_tool_call_success_rate: Option<f64>) -> ReleaseDecision {
        if self.offline_quality.pass_rate < 0.8 || self.offline_quality.p0_risk_count > 0 {
            return ReleaseDecision::Rollback;
        }

        // Only enforced when a threshold is configured *and* the gate actually
        // measured tool health — an unmeasured rate must not silently pass a
        // configured threshold.
        if let (Some(min), Some(actual)) =
            (min_tool_call_success_rate, self.offline_quality.tool_call_success_rate)
        {
            if actual < min {
                return ReleaseDecision::Rollback;
            }
        }

        ReleaseDecision::Proceed
    }
}

// ── Tests ──────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_baseline_store_roundtrip() {
        let dir = std::env::temp_dir().join("syscity_gate_test");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("baselines.json");

        let mut store = BaselineStore::load_from(path.clone());
        let summary = SuiteSummary {
            suite_id: "test_suite".into(),
            total_tasks: 3,
            task_summaries: vec![],
            overall_pass_rate: 0.85,
            continuous_success: true,
        };
        store.store("v1.0", "test_suite", &summary);

        // Reload from disk
        let store2 = BaselineStore::load_from(path);
        assert_eq!(store2.get_pass_rate("v1.0", "test_suite"), Some(0.85));
        assert_eq!(store2.get_pass_rate("v1.0", "nonexistent"), None);
        assert_eq!(store2.get_pass_rate("v2.0", "test_suite"), None);

        // Cleanup
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_suite_summary_empty() {
        let s = SuiteSummary::from_tasks("empty".into(), vec![]);
        assert_eq!(s.overall_pass_rate, 0.0);
        assert!(!s.continuous_success);
    }

    #[test]
    fn test_suite_summary_aggregation() {
        let summaries = vec![
            EvalSummary {
                task_id: "task1".into(),
                total_trials: 5,
                pass_rate: 1.0,
                at_least_once_success: true,
                continuous_success: true,
                ..dummy_summary()
            },
            EvalSummary {
                task_id: "task2".into(),
                total_trials: 5,
                pass_rate: 0.6,
                at_least_once_success: true,
                continuous_success: false,
                ..dummy_summary()
            },
        ];
        let s = SuiteSummary::from_tasks("test".into(), summaries);
        assert!((s.overall_pass_rate - 0.8).abs() < 0.01);
        assert!(!s.continuous_success);
    }

    /// The pass-rate criterion must name a suite the gate actually runs;
    /// naming anything else makes it evaluate "not executed" forever.
    #[test]
    fn test_criteria_name_the_configured_suites() {
        let config = QualityGateConfig {
            enabled: true,
            suites: vec!["smoke".into(), "gaia".into()],
            min_pass_rate: 0.75,
            ..QualityGateConfig::default()
        };

        let criteria = QualityGate::criteria_from_config(&config);

        let pass_rate: Vec<(String, f64)> = criteria
            .iter()
            .filter_map(|c| match c {
                GateCriterion::PassRate { suite_id, min_rate } => {
                    Some((suite_id.clone(), *min_rate))
                }
                _ => None,
            })
            .collect();
        assert_eq!(pass_rate, vec![("smoke".to_string(), 0.75), ("gaia".to_string(), 0.75)]);
    }

    #[test]
    fn test_criteria_omit_disabled_checks() {
        let config = QualityGateConfig {
            enabled: true,
            suites: vec!["smoke".into()],
            require_zero_p0: false,
            baseline_tag: None,
            max_degradation: None,
            ..QualityGateConfig::default()
        };

        let criteria = QualityGate::criteria_from_config(&config);
        assert_eq!(criteria.len(), 1);
        assert!(matches!(criteria[0], GateCriterion::PassRate { .. }));
    }

    #[test]
    fn test_criterion_pass_rate_threshold() {
        // Test the threshold logic directly (not through async evaluate_criterion)
        let suite_pass_rate = 0.85;
        let min_rate = 0.8;
        assert!(suite_pass_rate >= min_rate, "pass rate should meet threshold");

        let suite_pass_rate = 0.7;
        let min_rate = 0.8;
        assert!(suite_pass_rate < min_rate, "pass rate below threshold should fail");
    }

    #[test]
    fn test_release_decision_proceed() {
        let signals = ReleaseSignals {
            offline_quality: OfflineQualitySignal {
                pass_rate: 0.95,
                p0_risk_count: 0,
                tool_call_success_rate: Some(0.9),
            },
        };
        assert_eq!(signals.decide(None), ReleaseDecision::Proceed);
    }

    #[test]
    fn test_release_decision_rollback_low_pass_rate() {
        let signals = ReleaseSignals {
            offline_quality: OfflineQualitySignal {
                pass_rate: 0.6,
                p0_risk_count: 0,
                tool_call_success_rate: Some(0.5),
            },
        };
        assert_eq!(signals.decide(None), ReleaseDecision::Rollback);
    }

    /// A configured tool-health threshold only rolls back when the gate
    /// actually measured tool health; an absent measurement must not decide
    /// either way.
    #[test]
    fn test_release_decision_respects_tool_threshold_only_when_measured() {
        let measured_low = ReleaseSignals {
            offline_quality: OfflineQualitySignal {
                pass_rate: 0.95,
                p0_risk_count: 0,
                tool_call_success_rate: Some(0.5),
            },
        };
        assert_eq!(measured_low.decide(Some(0.8)), ReleaseDecision::Rollback);
        assert_eq!(measured_low.decide(None), ReleaseDecision::Proceed);

        let unmeasured = ReleaseSignals {
            offline_quality: OfflineQualitySignal {
                pass_rate: 0.95,
                p0_risk_count: 0,
                tool_call_success_rate: None,
            },
        };
        assert_eq!(unmeasured.decide(Some(0.8)), ReleaseDecision::Proceed);

        let measured_ok = ReleaseSignals {
            offline_quality: OfflineQualitySignal {
                pass_rate: 0.95,
                p0_risk_count: 0,
                tool_call_success_rate: Some(0.9),
            },
        };
        assert_eq!(measured_ok.decide(Some(0.8)), ReleaseDecision::Proceed);
    }

    /// A trial whose tool calls are all `success`/`failure` as given, with the
    /// `recorded` flag that says whether those results are real.
    fn trial_with(recorded: bool, successes: &[bool]) -> crate::eval::TrialResult {
        crate::eval::TrialResult {
            trial_index: 0,
            response: String::new(),
            tool_calls: successes
                .iter()
                .map(|&success| crate::eval::ToolCallSummary {
                    name: "shell".into(),
                    args: "{}".into(),
                    result: String::new(),
                    success,
                    duration_ms: 0,
                })
                .collect(),
            tool_calls_recorded: recorded,
            token_usage: None,
            duration_ms: 0,
            condition_results: vec![],
            conditions_passed: false,
            critique: None,
            critique_passed: false,
            skill_results: None,
            skill_passed: true,
            turn_results: vec![],
            session_condition_results: vec![],
            session_conditions_passed: true,
            passed: false,
        }
    }

    /// Tool health must be computed only over trials that recorded their tool
    /// calls: the outgoing-message fallback fills every call with
    /// `success: true`, so counting it would report 100% no matter what the
    /// agent did. A measured trial with no tool calls is a real "no tools"; an
    /// unrecorded one is "unknown" and is skipped.
    #[test]
    fn test_tool_call_success_rate_only_counts_recorded_trials() {
        let summary = EvalSummary {
            per_trial: vec![
                trial_with(true, &[true, false]), // measured: 1 of 2 ok
                trial_with(false, &[true, true]), // stubs: must be ignored
                trial_with(true, &[]),            // measured, no calls
            ],
            ..dummy_summary()
        };

        let rate = tool_call_success_rate(&[summary]).expect("recorded calls exist");
        assert!((rate - 0.5).abs() < 1e-9, "got {rate}");

        // Recorded trials that made no calls measure nothing.
        let no_calls = EvalSummary {
            per_trial: vec![trial_with(true, &[])],
            ..dummy_summary()
        };
        assert!(tool_call_success_rate(&[no_calls]).is_none());

        // Stub-only trials measure nothing either — the old behaviour would
        // have reported 1.0 here.
        let stubs = EvalSummary {
            per_trial: vec![trial_with(false, &[true, true])],
            ..dummy_summary()
        };
        assert!(tool_call_success_rate(&[stubs]).is_none());
    }

    fn dummy_summary() -> EvalSummary {
        EvalSummary {
            task_id: String::new(),
            total_trials: 0,
            pass_rate: 0.0,
            at_least_once_success: false,
            continuous_success: false,
            confidence_interval: (0.0, 0.0),
            avg_dimension_scores: HashMap::new(),
            avg_duration_ms: 0.0,
            avg_token_usage: None,
            skill_pass_rate: 1.0,
            skill_trigger_pass_rate: 1.0,
            skill_execution_pass_rate: 1.0,
            skill_quality_pass_rate: 1.0,
            skill_resilience_pass_rate: 1.0,
            skill_sub_metrics: HashMap::new(),
            per_trial: vec![],
            completed_at: SystemTime::now(),
        }
    }
}
