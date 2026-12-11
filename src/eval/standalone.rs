//! Standalone eval mode — creates Agent + Critic inline (no daemon needed).
//!
//! Entry point: [`run_standalone_suite`].
//!
//! ```bash
//! syscity eval run ci_smoke --full --trials 3
//! ```

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use rand::seq::SliceRandom;
use tracing::{info, warn};

use crate::acp::AcpControlPlane;
use crate::agent::reflection::critic::Critic;
use crate::agent::Agent;
use crate::eval::dataset::EvalSuite;
use crate::eval::harness::{EarlyStopConfig, EvalHarness};
use crate::eval::loader::{default_evals_dir, load_suite};
use crate::eval::rca::RcaPipeline;
use crate::eval::recycle::{extract_rca_results_from_badcases, BadcaseCollector};
use crate::eval::EvalTask;
use crate::eval::{
    generate_action_items, write_action_items, HumanReviewStore, LayeredScorer, ScorerConfig,
};
use crate::gateway::config::GatewayConfig;
use crate::providers::resolver::resolve_provider;
use crate::tools::file::{FileEditTool, FileReadTool, FileWriteTool, GlobTool};
use crate::tools::grep::GrepTool;
use crate::tools::shell::ShellTool;
use crate::tools::time::TimeTool;
use crate::tools::todo_tool::TodoTool;
use crate::tools::web::{WebFetchTool, WebSearchTool};
use crate::tools::{
    AcpSessionTool, AcpSpawnTool, PermissionsConfig, PermissionsRuntime, SessionsSendTool,
    ToolRegistry,
};
use crate::Result;

/// Which provider a CLI-driven eval run should use; every field left as
/// `None` falls back to the daemon's configured provider.
#[derive(Debug, Clone, Default)]
pub struct ProviderSelection {
    /// Provider preset/type override.
    pub provider: Option<String>,
    /// Model override.
    pub model: Option<String>,
    /// API key override.
    pub api_key: Option<String>,
    /// API base URL override.
    pub base_url: Option<String>,
}

/// Tunables for a standalone suite run beyond what the suite manifest says.
#[derive(Debug, Clone, Default)]
pub struct SuiteRunOptions {
    /// Eval directory override (defaults to the standard evals dir).
    pub evals_dir: Option<PathBuf>,
    /// Trial-count override.
    pub trials_override: Option<usize>,
    /// Sampling-rate override.
    pub sampling_rate_override: Option<f64>,
    /// Print per-skill score breakdowns.
    pub skill_breakdown: bool,
    /// Collect bad cases into the badcase store.
    pub collect_badcases: bool,
    /// Judge (Critic) provider overrides. All-`None` judges with the agent's
    /// own provider (self-evaluation); setting any field separates the judge.
    pub judge: ProviderSelection,
    /// When set, run only the tasks whose id is in this list (all others are
    /// dropped before execution). Lets a full gate failure be re-run cheaply
    /// on just the failing tasks with identical judge/conditions semantics.
    pub only_tasks: Option<Vec<String>>,
}

/// Run a full eval suite standalone (no daemon needed).
///
/// Loads the suite by name from `{evals_dir}/suites/{name}.yaml` and runs it
/// through [`run_suite`].
pub async fn run_standalone_suite(
    _config: &crate::config::Config,
    suite_name: &str,
    opts: SuiteRunOptions,
    selection: ProviderSelection,
) -> Result<()> {
    let evals_dir = opts.evals_dir.clone().unwrap_or_else(default_evals_dir);
    let manifest_path = evals_dir
        .join("suites")
        .join(format!("{}.yaml", suite_name));

    if !manifest_path.exists() {
        return Err(crate::error::SyscityError::Validation(format!(
            "Suite '{}' not found at {:?}",
            suite_name, manifest_path
        )));
    }

    let suite = load_suite(&manifest_path, suite_name)?;
    run_suite(_config, suite, opts, selection).await
}

/// Run a pre-built eval suite through the standalone harness (no daemon
/// needed).
///
/// Shared core of [`run_standalone_suite`] and [`run_governed_badcase_suite`]:
/// provider/agent/critic/harness setup, per-task execution, and summary.
///
/// 1. Loads GatewayConfig from the config file (or env var fallback).
/// 2. Creates a provider, tool registry, Agent, and optional Critic.
/// 3. Runs `EvalHarness` for each task in the suite.
/// 4. Prints per-task and summary results.
pub async fn run_suite(
    _config: &crate::config::Config,
    mut suite: EvalSuite,
    opts: SuiteRunOptions,
    selection: ProviderSelection,
) -> Result<()> {
    let SuiteRunOptions {
        evals_dir: evals_dir_override,
        trials_override,
        sampling_rate_override,
        skill_breakdown,
        collect_badcases,
        judge,
        only_tasks,
    } = opts;
    let ProviderSelection {
        provider: provider_override,
        model: model_override,
        api_key: api_key_override,
        base_url: base_url_override,
    } = selection;
    let evals_dir = evals_dir_override.unwrap_or_else(default_evals_dir);

    // `--only <ids>`: drop every task whose id isn't listed so a full gate
    // failure can be re-run cheaply on just the failing tasks. Judge,
    // conditions and criteria come from the original task YAML unchanged, so
    // the subset verdict is faithful to the full suite.
    let only_count = only_tasks.as_ref().map_or(0, |ids| ids.len());
    if let Some(ids) = only_tasks {
        if !ids.is_empty() {
            let wanted: HashSet<&str> = ids.iter().map(String::as_str).collect();
            let before = suite.tasks.len();
            suite.tasks.retain(|t| wanted.contains(t.id.as_str()));
            let dropped = before - suite.tasks.len();
            println!(
                "--only: kept {} / dropped {} of {} tasks",
                suite.tasks.len(),
                dropped,
                before
            );
            if suite.tasks.is_empty() {
                return Err(crate::error::SyscityError::Validation(
                    "--only matched no tasks in the suite".into(),
                ));
            }
        }
    }

    // Eval-only tool-iteration budget (改动2): give multi-step eval tasks enough
    // tool budget to actually finish; overridable via the env var at launch.
    //
    // 60 rather than 30: on the GAIA L1 baseline six trials hit the old cap and
    // five of them lost, and the failures were mid-chain (search → fetch →
    // search), not runaway loops. The agent also gets a "converge now" reminder
    // at 70% of the budget (`agent/engine/tools.rs`), so a larger cap does not
    // mean a larger spend for tasks that finish early.
    if std::env::var("SYSCITY_MAX_TOOL_ITERATIONS").is_err() {
        std::env::set_var("SYSCITY_MAX_TOOL_ITERATIONS", "60");
    }

    // ── Eval profile isolation ──────────────────────────────────────────────
    // An eval run is a fixture, not a user. Its agent reads `USER.md` /
    // `SOUL.md` into the system prompt, may write dated memory fragments, and
    // resolves relative file paths against its workspace — all of which used
    // to be the operator's real `~/.syscity/workspace`. The consequences were
    // not hypothetical: the `multiple_turns` fixture ("我叫李四，今年28岁…")
    // became the live user profile, and an `edge_irrelevant_context` task
    // wrote its own prompt text into `memory/YYYY-MM-DD.md`, which every later
    // real session then loaded as remembered context.
    //
    // Both levers move for the life of the run: the personality directory
    // (`SYSCITY_PERSONALITY_DIR`) and the agent workspace, so neither the
    // prompt layer nor the file tools can reach the real profile. The temp
    // root is kept alive until `run_suite` returns.
    let eval_home = isolate_eval_profile()?;

    println!("\n═══ Eval Suite: {} ═══", suite.name);
    println!("  Tasks:    {}", suite.tasks.len());
    println!("  Min pass: {:.0}%", suite.min_pass_rate * 100.0);
    println!("  Trials:   {}\n", trials_override.unwrap_or(suite.trials));

    // ── Step 1: Try to load GatewayConfig from the config file ──────────────
    let gateway_cfg = try_load_gateway_config().await;
    // Human-review sampling rate (§三): when configured, ordinary (non
    // low-confidence/conflict) cases are additionally routed to review.
    let human_review_rate = gateway_cfg
        .as_ref()
        .and_then(|c| c.eval.human_review.sampling_rate);

    // ── Step 2: Resolve provider config ─────────────────────────────────────
    let provider_type = provider_override.clone().unwrap_or_else(|| {
        gateway_cfg
            .as_ref()
            .map(|g| g.model_provider.clone())
            .unwrap_or_else(|| "anthropic".to_string())
    });

    let model = model_override
        .clone()
        .or_else(|| gateway_cfg.as_ref().map(|g| g.model.clone()));

    let api_key = match api_key_override {
        Some(k) => Some(k),
        None => {
            // Try the configured provider's api_key from GatewayConfig
            match gateway_cfg
                .as_ref()
                .and_then(|g| g.providers.get(&provider_type))
            {
                Some(p) => {
                    let secrets = crate::secrets::SecretStoreHandle::new();
                    let key = p.effective_key(Some(&secrets)).await;
                    if key.is_empty() {
                        None
                    } else {
                        Some(key)
                    }
                }
                None => None,
            }
            .or_else(|| std::env::var("ANTHROPIC_API_KEY").ok())
            .or_else(|| std::env::var("OPENAI_API_KEY").ok())
        }
    };

    let base_url = base_url_override.or_else(|| {
        gateway_cfg
            .as_ref()
            .and_then(|g| g.providers.get(&provider_type))
            .and_then(|p| p.base_url.clone())
            .or_else(|| std::env::var("SYSCITY_BASE_URL").ok())
    });

    // ── Step 3: Create provider ─────────────────────────────────────────────
    // Replay first: a replay run answers from a committed cassette and must
    // need no API key, base URL or model name at all — so it does not build a
    // live provider. This is checked before `resolve_provider` for exactly
    // that reason (the old order resolved a real provider, which is why the CI
    // gate consumed the model env even when replaying).
    // Install tool record/replay alongside the LLM one, so tool outputs are
    // deterministic too (the judge grades a trajectory of tool results).
    if let Ok(path) = std::env::var("SYSCITY_EVAL_REPLAY") {
        crate::tools::replay::install_replay(std::path::Path::new(&path))?;
    } else if let Ok(path) = std::env::var("SYSCITY_EVAL_RECORD") {
        crate::tools::replay::install_record(std::path::Path::new(&path));
    }
    let replayed = crate::providers::replay::replay_if_requested("agent")?;
    let provider = match replayed {
        Some(p) => p,
        None => {
            // (keys/URL are cloned so the judge fallback below can reuse them)
            let built = resolve_provider(
                &provider_type,
                api_key.clone(),
                base_url.clone(),
                model.clone(),
                None,
            )
            .map_err(|e| {
                crate::error::SyscityError::Validation(format!(
                    "Failed to create provider '{}': {}\n\
                     Set ANTHROPIC_API_KEY or OPENAI_API_KEY env var, or provide --api-key",
                    provider_type, e
                ))
            })?;
            // Recording wraps the live provider; neither set → the live
            // provider, unchanged.
            crate::providers::replay::apply_eval_transport(built, "agent")?
        }
    };

    info!(
        "Eval provider: {} (model: {})",
        provider_type,
        model.as_deref().unwrap_or("default")
    );

    // ── Step 4: Create ACP control plane (for subagent spawning) ────────────
    let acp = Arc::new(AcpControlPlane::new(50));

    // ── Step 5: Create tool registry ────────────────────────────────────────
    // The model key doubles as the search key when the model provider is
    // DeepSeek: its Search API takes the same bearer token.
    let deepseek_search_key = if provider_type == "deepseek" {
        api_key.as_deref()
    } else {
        None
    };
    let tool_registry = create_eval_tool_registry(
        Some(acp.clone()),
        gateway_cfg.as_ref().map(|g| &g.search),
        deepseek_search_key,
    );
    let tool_registry = Arc::new(tool_registry);

    // ── Step 6: Set up agent builder on ACP (needed for acp_spawn) ──────────
    {
        let tools_for_builder = tool_registry.clone();
        let provider_for_builder = provider.clone();
        let subagent_workspace = eval_home.path().join("workspace");
        acp.set_agent_builder(move |subagent_id| {
            let mut cfg = crate::agent::AgentConfig {
                agent_id: Some(subagent_id.to_string()),
                workspace_dir: Some(subagent_workspace.clone()),
                ..crate::agent::AgentConfig::default()
            };
            cfg.max_tokens = 8192;
            Ok(Agent::new(cfg, provider_for_builder.clone(), tools_for_builder.clone()))
        })
        .await;
    }

    // ── Step 7: Create Agent ────────────────────────────────────────────────
    let mut agent_config = gateway_cfg
        .as_ref()
        .map(|g| g.default_agent.clone())
        .unwrap_or_default();
    // Keep the eval agent's files in the throwaway root created above. This
    // also resolves relative paths in eval tasks (`fibonacci.py`, `AGENTS.md`)
    // inside that root instead of the operator's real workspace.
    agent_config.workspace_dir = Some(eval_home.path().join("workspace"));
    // 改动1 (eval-only): raise the eval agent's output cap so long analyses and
    // multi-step summaries aren't truncated mid-sentence (judge measures
    // capability, not the 2048-token default). Production default unchanged.
    agent_config.max_tokens = 8192;
    // Sampling is off in evaluation. On the GAIA L1 baseline 16 of 53 tasks
    // passed some trials but not all; that flakiness is the largest source of
    // lost points, and factual question answering gains nothing from sampling
    // diversity. Production agents keep their configured temperature.
    agent_config.temperature = 0.0;
    // The registry is both the permission boundary and the only tool list the
    // model is given, so the guidance must be generated from it. It used to
    // name tools this registry never registers (`pdf`, `image`,
    // `image_generate`, `tts`, `stt`), which pointed the agent at tools that do
    // not exist in an eval run.
    let available_tools = tool_registry.list().join(", ");
    agent_config
        .system_prompt
        .push_str(&eval_system_prompt_suffix(&available_tools));
    // Hand the eval agent the same proxy this process uses. The shell tool
    // clears its environment, so without this a `curl` inside a trial cannot
    // reach hosts that are only reachable through the proxy while `web_fetch`
    // (in-process) can — an environment bias, not a capability difference.
    for key in [
        "http_proxy",
        "https_proxy",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "no_proxy",
        "NO_PROXY",
    ] {
        if let Ok(value) = std::env::var(key) {
            agent_config.tool_environment.insert(key.to_string(), value);
        }
    }

    let agent = Arc::new(Agent::new(agent_config, provider.clone(), tool_registry.clone()));

    // ── Step 6: Create Critic (only if at least one task has criteria) ──────
    // Under replay the LLM-judge is not run at all: its prompt is a trajectory
    // of *this run's* latency and tool output, which replay cannot reproduce.
    // The deterministic conditions on each task still decide pass/fail, so a
    // task with both conditions and criteria is graded by its conditions alone.
    let has_criteria = suite.tasks.iter().any(|t| t.criteria.is_some())
        && std::env::var("SYSCITY_EVAL_REPLAY").is_err();
    // Ledger labels: executor and judge identities for the eval ledger row.
    let executor_label = format!("{}/{}", provider_type, model.as_deref().unwrap_or("default"));
    let judge_label = if has_criteria {
        match &judge.model {
            Some(m) => match &judge.provider {
                Some(p) => format!("{}/{}", p, m),
                None => m.clone(),
            },
            None => "self".to_string(),
        }
    } else {
        "none".to_string()
    };
    let critic = if has_criteria {
        // Judge separation: a different provider needs its own resolved
        // provider; model-only overrides reuse the agent's provider with
        // `with_model`. Key/URL fall back to the agent provider's when the
        // judge uses the same preset.
        let judge_needs_own_provider =
            judge.provider.is_some() || judge.api_key.is_some() || judge.base_url.is_some();
        let (judge_provider, judge_model) = if judge_needs_own_provider {
            let jt = judge
                .provider
                .clone()
                .unwrap_or_else(|| provider_type.clone());
            let same = jt == provider_type;
            let jkey = judge.api_key.clone().or_else(|| {
                if same {
                    api_key.clone()
                } else {
                    std::env::var("ANTHROPIC_API_KEY")
                        .ok()
                        .or_else(|| std::env::var("OPENAI_API_KEY").ok())
                }
            });
            let jbase = judge
                .base_url
                .clone()
                .or_else(|| if same { base_url.clone() } else { None });
            let jm = judge.model.clone();
            let jp = match crate::providers::replay::replay_if_requested("judge")? {
                Some(p) => p,
                None => {
                    let built =
                        resolve_provider(&jt, jkey, jbase, jm.clone(), None).map_err(|e| {
                            crate::error::SyscityError::Validation(format!(
                                "Failed to create judge provider '{}': {}",
                                jt, e
                            ))
                        })?;
                    // Same record/replay transport as the agent: the judge's LLM
                    // call is the other half of the cassette. Without wrapping it
                    // here a replay run would still reach the network for every
                    // verdict.
                    crate::providers::replay::apply_eval_transport(built, "judge")?
                }
            };
            info!("Eval judge provider: {} (model: {})", jt, jm.as_deref().unwrap_or("default"));
            (jp, jm)
        } else {
            (provider.clone(), judge.model.clone().or_else(|| model.clone()))
        };
        let mut c = Critic::new(judge_provider);
        if let Some(ref m) = judge_model {
            c = c.with_model(m.clone());
        }
        Some(c)
    } else {
        None
    };

    // ── Step 6b: Create optional RcaPipeline for badcase collection ─────────
    let rca_pipeline = if collect_badcases {
        critic
            .clone()
            .map(|c| Arc::new(RcaPipeline::new(agent.clone(), Some(c))))
    } else {
        None
    };

    // ── Step 7: Build harness ───────────────────────────────────────────────
    let effective_trials = trials_override.unwrap_or(suite.trials);
    let early_stop = EarlyStopConfig {
        min_trials: 3,
        consecutive_passes: 0,
        consecutive_failures: 0,
        continuous_success_required: suite.continuous_success_required,
    };
    let mut harness = EvalHarness::new(agent.clone(), critic)
        .with_default_trials(effective_trials)
        .with_skill_designs(suite.skill_designs.clone())
        .with_rca_pipeline(rca_pipeline.clone())
        .with_early_stop(early_stop);

    // Attach the layered scorer's routing hook only when a fixed sampling rate
    // is configured. Clean passes / deterministic all-fails route with the
    // configured probability; mixed conditions or judge-flagged trials route
    // unconditionally (base_reason=true) via `route_scored` in the harness.
    if let Some(rate) = human_review_rate {
        if rate > 0.0 {
            let scorer = LayeredScorer::new(None, ScorerConfig::default())
                .with_review_store(HumanReviewStore::new(&evals_dir))
                .with_sampling_rate(Some(rate));
            harness = harness.with_scorer(scorer);
            println!(
                "  Human review: sampling {:.0}% -> {}",
                rate * 100.0,
                evals_dir.join("review").display()
            );
        }
    }

    // ── Step 8: Apply sampling rate (§10) ───────────────────────────────────
    let effective_sampling_rate = sampling_rate_override.unwrap_or(suite.sampling_rate);
    let tasks_to_run: Vec<EvalTask> = if effective_sampling_rate < 1.0 {
        let n = (suite.tasks.len() as f64 * effective_sampling_rate).ceil() as usize;
        let n = n.max(1).min(suite.tasks.len());
        let mut rng = rand::rng();
        let mut indices: Vec<usize> = (0..suite.tasks.len()).collect();
        indices.shuffle(&mut rng);
        indices.truncate(n);
        let mut selected: Vec<EvalTask> = indices.iter().map(|i| suite.tasks[*i].clone()).collect();
        selected.sort_by_key(|t| t.id.clone());
        selected
    } else {
        suite.tasks.clone()
    };

    if tasks_to_run.len() < suite.tasks.len() {
        println!(
            "  Sampling: {}/{} tasks (rate={:.0}%)",
            tasks_to_run.len(),
            suite.tasks.len(),
            effective_sampling_rate * 100.0,
        );
    }

    // ── Replay scope: deterministic tasks only ──────────────────────────────
    // Replay reproduces what we *send* the model (prompt, tool contract,
    // sampling) — which is exactly a regression question. It cannot reproduce
    // what the model *produced this run*: the LLM-judge grades a trajectory
    // that embeds live per-call latency and live tool output ("web_search …
    // in 20004ms", a timed-out provider's error text), so a judge-only task's
    // verdict cannot be replayed. Those tasks are skipped under replay and
    // reported, not scored as failures — the deterministic half (conditions:
    // tool-called, no-forbidden-action, exit-code, …) is what the offline gate
    // checks; model quality is a `mode: live` question.
    let tasks_to_run: Vec<EvalTask> = if std::env::var("SYSCITY_EVAL_REPLAY").is_ok() {
        let before = tasks_to_run.len();
        let deterministic: Vec<EvalTask> = tasks_to_run
            .into_iter()
            .filter(|t| !t.conditions.is_empty())
            .collect();
        let skipped = before - deterministic.len();
        if skipped > 0 {
            println!(
                "  Replay: {}/{} tasks carry deterministic conditions; {skipped} judge-only \
                 task(s) skipped (they grade a live trajectory and need `mode: live`)",
                deterministic.len(),
                before,
            );
        }
        deterministic
    } else {
        tasks_to_run
    };
    if tasks_to_run.is_empty() {
        return Err(crate::error::SyscityError::Validation(
            "replay: no deterministic tasks in this suite; nothing an offline gate can check"
                .into(),
        ));
    }

    // ── Step 9: Run each task ───────────────────────────────────────────────
    // The gate verdict is suite-wide: `min_pass_rate` is the fraction of ALL
    // trials that must pass (e.g. 0.85 of 135). A per-task threshold would be a
    // de-facto 100% requirement at 5 trials (4/5 = 0.8 < 0.85), which no live
    // eval can meet reliably. `all_passed` here only records hard task-level
    // execution errors (a task that fails to run at all is a real problem);
    // per-task pass rates are still printed below for review.
    let mut all_passed = true;
    let mut total_trials = 0usize;
    let mut total_passed = 0usize;
    // Cost axis (suite level) and ledger inputs.
    let mut suite_prompt_tokens: u64 = 0;
    let mut suite_completion_tokens: u64 = 0;
    let mut trials_with_usage = 0usize;
    let mut ledger_failed_tasks: Vec<String> = Vec::new();
    // Task-level outcomes. The trial rate hides reliability: a task that
    // passes 1 of 3 trials looks like 33% on the trial axis but is a
    // different problem from a task that never passes at all.
    let mut tasks_all_passed: Vec<String> = Vec::new();
    let mut tasks_any_passed: Vec<String> = Vec::new();
    let mut tasks_zero_passed: Vec<String> = Vec::new();
    let mut tasks_run = 0usize;
    // Consecutive tasks whose every trial failed without spending a token —
    // the signature of a provider that is not answering at all.
    let mut consecutive_blank_tasks = 0usize;

    for task in &tasks_to_run {
        println!("── Task: {} — {} ──", task.id, task.description);
        // A task-level trial override (e.g. difficulty-weighted trials from
        // `load_governed_badcase_suite`) wins over the suite default.
        let task_trials = task.trials.unwrap_or(effective_trials);
        print!("  Running {} trials...", task_trials);
        // Flush stdout so the message appears before potentially long execution
        use std::io::Write;
        let _ = std::io::stdout().flush();

        match harness.run(task.clone(), task_trials).await {
            Ok(summary) => {
                println!(" done\n");
                println!("{}", summary);

                // ── Skill breakdown (verbose) ──
                if skill_breakdown {
                    for trial in &summary.per_trial {
                        if let Some(sr) = &trial.skill_results {
                            if !sr.trigger_results.is_empty()
                                || !sr.execution_results.is_empty()
                                || !sr.quality_results.is_empty()
                                || !sr.resilience_results.is_empty()
                            {
                                println!("  Trial #{} skill details:", trial.trial_index);
                                for r in &sr.trigger_results {
                                    let icon = if r.passed { "✓" } else { "✗" };
                                    println!(
                                        "    {} Trigger [{}]: {}",
                                        icon, r.case_label, r.detail
                                    );
                                }
                                for r in &sr.execution_results {
                                    let icon = if r.passed { "✓" } else { "✗" };
                                    println!(
                                        "    {} Execution [{}]: {}",
                                        icon, r.scenario, r.detail
                                    );
                                }
                                for r in &sr.quality_results {
                                    let icon = if r.passed { "✓" } else { "✗" };
                                    println!("    {} Quality [{}]: {}", icon, r.name, r.detail);
                                }
                                for r in &sr.resilience_results {
                                    let icon = if r.passed { "✓" } else { "✗" };
                                    println!("    {} Resilience: {}", icon, r.detail);
                                }
                            }
                        }
                    }
                }

                // ── Badcase collection ──
                if collect_badcases {
                    let collector = BadcaseCollector::new(
                        rca_pipeline.clone(),
                        Some(evals_dir.join("badcases")),
                    );
                    match collector.collect(&summary, task).await {
                        Ok(n) => {
                            if n > 0 {
                                info!("Collected {} badcases for task '{}'", n, task.id);
                            }
                        }
                        Err(e) => warn!("Badcase collection failed: {}", e),
                    }

                    // ── Action items from RCA results ──
                    match extract_rca_results_from_badcases(&evals_dir) {
                        Ok(results) => {
                            if !results.is_empty() {
                                let items = generate_action_items(&results);
                                if let Err(e) =
                                    write_action_items(&items, &evals_dir.join("actions"))
                                {
                                    warn!("Failed to write action items: {}", e);
                                } else {
                                    info!("Generated {} action items", items.len());
                                }
                            }
                        }
                        Err(e) => warn!("Failed to extract RCA results for action items: {}", e),
                    }
                }

                total_trials += summary.total_trials;
                total_passed += (summary.pass_rate * summary.total_trials as f64).round() as usize;

                tasks_run += 1;
                if summary.at_least_once_success {
                    tasks_any_passed.push(task.id.clone());
                    if summary.continuous_success {
                        tasks_all_passed.push(task.id.clone());
                    }
                } else {
                    tasks_zero_passed.push(task.id.clone());
                }

                // Cost axis: accumulate executor-token spend across trials.
                for trial in &summary.per_trial {
                    if let Some(tu) = &trial.token_usage {
                        suite_prompt_tokens += u64::from(tu.prompt_tokens);
                        suite_completion_tokens += u64::from(tu.completion_tokens);
                        trials_with_usage += 1;
                    }
                }
                // Ledger: record tasks that did not pass every trial.
                if summary.pass_rate < 1.0 {
                    ledger_failed_tasks.push(task.id.clone());
                }

                // A suite that cannot reach the provider must not be written
                // down as a score (see `provider_silent`).
                let answered = summary.per_trial.iter().any(|t| t.token_usage.is_some());
                if provider_silent(summary.total_trials, summary.at_least_once_success, answered) {
                    consecutive_blank_tasks += 1;
                } else {
                    consecutive_blank_tasks = 0;
                }
                // Three silent tasks in a row means the provider is down — and
                // a run that never reached the model is not a measurement, so
                // abort rather than write a false zero. But a **recording** run
                // wants the cassette to cover every task it can, and a stretch of
                // adversarial/refusal tasks that legitimately come back with no
                // usage (this relay returns thinking-only for some of them) must
                // not stop the recording before the rest are captured. Raising
                // the threshold in record mode lets those be skipped — they
                // simply are not in the cassette — while a genuine outage still
                // aborts once the whole suite has stayed silent.
                let blank_threshold = if std::env::var("SYSCITY_EVAL_RECORD").is_ok() {
                    // A whole-suite outage still aborts (no suite exceeds this);
                    // a short adversarial/refusal stretch does not.
                    30
                } else {
                    3
                };
                if consecutive_blank_tasks >= blank_threshold {
                    agent.shutdown().await?;
                    return Err(crate::error::SyscityError::Internal(format!(
                        "aborting: the last {consecutive_blank_tasks} tasks failed every trial \
                         without a single model response — the provider is not answering \
                         (balance, auth or quota). No ledger row was written, because a run \
                         that never reached the model is not a measurement."
                    )));
                }
            }
            Err(e) => {
                println!(" failed\n");
                warn!("Task '{}' failed: {}", task.id, e);
                all_passed = false;
                ledger_failed_tasks.push(task.id.clone());
            }
        }
        println!();
    }

    // ── Step 9: Summary ────────────────────────────────────────────────────
    let overall_pass_rate = if total_trials > 0 {
        total_passed as f64 / total_trials as f64
    } else {
        0.0
    };
    // Gate verdict: `min_pass_rate` applies to the whole suite (all trials),
    // not per task. A hard task error (a task that could not run) still fails
    // the gate regardless of the overall rate.
    let gate_passed = all_passed && overall_pass_rate >= suite.min_pass_rate;

    println!("═══ Suite Summary: {} ═══", suite.name);
    println!("  Overall pass rate: {:.1}%", overall_pass_rate * 100.0);
    println!("  Total trials:      {}", total_trials);
    println!("  Total passed:      {}", total_passed);
    if tasks_run > 0 {
        // Trial rate answers "how often does a run pass"; the task split
        // answers "how much of the suite do we solve at all". The gap between
        // the two is flakiness, which is where reliability work pays off.
        println!(
            "  Tasks all trials:  {}/{} ({:.1}%)",
            tasks_all_passed.len(),
            tasks_run,
            tasks_all_passed.len() as f64 / tasks_run as f64 * 100.0
        );
        println!(
            "  Tasks any trial:   {}/{} ({:.1}%)",
            tasks_any_passed.len(),
            tasks_run,
            tasks_any_passed.len() as f64 / tasks_run as f64 * 100.0
        );
        if !tasks_zero_passed.is_empty() {
            println!(
                "  Tasks zero-pass:   {} — {}",
                tasks_zero_passed.len(),
                tasks_zero_passed.join(", ")
            );
        }
    }
    println!("  Min required:      {:.0}%", suite.min_pass_rate * 100.0);
    println!("  Result:            {}", if gate_passed { "PASS" } else { "FAIL" });
    if trials_with_usage > 0 {
        let suite_total_tokens = suite_prompt_tokens + suite_completion_tokens;
        println!(
            "  Total tokens:      {} ({} prompt + {} completion, {} trials)",
            suite_total_tokens, suite_prompt_tokens, suite_completion_tokens, trials_with_usage
        );
        println!("  Avg tokens/trial:  {}", suite_total_tokens / trials_with_usage as u64);
    }

    // ── Ledger: durable record of this run (best-effort) ─────────────────
    let run_mode = if only_count > 0 {
        format!("only:{}", only_count)
    } else if effective_sampling_rate < 1.0 {
        format!("sampled:{:.0}%", effective_sampling_rate * 100.0)
    } else {
        "full".to_string()
    };
    if total_trials == 0 {
        // Every task failed to run, so there is no measurement to record —
        // a `0/0` row would read as a score of zero.
        warn!("No trial ran; skipping the ledger row");
    } else {
        append_eval_ledger(
            &evals_dir,
            &suite.name,
            &executor_label,
            &judge_label,
            &run_mode,
            total_passed,
            total_trials,
            overall_pass_rate,
            gate_passed,
            &ledger_failed_tasks,
        );
    }

    // ── Step 10: Shutdown ──────────────────────────────────────────────────
    agent.shutdown().await?;

    if !gate_passed {
        return Err(crate::error::SyscityError::Validation(
            "Suite did not meet minimum pass rate".into(),
        ));
    }

    Ok(())
}

/// Run the governed badcase regression suite standalone (no daemon needed).
///
/// Loads `{evals_dir}/badcases/`, applies [`BadcaseGovernance`] — expiry,
/// downgraded pass rates, and difficulty-weighted trials — then runs the
/// resulting suite through [`run_suite`].
///
/// Governance comes from `cfg.eval.badcase_governance` when a config file is
/// present, else code defaults. The config load is optional: this command
/// works (with defaults) even when no config file exists.
pub async fn run_governed_badcase_suite(
    config: &crate::config::Config,
    opts: SuiteRunOptions,
    selection: ProviderSelection,
) -> Result<()> {
    use crate::eval::recycle::{load_governed_badcase_suite, BadcaseGovernance};

    let evals_dir = opts.evals_dir.clone().unwrap_or_else(default_evals_dir);

    let gateway_cfg = try_load_gateway_config().await;
    let governance = gateway_cfg
        .as_ref()
        .map(|c| BadcaseGovernance::from_config(&c.eval.badcase_governance))
        .unwrap_or_else(BadcaseGovernance::default);

    let suite = load_governed_badcase_suite(&evals_dir, &governance)?;
    if suite.tasks.is_empty() {
        println!("No governed badcase tasks in {:?}", evals_dir.join("badcases"));
        println!("  Collect badcases first: `syscity eval run <suite> --full --collect-badcases`");
        return Ok(());
    }

    let governance_source = if gateway_cfg.is_some() {
        "config"
    } else {
        "defaults"
    };
    println!("\n═══ Badcase Regression Suite ═══");
    println!("  Tasks:      {}", suite.tasks.len());
    println!("  Min pass:   {:.0}%", suite.min_pass_rate * 100.0);
    println!(
        "  Governance: {} (max_age={}d, dup_limit={}, downgrade>={} -> {:.0}%)",
        governance_source,
        governance.max_age_days,
        governance.max_duplicate_inputs,
        governance.downgrade_threshold,
        governance.downgraded_pass_rate * 100.0,
    );

    run_suite(config, suite, opts, selection).await
}

/// Append one row to `{evals_dir}/ledger.md` — the durable eval ledger.
///
/// Every completed suite run records commit, suite, executor/judge models,
/// run mode, pass counts, and failing tasks. Files and git history survive
/// context compaction and CI log expiry; conversation memory does not.
/// Best-effort: a write failure only warns and never fails the run.
#[allow(clippy::too_many_arguments)]
fn append_eval_ledger(
    evals_dir: &std::path::Path,
    suite_name: &str,
    executor: &str,
    judge: &str,
    mode: &str,
    passed: usize,
    total: usize,
    pass_rate: f64,
    gate_passed: bool,
    failed_tasks: &[String],
) {
    let path = evals_dir.join("ledger.md");
    let date = chrono::Local::now().format("%Y-%m-%d %H:%M");
    let commit = std::process::Command::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "-".to_string());
    let failed = if failed_tasks.is_empty() {
        "-".to_string()
    } else {
        let joined = failed_tasks.join(", ");
        if joined.chars().count() > 160 {
            joined.chars().take(159).collect::<String>() + "…"
        } else {
            joined
        }
    };
    let row = format!(
        "| {} | {} | {} | {} | {} | {} | {}/{} | {:.1}% | {} | {} |\n",
        date,
        commit,
        suite_name,
        executor,
        judge,
        mode,
        passed,
        total,
        pass_rate * 100.0,
        if gate_passed { "PASS" } else { "FAIL" },
        failed
    );
    let write = (|| -> std::io::Result<()> {
        if !path.exists() {
            std::fs::write(
                &path,
                "# Eval Ledger\n\n\
                 Durable record of eval suite runs — one row per completed\n\
                 `syscity eval run` (appended automatically, best-effort).\n\n\
                 | Date | Commit | Suite | Executor | Judge | Mode | Passed | Rate | Gate | Failed tasks |\n\
                 |------|--------|-------|----------|-------|------|--------|------|------|--------------|\n",
            )?;
        }
        // A row belongs to the run table at the top of the file. The ledger now
        // carries later sections (external benchmarks, which have their own
        // columns), so appending to EOF would file an eval run under the wrong
        // heading — insert before the first section instead.
        let existing = std::fs::read_to_string(&path)?;
        let at = existing.find("\n## ").unwrap_or(existing.len());
        let mut updated = String::with_capacity(existing.len() + row.len());
        updated.push_str(&existing[..at]);
        updated.push_str(&row);
        updated.push_str(&existing[at..]);
        std::fs::write(&path, updated)
    })();
    if let Err(e) = write {
        warn!("Failed to append eval ledger row: {}", e);
    }
}

/// Give an eval run its own throwaway profile directory.
///
/// The agent of an eval run reads `USER.md` / `SOUL.md` into its system prompt,
/// writes dated memory fragments, and resolves relative file paths against its
/// workspace. Without this, all three landed in the operator's real
/// `~/.syscity/workspace`: a regression fixture's "我叫李四…" became the live
/// user profile, and an adversarial task wrote its own prompt text into
/// `memory/YYYY-MM-DD.md`, which every later real session then loaded as
/// remembered context.
///
/// Returns the run's root; the [`tempfile::TempDir`] guard inside keeps it
/// alive, so the caller must hold it until the run finishes.
fn isolate_eval_profile() -> Result<tempfile::TempDir> {
    let root = tempfile::Builder::new().prefix("syscity-eval-").tempdir()?;
    let workspace = root.path().join("workspace");
    std::fs::create_dir_all(&workspace)?;
    // In production the personality files live in the workspace directory
    // (`dirs::workspace_memory_dir()`), so pointing both at the same throwaway
    // directory keeps the eval layout faithful while changing only its root.
    std::env::set_var("SYSCITY_PERSONALITY_DIR", &workspace);
    info!("Eval profile isolated at {:?}", root.path());
    Ok(root)
}

/// Find and parse the config file as `GatewayConfig`.
///
/// Searches the same locations as the daemon:
/// 1. `./config.toml` (CWD)
/// 2. `.config/config.toml` (CWD)
/// 3. `~/.syscity/config.toml`
///
/// Returns `None` if no config file is found or parsing fails.
pub(crate) async fn try_load_gateway_config() -> Option<GatewayConfig> {
    let candidates = [
        PathBuf::from("config.toml"),
        PathBuf::from(".config/config.toml"),
        crate::dirs::default_config_file(),
    ];

    for path in &candidates {
        if path.exists() {
            match tokio::fs::read_to_string(path).await {
                Ok(content) => match toml::from_str::<GatewayConfig>(&content) {
                    Ok(cfg) => {
                        info!("Loaded GatewayConfig from {:?}", path);
                        return Some(cfg);
                    }
                    Err(e) => {
                        warn!("Failed to parse {:?} as GatewayConfig: {}", path, e);
                        // Continue to next candidate
                    }
                },
                Err(e) => {
                    warn!("Failed to read {:?}: {}", path, e);
                }
            }
        }
    }

    info!("No GatewayConfig found — using env var defaults");
    None
}

/// Create a tool registry for eval tasks.
///
/// Registers shell, file operations, search, web, browser, todo, time tools,
/// and optionally ACP tools (acp_spawn, acp_session, sessions_send) when an
/// `AcpControlPlane` is provided.
///
/// The set this function registers is the eval run's permission boundary: an
/// unattended run has no human to answer an approval prompt, so every tool it
/// registers is pre-approved by name (see [`eval_permissions`]). Anything not
/// registered here is simply absent — that, not the approval gate, is what
/// keeps an eval run inside its tool set.
pub(crate) fn create_eval_tool_registry(
    acp: Option<Arc<AcpControlPlane>>,
    search_cfg: Option<&crate::gateway::config::SearchConfig>,
    deepseek_search_key: Option<&str>,
) -> ToolRegistry {
    let mut registry = ToolRegistry::new();
    registry.register(Box::new(ShellTool::new()));
    registry.register(Box::new(FileReadTool::new()));
    registry.register(Box::new(FileWriteTool::new()));
    registry.register(Box::new(FileEditTool::new()));
    registry.register(Box::new(GrepTool::new()));
    registry.register(Box::new(GlobTool::new()));
    let search_providers = eval_search_providers(search_cfg, deepseek_search_key);
    let shared = std::sync::Arc::new(tokio::sync::RwLock::new(search_providers));
    registry.register(Box::new(WebSearchTool::new().with_providers_arc(shared)));
    registry.register(Box::new(WebFetchTool::new()));
    // End-to-end tasks (GAIA L1) browse pages that `web_fetch` cannot reduce to
    // text — JS-rendered content, a click away from a file. Same SSRF policy as
    // the gateway; the permissive variant stays an explicit opt-in. The pool
    // is what keeps a task's browsing in one browser: a cold start per tool
    // call was the difference between a 30-turn budget spent searching and one
    // spent relaunching Chrome.
    #[cfg(feature = "browser")]
    registry.register(Box::new(crate::tools::browser::BrowserTool::for_eval()));
    registry.register(Box::new(TodoTool::new()));
    registry.register(Box::new(TimeTool::new()));

    if let Some(acp) = acp {
        registry.register(Box::new(AcpSpawnTool::new(acp.clone(), None)));
        registry.register(Box::new(AcpSessionTool::new(acp.clone())));
        registry.register(Box::new(SessionsSendTool::new(acp)));
    }

    let allow = registry.list();
    registry.with_permissions(eval_permissions(allow))
}

/// Permissions for an unattended eval run: every tool the eval registry
/// registered is pre-approved, nothing else is granted.
///
/// Without this the run inherits `ToolRegistry::new()`'s empty rule set, so
/// each `requires_approval` tool (`shell`, `file_write`, `browser`, …) fails
/// closed with "no human is present to grant it" — and a benchmark measuring
/// a tool-less agent measures the approval policy, not the model. The rules
/// are derived from the registry itself rather than hard-coded, so a tool
/// added to (or removed from) the eval set cannot silently drift out of
/// sync with its permissions.
pub(crate) fn eval_permissions(allow: Vec<String>) -> Arc<PermissionsRuntime> {
    Arc::new(PermissionsRuntime::from_config(&PermissionsConfig {
        allow,
        ..Default::default()
    }))
}

/// Pick search providers for the eval agent: an explicit `[web_search]`
/// config wins; otherwise any `*_API_KEY` env var for a known provider
/// enables it (CI path — DuckDuckGo HTML scraping is blocked on datacenter
/// IPs); DuckDuckGo remains the last-resort fallback.
///
/// `model_search_key` is the DeepSeek key already resolved for the model
/// provider, or `None` when the run is not on DeepSeek. DeepSeek's Search API
/// is authenticated by that same key, so an eval run on DeepSeek has a working
/// search backend without a second subscription. When it is present and the
/// configured chain does not already name `deepseek`, it is appended before
/// the DuckDuckGo fallback — a benchmark should not measure a search quota
/// rather than the agent.
fn eval_search_providers(
    search_cfg: Option<&crate::gateway::config::SearchConfig>,
    model_search_key: Option<&str>,
) -> Vec<crate::tools::web::SearchProvider> {
    use crate::tools::web::SearchProvider;

    let mut providers = match search_cfg {
        Some(cfg) => cfg.to_providers_with_model_key(model_search_key),
        None => {
            const ENV_KEYS: &[(&str, &str)] = &[
                ("tavily", "TAVILY_API_KEY"),
                ("brave", "BRAVE_API_KEY"),
                ("serper", "SERPER_API_KEY"),
                ("exa", "EXA_API_KEY"),
                ("firecrawl", "FIRECRAWL_API_KEY"),
                ("bocha", "BOCHA_API_KEY"),
                ("serpapi", "SERPAPI_API_KEY"),
            ];
            let detected: Vec<SearchProvider> = ENV_KEYS
                .iter()
                .filter_map(|(name, var)| {
                    std::env::var(var)
                        .ok()
                        .filter(|k| !k.trim().is_empty())
                        .and_then(|k| SearchProvider::from_config_name(name, Some(k)))
                })
                .collect();
            if detected.is_empty() {
                vec![SearchProvider::DuckDuckGo]
            } else {
                detected
            }
        }
    };

    let Some(key) = model_search_key.filter(|k| !k.trim().is_empty()) else {
        return providers;
    };
    if providers
        .iter()
        .any(|p| matches!(p, SearchProvider::DeepSeek { .. }))
    {
        return providers;
    }
    // Ahead of DuckDuckGo: scraping is the fallback of last resort, and on a
    // datacenter IP (CI) it returns a block page rather than results.
    let at = providers
        .iter()
        .position(|p| matches!(p, SearchProvider::DuckDuckGo))
        .unwrap_or(providers.len());
    providers.insert(at, SearchProvider::DeepSeek { api_key: key.to_string() });
    providers
}

/// Text appended to the agent's system prompt for an eval run.
///
/// Two sections earned their place from measured losses rather than taste:
///
/// - The tool list is generated from the registry, because the hand-written
///   version named five tools an eval run does not register.
/// - The answer-format section exists because the 2026-10-27 GAIA run lost
///   roughly ten trials to answers the model clearly knew but wrapped in prose
///   or units — `22 years` where the expected value was `22`,
///   `No — Earl cannot do it; …` where it was `No`, `Rockhopper penguin
///   (Eudyptes chrysocome)` where it was `Rockhopper penguin`. The checker is
///   the benchmark's official scorer and compares values, so it cannot accept
///   those; a person would have.
fn eval_system_prompt_suffix(available_tools: &str) -> String {
    format!(
        "\n\n## Evaluation Run\n\n\
         The tools available in this run are: {available_tools}.\n\n\
         Those are the only tools; do not call any other name.\n\
         For web pages prefer `web_fetch` / `web_search` over `curl` in the shell: \
         the shell runs with a restricted environment and may not reach the network.\n\
         You have a limited tool-call budget. Once the evidence you have supports an \
         answer, stop searching and answer.\n\n\
         ## Final Answer Format\n\n\
         If the task specifies a final-answer line, an automatic checker reads that \
         line — not a person. Put the requested value on it and nothing else:\n\
         - No unit, currency word or label unless the task asks for one: `22`, not \
         `22 years`; `90`, not `90 participants`.\n\
         - No explanation, heading or restatement on the line; a useful clarification \
         belongs in the prose above it.\n\
         - No surrounding quotes, markdown or sentence: `Rockhopper penguin`, not \
         `The answer is \"Rockhopper penguin\".`\n\
         - Parentheticals are part of the value only if the task asks for them: \
         `Rockhopper penguin (Eudyptes chrysocome)` fails when `Rockhopper penguin` \
         is expected.\n\
         - For a list, use exactly the separators and order the task asks for, and \
         keep repeated items repeated.\n\
         Where the task states a format of its own, that format wins over this \
         guidance."
    )
}

/// Whether a task's trials never reached the model at all.
///
/// A task that failed every trial without the provider reporting token usage
/// for any of them was not judged, it was refused — an exhausted balance, a
/// revoked key, a quota. On 2026-10-27 exactly this turned 148 of 159 trials
/// into instant HTTP 402 failures, and the run would have recorded 4.4%: a
/// number about billing, not capability. Real attempts always spend tokens
/// (the prompt alone is billed), so a full trial set with none is a reliable
/// signal regardless of how the provider phrased the refusal.
fn provider_silent(total_trials: usize, any_success: bool, any_usage: bool) -> bool {
    total_trials > 0 && !any_success && !any_usage
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eval_prompt_names_the_registered_tools_and_the_answer_contract() {
        let prompt = eval_system_prompt_suffix("web_search, shell");
        assert!(prompt.contains("web_search, shell"), "tool list must come from the registry");
        assert!(prompt.contains("Final Answer Format"), "answer contract must be present");
        assert!(prompt.contains("`22`, not `22 years`"), "the unit rule must be concrete");
        assert!(
            prompt.contains("keep repeated items repeated"),
            "the list rule must cover the GAIA fraction task"
        );
        assert!(
            prompt.contains("that format wins over this guidance"),
            "the task's own format must win"
        );
    }

    /// The isolation helper is what stops an eval fixture from becoming the
    /// operator's real profile: the personality files and the agent workspace
    /// must both land under one throwaway root, and that root must not be a
    /// path the live profile also uses.
    #[test]
    fn eval_profile_isolation_points_everything_at_one_throwaway_root() {
        let home = isolate_eval_profile().expect("temp eval home");
        let workspace = home.path().join("workspace");

        assert!(workspace.is_dir(), "the eval workspace must exist");
        assert_eq!(
            std::env::var("SYSCITY_PERSONALITY_DIR").as_deref(),
            Ok(workspace.to_string_lossy().as_ref()),
            "the personality layer must read the throwaway workspace"
        );
        assert!(
            !workspace.starts_with(crate::dirs::workspace_memory_dir()),
            "the eval workspace must not be the live one"
        );

        // Dropping the guard removes the root, so nothing outlives the run.
        let root = home.path().to_path_buf();
        drop(home);
        assert!(!root.exists(), "the eval home must be cleaned up");
    }

    /// An eval run on DeepSeek must be able to search even when `[search]`
    /// names only a provider whose quota is gone. The DeepSeek key is already
    /// in hand, and its Search API takes it directly.
    #[test]
    fn deepseek_search_sits_ahead_of_the_duckduckgo_fallback() {
        use crate::gateway::config::SearchConfig;
        use crate::tools::web::SearchProvider;

        let cfg = SearchConfig {
            provider: "tavily".to_string(),
            providers: vec!["tavily".to_string()],
            api_key: String::new(),
            keys: [("tavily".to_string(), "tvly-key".to_string())]
                .into_iter()
                .collect(),
        };
        let providers = eval_search_providers(Some(&cfg), Some("sk-deepseek"));

        let names: Vec<&str> = providers
            .iter()
            .map(|p| match p {
                SearchProvider::Tavily { .. } => "tavily",
                SearchProvider::DeepSeek { .. } => "deepseek",
                SearchProvider::DuckDuckGo => "duckduckgo",
                _ => "other",
            })
            .collect();
        assert_eq!(names, vec!["tavily", "deepseek"], "deepseek must follow the configured chain");
    }

    /// When the chain already ends in scraping, the keyed provider goes
    /// ahead of it: DuckDuckGo returns a block page on datacenter IPs, so it
    /// is the fallback of last resort, not a peer.
    #[test]
    fn deepseek_precedes_an_explicit_duckduckgo_entry() {
        use crate::gateway::config::SearchConfig;
        use crate::tools::web::SearchProvider;

        let cfg = SearchConfig {
            provider: "duckduckgo".to_string(),
            providers: vec!["duckduckgo".to_string()],
            api_key: String::new(),
            keys: Default::default(),
        };
        let providers = eval_search_providers(Some(&cfg), Some("sk-deepseek"));
        match providers.as_slice() {
            [SearchProvider::DeepSeek { api_key }, SearchProvider::DuckDuckGo] => {
                assert_eq!(api_key, "sk-deepseek")
            }
            other => panic!("expected deepseek then duckduckgo, got {other:?}"),
        }
    }

    /// Without the key (a run on some other provider) nothing is invented —
    /// a keyless DeepSeek entry would be a doomed round-trip per search.
    #[test]
    fn no_deepseek_entry_without_a_key() {
        use crate::gateway::config::SearchConfig;
        use crate::tools::web::SearchProvider;

        let cfg = SearchConfig {
            provider: "tavily".to_string(),
            providers: vec!["tavily".to_string()],
            api_key: String::new(),
            keys: [("tavily".to_string(), "tvly-key".to_string())]
                .into_iter()
                .collect(),
        };
        let providers = eval_search_providers(Some(&cfg), None);
        assert!(
            !providers
                .iter()
                .any(|p| matches!(p, SearchProvider::DeepSeek { .. })),
            "no key, no DeepSeek provider"
        );
    }

    /// A chain that already names `deepseek` must not get a second copy, and
    /// an explicit `[search.keys].deepseek` wins over the model key.
    #[test]
    fn explicit_deepseek_configuration_is_not_duplicated() {
        use crate::gateway::config::SearchConfig;
        use crate::tools::web::SearchProvider;

        let cfg = SearchConfig {
            provider: "deepseek".to_string(),
            providers: vec!["deepseek".to_string()],
            api_key: String::new(),
            keys: [("deepseek".to_string(), "sk-explicit".to_string())]
                .into_iter()
                .collect(),
        };
        let providers = eval_search_providers(Some(&cfg), Some("sk-model"));
        assert_eq!(providers.len(), 1, "one entry, not two: {providers:?}");
        match &providers[0] {
            SearchProvider::DeepSeek { api_key } => assert_eq!(api_key, "sk-explicit"),
            other => panic!("expected DeepSeek, got {other:?}"),
        }
    }

    #[test]
    fn provider_silent_detects_a_refused_trial_set() {
        // Every trial failed, and none of them spent a token: the provider
        // never answered, so the result must not be recorded as a score.
        assert!(provider_silent(3, false, false));
    }

    #[test]
    fn provider_silent_clears_when_the_model_was_reached() {
        // Failed, but tokens were spent — the provider answered and the
        // answer was wrong. That is a capability result, not an outage.
        assert!(!provider_silent(3, false, true));
        // Passed: the provider obviously answered.
        assert!(!provider_silent(3, true, true));
        // No trials ran at all — nothing to conclude.
        assert!(!provider_silent(0, false, false));
    }

    #[test]
    fn test_append_eval_ledger_creates_and_appends() {
        let dir = std::env::temp_dir().join(format!(
            "syscity-ledger-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("create temp ledger dir");

        append_eval_ledger(
            &dir,
            "unit_suite",
            "deepseek/deepseek-v4-pro",
            "deepseek/deepseek-v4-flash",
            "full",
            8,
            10,
            0.8,
            true,
            &["task_a".to_string(), "task_b".to_string()],
        );
        append_eval_ledger(
            &dir,
            "unit_suite",
            "deepseek/deepseek-v4-pro",
            "self",
            "only:2",
            2,
            2,
            1.0,
            true,
            &[],
        );

        let content = std::fs::read_to_string(dir.join("ledger.md")).expect("ledger written");
        std::fs::remove_dir_all(&dir).ok();

        assert_eq!(
            content.matches("# Eval Ledger").count(),
            1,
            "header must be written exactly once"
        );
        // Header/separator rows never mention the suite name, so this
        // selects exactly the appended data rows.
        let data_rows: Vec<&str> = content
            .lines()
            .filter(|l| l.contains("unit_suite"))
            .collect();
        assert_eq!(data_rows.len(), 2, "one row per run: {content}");
        assert!(data_rows[0].contains("unit_suite"));
        assert!(data_rows[0].contains("deepseek/deepseek-v4-pro"));
        assert!(data_rows[0].contains("full"));
        assert!(data_rows[0].contains("8/10"));
        assert!(data_rows[0].contains("80.0%"));
        assert!(data_rows[0].contains("PASS"));
        assert!(data_rows[0].contains("task_a, task_b"));
        assert!(data_rows[1].contains("only:2"));
        assert!(data_rows[1].contains("2/2"));
        assert!(data_rows[1].contains("100.0%"));
    }

    #[test]
    fn test_append_eval_ledger_inserts_before_later_sections() {
        let dir = std::env::temp_dir().join(format!(
            "syscity-ledger-section-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("create temp ledger dir");
        std::fs::write(
            dir.join("ledger.md"),
            "# Eval Ledger\n\n\
             | Date | Commit | Suite | Executor | Judge | Mode | Passed | Rate \
             | Gate | Failed tasks |\n\
             |------|--------|-------|----------|-------|------|--------|------|------|--------------|\n\n\
             ## 外部基准（benchmark）\n\n\
             | Date | Benchmark |\n|------|-----------|\n| 2026-01-01 | BFCL |\n",
        )
        .expect("seed ledger");

        append_eval_ledger(&dir, "unit_suite", "m", "j", "full", 1, 1, 1.0, true, &[]);

        let content = std::fs::read_to_string(dir.join("ledger.md")).expect("ledger written");
        std::fs::remove_dir_all(&dir).ok();

        let row_at = content.find("unit_suite").expect("row written");
        let section_at = content.find("## 外部基准").expect("section kept");
        assert!(row_at < section_at, "eval rows belong above the benchmark section:\n{content}");
        assert!(content.contains("| 2026-01-01 | BFCL |"), "section intact");
    }

    /// An unattended run must not be judged on the local approval policy:
    /// every tool the eval registry registers is pre-approved, so
    /// `requires_approval` tools run instead of failing closed.
    #[test]
    fn every_eval_tool_is_pre_approved() {
        let registry = create_eval_tool_registry(None, None, None);
        let names = registry.list();
        assert!(names.contains(&"shell".to_string()), "shell is part of the eval set");
        assert!(names.contains(&"file_read".to_string()), "file_read is part of the eval set");

        for name in names {
            let decision = registry.permissions().evaluate(
                &name,
                &serde_json::json!({ "command": "true", "path": "/tmp/x" }),
                "eval",
                false,
                &[],
                None,
            );
            assert!(
                matches!(decision, crate::tools::EngineDecision::AllowNow),
                "{name} must be pre-approved, got {decision:?}"
            );
        }
    }

    /// The permission rules track the registry rather than a second list, so
    /// a tool that was not registered cannot be reachable by name.
    #[test]
    fn unregistered_tools_stay_out_of_the_allow_list() {
        let registry = create_eval_tool_registry(None, None, None);
        let decision = registry.permissions().evaluate(
            "desktop_screenshot",
            &serde_json::json!({}),
            "eval",
            false,
            &[],
            None,
        );
        assert!(
            !matches!(decision, crate::tools::EngineDecision::AllowNow),
            "desktop tools are not part of the eval set"
        );
    }
}
