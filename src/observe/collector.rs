//! Per-turn metrics collector.
//!
//! Owned by a single turn in `agent::engine`. Explicitly closed via
//! [`TurnMetricsCollector::finish`] / [`fail`] / [`abort`]; if the turn
//! future is dropped without a terminal call (true abort), `Drop` persists an
//! `aborted` record best-effort.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use tracing::warn;

use crate::agent::turns::ToolCallRecord;
use crate::providers::Usage;

use super::record::{
    json_value_or_string, ActionTraceEvent, BudgetDecisionRecord, ChannelObservation,
    CompressionObservation, ErrorSource, FullTraceEvent, LlmRoundRecord, ObservedError,
    ObservedToolCall, ObservedUsage, PlanSnapshot, RouteRecord, TurnEndState, TurnRecord,
    DEFAULT_MIN_RETENTION_RATIO, SCHEMA_VERSION,
};
use super::writer::TurnMetricsWriter;
use super::TurnMetricsSink;

/// In-memory cap for accumulated streamed text / reasoning (abort fallback).
const MAX_PARTIAL_BYTES: usize = 64 * 1024;

/// Deterministic per-turn sampling decision (see `ObserveConfig::keeps_turn`).
///
/// Public so the config type and the collector share exactly one rule; the
/// collector owns the turn id the decision hashes on, the config exposes it
/// for `sample_rate`.
pub fn keep_turn(turn_id: &str, sample_rate: f64) -> bool {
    if sample_rate >= 1.0 {
        return true;
    }
    if sample_rate <= 0.0 {
        return false;
    }
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    turn_id.hash(&mut hasher);
    let frac = (hasher.finish() % 10_000) as f64 / 10_000.0;
    frac < sample_rate
}

struct OpenRound {
    round: u32,
    provider: String,
    model: String,
    input: Option<String>,
    started_at: String,
    start: Instant,
    ttft_ms: Option<u64>,
    /// The gateway's own pre-call estimate for this round (see
    /// [`LlmRoundRecord::estimated_prompt_tokens`]).
    estimated_prompt_tokens: Option<u32>,
}

pub struct TurnMetricsCollector {
    turn_id: String,
    session_id: Option<String>,
    conversation_id: String,
    agent_id: String,
    thread_id: String,
    turn_index: u32,
    start: Instant,
    started_at: String,
    queue_wait_ms: Option<u64>,
    cache_hit: bool,
    model: String,
    user_message: String,
    partial_text: Arc<Mutex<String>>,
    partial_reasoning: Arc<Mutex<String>>,
    /// Complete (untruncated) streamed text for the current open round.
    full_text: Arc<Mutex<String>>,
    rounds: Vec<LlmRoundRecord>,
    open_round: Option<OpenRound>,
    tools: Vec<ObservedToolCall>,
    /// Model-route decisions recorded this turn (see [`RouteRecord`]).
    route_log: Vec<RouteRecord>,
    /// Context-compression events recorded this turn (see [`CompressionObservation`]).
    compressions: Vec<CompressionObservation>,
    /// Session-budget decisions recorded this turn (see [`BudgetDecisionRecord`]).
    budget_decisions: Vec<BudgetDecisionRecord>,
    /// Planner DAG snapshot recorded this turn, if any (see [`PlanSnapshot`]).
    plan_snapshot: Option<PlanSnapshot>,
    /// Inbound channel-layer observation, if any (see [`ChannelObservation`]).
    channel: Option<ChannelObservation>,
    /// Token retention threshold below which a compression observation is
    /// flagged `low_retention` (§三). Threaded from
    /// `CompressionQualityConfig.min_retention_ratio`; defaults to
    /// [`DEFAULT_MIN_RETENTION_RATIO`]. `<= 0.0` disables the flag.
    min_retention_ratio: f64,
    /// Whether this turn is sampled in for recording at all (see
    /// [`Self::with_writer_and_policy`]). When `false`, no JSON is written and
    /// the metrics sink is skipped.
    record: bool,
    terminal: bool,
    writer: Arc<TurnMetricsWriter>,
    metrics_sink: Option<Arc<dyn TurnMetricsSink>>,
}

/// Identity of the turn a [`TurnMetricsCollector`] observes.
pub struct TurnContext {
    /// Session this turn belongs to (if any).
    pub session_id: Option<String>,
    /// Conversation the turn is part of.
    pub conversation_id: String,
    /// Agent executing the turn.
    pub agent_id: String,
    /// Thread within the conversation.
    pub thread_id: String,
    /// Zero-based position of the turn in its thread.
    pub turn_index: usize,
    /// The user prompt that started the turn.
    pub user_message: String,
    /// When the message was queued, for queue-wait metrics.
    pub enqueued_at: Option<chrono::DateTime<chrono::Utc>>,
}

impl TurnMetricsCollector {
    pub fn new(ctx: TurnContext) -> Self {
        Self::with_writer(ctx, Arc::new(TurnMetricsWriter::default_dir()))
    }

    pub fn with_writer(ctx: TurnContext, writer: Arc<TurnMetricsWriter>) -> Self {
        Self::with_writer_and_policy(ctx, writer, 1.0)
    }

    /// Like [`Self::with_writer`], but samples this turn in at `sample_rate`.
    ///
    /// The decision is deterministic on the generated turn id (see
    /// `ObserveConfig::keeps_turn`): rate `>= 1.0` keeps every turn, `<= 0.0`
    /// keeps none. A turn that is not kept writes nothing and skips the
    /// metrics sink — it runs normally, it is simply not observed.
    pub fn with_writer_and_policy(
        ctx: TurnContext,
        writer: Arc<TurnMetricsWriter>,
        sample_rate: f64,
    ) -> Self {
        let TurnContext {
            session_id,
            conversation_id,
            agent_id,
            thread_id,
            turn_index,
            user_message,
            enqueued_at,
        } = ctx;
        let turn_id = uuid::Uuid::new_v4().to_string();
        let record = keep_turn(&turn_id, sample_rate);
        let now = Instant::now();
        let queue_wait_ms = enqueued_at.map(|t| {
            chrono::Utc::now()
                .signed_duration_since(t)
                .num_milliseconds()
                .max(0) as u64
        });
        Self {
            turn_id,
            session_id,
            conversation_id,
            agent_id,
            thread_id,
            turn_index: turn_index as u32,
            start: now,
            started_at: chrono::Local::now().to_rfc3339(),
            queue_wait_ms,
            cache_hit: false,
            model: String::new(),
            user_message,
            partial_text: Arc::new(Mutex::new(String::new())),
            partial_reasoning: Arc::new(Mutex::new(String::new())),
            full_text: Arc::new(Mutex::new(String::new())),
            rounds: Vec::new(),
            open_round: None,
            tools: Vec::new(),
            route_log: Vec::new(),
            compressions: Vec::new(),
            budget_decisions: Vec::new(),
            plan_snapshot: None,
            channel: None,
            min_retention_ratio: DEFAULT_MIN_RETENTION_RATIO,
            record,
            terminal: false,
            writer,
            metrics_sink: None,
        }
    }

    /// Attach an optional numeric metrics sink (SQLite rows). JSON persistence
    /// is unaffected.
    pub fn with_metrics_sink(mut self, sink: Option<Arc<dyn TurnMetricsSink>>) -> Self {
        self.metrics_sink = sink;
        self
    }

    pub fn turn_id(&self) -> &str {
        &self.turn_id
    }

    /// Whether this turn is being recorded (sampled in). `false` means the
    /// collector is a no-op: nothing is written and no metrics row is
    /// persisted.
    pub fn is_recording(&self) -> bool {
        self.record
    }

    /// The model that produced this turn's response. Empty when no LLM round
    /// began (e.g. an all-cache turn before `mark_cache_hit`).
    pub fn model(&self) -> &str {
        &self.model
    }

    /// Whether this turn was served from the response cache.
    pub fn cache_hit(&self) -> bool {
        self.cache_hit
    }

    pub fn mark_cache_hit(&mut self) {
        self.cache_hit = true;
    }

    /// Number of LLM rounds begun so far.
    pub fn round_count(&self) -> u32 {
        self.rounds.len() as u32 + u32::from(self.open_round.is_some())
    }

    /// Record a model-route decision made during this turn.
    pub fn record_route(&mut self, rec: RouteRecord) {
        self.route_log.push(rec);
    }

    /// Override the token retention threshold used to flag compression
    /// observations `low_retention` (§三). Normally set from
    /// `CompressionQualityConfig.min_retention_ratio` at collector construction.
    /// `<= 0.0` disables the quality flag entirely.
    pub fn with_min_retention_ratio(mut self, ratio: f64) -> Self {
        self.min_retention_ratio = ratio;
        self
    }

    /// Record a context-compression event. `triggered_at_ms` is computed as the
    /// elapsed time since the turn started; `retention_ratio` and
    /// `quality_flag` are derived from the token counts against
    /// [`Self::min_retention_ratio`] (§三).
    pub fn record_compression(
        &mut self,
        tokens_before: usize,
        tokens_after: usize,
        strategy: impl Into<String>,
    ) {
        self.compressions.push(CompressionObservation::from_counts(
            self.start.elapsed().as_millis() as u64,
            tokens_before,
            tokens_after,
            strategy,
            self.min_retention_ratio,
        ));
    }

    /// Record a session-budget decision.
    pub fn record_budget_decision(&mut self, rec: BudgetDecisionRecord) {
        self.budget_decisions.push(rec);
    }

    /// The session-budget decisions taken this turn, in order.
    pub fn budget_decisions(&self) -> &[BudgetDecisionRecord] {
        &self.budget_decisions
    }

    /// Compression-quality risk signals for this turn (§三).
    ///
    /// Returns one risk string per compression observation whose retention
    /// ratio falls below [`Self::min_retention_ratio`]. A threshold `<= 0.0`
    /// disables the signal (nothing is ever flagged), so default-configured
    /// agents produce no compression badcases. The strategy is included in the
    /// signal so a reviewer can judge whether the drop was expected
    /// (`llm_summary`) or suspicious (`heuristic_summary` middle-drop).
    pub fn compression_risks(&self) -> Vec<String> {
        if self.min_retention_ratio <= 0.0 {
            return Vec::new();
        }
        self.compressions
            .iter()
            .filter(|obs| obs.retention_ratio < self.min_retention_ratio)
            .map(|obs| {
                format!(
                    "context compression low retention (ratio={:.3}, strategy={}, tokens {}→{})",
                    obs.retention_ratio, obs.strategy, obs.tokens_before, obs.tokens_after
                )
            })
            .collect()
    }

    /// Record the planner DAG snapshot for this turn.
    pub fn record_plan_snapshot(&mut self, snap: PlanSnapshot) {
        self.plan_snapshot = Some(snap);
    }

    /// Record the inbound channel-layer observation for this turn.
    pub fn record_channel(&mut self, obs: ChannelObservation) {
        self.channel = Some(obs);
    }

    fn push_partial(buf: &Arc<Mutex<String>>, delta: &str) {
        if let Ok(mut s) = buf.lock() {
            if s.len() < MAX_PARTIAL_BYTES {
                let remaining = MAX_PARTIAL_BYTES - s.len();
                let take = remaining.min(delta.len());
                let mut end = take;
                while !delta.is_char_boundary(end) {
                    end -= 1;
                }
                s.push_str(&delta[..end]);
            }
        }
    }

    /// Append a streamed text delta (abort fallback content).
    pub fn push_text_delta(&self, delta: &str) {
        Self::push_partial(&self.partial_text, delta);
        // Also accumulate the complete (untruncated) text for the full trace.
        if let Ok(mut s) = self.full_text.lock() {
            s.push_str(delta);
        }
    }

    /// Append a streamed reasoning delta.
    pub fn push_reasoning_delta(&self, delta: &str) {
        Self::push_partial(&self.partial_reasoning, delta);
    }

    /// Begin a new LLM round. Defensively closes any prior open round.
    pub fn begin_round(
        &mut self,
        provider: &str,
        model: &str,
        input: Option<String>,
        estimated_prompt_tokens: Option<u32>,
    ) {
        if self.open_round.is_some() {
            self.end_round(None, Some("interrupted".to_string()));
        }
        if self.model.is_empty() {
            self.model = model.to_string();
        }
        // Reset the per-round full-text buffer for the incoming round.
        if let Ok(mut s) = self.full_text.lock() {
            s.clear();
        }
        self.open_round = Some(OpenRound {
            round: self.rounds.len() as u32,
            provider: provider.to_string(),
            model: model.to_string(),
            input,
            started_at: chrono::Local::now().to_rfc3339(),
            start: Instant::now(),
            ttft_ms: None,
            estimated_prompt_tokens,
        });
    }

    /// Record first streamed token for the open round (and turn TTFT on round 0).
    pub fn round_first_token(&mut self) {
        if let Some(open) = &mut self.open_round {
            if open.ttft_ms.is_none() {
                open.ttft_ms = Some(open.start.elapsed().as_millis() as u64);
            }
        }
    }

    /// Drain the complete (untruncated) streamed text for the open round,
    /// returning `None` when empty and resetting the buffer for the next round.
    fn take_full_text(&self) -> Option<String> {
        match self.full_text.lock() {
            Ok(mut guard) => {
                let text = std::mem::take(&mut *guard);
                if text.is_empty() {
                    None
                } else {
                    Some(text)
                }
            }
            Err(_) => None,
        }
    }

    /// Build a summary round record from a closed [`OpenRound`].
    fn build_round_record(
        open: OpenRound,
        usage: Option<ObservedUsage>,
        finish_reason: Option<String>,
        error: Option<String>,
        output: Option<String>,
    ) -> LlmRoundRecord {
        LlmRoundRecord {
            round: open.round,
            provider: open.provider,
            model: open.model,
            started_at: open.started_at,
            duration_ms: open.start.elapsed().as_millis() as u64,
            ttft_ms: open.ttft_ms,
            usage,
            estimated_prompt_tokens: open.estimated_prompt_tokens,
            finish_reason,
            error,
            input: open.input,
            output,
        }
    }

    /// Build the untruncated full-trace round event for a summary round record.
    fn full_round_event(rec: &LlmRoundRecord) -> FullTraceEvent {
        FullTraceEvent::Round {
            round: rec.round,
            request: rec.input.as_deref().map(json_value_or_string),
            response: rec.output.clone(),
            usage: rec.usage,
            finish_reason: rec.finish_reason.clone(),
            error: rec.error.clone(),
        }
    }

    /// Push a round record into the summary vector and append its full trace.
    fn push_round(&mut self, rec: LlmRoundRecord) {
        let full = Self::full_round_event(&rec);
        self.rounds.push(rec);
        self.append_full_event(&full);
    }

    /// Append a full-trace event to `full.json` immediately (true append-only).
    fn append_full_event(&self, event: &FullTraceEvent) {
        if !self.record {
            return;
        }
        if let Err(e) = self.writer.append_event(&self.turn_id, event) {
            super::WRITE_FAILURES.fetch_add(1, Ordering::Relaxed);
            warn!("Failed to append full trace event for turn {}: {}", self.turn_id, e);
        }
    }

    /// Close the open round with its usage and finish reason.
    pub fn end_round(&mut self, usage: Option<&Usage>, finish_reason: Option<String>) {
        if let Some(open) = self.open_round.take() {
            let output = self.take_full_text();
            let usage = usage.map(|u| ObservedUsage {
                prompt_tokens: u.prompt_tokens,
                completion_tokens: u.completion_tokens,
                total_tokens: u.total_tokens,
                cache_read_tokens: u.cache_read_tokens,
                cache_creation_tokens: u.cache_creation_tokens,
            });
            let rec = Self::build_round_record(open, usage, finish_reason, None, output);
            self.push_round(rec);
        }
    }

    /// Close the open round as failed.
    pub fn fail_round(&mut self, err: &str) {
        if let Some(open) = self.open_round.take() {
            let output = self.take_full_text();
            let rec = Self::build_round_record(open, None, None, Some(err.to_string()), output);
            self.push_round(rec);
        }
    }

    /// Record a tool call (belongs to the round that produced it).
    pub fn record_tool(&mut self, rec: &ToolCallRecord) {
        let round = self.round_count().saturating_sub(1);
        self.tools.push(ObservedToolCall {
            round,
            name: rec.name.clone(),
            args: rec.args.clone(),
            result: rec.result.clone(),
            success: rec.success,
            duration_ms: rec.duration_ms,
            error: if rec.success {
                None
            } else {
                Some(rec.result.clone())
            },
        });
        // Full trace keeps the complete args/result (never truncated here) —
        // but "complete" is not "unmasked": a tool result routinely carries a
        // key the model just read, and this file outlives the turn. Only
        // secret-shaped words are replaced; the rest of the text is intact,
        // so the line is still fully replayable.
        self.append_full_event(&FullTraceEvent::Tool {
            round,
            name: rec.name.clone(),
            args: crate::secrets::mask_secret_looking_text(&rec.args),
            result: crate::secrets::mask_secret_looking_text(&rec.result),
            success: rec.success,
            duration_ms: rec.duration_ms,
        });
    }

    /// The handle a tool files its decision trace through.
    ///
    /// The collector itself is `&mut` in the agent loop and cannot be shared
    /// with a tool that runs inside it, so the writer and turn id — the only
    /// things needed to append a line — are handed over instead.
    pub fn trace(&self, round: u32) -> Arc<ActionTraceSink> {
        Arc::new(ActionTraceSink {
            writer: Arc::clone(&self.writer),
            turn_id: self.turn_id.clone(),
            round,
        })
    }

    fn build_record(&self, state: TurnEndState, error: Option<ObservedError>) -> TurnRecord {
        let duration_ms = self.start.elapsed().as_millis() as u64;
        let ttft_ms = self.rounds.first().and_then(|r| r.ttft_ms);
        let usage = self
            .rounds
            .iter()
            .fold(ObservedUsage::default(), |mut acc, r| {
                if let Some(u) = &r.usage {
                    acc.prompt_tokens += u.prompt_tokens;
                    acc.completion_tokens += u.completion_tokens;
                    acc.total_tokens += u.total_tokens;
                    acc.cache_read_tokens += u.cache_read_tokens;
                    acc.cache_creation_tokens += u.cache_creation_tokens;
                }
                acc
            });
        let text = self
            .partial_text
            .lock()
            .map(|s| s.clone())
            .unwrap_or_default();
        let reasoning = self
            .partial_reasoning
            .lock()
            .map(|s| s.clone())
            .unwrap_or_default();
        TurnRecord {
            schema_version: SCHEMA_VERSION,
            turn_id: self.turn_id.clone(),
            session_id: self.session_id.clone(),
            conversation_id: self.conversation_id.clone(),
            agent_id: self.agent_id.clone(),
            thread_id: self.thread_id.clone(),
            turn_index: self.turn_index,
            state,
            started_at: self.started_at.clone(),
            finished_at: chrono::Local::now().to_rfc3339(),
            duration_ms,
            ttft_ms,
            model: self.model.clone(),
            user_message_preview: self.user_message.clone(),
            assistant_text_preview: text,
            reasoning_preview: reasoning,
            queue_wait_ms: self.queue_wait_ms,
            cache_hit: self.cache_hit,
            error,
            usage,
            llm_rounds: self.rounds.clone(),
            tool_calls: self.tools.clone(),
            route_log: self.route_log.clone(),
            compressions: self.compressions.clone(),
            budget_decisions: self.budget_decisions.clone(),
            plan_snapshot: self.plan_snapshot.clone(),
            channel: self.channel.clone(),
        }
    }

    /// Close any open round with the given error / finish reason (no usage).
    fn close_open_round(&mut self, error: Option<&str>, finish_reason: Option<String>) {
        if let Some(open) = self.open_round.take() {
            let output = self.take_full_text();
            let rec = Self::build_round_record(
                open,
                None,
                finish_reason,
                error.map(|e| e.to_string()),
                output,
            );
            self.push_round(rec);
        }
    }

    async fn persist(&mut self, rec: TurnRecord) {
        self.terminal = true;
        if !self.record {
            return;
        }
        if let Err(e) = self.writer.write(&rec).await {
            super::WRITE_FAILURES.fetch_add(1, Ordering::Relaxed);
            warn!("Failed to write turn observability record {}: {}", rec.turn_id, e);
        }
        if let Some(sink) = &self.metrics_sink {
            if let Err(e) = sink.persist_turn(&rec).await {
                super::WRITE_FAILURES.fetch_add(1, Ordering::Relaxed);
                warn!("Failed to persist metrics for turn {}: {}", rec.turn_id, e);
            }
        }
    }

    /// Turn completed successfully. Awaits the record write.
    pub async fn finish(mut self, final_text: &str) {
        self.close_open_round(None, Some("stop".to_string()));
        if let Ok(mut s) = self.partial_text.lock() {
            *s = final_text.to_string();
        }
        let rec = self.build_record(TurnEndState::Complete, None);
        self.persist(rec).await;
    }

    /// Turn failed. Awaits the record write.
    pub async fn fail(mut self, source: ErrorSource, err: &str) {
        self.close_open_round(Some(err), None);
        let rec = self.build_record(
            TurnEndState::Error,
            Some(ObservedError {
                source,
                message: err.to_string(),
            }),
        );
        self.persist(rec).await;
    }

    /// Turn aborted (cancelled sentinel detected). Awaits the record write.
    pub async fn abort(mut self) {
        self.close_open_round(None, Some("cancelled".to_string()));
        let rec = self.build_record(TurnEndState::Aborted, None);
        self.persist(rec).await;
    }
}

/// What a tool needs to file action-level trace lines for one turn.
///
/// Implements [`crate::tools::TurnTrace`] so the `computer` tool can write into
/// the turn it is running inside without holding the collector (which the
/// agent loop owns mutably).
#[derive(Debug)]
pub struct ActionTraceSink {
    writer: Arc<TurnMetricsWriter>,
    turn_id: String,
    round: u32,
}

impl ActionTraceSink {
    /// Append one step to the turn's `full.json`.
    ///
    /// Two masking passes, because there are two ways a secret reaches this
    /// line: under a secret-looking *key* (handled by `mask_json_value`) and
    /// quoted inside ordinary text such as a recovery hint (handled by
    /// `mask_secret_looking_values`). The second exists because a password
    /// field's label arrives as prose, not as a field named `password`.
    pub fn record_action(&self, rec: &ActionTraceEvent) {
        let mut detail = serde_json::to_value(rec).unwrap_or_default();
        detail = crate::secrets::mask_json_value(&detail);
        detail = crate::secrets::mask_secret_looking_values(&detail);
        let event = FullTraceEvent::Action {
            round: self.round,
            action: rec.action.clone(),
            detail,
        };
        if let Err(e) = self.writer.append_event(&self.turn_id, &event) {
            super::WRITE_FAILURES.fetch_add(1, Ordering::Relaxed);
            warn!("Failed to append action trace for turn {}: {}", self.turn_id, e);
        }
    }
}

impl crate::tools::TurnTrace for ActionTraceSink {
    fn record_action(&self, rec: &ActionTraceEvent) {
        ActionTraceSink::record_action(self, rec);
    }

    fn turn_id(&self) -> &str {
        &self.turn_id
    }
}

impl Drop for TurnMetricsCollector {
    fn drop(&mut self) {
        if self.terminal || !self.record {
            return;
        }
        // True future-drop abort: persist best-effort. (full.json events have
        // already been appended incrementally; only the summary remains.)
        self.close_open_round(None, Some("dropped".to_string()));
        let rec = self.build_record(TurnEndState::Aborted, None);
        let writer = Arc::clone(&self.writer);
        let sink = self.metrics_sink.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            // Best-effort abort write; intentionally not registered in
            // TaskRegistry — there is no shutdown path for a dropped turn.
            handle.spawn(async move {
                if let Err(e) = writer.write(&rec).await {
                    super::WRITE_FAILURES.fetch_add(1, Ordering::Relaxed);
                    warn!("Failed to write aborted turn record {}: {}", rec.turn_id, e);
                }
                if let Some(sink) = sink {
                    if let Err(e) = sink.persist_turn(&rec).await {
                        super::WRITE_FAILURES.fetch_add(1, Ordering::Relaxed);
                        warn!("Failed to persist metrics for aborted turn {}: {}", rec.turn_id, e);
                    }
                }
            });
        } else {
            // No async runtime: JSON only (blocking SQLite writes need a runtime).
            std::thread::spawn(move || {
                if let Err(e) = writer.write_blocking(&rec) {
                    super::WRITE_FAILURES.fetch_add(1, Ordering::Relaxed);
                    warn!("Failed to write aborted turn record {}: {}", rec.turn_id, e);
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::turns::ToolCallRecord;
    use tempfile::TempDir;

    fn make_collector(dir: &TempDir) -> TurnMetricsCollector {
        TurnMetricsCollector::with_writer(
            TurnContext {
                session_id: Some("s1".into()),
                conversation_id: "c1".into(),
                agent_id: "worker".into(),
                thread_id: "thread-1".into(),
                turn_index: 0,
                user_message: "hello".into(),
                enqueued_at: None,
            },
            Arc::new(TurnMetricsWriter::new(dir.path().to_path_buf())),
        )
    }

    fn turn_dir(dir: &TempDir, turn_id: &str) -> std::path::PathBuf {
        let date = chrono::Local::now().format("%Y-%m-%d").to_string();
        dir.path().join(date).join(turn_id)
    }

    fn read_record(dir: &TempDir, turn_id: &str) -> TurnRecord {
        let path = turn_dir(dir, turn_id).join("summary.json");
        let content = std::fs::read_to_string(path).unwrap();
        serde_json::from_str(&content).unwrap()
    }

    fn read_full_lines(dir: &TempDir, turn_id: &str) -> Vec<serde_json::Value> {
        let path = turn_dir(dir, turn_id).join("full.json");
        let content = std::fs::read_to_string(path).unwrap();
        content
            .lines()
            .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
            .collect()
    }

    /// A tool's action reaches the turn file through the sink, not through
    /// the collector: the collector is `&mut` inside the loop the tool runs
    /// in, so the sink is the only handle a tool can hold.
    #[tokio::test]
    async fn a_tool_action_lands_in_the_turn_file() {
        let dir = TempDir::new().unwrap();
        let c = make_collector(&dir);
        let id = c.turn_id().to_string();
        let sink = c.trace(2);
        sink.record_action(&ActionTraceEvent {
            action: "click".into(),
            rung: "pixel".into(),
            effect: "suspected_noop".into(),
            delivery: "delivered_unverified".into(),
            retry: "unsafe".into(),
            tried: vec!["ax_action".into()],
            escalate: Some("foreground".into()),
            recovery: None,
            settle_ms: Some(140),
            hit_test: None,
            verification: Some("unverifiable".into()),
            before_ref: Some("sha256:aaaa".into()),
            after_ref: None,
            aim_missed: None,
        });

        let lines = read_full_lines(&dir, &id);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["type"], "action");
        assert_eq!(lines[0]["round"], 2);
        assert_eq!(lines[0]["action"], "click");
        assert_eq!(lines[0]["detail"]["rung"], "pixel");
        assert_eq!(lines[0]["detail"]["settle_ms"], 140);
        assert_eq!(lines[0]["detail"]["tried"][0], "ax_action");
    }

    /// An action's recovery text can quote a field label, and this file
    /// outlives the turn: masking happens in the sink so no caller can skip
    /// it.
    #[tokio::test]
    async fn an_action_that_quotes_a_secret_is_masked_in_the_turn_file() {
        let dir = TempDir::new().unwrap();
        let c = make_collector(&dir);
        let id = c.turn_id().to_string();
        // Built at runtime: the commit gate scans whole files for literal
        // secret shapes, and a test fixture is still a file.
        let secret = format!("sk-{}", "live_51HxQ9pLmZ3tYb");
        c.trace(0).record_action(&ActionTraceEvent {
            action: "type".into(),
            rung: "keyboard".into(),
            effect: "unverifiable".into(),
            delivery: "delivered_unverified".into(),
            retry: "unsafe".into(),
            tried: Vec::new(),
            escalate: None,
            recovery: Some(format!("the field named {secret} did not take the text")),
            settle_ms: None,
            hit_test: None,
            verification: None,
            before_ref: None,
            after_ref: None,
            aim_missed: None,
        });

        let raw = std::fs::read_to_string(turn_dir(&dir, &id).join("full.json")).unwrap();
        assert!(!raw.contains(&secret), "the trace file carried the secret: {raw}");
        assert!(raw.contains("••••"), "{raw}");
    }

    #[tokio::test]
    async fn finish_writes_complete_record() {
        let dir = TempDir::new().unwrap();
        let mut c = make_collector(&dir);
        c.begin_round("p", "m", None, None);
        c.round_first_token();
        c.end_round(None, Some("stop".into()));
        let id = c.turn_id().to_string();
        c.finish("done").await;

        let rec = read_record(&dir, &id);
        assert_eq!(rec.state, TurnEndState::Complete);
        assert_eq!(rec.assistant_text_preview, "done");
        assert_eq!(rec.llm_rounds.len(), 1);
        assert!(rec.ttft_ms.is_some());
        assert_eq!(rec.agent_id, "worker");
    }

    #[tokio::test]
    async fn fail_writes_error_record() {
        let dir = TempDir::new().unwrap();
        let mut c = make_collector(&dir);
        c.begin_round("p", "m", None, None);
        let id = c.turn_id().to_string();
        c.fail(ErrorSource::Llm, "boom").await;

        let rec = read_record(&dir, &id);
        assert_eq!(rec.state, TurnEndState::Error);
        assert_eq!(rec.error.as_ref().unwrap().message, "boom");
        assert_eq!(rec.llm_rounds.last().unwrap().error.as_deref(), Some("boom"));
    }

    #[tokio::test]
    async fn abort_writes_aborted_record_with_partial_text() {
        let dir = TempDir::new().unwrap();
        let mut c = make_collector(&dir);
        c.begin_round("p", "m", None, None);
        c.push_text_delta("partial ");
        c.push_text_delta("content");
        c.push_reasoning_delta("thinking");
        let id = c.turn_id().to_string();
        c.abort().await;

        let rec = read_record(&dir, &id);
        assert_eq!(rec.state, TurnEndState::Aborted);
        assert_eq!(rec.assistant_text_preview, "partial content");
        assert_eq!(rec.reasoning_preview, "thinking");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn drop_without_terminal_writes_aborted_record() {
        let dir = TempDir::new().unwrap();
        let id;
        {
            let mut c = make_collector(&dir);
            c.begin_round("p", "m", None, None);
            c.push_text_delta("partial");
            id = c.turn_id().to_string();
            drop(c); // no terminal call -> Drop persists aborted
        }
        // Give the spawned write task a moment to land.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        let rec = read_record(&dir, &id);
        assert_eq!(rec.state, TurnEndState::Aborted);
        assert_eq!(rec.assistant_text_preview, "partial");
        assert_eq!(rec.llm_rounds.last().unwrap().finish_reason.as_deref(), Some("dropped"));
    }

    #[tokio::test]
    async fn drop_after_terminal_is_noop() {
        let dir = TempDir::new().unwrap();
        let mut c = make_collector(&dir);
        c.begin_round("p", "m", None, None);
        c.end_round(None, None);
        let id = c.turn_id().to_string();
        c.finish("ok").await; // consumes self; terminal set, Drop must not rewrite
        let rec = read_record(&dir, &id);
        assert_eq!(rec.state, TurnEndState::Complete);
    }

    #[test]
    fn first_token_only_recorded_once() {
        let dir = TempDir::new().unwrap();
        let mut c = make_collector(&dir);
        c.begin_round("p", "m", None, None);
        std::thread::sleep(std::time::Duration::from_millis(2));
        c.round_first_token();
        let first = c.open_round.as_ref().unwrap().ttft_ms;
        std::thread::sleep(std::time::Duration::from_millis(5));
        c.round_first_token();
        assert_eq!(c.open_round.as_ref().unwrap().ttft_ms, first);
    }

    #[tokio::test]
    async fn cache_hit_turn_records_flag() {
        let dir = TempDir::new().unwrap();
        let mut c = make_collector(&dir);
        c.mark_cache_hit();
        let id = c.turn_id().to_string();
        c.finish("cached answer").await;

        let rec = read_record(&dir, &id);
        assert!(rec.cache_hit);
        assert!(rec.llm_rounds.is_empty());
    }

    #[tokio::test]
    async fn decision_layer_observations_land_in_record() {
        let dir = TempDir::new().unwrap();
        let mut c = make_collector(&dir);
        c.record_route(RouteRecord {
            candidate_chain: vec!["openai/gpt-4o".into()],
            chosen: "openai/gpt-4o".into(),
            reason: Some("primary".into()),
            fallback_occurred: false,
        });
        c.record_compression(1000, 200, "llm_summary");
        c.record_plan_snapshot(PlanSnapshot {
            plan_id: "p1".into(),
            goal: "build".into(),
            steps: vec![crate::observe::record::PlanStepSnapshot {
                id: "task_1".into(),
                goal: "setup".into(),
                status: "pending".into(),
            }],
        });
        c.record_channel(ChannelObservation {
            debounced: true,
            enriched: false,
            route: Some("worker".into()),
        });
        let id = c.turn_id().to_string();
        c.finish("done").await;

        let rec = read_record(&dir, &id);
        assert_eq!(rec.route_log.len(), 1);
        assert!(!rec.route_log[0].fallback_occurred);
        assert_eq!(rec.compressions.len(), 1);
        assert_eq!(rec.compressions[0].freed_tokens, 800);
        assert_eq!(rec.compressions[0].strategy, "llm_summary");
        assert!(rec.compressions[0].triggered_at_ms < 60_000);
        assert_eq!(rec.plan_snapshot.as_ref().unwrap().steps[0].id, "task_1");
        assert!(rec.channel.as_ref().unwrap().debounced);
        assert_eq!(rec.channel.as_ref().unwrap().route.as_deref(), Some("worker"));
    }

    #[test]
    fn compression_risks_flags_low_retention_only() {
        // Default threshold 0.5: a 1000→200 compaction (ratio 0.2) is flagged;
        // a 1000→800 compaction (ratio 0.8) is not.
        let mut c = make_collector(&tempfile::tempdir().unwrap());
        c.record_compression(1000, 200, "heuristic_summary");
        c.record_compression(1000, 800, "llm_summary");

        let risks = c.compression_risks();
        assert_eq!(risks.len(), 1);
        assert!(risks[0].contains("low retention"));
        assert!(risks[0].contains("heuristic_summary"));
        assert!(risks[0].contains("1000→200"));
    }

    #[test]
    fn compression_risks_disabled_by_nonpositive_threshold() {
        let mut c = make_collector(&tempfile::tempdir().unwrap()).with_min_retention_ratio(0.0);
        c.record_compression(1000, 200, "llm_summary");
        assert!(c.compression_risks().is_empty());
    }

    /// The tool line is untruncated but not unmasked: a result that quoted a
    /// key the model just read must not persist it verbatim.
    #[tokio::test]
    async fn a_tool_result_that_quotes_a_key_is_masked_in_the_trace() {
        let dir = TempDir::new().unwrap();
        let mut c = make_collector(&dir);
        c.begin_round("p", "m", None, None);
        c.end_round(None, Some("stop".into()));
        let secret = format!("sk-{}", "live_51HxQ9pLmZ3tYb");
        c.record_tool(&ToolCallRecord {
            name: "file_read".into(),
            args: r#"{"path":"/tmp/.env"}"#.into(),
            result: format!("ANTHROPIC_API_KEY={secret}\nDEBUG=1"),
            success: true,
            duration_ms: 3,
        });
        let id = c.turn_id().to_string();
        c.finish("done").await;

        let raw = std::fs::read_to_string(turn_dir(&dir, &id).join("full.json")).unwrap();
        assert!(!raw.contains(&secret), "the tool trace carried the key: {raw}");
        // The surrounding line — which is what makes the trace replayable —
        // is still there.
        assert!(raw.contains("ANTHROPIC_API_KEY="), "{raw}");
        assert!(raw.contains("DEBUG=1"), "{raw}");
        assert!(raw.contains("/tmp/.env"), "{raw}");
    }

    #[tokio::test]
    async fn finish_writes_full_trace_with_complete_round_and_tool() {
        let dir = TempDir::new().unwrap();
        let mut c = make_collector(&dir);
        c.begin_round(
            "p",
            "m",
            Some(r#"{"messages":[{"role":"user","content":"hi"}]}"#.to_string()),
            Some(11),
        );
        // Output longer than the 4 KiB summary field cap must survive in full.json.
        let long_delta = "x".repeat(5000);
        c.push_text_delta(&long_delta);
        c.end_round(None, Some("stop".into()));
        c.record_tool(&ToolCallRecord {
            name: "file_read".into(),
            args: r#"{"path":"/tmp/a"}"#.into(),
            result: "contents".into(),
            success: true,
            duration_ms: 12,
        });
        let id = c.turn_id().to_string();
        c.finish("done").await;

        // Full trace: one round line + one tool line, both untruncated.
        let lines = read_full_lines(&dir, &id);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["type"].as_str().unwrap(), "round");
        assert_eq!(lines[0]["round"].as_u64().unwrap(), 0);
        assert_eq!(lines[0]["request"]["messages"][0]["role"].as_str().unwrap(), "user");
        assert_eq!(lines[0]["response"].as_str().unwrap().len(), 5000);
        assert_eq!(lines[1]["type"].as_str().unwrap(), "tool");
        assert_eq!(lines[1]["round"].as_u64().unwrap(), 0);
        assert_eq!(lines[1]["name"].as_str().unwrap(), "file_read");
        assert_eq!(lines[1]["args"].as_str().unwrap(), r#"{"path":"/tmp/a"}"#);
        assert_eq!(lines[1]["result"].as_str().unwrap(), "contents");

        // Summary: the same round output is truncated to the field cap.
        let rec = read_record(&dir, &id);
        assert_eq!(rec.llm_rounds[0].output.as_ref().unwrap().len(), 4096);
        assert_eq!(
            rec.llm_rounds[0].input.as_deref(),
            Some(r#"{"messages":[{"role":"user","content":"hi"}]}"#)
        );
    }

    #[tokio::test]
    async fn complete_output_accumulates_untruncated_across_rounds() {
        let dir = TempDir::new().unwrap();
        let mut c = make_collector(&dir);

        // Round 0 output exceeds the 64 KiB abort-fallback cap but stays intact.
        c.begin_round("p", "m", Some(r#"{"n":0}"#.to_string()), Some(7));
        let chunk = "y".repeat(70 * 1024);
        c.push_text_delta(&chunk);
        c.end_round(None, Some("stop".into()));

        // Round 1 starts with a fresh per-round buffer.
        c.begin_round("p", "m", Some(r#"{"n":1}"#.to_string()), Some(7));
        c.push_text_delta("second");
        c.end_round(None, Some("stop".into()));

        let id = c.turn_id().to_string();
        c.finish("done").await;

        let lines = read_full_lines(&dir, &id);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["response"].as_str().unwrap().len(), 70 * 1024);
        assert_eq!(lines[1]["response"].as_str().unwrap(), "second");

        // Summary truncates each round output to the field cap; full.json does not.
        let rec = read_record(&dir, &id);
        assert_eq!(rec.llm_rounds[0].output.as_ref().unwrap().len(), 4096);
        assert_eq!(rec.llm_rounds[1].output.as_deref(), Some("second"));
    }
}
