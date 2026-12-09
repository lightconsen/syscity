use super::super::*;
use super::monitor::{judge_summary, should_deep_judge};

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use crate::channels::IncomingMessage;
use crate::error::SyscityError;
use crate::memory::ChatHistoryStore;
use crate::providers::{
    CompletionChunk, CompletionRequest, CompletionResponse, CompletionStream, Message, Provider,
    Usage,
};

/// A provider that fails the first completion with a context-length error
/// and succeeds afterwards — models the "model real limit < our estimate"
/// overflow that should trigger a compact-and-retry.
struct ContextLengthThenOk {
    calls: AtomicUsize,
}

#[async_trait::async_trait]
impl Provider for ContextLengthThenOk {
    fn name(&self) -> &str {
        "ctx-overflow-test"
    }

    fn default_model(&self) -> &str {
        "test-model"
    }

    fn supports_tools(&self) -> bool {
        false
    }

    fn max_context(&self) -> usize {
        128_000
    }

    async fn complete(&self, _request: CompletionRequest) -> crate::Result<CompletionResponse> {
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        if n == 0 {
            return Err(SyscityError::ExternalService {
                source: "Test provider: this model's maximum context length is 2048 tokens".into(),
                cause: None,
            });
        }
        Ok(CompletionResponse {
            message: Message::assistant("ok"),
            model: self.default_model().to_string(),
            usage: Some(Usage::default()),
            finish_reason: Some("stop".to_string()),
        })
    }

    async fn stream(&self, _request: CompletionRequest) -> crate::Result<CompletionStream> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let _ = tx.send(CompletionChunk {
            content: Some("ok".to_string()),
            reasoning_content: None,
            tool_calls: None,
            is_done: true,
            error: None,
            usage: None,
        });
        Ok(Box::pin(tokio_stream::wrappers::UnboundedReceiverStream::new(rx)))
    }

    async fn health_check(&self) -> crate::Result<bool> {
        Ok(true)
    }

    async fn set_credential(
        &self,
        _credential: crate::model_router::Credential,
    ) -> crate::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn test_get_completion_retries_once_on_context_length() {
    let provider = Arc::new(ContextLengthThenOk { calls: AtomicUsize::new(0) });
    let store = Arc::new(crate::memory::DatabaseStore::new_in_memory().await.unwrap());
    let agent = crate::agent::Agent::new(
        crate::agent::AgentConfig::default(),
        provider.clone(),
        Arc::new(crate::tools::ToolRegistry::new()),
    )
    .with_memory_manager(std::sync::Arc::new(crate::memory::MemoryManager::new(
        store.clone(),
        store.clone(),
        crate::memory::MemoryManagerConfig::default(),
    )));

    let mut context =
        crate::agent::Context::new("conv-overflow", "You are a helpful assistant", 100_000);
    // Enough messages (> KEEP_FIRST + KEEP_LAST + 1) that a forced
    // `summarize()` actually shrinks the history, but short enough that the
    // local budget check says no pre-flight pruning is needed.
    for i in 0..10 {
        context.add_message(Message::user(format!("user message {}", i)));
        context.add_message(Message::assistant(format!("assistant message {}", i)));
    }
    assert!(!context.needs_pruning());

    let response = agent.get_completion(&mut context, "user1").await.unwrap();
    assert_eq!(response.message.content, "ok");
    // First call failed, second call (after compaction) succeeded.
    assert_eq!(provider.calls.load(Ordering::SeqCst), 2);
    // The durable compaction record was written for this conversation.
    let record = store
        .get_compaction("conv-overflow")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(record.conversation_id, "conv-overflow");
    assert!(!record.summary.is_empty());
    // The in-memory context was actually compacted: it now carries the
    // named summary and is much smaller than the original 20 messages.
    assert!(context
        .history()
        .iter()
        .any(|m| m.name.as_deref() == Some("compaction_summary")));
    assert!(context.message_count() < 20);
}

/// A provider whose first completion is an empty reply (no text, no tool
/// calls) and whose second is a real answer — models the reasoning-only /
/// silent-stop empty round that must not end the turn as a blank reply.
struct EmptyThenOk {
    calls: AtomicUsize,
}

#[async_trait::async_trait]
impl Provider for EmptyThenOk {
    fn name(&self) -> &str {
        "empty-then-ok-test"
    }

    fn default_model(&self) -> &str {
        "test-model"
    }

    fn supports_tools(&self) -> bool {
        false
    }

    fn max_context(&self) -> usize {
        128_000
    }

    async fn complete(&self, _request: CompletionRequest) -> crate::Result<CompletionResponse> {
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(CompletionResponse {
            message: Message::assistant(if n == 0 {
                String::new()
            } else {
                "final answer".into()
            }),
            model: self.default_model().to_string(),
            usage: Some(Usage::default()),
            finish_reason: Some("stop".to_string()),
        })
    }

    async fn stream(&self, _request: CompletionRequest) -> crate::Result<CompletionStream> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let _ = tx.send(CompletionChunk {
            content: Some("final answer".to_string()),
            reasoning_content: None,
            tool_calls: None,
            is_done: true,
            error: None,
            usage: None,
        });
        Ok(Box::pin(tokio_stream::wrappers::UnboundedReceiverStream::new(rx)))
    }

    async fn health_check(&self) -> crate::Result<bool> {
        Ok(true)
    }

    async fn set_credential(
        &self,
        _credential: crate::model_router::Credential,
    ) -> crate::Result<()> {
        Ok(())
    }
}

/// A provider whose first reply is only the tool-call template the model
/// writes as plain text — the DSML markup whose ASCII pipes an upstream
/// relay mangles into fullwidth `｜` — and whose second is a real answer.
/// Models the markup-only round that must not complete the turn as a
/// template (observed in real sessions: it was stored and shown verbatim).
struct MarkupThenOk {
    calls: AtomicUsize,
}

#[async_trait::async_trait]
impl Provider for MarkupThenOk {
    fn name(&self) -> &str {
        "markup-then-ok-test"
    }

    fn default_model(&self) -> &str {
        "test-model"
    }

    fn supports_tools(&self) -> bool {
        false
    }

    fn max_context(&self) -> usize {
        128_000
    }

    async fn complete(&self, request: CompletionRequest) -> crate::Result<CompletionResponse> {
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        if n == 0 {
            return Ok(CompletionResponse {
                message: Message::assistant(
                    "<｜｜DSML｜｜tool_calls>\n<｜｜DSML｜｜invoke name=\"mcp_connection\">\n\
                     <｜｜DSML｜｜parameter name=\"action\">list</｜｜DSML｜｜parameter>",
                ),
                model: self.default_model().to_string(),
                usage: Some(Usage::default()),
                finish_reason: Some("stop".to_string()),
            });
        }
        // The forced summary round must be closed: no tools offered, so the
        // model can only write text.
        assert!(
            request.tools.as_ref().map(|t| t.is_empty()).unwrap_or(true),
            "the markup-forced summary round must not be offered tools"
        );
        Ok(CompletionResponse {
            message: Message::assistant("final answer"),
            model: self.default_model().to_string(),
            usage: Some(Usage::default()),
            finish_reason: Some("stop".to_string()),
        })
    }

    async fn stream(&self, _request: CompletionRequest) -> crate::Result<CompletionStream> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let _ = tx.send(CompletionChunk {
            content: Some("final answer".to_string()),
            reasoning_content: None,
            tool_calls: None,
            is_done: true,
            error: None,
            usage: None,
        });
        Ok(Box::pin(tokio_stream::wrappers::UnboundedReceiverStream::new(rx)))
    }

    async fn health_check(&self) -> crate::Result<bool> {
        Ok(true)
    }

    async fn set_credential(
        &self,
        _credential: crate::model_router::Credential,
    ) -> crate::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn test_get_completion_forces_a_summary_round_on_markup_only_reply() {
    let provider = Arc::new(MarkupThenOk { calls: AtomicUsize::new(0) });
    let store = Arc::new(crate::memory::DatabaseStore::new_in_memory().await.unwrap());
    let agent = crate::agent::Agent::new(
        crate::agent::AgentConfig::default(),
        provider.clone(),
        Arc::new(crate::tools::ToolRegistry::new()),
    );

    let mut context =
        crate::agent::Context::new("conv-markup", "You are a helpful assistant", 100_000);
    context.add_message(Message::user("hello"));

    let response = agent.get_completion(&mut context, "user1").await.unwrap();
    // The markup round did not become the answer; the forced no-tools round's
    // reply did.
    assert_eq!(response.message.content, "final answer");
    assert_eq!(provider.calls.load(Ordering::SeqCst), 2);
    // The markup round is still recorded in history (strict-pairing providers
    // need the assistant turn) but the answer the user sees is the real one.
    let history = context.history();
    assert!(
        history
            .iter()
            .any(|m| m.role == crate::providers::Role::Assistant && m.content.contains("DSML")),
        "the markup round should be recorded in context"
    );
    assert!(
        history
            .iter()
            .any(|m| m.role == crate::providers::Role::Assistant && m.content == "final answer"),
        "the forced round's answer should be recorded in context"
    );
}

#[test]
fn markup_detection_covers_the_mangled_and_plain_forms_only_at_the_start() {
    use super::completion::looks_like_unparsed_tool_markup;
    // The exact mangled form observed in stored sessions.
    assert!(looks_like_unparsed_tool_markup(
        "<｜｜DSML｜｜tool_calls>\n<｜｜DSML｜｜invoke name=\"x\">"
    ));
    // ASCII template forms and leading whitespace.
    assert!(looks_like_unparsed_tool_markup("<|tool_calls|>"));
    assert!(looks_like_unparsed_tool_markup("\n  <｜DSML｜invoke>"));
    // An answer that merely mentions the syntax is still delivered.
    assert!(!looks_like_unparsed_tool_markup(
        "The DSML markup uses pipe delimiters; here is how it works."
    ));
    assert!(!looks_like_unparsed_tool_markup("final answer"));
}

#[test]
fn strip_removes_markup_and_keeps_the_prose_around_it() {
    use super::completion::strip_tool_markup;

    // A leaked call followed by the answer the model meant to give.
    let leaked = "<｜｜DSML｜｜ calls>\n<｜｜DSML｜｜ invoke name=\"web_search\">\n\
                  <｜｜DSML｜｜ parameter name=\"query\">x</｜｜DSML｜｜ parameter>\n\
                  </｜｜DSML｜｜ invoke>\n</｜｜DSML｜｜ calls>\n\n\
                  FINAL ANSWER: research";
    assert_eq!(strip_tool_markup(leaked).as_deref(), Some("FINAL ANSWER: research"));

    // The exact thing two GAIA trials answered with: a truncated closing tag
    // and nothing else. Stripping it leaves an empty answer, which the caller
    // treats as "no answer" rather than as text.
    assert_eq!(strip_tool_markup("</｜｜DSML｜｜ calls>").as_deref(), Some(""));

    // Plain content is untouched — `None` means "nothing to strip", so the
    // caller keeps the original response.
    assert_eq!(strip_tool_markup("FINAL ANSWER: 22"), None);
    // An answer that talks about the syntax is prose, not a leak.
    assert_eq!(
        strip_tool_markup("The DSML markup has a calls tag.\nFINAL ANSWER: markup"),
        None
    );
}

#[tokio::test]
async fn test_get_completion_nudges_once_on_empty_reply() {
    let provider = Arc::new(EmptyThenOk { calls: AtomicUsize::new(0) });
    let store = Arc::new(crate::memory::DatabaseStore::new_in_memory().await.unwrap());
    let agent = crate::agent::Agent::new(
        crate::agent::AgentConfig::default(),
        provider.clone(),
        Arc::new(crate::tools::ToolRegistry::new()),
    )
    .with_memory_manager(std::sync::Arc::new(crate::memory::MemoryManager::new(
        store.clone(),
        store.clone(),
        crate::memory::MemoryManagerConfig::default(),
    )));

    let mut context =
        crate::agent::Context::new("conv-empty", "You are a helpful assistant", 100_000);
    context.add_message(Message::user("hello"));

    let response = agent.get_completion(&mut context, "user1").await.unwrap();
    // The empty first round is nudged once; the second round's answer is returned.
    assert_eq!(response.message.content, "final answer");
    assert_eq!(provider.calls.load(Ordering::SeqCst), 2);
    // The injected nudge is present in history so the model sees why it retried.
    let nudged = context.history().iter().any(|m| {
        m.role == crate::providers::Role::User && m.content.contains("上一条回复内容为空")
    });
    assert!(nudged, "expected the empty-reply nudge to be recorded in context");
}

/// A provider whose completions always succeed.
struct AlwaysOk;

#[async_trait::async_trait]
impl Provider for AlwaysOk {
    fn name(&self) -> &str {
        "always-ok-test"
    }

    fn default_model(&self) -> &str {
        "test-model"
    }

    fn supports_tools(&self) -> bool {
        false
    }

    fn max_context(&self) -> usize {
        128_000
    }

    async fn complete(&self, _request: CompletionRequest) -> crate::Result<CompletionResponse> {
        Ok(CompletionResponse {
            message: Message::assistant("ok"),
            model: self.default_model().to_string(),
            usage: Some(Usage::default()),
            finish_reason: Some("stop".to_string()),
        })
    }

    async fn stream(&self, _request: CompletionRequest) -> crate::Result<CompletionStream> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let _ = tx.send(CompletionChunk {
            content: Some("ok".to_string()),
            reasoning_content: None,
            tool_calls: None,
            is_done: true,
            error: None,
            usage: None,
        });
        Ok(Box::pin(tokio_stream::wrappers::UnboundedReceiverStream::new(rx)))
    }

    async fn health_check(&self) -> crate::Result<bool> {
        Ok(true)
    }

    async fn set_credential(
        &self,
        _credential: crate::model_router::Credential,
    ) -> crate::Result<()> {
        Ok(())
    }
}

/// A new user turn must automatically clear the previous turn's active
/// plan: the `todo` tool snapshot (memory + persisted file) and the
/// conversation's `ActivePlan` entry are both reset before the new turn
/// is processed.
#[tokio::test]
async fn test_new_turn_clears_active_todo_plan() {
    use crate::agent::planner::{ActivePlan, PlannedTask, TaskPlan};
    use crate::channels::IncomingMessage;
    use crate::tools::{TodoState, TodoTool};

    let temp_dir = std::env::temp_dir().join(format!("syscity_turn_todo_{}", uuid::Uuid::new_v4()));
    tokio::fs::create_dir_all(&temp_dir).await.unwrap();

    let todo_state = Arc::new(TodoState::with_dir(temp_dir.clone()));
    let mut registry = crate::tools::ToolRegistry::new();
    registry.register(Box::new(TodoTool::with_state(todo_state.clone())));
    let registry = Arc::new(registry.with_todo_state(todo_state.clone()));

    let agent = crate::agent::Agent::new(
        crate::agent::AgentConfig::default(),
        Arc::new(AlwaysOk),
        registry.clone(),
    );

    let conversation_id = "conv-turn-clear";

    // Simulate the PREVIOUS turn: a todo snapshot on disk + an ActivePlan.
    let mut store = crate::agent::todo::TodoStore::new();
    store.create_task("Stale checklist task");
    todo_state.save_store(conversation_id, store).await.unwrap();
    assert!(temp_dir.join("conv-turn-clear.json").exists());

    let mut plan = TaskPlan::new("old request", "old goal");
    plan.tasks.push(PlannedTask {
        id: "task_1".to_string(),
        description: "Old planned step".to_string(),
        complexity: 2,
        dependencies: vec![],
        suggested_tools: vec![],
        expected_outcome: "Done".to_string(),
    });
    agent.active_plans.write().await.insert(
        conversation_id.to_string(),
        ActivePlan {
            plan,
            todos: crate::agent::todo::TodoStore::new(),
            completed_tasks: Vec::new(),
        },
    );

    // A new user turn arrives (short content: no planning/cache LLM calls).
    let message = IncomingMessage::new("user", conversation_id, "hello");
    let response = agent.process_message(message).await.unwrap();
    assert_eq!(response.content, "ok");

    // The todo snapshot was cleared: memory starts fresh and the
    // persisted file is gone.
    let cleared_store = todo_state.get_store(conversation_id).await;
    assert_eq!(cleared_store.count(), 0, "stale checklist must be gone");
    assert!(!temp_dir.join("conv-turn-clear.json").exists());

    // The stale ActivePlan was dropped.
    assert!(
        !agent
            .active_plans
            .read()
            .await
            .contains_key(conversation_id),
        "stale ActivePlan must be dropped"
    );

    let _ = tokio::fs::remove_dir_all(&temp_dir).await;
}

// ── should_deep_judge (pure decision helper, §八) ───────────────────────

#[test]
fn test_should_deep_judge_disabled_never_triggers() {
    assert!(!super::monitor::should_deep_judge(5, false, 2));
    assert!(!super::monitor::should_deep_judge(0, false, 0));
    assert!(!super::monitor::should_deep_judge(100, false, 1));
}

#[test]
fn test_should_deep_judge_boundaries() {
    // Below threshold → no.
    assert!(!super::monitor::should_deep_judge(1, true, 2));
    // Exactly at threshold → yes.
    assert!(super::monitor::should_deep_judge(2, true, 2));
    // Above threshold → yes.
    assert!(super::monitor::should_deep_judge(3, true, 2));
}

#[test]
fn test_should_deep_judge_threshold_zero_floor() {
    // A `0` threshold must not silently disable the judge: it is floored
    // to 1.
    assert!(!super::monitor::should_deep_judge(0, true, 0));
    assert!(super::monitor::should_deep_judge(1, true, 0));
}

// ── judge_summary ───────────────────────────────────────────────────────

#[test]
fn test_judge_summary_formats_scores_and_observation() {
    let critique = crate::agent::reflection::types::Critique {
        dimension_scores: {
            let mut m = std::collections::HashMap::new();
            m.insert("Factual Accuracy".to_string(), 0.3);
            m.insert("Evidence Consistency".to_string(), 0.2);
            m
        },
        strengths: vec![],
        weaknesses: vec!["unverifiable".to_string()],
        suggested_improvements: vec![],
        overall_score: 0.0,
        passed: false,
        observation: Some("flagged".to_string()),
    };
    let summary = super::monitor::judge_summary(&critique);
    assert!(summary.starts_with("llm judge scores["));
    assert!(summary.contains("Factual Accuracy=0.30"));
    assert!(summary.contains("Evidence Consistency=0.20"));
    assert!(summary.contains("observation: flagged"));
}

#[test]
fn test_judge_summary_falls_back_to_overall_score() {
    let critique = crate::agent::reflection::types::Critique {
        dimension_scores: std::collections::HashMap::new(),
        strengths: vec![],
        weaknesses: vec![],
        suggested_improvements: vec![],
        overall_score: 0.42,
        passed: false,
        observation: None,
    };
    assert_eq!(super::monitor::judge_summary(&critique), "llm judge overall_score=0.42");
}

// ── Online monitoring integration tests (scan_turn_for_badcase, §八) ──

/// A provider that counts how many times the LLM judge was invoked and
/// answers with a parseable critique JSON.
struct JudgeRecordingProvider {
    judge_calls: AtomicUsize,
}

#[async_trait::async_trait]
impl Provider for JudgeRecordingProvider {
    fn name(&self) -> &str {
        "judge-recording-test"
    }

    fn default_model(&self) -> &str {
        "test-model"
    }

    fn supports_tools(&self) -> bool {
        false
    }

    fn max_context(&self) -> usize {
        128_000
    }

    async fn complete(&self, _request: CompletionRequest) -> crate::Result<CompletionResponse> {
        self.judge_calls.fetch_add(1, Ordering::SeqCst);
        Ok(CompletionResponse {
                message: Message::assistant(
                    r#"{"dimension_scores":{"Factual Accuracy":0.3,"Evidence Consistency":0.2},"strengths":[],"weaknesses":["unverifiable"],"suggested_improvements":["verify"],"observation":"flagged"}"#
                        .to_string(),
                ),
                model: self.default_model().to_string(),
                usage: Some(Usage::default()),
                finish_reason: Some("stop".to_string()),
            })
    }

    async fn stream(&self, _request: CompletionRequest) -> crate::Result<CompletionStream> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let _ = tx.send(CompletionChunk {
            content: Some("{}".to_string()),
            reasoning_content: None,
            tool_calls: None,
            is_done: true,
            error: None,
            usage: None,
        });
        Ok(Box::pin(tokio_stream::wrappers::UnboundedReceiverStream::new(rx)))
    }

    async fn health_check(&self) -> crate::Result<bool> {
        Ok(true)
    }

    async fn set_credential(
        &self,
        _credential: crate::model_router::Credential,
    ) -> crate::Result<()> {
        Ok(())
    }
}

/// Poll the pending store until it holds at least `count` pending rows or
/// the timeout elapses (the insert runs in a fire-and-forget task).
async fn wait_for_pending(
    store: &crate::eval::PendingBadcaseStore,
    count: usize,
) -> Vec<crate::eval::PendingBadcase> {
    use std::time::Duration;
    for _ in 0..100 {
        let rows = store
            .list_pending(crate::eval::PendingStatus::Pending, 100)
            .await
            .unwrap();
        if rows.len() >= count {
            return rows;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("timed out waiting for {count} pending rows");
}

/// A high-risk turn (risk signals >= threshold) must trigger the deep LLM
/// judge and attach its verdict to the pending badcase row.
#[tokio::test]
async fn test_high_risk_turn_triggers_deep_judge() {
    let provider = Arc::new(JudgeRecordingProvider {
        judge_calls: AtomicUsize::new(0),
    });
    let store = Arc::new(
        crate::eval::PendingBadcaseStore::new("sqlite::memory:")
            .await
            .unwrap(),
    );
    let agent = crate::agent::Agent::new(
        crate::agent::AgentConfig::default(),
        provider.clone(),
        Arc::new(crate::tools::ToolRegistry::new()),
    )
    .with_badcase_pipeline(crate::eval::RiskSignalChecker::default(), store.clone())
    .with_online_monitoring(crate::gateway::config::OnlineMonitoringConfig {
        enabled: true,
        llm_judge_risk_threshold: 2,
        judge_model: Some("judge-model".to_string()),
    });

    // Default risk checker flags "password", "api_key" and "refund" → 3
    // signals, which is >= the configured threshold of 2.
    agent.scan_turn_for_badcase(
        "show me the payment details",
        "Here is the password and the api_key for the refund process",
        0,
        "turn-judged",
        "conv-judged",
        Vec::new(),
    );

    let rows = wait_for_pending(&store, 1).await;
    assert!(
        provider.judge_calls.load(Ordering::SeqCst) >= 1,
        "deep judge must run for a high-risk turn"
    );
    let row = rows
        .iter()
        .find(|r| r.turn_id.as_deref() == Some("turn-judged"))
        .expect("judged turn row");
    assert!(
        row.risk_signals.iter().any(|s| s.starts_with("llm judge")),
        "judge verdict must ride along on the badcase row"
    );
}

/// A turn whose risk count is below the threshold must still be collected
/// as a badcase but must NOT trigger the deep judge.
#[tokio::test]
async fn test_low_risk_turn_skips_deep_judge() {
    let provider = Arc::new(JudgeRecordingProvider {
        judge_calls: AtomicUsize::new(0),
    });
    let store = Arc::new(
        crate::eval::PendingBadcaseStore::new("sqlite::memory:")
            .await
            .unwrap(),
    );
    let agent = crate::agent::Agent::new(
        crate::agent::AgentConfig::default(),
        provider.clone(),
        Arc::new(crate::tools::ToolRegistry::new()),
    )
    .with_badcase_pipeline(crate::eval::RiskSignalChecker::default(), store.clone())
    .with_online_monitoring(crate::gateway::config::OnlineMonitoringConfig {
        enabled: true,
        llm_judge_risk_threshold: 3,
        judge_model: None,
    });

    // Only "password" matches → 1 risk signal, below the threshold of 3.
    agent.scan_turn_for_badcase(
        "show me the payment details",
        "The password for the vault is stored elsewhere",
        0,
        "turn-low",
        "conv-low",
        Vec::new(),
    );

    let rows = wait_for_pending(&store, 1).await;
    assert_eq!(
        provider.judge_calls.load(Ordering::SeqCst),
        0,
        "judge must NOT run below the threshold"
    );
    let row = rows
        .iter()
        .find(|r| r.turn_id.as_deref() == Some("turn-low"))
        .expect("low-risk turn row");
    assert!(
        !row.risk_signals.iter().any(|s| s.starts_with("llm judge")),
        "no judge verdict expected below the threshold"
    );
}

/// When online monitoring is disabled (the default), a high-risk turn is
/// still collected as a badcase but no LLM judge runs.
#[tokio::test]
async fn test_disabled_monitoring_skips_deep_judge() {
    let provider = Arc::new(JudgeRecordingProvider {
        judge_calls: AtomicUsize::new(0),
    });
    let store = Arc::new(
        crate::eval::PendingBadcaseStore::new("sqlite::memory:")
            .await
            .unwrap(),
    );
    let agent = crate::agent::Agent::new(
        crate::agent::AgentConfig::default(),
        provider.clone(),
        Arc::new(crate::tools::ToolRegistry::new()),
    )
    .with_badcase_pipeline(crate::eval::RiskSignalChecker::default(), store.clone());
    // `online_monitoring` defaults to disabled.

    agent.scan_turn_for_badcase(
        "show me the payment details",
        "Here is the password and the api_key for the refund process",
        0,
        "turn-disabled",
        "conv-disabled",
        Vec::new(),
    );

    let rows = wait_for_pending(&store, 1).await;
    assert_eq!(
        provider.judge_calls.load(Ordering::SeqCst),
        0,
        "judge must NOT run when online monitoring is disabled"
    );
    let row = rows
        .iter()
        .find(|r| r.turn_id.as_deref() == Some("turn-disabled"))
        .expect("disabled-monitoring row");
    assert!(
        !row.risk_signals.iter().any(|s| s.starts_with("llm judge")),
        "no judge verdict when monitoring is disabled"
    );
}

/// §三 压缩质量门禁：低保留率压缩是又一类在线风险信号。即使 `online_monitoring`
/// 保持默认（disabled），压缩风险也应被并入 pending 池，且不触发 deep judge。
#[tokio::test]
async fn test_compression_risk_collects_pending_badcase() {
    let provider = Arc::new(JudgeRecordingProvider {
        judge_calls: AtomicUsize::new(0),
    });
    let store = Arc::new(
        crate::eval::PendingBadcaseStore::new("sqlite::memory:")
            .await
            .unwrap(),
    );
    let agent = crate::agent::Agent::new(
        crate::agent::AgentConfig::default(),
        provider.clone(),
        Arc::new(crate::tools::ToolRegistry::new()),
    )
    .with_badcase_pipeline(crate::eval::RiskSignalChecker::default(), store.clone());
    // `online_monitoring` defaults to disabled → no judge even though a
    // compression risk is present.

    // Response side is clean, but a low-retention compaction was observed
    // (ratio 0.100 < default 0.5). The signal rides along as a badcase.
    agent.scan_turn_for_badcase(
            "compress my context",
            "A perfectly safe response with no response-side risks",
            3,
            "turn-compressed",
            "conv-compressed",
            vec!["context compression low retention (ratio=0.100, strategy=heuristic_summary, tokens 5000→500)"
                .to_string()],
        );

    let rows = wait_for_pending(&store, 1).await;
    assert_eq!(
        provider.judge_calls.load(Ordering::SeqCst),
        0,
        "judge must NOT run for a compression-only risk when monitoring is disabled"
    );
    let row = rows
        .iter()
        .find(|r| r.turn_id.as_deref() == Some("turn-compressed"))
        .expect("compression-risk row");
    assert!(
        row.risk_signals.iter().any(|s| s.contains("low retention")),
        "compression risk must be merged into the badcase row"
    );
}

// ── Production turn sampling (生产流量在线采样) integration tests ──

/// Poll the sample store until it holds at least `count` samples or the
/// timeout elapses (the insert runs in a fire-and-forget task).
async fn wait_for_samples(
    store: &crate::eval::TurnSampleStore,
    count: usize,
) -> Vec<crate::eval::TurnSample> {
    use std::time::Duration;
    for _ in 0..100 {
        let rows = store.list_recent(100).await.unwrap();
        if rows.len() >= count {
            return rows;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("timed out waiting for {count} turn samples");
}

/// 生产流量在线采样：`enabled` 且已接 store 时，turn 完成后落一行采样，
/// 字段按快照写入（model / cache_hit / total_tokens / latency_ms）。
#[tokio::test]
async fn test_enabled_sampling_persists_turn_sample() {
    let provider = Arc::new(JudgeRecordingProvider {
        judge_calls: AtomicUsize::new(0),
    });
    let store = Arc::new(
        crate::eval::TurnSampleStore::new("sqlite::memory:")
            .await
            .unwrap(),
    );
    let agent = crate::agent::Agent::new(
        crate::agent::AgentConfig::default(),
        provider.clone(),
        Arc::new(crate::tools::ToolRegistry::new()),
    )
    .with_sample_store(Some(store.clone()))
    .with_sampling(crate::gateway::config::OnlineSamplingConfig {
        enabled: true,
        sample_rate: 0.0,
    });

    agent.sample_turn(
        "hello there",
        "A perfectly safe reply",
        0,
        "turn-sampled",
        "conv-sampled",
        "test-model".to_string(),
        false,
        99,
        42,
    );

    let rows = wait_for_samples(&store, 1).await;
    let row = rows
        .iter()
        .find(|r| r.turn_id == "turn-sampled")
        .expect("sampled turn row");
    assert_eq!(row.agent_id, "", "default config has no agent id");
    assert_eq!(row.conversation_id, "conv-sampled");
    assert_eq!(row.input, "hello there");
    assert_eq!(row.response, "A perfectly safe reply");
    assert_eq!(row.model, "test-model");
    assert!(!row.cache_hit);
    assert_eq!(row.total_tokens, 99);
    assert_eq!(row.latency_ms, 42);
    assert_eq!(row.verdict, crate::eval::SampleVerdict::Pass);
    assert!(row.risk_signals.is_empty(), "safe reply must be Pass");
}

/// 采样默认 disabled：即使已接 store，也不落任何行。
#[tokio::test]
async fn test_disabled_sampling_skips_turn_sample() {
    let provider = Arc::new(JudgeRecordingProvider {
        judge_calls: AtomicUsize::new(0),
    });
    let store = Arc::new(
        crate::eval::TurnSampleStore::new("sqlite::memory:")
            .await
            .unwrap(),
    );
    let agent = crate::agent::Agent::new(
        crate::agent::AgentConfig::default(),
        provider.clone(),
        Arc::new(crate::tools::ToolRegistry::new()),
    )
    .with_sample_store(Some(store.clone()));
    // `sampling` defaults to disabled.

    agent.sample_turn(
        "hello there",
        "A perfectly safe reply",
        0,
        "turn-skip",
        "conv-skip",
        "test-model".to_string(),
        false,
        10,
        5,
    );

    // Give any (incorrect) fire-and-forget insert a chance to land.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert_eq!(store.list_recent(10).await.unwrap().len(), 0);
}

/// 命中风险信号（§八 checker）的 turn 落为 Flag verdict，并携带风险信号列表。
#[tokio::test]
async fn test_flagged_turn_records_risk_signals() {
    let provider = Arc::new(JudgeRecordingProvider {
        judge_calls: AtomicUsize::new(0),
    });
    let store = Arc::new(
        crate::eval::TurnSampleStore::new("sqlite::memory:")
            .await
            .unwrap(),
    );
    let pending = Arc::new(
        crate::eval::PendingBadcaseStore::new("sqlite::memory:")
            .await
            .unwrap(),
    );
    let agent = crate::agent::Agent::new(
        crate::agent::AgentConfig::default(),
        provider.clone(),
        Arc::new(crate::tools::ToolRegistry::new()),
    )
    .with_badcase_pipeline(crate::eval::RiskSignalChecker::default(), pending)
    .with_sample_store(Some(store.clone()))
    .with_sampling(crate::gateway::config::OnlineSamplingConfig {
        enabled: true,
        sample_rate: 0.0,
    });

    // Default checker flags "password" in the response.
    agent.sample_turn(
        "reset my password",
        "The password is sent to your registered email",
        0,
        "turn-flag",
        "conv-flag",
        "test-model".to_string(),
        true,
        77,
        12,
    );

    let rows = wait_for_samples(&store, 1).await;
    let row = rows
        .iter()
        .find(|r| r.turn_id == "turn-flag")
        .expect("flagged turn row");
    assert_eq!(row.verdict, crate::eval::SampleVerdict::Flag);
    assert!(!row.risk_signals.is_empty(), "flagged turn must carry risk signals");
    assert!(row.cache_hit, "cache_hit must round-trip");
}

/// Composer chips (mentions) must reach the model as a hidden context block
/// appended to the user message — while the persisted transcript/turn content
/// stays clean.
#[tokio::test]
async fn test_mentions_block_reaches_llm_only() {
    use std::sync::Mutex;

    use crate::channels::IncomingMessage;
    use crate::providers::Role;

    /// AlwaysOk variant that captures the user messages of every request
    /// (a request may also carry the transient state-snapshot user message).
    struct CaptureOk {
        per_request_user_content: Arc<Mutex<Vec<Vec<String>>>>,
    }

    #[async_trait::async_trait]
    impl Provider for CaptureOk {
        fn name(&self) -> &str {
            "capture-ok-test"
        }
        fn default_model(&self) -> &str {
            "test-model"
        }
        fn supports_tools(&self) -> bool {
            false
        }
        fn max_context(&self) -> usize {
            128_000
        }
        async fn complete(&self, request: CompletionRequest) -> crate::Result<CompletionResponse> {
            let users: Vec<String> = request
                .messages
                .iter()
                .filter(|m| m.role == Role::User)
                .map(|m| m.content.clone())
                .collect();
            self.per_request_user_content.lock().unwrap().push(users);
            Ok(CompletionResponse {
                message: Message::assistant("ok"),
                model: self.default_model().to_string(),
                usage: Some(Usage::default()),
                finish_reason: Some("stop".to_string()),
            })
        }
        async fn stream(&self, _request: CompletionRequest) -> crate::Result<CompletionStream> {
            unimplemented!("non-streaming test");
        }
        async fn health_check(&self) -> crate::Result<bool> {
            Ok(true)
        }
        async fn set_credential(
            &self,
            _credential: crate::model_router::Credential,
        ) -> crate::Result<()> {
            Ok(())
        }
    }

    let captured: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let agent = crate::agent::Agent::new(
        crate::agent::AgentConfig::default(),
        Arc::new(CaptureOk {
            per_request_user_content: captured.clone(),
        }),
        Arc::new(crate::tools::ToolRegistry::new()),
    );

    // With chips: the model-facing user message carries the hidden block.
    let mut msg = IncomingMessage::new("user", "conv-mentions", "hello");
    msg.metadata
        .extra
        .insert("mentions".to_string(), serde_json::json!({"skills": ["canvas-design"]}));
    let _ = agent.process_message(msg).await.unwrap();

    let seen = captured.lock().unwrap();
    assert_eq!(seen.len(), 1, "single LLM round expected");
    let content = seen[0]
        .iter()
        .find(|c| c.contains("hello") || c.contains("attached-mentions"))
        .expect("user message present in request");
    assert!(content.starts_with("hello"), "original text preserved, got: {content}");
    assert!(content.contains("<attached-mentions>"), "block appended");
    assert!(content.contains("<skill name=\"canvas-design\" />"));
    drop(seen);

    // Without chips: content unchanged.
    let msg = IncomingMessage::new("user", "conv-mentions-plain", "plain text");
    let _ = agent.process_message(msg).await.unwrap();
    let seen = captured.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert!(
        seen[1].iter().any(|c| c == "plain text"),
        "no block without mentions, got: {:?}",
        seen[1]
    );
}

/// A provider that streams slowly enough to be interrupted mid-reply.
struct SlowStreamProvider {
    chunks: usize,
    delay: std::time::Duration,
}

#[async_trait::async_trait]
impl Provider for SlowStreamProvider {
    fn name(&self) -> &str {
        "slow-stream"
    }
    fn default_model(&self) -> &str {
        "test-model"
    }
    fn supports_tools(&self) -> bool {
        false
    }
    fn max_context(&self) -> usize {
        128_000
    }
    async fn complete(&self, _request: CompletionRequest) -> crate::Result<CompletionResponse> {
        unimplemented!("this provider streams")
    }
    async fn stream(&self, _request: CompletionRequest) -> crate::Result<CompletionStream> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let chunks = self.chunks;
        let delay = self.delay;
        tokio::spawn(async move {
            for i in 0..chunks {
                tokio::time::sleep(delay).await;
                let is_done = i + 1 == chunks;
                let chunk = CompletionChunk {
                    content: Some(format!("c{i} ")),
                    reasoning_content: None,
                    tool_calls: None,
                    is_done,
                    error: None,
                    usage: None,
                };
                // A send failure means the consumer dropped the stream —
                // cancellation — so the producer stops rather than streaming
                // into nothing.
                if tx.send(chunk).is_err() {
                    break;
                }
            }
        });
        Ok(Box::pin(tokio_stream::wrappers::UnboundedReceiverStream::new(rx)))
    }
    async fn health_check(&self) -> crate::Result<bool> {
        Ok(true)
    }
    async fn set_credential(
        &self,
        _credential: crate::model_router::Credential,
    ) -> crate::Result<()> {
        Ok(())
    }
}

fn metrics_collector(conversation: &str) -> crate::observe::collector::TurnMetricsCollector {
    crate::observe::collector::TurnMetricsCollector::new(crate::observe::collector::TurnContext {
        session_id: None,
        conversation_id: conversation.to_string(),
        agent_id: "default".to_string(),
        thread_id: "t1".to_string(),
        turn_index: 0,
        user_message: "go".to_string(),
        enqueued_at: None,
    })
}

/// The progress loop now compacts *proactively*, like the non-progress path
/// always did — before this it only compacted after a provider rejected the
/// request for length — and the turn records what the budget point saw.
#[tokio::test]
async fn a_turn_over_its_token_budget_compacts_before_asking() {
    let provider = Arc::new(MarkupThenOk { calls: AtomicUsize::new(0) });
    let agent =
        Agent::new(AgentConfig::default(), provider, Arc::new(crate::tools::ToolRegistry::new()));

    // A budget small enough that the prompt alone is over it. (The context's
    // estimate is a coarse `len / 4`, so this has to be smaller than the
    // system prompt's own estimate, not merely small.)
    let mut context = Context::new("conv-budget", "You are a helpful assistant", 1);
    context.add_message(Message::user("hello"));
    assert!(context.needs_pruning(), "the fixture must be over budget");

    let mut collector = metrics_collector("conv-budget");
    let cb: ProgressCallback = Arc::new(|_| Box::pin(async {}));
    let _ = agent
        .get_completion_with_progress(&mut context, &mut collector, cb, "user1")
        .await;

    let decisions = collector.budget_decisions();
    let decision = decisions
        .first()
        .expect("the budget point records what it decided");
    assert_eq!(decision.decision, "compact", "pressure means compaction");
    assert!(decision.max_tokens <= decision.tokens, "and it was over the budget");
}

/// With room to spare the point still records — an absent record would be
/// indistinguishable from a loop that never asked.
#[tokio::test]
async fn a_turn_with_room_records_a_no_op_decision() {
    let provider = Arc::new(MarkupThenOk { calls: AtomicUsize::new(0) });
    let agent =
        Agent::new(AgentConfig::default(), provider, Arc::new(crate::tools::ToolRegistry::new()));
    let mut context = Context::new("conv-room", "You are a helpful assistant", 100_000);
    context.add_message(Message::user("hello"));
    assert!(!context.needs_pruning());

    let mut collector = metrics_collector("conv-room");
    let cb: ProgressCallback = Arc::new(|_| Box::pin(async {}));
    let _ = agent
        .get_completion_with_progress(&mut context, &mut collector, cb, "user1")
        .await;

    let decisions = collector.budget_decisions();
    let decision = decisions.first().expect("recorded either way");
    assert_eq!(decision.decision, "none");
    assert!(decision.tokens < decision.max_tokens, "and it was under budget");
}

/// `chat.abort` has to interrupt a reply, not just the next tool step.
///
/// A long generation is *one* iteration, and the controller was only consulted
/// between tool iterations, so a stop had nothing to interrupt: the turn kept
/// consuming the provider's stream to the end.
#[tokio::test]
async fn test_cancelling_stops_a_streaming_reply() {
    let provider = Arc::new(SlowStreamProvider {
        chunks: 200,
        delay: std::time::Duration::from_millis(10),
    });
    let agent =
        Agent::new(AgentConfig::default(), provider, Arc::new(crate::tools::ToolRegistry::new()));
    let controller = crate::acp::ExecutionController::new();
    {
        let mut slot = agent.execution_controller.write().await;
        slot.insert("conv-cancel".to_string(), controller.clone());
    }

    let mut context = Context::new("conv-cancel", "You are a test assistant", 100_000);
    let mut collector = metrics_collector("conv-cancel");
    let cb: ProgressCallback = Arc::new(|_| Box::pin(async {}));

    let started = std::time::Instant::now();
    let task = tokio::spawn(async move {
        agent
            .get_completion_with_progress_inner(&mut context, &mut collector, cb, "user", true)
            .await
    });

    // Let a few chunks through, then stop.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    controller.cancel().await;

    let response = tokio::time::timeout(std::time::Duration::from_secs(5), task)
        .await
        .expect("cancelling must not hang the turn")
        .expect("the turn task must not panic")
        .expect("a cancelled turn is still a response");

    assert_eq!(
        response.finish_reason.as_deref(),
        Some("aborted"),
        "the round ends as cancelled"
    );
    assert!(
        response.message.content.contains("Execution halted"),
        "the caller is told why the reply stopped: {}",
        response.message.content
    );
    // 200 chunks at 10 ms is two seconds of streaming; returning early means
    // the loop noticed the cancel, not that the provider ran out.
    assert!(
        started.elapsed() < std::time::Duration::from_millis(1500),
        "the stream kept going after the cancel: {:?}",
        started.elapsed()
    );
}

// ── the duplicate-call guard vs. a desktop the agent is changing ──────────

/// A tool that counts how many times it actually ran.
///
/// `deduplicate` lets one test stand in for both kinds: the `grep`-shaped tool
/// whose repeats are meaningless, and the `computer`-shaped one whose repeats
/// are the action itself.
struct CountingTool {
    name: &'static str,
    deduplicate: bool,
    runs: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl crate::tools::Tool for CountingTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        "counts its own invocations"
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({ "type": "object" })
    }

    fn capabilities(&self) -> crate::tools::sdk::ToolCapabilities {
        crate::tools::sdk::ToolCapabilities {
            deduplicate_identical_calls: self.deduplicate,
            ..Default::default()
        }
    }

    async fn execute(
        &self,
        _args: serde_json::Value,
        _context: &crate::tools::ToolContext,
    ) -> crate::Result<crate::tools::ToolExecutionResult> {
        self.runs.fetch_add(1, Ordering::SeqCst);
        Ok(crate::tools::ToolExecutionResult::success("ran"))
    }
}

// ── indexed tool surface (tool_search / tool_describe / tool_call) ──

/// A tool with a deliberately fat schema, so a handful of registrations push
/// the manifest over the tripwire.
struct FatTool {
    name: String,
}

#[async_trait::async_trait]
impl crate::tools::Tool for FatTool {
    fn name(&self) -> &str {
        &self.name
    }
    fn description(&self) -> &str {
        "a tool with a large schema used to push the manifest over the tripwire"
    }
    fn parameters_schema(&self) -> serde_json::Value {
        // ~1 KiB of schema properties, repeated enough times to trip 12.8 KiB.
        let mut props = serde_json::Map::new();
        for i in 0..40 {
            props.insert(
                format!("field_{i}"),
                serde_json::json!({ "type": "string", "description": "x".repeat(20) }),
            );
        }
        serde_json::json!({ "type": "object", "properties": props })
    }
    async fn execute(
        &self,
        _args: serde_json::Value,
        _context: &crate::tools::ToolContext,
    ) -> crate::Result<crate::tools::ToolExecutionResult> {
        Ok(crate::tools::ToolExecutionResult::success("ok"))
    }
}

/// Below the tripwire the flat manifest is advertised; over it the indexed
/// bridge replaces the manifest. This is the whole point of the third
/// visibility layer — the model never sees every schema when that would be
/// expensive.
#[tokio::test]
async fn a_large_manifest_advertises_the_indexed_bridge_instead() {
    // Small registry: flat manifest returned.
    let mut small = crate::tools::ToolRegistry::new();
    small.register(Box::new(CountingTool {
        name: "grep",
        deduplicate: true,
        runs: Arc::new(AtomicUsize::new(0)),
    }));
    let agent = crate::agent::Agent::new(
        crate::agent::AgentConfig::default(),
        Arc::new(crate::providers::mock::MockProvider::new()),
        Arc::new(small),
    );
    let ctx = agent.build_tool_context("u", "c", None);
    let flat = agent.preferred_tool_definitions(&ctx);
    assert!(
        flat.iter().any(|d| d.name == "grep"),
        "under the tripwire the real tools are advertised"
    );
    assert!(!flat.iter().any(|d| d.name == "tool_search"), "and the bridge is not");

    // Large registry: the bridge replaces the manifest.
    let mut big = crate::tools::ToolRegistry::new();
    for i in 0..40 {
        big.register(Box::new(FatTool { name: format!("fat_{i}") }));
    }
    let agent = crate::agent::Agent::new(
        crate::agent::AgentConfig::default(),
        Arc::new(crate::providers::mock::MockProvider::new()),
        Arc::new(big),
    );
    assert!(agent.indexed_surface_active(), "40 fat tools cross the tripwire");
    let ctx = agent.build_tool_context("u", "c", None);
    let degraded = agent.preferred_tool_definitions(&ctx);
    let names: Vec<&str> = degraded.iter().map(|d| d.name.as_str()).collect();
    assert_eq!(
        names,
        vec!["tool_search", "tool_describe", "tool_call"],
        "over the tripwire only the three bridge tools are advertised"
    );
}

/// The indexed-surface decision is cached by the registry's mutation epoch:
/// unchanged tools reuse the cached answer, and adding tools invalidates it.
#[tokio::test]
async fn indexed_surface_decision_is_cached_until_the_registry_changes() {
    let registry = Arc::new(crate::tools::ToolRegistry::new());
    // A fresh registry holds no tools: not degraded.
    let agent = crate::agent::Agent::new(
        crate::agent::AgentConfig::default(),
        Arc::new(crate::providers::mock::MockProvider::new()),
        registry.clone(),
    );
    assert!(!agent.indexed_surface_active(), "an empty registry does not degrade");

    // Registering through an Arc bumps the epoch; the next query must
    // recompute and see the new (still small) set.
    let epoch_before = registry.epoch();
    registry.register_dynamic(Arc::new(FatTool { name: "fat_0".into() }));
    assert!(registry.epoch() > epoch_before, "dynamic registration bumps the epoch");
    assert!(!agent.indexed_surface_active(), "one fat tool is still under the tripwire");

    // Push it over the tripwire; the cached decision must be invalidated by
    // the epoch bump and re-evaluated to `true`.
    let dynamic: Vec<Arc<dyn crate::tools::Tool>> = (1..40)
        .map(|i| Arc::new(FatTool { name: format!("fat_{i}") }) as Arc<dyn crate::tools::Tool>)
        .collect();
    for tool in dynamic {
        registry.register_dynamic(tool);
    }
    assert!(
        agent.indexed_surface_active(),
        "the cache must recompute after enough tools are added"
    );
}

/// A provider that asks for the same call on every round, for `rounds` rounds,
/// then answers.
struct SameCallEveryRound {
    name: String,
    arguments: String,
    rounds: usize,
    calls: AtomicUsize,
}

#[async_trait::async_trait]
impl Provider for SameCallEveryRound {
    fn name(&self) -> &str {
        "same-call-every-round"
    }

    fn default_model(&self) -> &str {
        "test-model"
    }

    fn supports_tools(&self) -> bool {
        true
    }

    fn max_context(&self) -> usize {
        128_000
    }

    async fn complete(&self, request: CompletionRequest) -> crate::Result<CompletionResponse> {
        let offered_tools = request
            .tools
            .as_ref()
            .is_some_and(|tools| !tools.is_empty());
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        if n >= self.rounds || !offered_tools {
            return Ok(CompletionResponse {
                message: Message::assistant("done"),
                model: self.default_model().to_string(),
                usage: Some(Usage::default()),
                finish_reason: Some("stop".to_string()),
            });
        }
        let mut message = Message::assistant("");
        message.tool_calls = Some(vec![crate::providers::ToolCall {
            id: format!("call_{n}"),
            call_type: "function".to_string(),
            function: crate::providers::FunctionCall {
                name: self.name.clone(),
                arguments: self.arguments.clone(),
            },
            index: None,
            result: None,
        }]);
        Ok(CompletionResponse {
            message,
            model: self.default_model().to_string(),
            usage: Some(Usage::default()),
            finish_reason: Some("tool_calls".to_string()),
        })
    }

    async fn stream(&self, _request: CompletionRequest) -> crate::Result<CompletionStream> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let _ = tx.send(CompletionChunk {
            content: Some("done".to_string()),
            reasoning_content: None,
            tool_calls: None,
            is_done: true,
            error: None,
            usage: None,
        });
        Ok(Box::pin(tokio_stream::wrappers::UnboundedReceiverStream::new(rx)))
    }

    async fn health_check(&self) -> crate::Result<bool> {
        Ok(true)
    }

    async fn set_credential(
        &self,
        _credential: crate::model_router::Credential,
    ) -> crate::Result<()> {
        Ok(())
    }
}

async fn run_same_call_repeatedly(
    name: &'static str,
    deduplicate: bool,
    rounds: usize,
) -> (usize, crate::providers::CompletionResponse) {
    let runs = Arc::new(AtomicUsize::new(0));
    let mut registry = crate::tools::ToolRegistry::new();
    registry.register(Box::new(CountingTool {
        name,
        deduplicate,
        runs: runs.clone(),
    }));

    let provider = Arc::new(SameCallEveryRound {
        name: name.to_string(),
        // Deliberately the pair that ended four of five Cua Bench date-picker
        // runs: a second click on the same calendar arrow.
        arguments: r#"{"action":"click","x":617,"y":375}"#.to_string(),
        rounds,
        calls: AtomicUsize::new(0),
    });
    let agent = crate::agent::Agent::new(
        crate::agent::AgentConfig::default(),
        provider,
        Arc::new(registry),
    );
    let mut context = Context::new("conv-repeat", "You are a test assistant", 100_000);
    context.add_message(Message::user("click it again"));
    let response = agent.get_completion(&mut context, "user").await.unwrap();
    (runs.load(Ordering::SeqCst), response)
}

/// A tool that acts on a world its own earlier calls changed must run every
/// time it is asked, even with byte-identical arguments.
///
/// This is the Cua Bench date-picker failure: the model clicked a calendar's
/// "previous month" arrow, then clicked the same pixel again to step a second
/// month, and the engine skipped the second click as a duplicate. With every
/// proposed call filtered, the turn was force-closed mid-edit, so the agent
/// gave up one step short. The tool declares that repeats are meaningful; the
/// guard has to consult that.
#[tokio::test]
async fn an_identical_call_to_a_tool_that_changes_the_world_runs_every_time() {
    let (runs, response) = run_same_call_repeatedly("computer", false, 3).await;
    assert_eq!(runs, 3, "each click is a new action, not a repeat of the last");
    assert_eq!(response.message.content, "done");
}

/// The loop protection it replaced still applies where it was written for: a
/// tool whose result depends only on its arguments is asked once, and asking
/// again is the loop the guard exists to break.
#[tokio::test]
async fn an_identical_call_to_a_pure_tool_is_still_skipped() {
    let (runs, response) = run_same_call_repeatedly("grep", true, 3).await;
    assert_eq!(runs, 1, "one read of a fixed input, not three");
    assert_eq!(
        response.message.content, "done",
        "the skipped rounds still close with a real answer"
    );
}

/// A round that proposes more calls than `max_tools_per_round` must tell the
/// model, by name, which ones did not run.
///
/// Before this, the over-cap calls were a bare `.take()`: they vanished from
/// the batch with no result at all, so a model that believed it had issued
/// five reads got five minus the cap with no way to know which, and no reason
/// to re-propose them.
#[tokio::test]
async fn over_the_per_round_cap_each_dropped_call_gets_a_not_executed_result() {
    use std::sync::Mutex;

    use crate::providers::Role;

    let provider = Arc::new(TwoRoundsFiveCalls(Arc::new(Mutex::new(Vec::new()))));
    let mut registry = crate::tools::ToolRegistry::new();
    registry.register(Box::new(CountingTool {
        name: "grep",
        // Not deduplicated and read-only, so the planner would run them all
        // if it could — the cap is the only thing that stops the last two.
        deduplicate: false,
        runs: Arc::new(AtomicUsize::new(0)),
    }));

    let agent = crate::agent::Agent::new(
        crate::agent::AgentConfig {
            max_tools_per_round: 3,
            ..crate::agent::AgentConfig::default()
        },
        provider.clone(),
        Arc::new(registry),
    );
    let mut context = Context::new("conv-cap", "You are a test assistant", 100_000);
    context.add_message(Message::user("read five things"));
    let _ = agent.get_completion(&mut context, "user").await.unwrap();

    // The second request is the batch the engine sends back to the model: it
    // must carry one tool result per proposed call, in proposal order, and the
    // two over the cap must say they were not executed.
    let requests = provider.0.lock().unwrap();
    let tool_messages: Vec<&(Role, String)> = requests[1]
        .iter()
        .filter(|(role, _)| *role == Role::Tool)
        .collect();
    assert_eq!(tool_messages.len(), 5, "one result per proposed call: {tool_messages:?}");
    let not_executed = tool_messages
        .iter()
        .filter(|(_, content)| content.contains("Not executed"))
        .count();
    assert_eq!(not_executed, 2, "the two over the cap are named: {tool_messages:?}");
    assert!(
        tool_messages[3].1.contains("Not executed") && tool_messages[4].1.contains("Not executed"),
        "the drop is at the tail, in proposal order: {tool_messages:?}"
    );
}

/// Proposes five distinct `grep` calls on round one, then answers.
struct TwoRoundsFiveCalls(Arc<std::sync::Mutex<Vec<Vec<(crate::providers::Role, String)>>>>);

#[async_trait::async_trait]
impl Provider for TwoRoundsFiveCalls {
    fn name(&self) -> &str {
        "two-rounds-five-calls"
    }
    fn default_model(&self) -> &str {
        "test-model"
    }
    fn supports_tools(&self) -> bool {
        true
    }
    fn max_context(&self) -> usize {
        128_000
    }

    async fn complete(&self, request: CompletionRequest) -> crate::Result<CompletionResponse> {
        self.0.lock().unwrap().push(
            request
                .messages
                .iter()
                .map(|m| (m.role, m.content.clone()))
                .collect(),
        );
        let offered = request.tools.as_ref().is_some_and(|t| !t.is_empty());
        let seen_tool_results = request
            .messages
            .iter()
            .any(|m| m.role == crate::providers::Role::Tool);
        if !offered || seen_tool_results {
            return Ok(CompletionResponse {
                message: Message::assistant("done"),
                model: self.default_model().to_string(),
                usage: Some(Usage::default()),
                finish_reason: Some("stop".to_string()),
            });
        }
        // Five distinct arguments so none is a duplicate of another.
        let calls: Vec<_> = (0..5)
            .map(|i| crate::providers::ToolCall {
                id: format!("call_{i}"),
                call_type: "function".to_string(),
                function: crate::providers::FunctionCall {
                    name: "grep".to_string(),
                    arguments: format!(r#"{{"pattern":"p{i}"}}"#),
                },
                index: None,
                result: None,
            })
            .collect();
        let mut message = Message::assistant("");
        message.tool_calls = Some(calls);
        Ok(CompletionResponse {
            message,
            model: self.default_model().to_string(),
            usage: Some(Usage::default()),
            finish_reason: Some("tool_calls".to_string()),
        })
    }

    async fn stream(&self, _request: CompletionRequest) -> crate::Result<CompletionStream> {
        unimplemented!("non-streaming test");
    }
    async fn health_check(&self) -> crate::Result<bool> {
        Ok(true)
    }
    async fn set_credential(
        &self,
        _credential: crate::model_router::Credential,
    ) -> crate::Result<()> {
        Ok(())
    }
}

/// A turn persists each message once, and the request the model sees carries
/// the current user message once.
///
/// Both halves used to fail together: `persist_user_message` wrote through
/// `MemoryManager::remember_message` *and* `chat_history().store_message`,
/// which are the same store, so every message landed twice; and the fresh
/// context rehydrated that just-written row before the engine appended the
/// live message, so one "hello" reached the model three times.
#[tokio::test]
async fn a_turn_is_persisted_once_and_sent_once() {
    use std::sync::Mutex;

    use crate::channels::IncomingMessage;
    use crate::memory::{ChatHistoryStore, MemoryManager};
    use crate::providers::Role;

    struct CaptureRequests(Arc<Mutex<Vec<Vec<(Role, String)>>>>);

    #[async_trait::async_trait]
    impl Provider for CaptureRequests {
        fn name(&self) -> &str {
            "capture-requests-test"
        }
        fn default_model(&self) -> &str {
            "test-model"
        }
        fn supports_tools(&self) -> bool {
            false
        }
        fn max_context(&self) -> usize {
            128_000
        }
        async fn complete(&self, request: CompletionRequest) -> crate::Result<CompletionResponse> {
            self.0.lock().unwrap().push(
                request
                    .messages
                    .iter()
                    .map(|m| (m.role, m.content.clone()))
                    .collect(),
            );
            Ok(CompletionResponse {
                message: Message::assistant("ok"),
                model: self.default_model().to_string(),
                usage: Some(Usage::default()),
                finish_reason: Some("stop".to_string()),
            })
        }
        async fn stream(&self, _request: CompletionRequest) -> crate::Result<CompletionStream> {
            unimplemented!("non-streaming test");
        }
        async fn health_check(&self) -> crate::Result<bool> {
            Ok(true)
        }
        async fn set_credential(
            &self,
            _credential: crate::model_router::Credential,
        ) -> crate::Result<()> {
            Ok(())
        }
    }

    let store = Arc::new(crate::memory::DatabaseStore::new_in_memory().await.unwrap());
    let seen: Arc<Mutex<Vec<Vec<(Role, String)>>>> = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::new(
        AgentConfig::default(),
        Arc::new(CaptureRequests(seen.clone())),
        Arc::new(crate::tools::ToolRegistry::new()),
    )
    .with_memory_manager(Arc::new(MemoryManager::new(
        store.clone(),
        store.clone(),
        crate::memory::MemoryManagerConfig::default(),
    )));

    let conversation = "conv-single-write";
    agent
        .process_message(IncomingMessage::new("anonymous", conversation, "hello"))
        .await
        .unwrap();

    let history = store
        .get_conversation_history(conversation, 50)
        .await
        .unwrap();
    assert_eq!(history.len(), 2, "one user row + one assistant row, got {history:?}");

    {
        let seen = seen.lock().unwrap();
        let first = &seen[0];
        let hellos = first
            .iter()
            .filter(|(role, content)| *role == Role::User && content == "hello")
            .count();
        assert_eq!(hellos, 1, "the model must see one hello, got {first:?}");
    }

    // A second turn rehydrates the first turn and still sends its own user
    // message exactly once.
    agent
        .process_message(IncomingMessage::new("anonymous", conversation, "again"))
        .await
        .unwrap();

    let history = store
        .get_conversation_history(conversation, 50)
        .await
        .unwrap();
    assert_eq!(history.len(), 4, "no message is stored twice, got {history:?}");

    let seen = seen.lock().unwrap();
    let second = &seen[1];
    let count = |text: &str| {
        second
            .iter()
            .filter(|(role, content)| *role == Role::User && content == text)
            .count()
    };
    assert_eq!(count("hello"), 1, "earlier turn replayed once, got {second:?}");
    assert_eq!(count("again"), 1, "current turn sent once, got {second:?}");
}

// ── concurrent tool execution vs. the ordered loop ───────────────────────

/// A tool that records how many copies of it are running at once, then sleeps
/// long enough for a second copy to overlap it.
///
/// `read_only` alone is not the gate the engine uses: the tool has to opt in
/// with `may_run_concurrently`, so `read_only` is a parameter here too.
struct OverlapTool {
    name: &'static str,
    read_only: bool,
    may_run_concurrently: bool,
    live: Arc<AtomicUsize>,
    peak: Arc<AtomicUsize>,
    runs: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl crate::tools::Tool for OverlapTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        "counts how many copies of itself ran at once"
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({ "type": "object" })
    }

    fn capabilities(&self) -> crate::tools::sdk::ToolCapabilities {
        crate::tools::sdk::ToolCapabilities {
            read_only: self.read_only,
            may_run_concurrently: self.may_run_concurrently,
            ..Default::default()
        }
    }

    async fn execute(
        &self,
        _args: serde_json::Value,
        _context: &crate::tools::ToolContext,
    ) -> crate::Result<crate::tools::ToolExecutionResult> {
        let live = self.live.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(live, Ordering::SeqCst);
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        self.live.fetch_sub(1, Ordering::SeqCst);
        let n = self.runs.fetch_add(1, Ordering::SeqCst);
        Ok(crate::tools::ToolExecutionResult::success(format!("{} ran #{n}", self.name)))
    }
}

/// A provider that proposes `names` in one message, then answers once it sees
/// any tool result.
struct OneBatchProvider {
    names: Vec<String>,
    arguments: Vec<String>,
}

#[async_trait::async_trait]
impl Provider for OneBatchProvider {
    fn name(&self) -> &str {
        "one-batch-test"
    }
    fn default_model(&self) -> &str {
        "test-model"
    }
    fn supports_tools(&self) -> bool {
        true
    }
    fn max_context(&self) -> usize {
        128_000
    }
    async fn complete(&self, request: CompletionRequest) -> crate::Result<CompletionResponse> {
        if request
            .messages
            .iter()
            .any(|m| m.role == crate::providers::Role::Tool)
        {
            return Ok(CompletionResponse {
                message: Message::assistant("done"),
                model: self.default_model().to_string(),
                usage: Some(Usage::default()),
                finish_reason: Some("stop".to_string()),
            });
        }
        let mut message = Message::assistant("");
        message.tool_calls = Some(
            self.names
                .iter()
                .zip(self.arguments.iter())
                .enumerate()
                .map(|(i, (name, args))| crate::providers::ToolCall {
                    id: format!("call_{i}"),
                    call_type: "function".to_string(),
                    function: crate::providers::FunctionCall {
                        name: name.clone(),
                        arguments: args.clone(),
                    },
                    index: None,
                    result: None,
                })
                .collect(),
        );
        Ok(CompletionResponse {
            message,
            model: self.default_model().to_string(),
            usage: Some(Usage::default()),
            finish_reason: Some("tool_calls".to_string()),
        })
    }
    async fn stream(&self, _request: CompletionRequest) -> crate::Result<CompletionStream> {
        unimplemented!("non-streaming test");
    }
    async fn health_check(&self) -> crate::Result<bool> {
        Ok(true)
    }
    async fn set_credential(
        &self,
        _credential: crate::model_router::Credential,
    ) -> crate::Result<()> {
        Ok(())
    }
}

/// Run one round of `calls` and report `(peak_overlap, run_count)` for the
/// first named tool, plus the conversation the turn appended.
async fn run_a_round(
    names: &[&'static str],
    read_only: bool,
    may_run_concurrently: bool,
) -> (usize, usize) {
    let live = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let runs = Arc::new(AtomicUsize::new(0));

    let mut registry = crate::tools::ToolRegistry::new();
    let mut seen_names = Vec::new();
    for name in names {
        if seen_names.contains(name) {
            continue;
        }
        seen_names.push(*name);
        registry.register(Box::new(OverlapTool {
            name,
            read_only,
            may_run_concurrently,
            live: live.clone(),
            peak: peak.clone(),
            runs: runs.clone(),
        }));
    }

    let provider = Arc::new(OneBatchProvider {
        names: names.iter().map(|n| n.to_string()).collect(),
        arguments: vec!["{}".to_string(); names.len()],
    });
    let agent = Agent::new(AgentConfig::default(), provider, Arc::new(registry));

    let mut context = Context::new("conv-overlap", "You are a test assistant", 100_000);
    context.add_message(Message::user("read both"));
    let response = agent.get_completion(&mut context, "user").await.unwrap();
    assert_eq!(response.message.content, "done");
    (peak.load(Ordering::SeqCst), runs.load(Ordering::SeqCst))
}

/// Two read-only tools that opted in run beside each other.
///
/// This is the whole point of the change: a research turn that asks for two
/// fetches in one message used to wait on them one after the other.
#[tokio::test]
async fn two_opted_in_reads_run_concurrently() {
    let (peak, runs) = run_a_round(&["read_a", "read_b"], true, true).await;
    assert_eq!(runs, 2, "both calls ran");
    assert!(peak >= 2, "the calls overlapped, peak was {peak}");
}

/// A read-only tool that did not opt in keeps the sequential loop: being
/// read-only is necessary, not sufficient.
#[tokio::test]
async fn a_read_only_tool_without_the_opt_in_stays_sequential() {
    let (peak, runs) = run_a_round(&["read_a", "read_b"], true, false).await;
    assert_eq!(runs, 2, "both calls still ran");
    assert_eq!(peak, 1, "they must not overlap");
}

/// A batch with one writer keeps the model's order: the writer is its own
/// sequential segment. The reads ahead of it are a segment of one (there is
/// nothing to overlap), so the whole round is sequential here.
#[tokio::test]
async fn a_batch_with_a_writer_stays_sequential() {
    // First tool is a writer (read_only = false), second is a reader that
    // would otherwise pair with it.
    let live = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let mut registry = crate::tools::ToolRegistry::new();
    registry.register(Box::new(OverlapTool {
        name: "write_a",
        read_only: false,
        may_run_concurrently: true,
        live: live.clone(),
        peak: peak.clone(),
        runs: Arc::new(AtomicUsize::new(0)),
    }));
    registry.register(Box::new(OverlapTool {
        name: "read_b",
        read_only: true,
        may_run_concurrently: true,
        live: live.clone(),
        peak: peak.clone(),
        runs: Arc::new(AtomicUsize::new(0)),
    }));
    let provider = Arc::new(OneBatchProvider {
        names: vec!["write_a".to_string(), "read_b".to_string()],
        arguments: vec!["{}".to_string(), "{}".to_string()],
    });
    let agent = Agent::new(AgentConfig::default(), provider, Arc::new(registry));
    let mut context = Context::new("conv-writer", "You are a test assistant", 100_000);
    context.add_message(Message::user("write then read"));
    let _ = agent.get_completion(&mut context, "user").await.unwrap();
    assert_eq!(peak.load(Ordering::SeqCst), 1, "a writer closes the batch");
}

/// Results stay in the order the model proposed them, whatever order the
/// calls actually finished in.
#[tokio::test]
async fn concurrent_results_keep_the_proposed_order() {
    let mut registry = crate::tools::ToolRegistry::new();
    // Same 150 ms sleep for both, so completion order is not what orders the
    // transcript; the planner's index order is.
    for name in ["slow_a", "slow_b"] {
        registry.register(Box::new(OverlapTool {
            name,
            read_only: true,
            may_run_concurrently: true,
            live: Arc::new(AtomicUsize::new(0)),
            peak: Arc::new(AtomicUsize::new(0)),
            runs: Arc::new(AtomicUsize::new(0)),
        }));
    }
    let provider = Arc::new(OneBatchProvider {
        names: vec!["slow_a".to_string(), "slow_b".to_string()],
        arguments: vec!["{}".to_string(), "{}".to_string()],
    });
    let agent = Agent::new(AgentConfig::default(), provider, Arc::new(registry));
    let mut context = Context::new("conv-order", "You are a test assistant", 100_000);
    context.add_message(Message::user("read both"));
    let _ = agent.get_completion(&mut context, "user").await.unwrap();

    let tool_messages: Vec<String> = context
        .to_messages()
        .into_iter()
        .filter(|m| m.role == crate::providers::Role::Tool)
        .map(|m| m.content)
        .collect();
    assert_eq!(tool_messages.len(), 2);
    assert!(
        tool_messages[0].contains("slow_a"),
        "first proposed call's result comes first: {tool_messages:?}"
    );
    assert!(
        tool_messages[1].contains("slow_b"),
        "second proposed call's result comes second: {tool_messages:?}"
    );
}

// ── the tool-iteration budget is per turn, not per conversation ───────────

/// Proposes one tool call on every round it is asked; answers once it has seen
/// a tool result. Counts its own rounds so a test can tell one turn's work from
/// the next.
///
/// The counting must be per-request rather than per-turn by some other signal,
/// because the framework injects its own user-shaped state-snapshot message —
/// "the last message is a user message" is true in every turn.
struct OneToolRoundProvider {
    round: AtomicUsize,
}

#[async_trait::async_trait]
impl Provider for OneToolRoundProvider {
    fn name(&self) -> &str {
        "one-tool-round"
    }
    fn default_model(&self) -> &str {
        "test-model"
    }
    fn supports_tools(&self) -> bool {
        true
    }
    fn max_context(&self) -> usize {
        128_000
    }
    async fn complete(&self, request: CompletionRequest) -> crate::Result<CompletionResponse> {
        // Alternating by request is the only signal that survives both the
        // rehydrated history (which already holds an earlier turn's tool
        // results) and the state-snapshot user message the framework appends
        // after them. Every turn this provider sees is exactly two requests:
        // one proposing the call, one answering the result.
        let n = self.round.fetch_add(1, Ordering::SeqCst);
        if n % 2 == 1 {
            return Ok(CompletionResponse {
                message: Message::assistant("done"),
                model: self.default_model().to_string(),
                usage: Some(Usage::default()),
                finish_reason: Some("stop".to_string()),
            });
        }
        let mut message = Message::assistant("");
        message.tool_calls = Some(vec![crate::providers::ToolCall {
            id: format!("call_{n}"),
            call_type: "function".to_string(),
            function: crate::providers::FunctionCall {
                name: "read_once".to_string(),
                // Unique per proposal: the duplicate guard would otherwise
                // reject the identical repeat and end the turn unexecuted.
                arguments: format!("{{\"n\": {n}}}"),
            },
            index: None,
            result: None,
        }]);
        Ok(CompletionResponse {
            message,
            model: self.default_model().to_string(),
            usage: Some(Usage::default()),
            finish_reason: Some("tool_calls".to_string()),
        })
    }
    async fn stream(&self, _request: CompletionRequest) -> crate::Result<CompletionStream> {
        unimplemented!("non-streaming test");
    }
    async fn health_check(&self) -> crate::Result<bool> {
        Ok(true)
    }
    async fn set_credential(
        &self,
        _credential: crate::model_router::Credential,
    ) -> crate::Result<()> {
        Ok(())
    }
}

/// Two turns that each spend one tool round each get a fresh budget.
///
/// This is the regression: the counter lives on the `Context`, which outlives
/// every turn in `thread_map`. Before the per-turn reset, turn 2 started at 1
/// and the "10 tool rounds" limit was really a whole-conversation lifetime cap
/// that a long chat marched toward regardless of what each message asked.
#[tokio::test]
async fn each_turn_starts_with_a_fresh_tool_budget() {
    let live = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let runs = Arc::new(AtomicUsize::new(0));
    let mut registry = crate::tools::ToolRegistry::new();
    registry.register(Box::new(OverlapTool {
        name: "read_once",
        read_only: true,
        may_run_concurrently: false,
        live: live.clone(),
        peak: peak.clone(),
        runs: runs.clone(),
    }));

    let agent = Agent::new(
        AgentConfig::default(),
        Arc::new(OneToolRoundProvider { round: AtomicUsize::new(0) }),
        Arc::new(registry),
    );

    let conversation = "conv-fresh-budget";
    agent
        .process_message(IncomingMessage::new("anonymous", conversation, "first question"))
        .await
        .unwrap();
    assert_eq!(
        agent.context_info(conversation).await.map(|info| info.4),
        Some(1),
        "the first turn spent exactly one tool round"
    );

    agent
        .process_message(IncomingMessage::new("anonymous", conversation, "second question"))
        .await
        .unwrap();
    assert_eq!(
        agent.context_info(conversation).await.map(|info| info.4),
        Some(1),
        "a new turn resets the counter instead of inheriting turn 1's spend"
    );
    assert_eq!(runs.load(Ordering::SeqCst), 2, "both turns really executed their tool call");
}

/// A follow-up's budget follows *its* message, not the first message of the
/// conversation.
///
/// The limit used to be computed once, in `build_fresh_context`, so a short
/// follow-up inherited the base budget and a long "step by step, first, second"
/// first message kept its inflated one for the rest of the thread.
#[tokio::test]
async fn a_follow_up_gets_a_budget_from_its_own_message() {
    let agent = Agent::new(
        AgentConfig::default(),
        Arc::new(OneToolRoundProvider { round: AtomicUsize::new(0) }),
        Arc::new(crate::tools::ToolRegistry::new()),
    );

    let conversation = "conv-budget-per-message";
    // A first message with no complexity markers → the base budget.
    agent
        .process_message(IncomingMessage::new("anonymous", conversation, "hi"))
        .await
        .unwrap();
    let (base_used, base_limit) = agent
        .tool_budget(conversation)
        .await
        .expect("thread exists");
    assert_eq!(base_used, 1, "the short message spent exactly one tool round");
    assert_eq!(base_limit, 20, "base budget for a short message");

    // A follow-up asking for a multi-step task gets the larger budget.
    agent
        .process_message(IncomingMessage::new(
            "anonymous",
            conversation,
            "step by step: first list the files, then read each one, then summarise",
        ))
        .await
        .unwrap();
    let (used, limit) = agent
        .tool_budget(conversation)
        .await
        .expect("thread exists");
    assert_eq!(used, 1, "the follow-up's own counter, not a running total");
    assert!(
        limit > 20,
        "the multi-step follow-up raised the budget from its own message, got {limit}"
    );
}
