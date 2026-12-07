//! Tool-call dispatch loops (plain and progress-reporting).
//! (Split out of the former single-file `agent_engine.rs`; same `impl Agent`.)

use crate::agent::turns::ToolCallRecord;
use crate::observe::TurnMetricsCollector;
use crate::providers::{Message, Role, ToolCall, ToolResult};
use tracing::{debug, info, warn};

use super::super::*;
use super::batch;

/// Tools whose success changes on-disk state, invalidating any earlier
/// identical read/run result. After one of these succeeds the cross-turn
/// duplicate filter is reset so the model can re-run a command or re-read a
/// file it just touched (e.g. edit a script, then re-run the same test
/// command to verify).
fn tool_mutates_filesystem(name: &str) -> bool {
    matches!(name, "file_write" | "file_edit")
}

/// The synthetic result for a call dropped because the round already used its
/// [`AgentConfig::max_tools_per_round`](crate::agent::AgentConfig) budget.
///
/// Named specifically so the model knows *why* this call did not run and can
/// re-propose it next round — "not executed" alone reads like a failure, and a
/// silent drop (what this used to be) reads like the call never existed.
fn over_cap_note(cap: usize) -> String {
    format!(
        "[Not executed — this round already ran its {cap} most recent calls \
         (`max_tools_per_round`). Re-propose this call in the next round if you still need it.]"
    )
}

/// Fraction of the tool-iteration budget after which every subsequent tool
/// batch carries a "converge now" reminder.
///
/// Multi-step research tasks routinely spend their last third of the budget on
/// exploration they cannot finish; the reminder is a nudge, not a hard stop —
/// the hard stop remains `increment_tool_iteration`.
const BUDGET_REMINDER_AT_PERCENT: usize = 70;

/// The reminder appended to the last tool result of a batch, when the agent has
/// spent [`BUDGET_REMINDER_AT_PERCENT`] of its tool-iteration budget.
fn budget_reminder(context: &Context) -> Option<String> {
    let max = context.max_tool_iterations();
    if max == 0 {
        return None;
    }
    let used = context.tool_iterations();
    if used * 100 < max * BUDGET_REMINDER_AT_PERCENT {
        return None;
    }
    let left = max.saturating_sub(used);
    Some(format!(
        "\n\n[Tool budget: {used} of {max} calls used, {left} left. Stop opening new lines of \
         investigation. Consolidate what you already have, verify only the specific fact you \
         still need, and deliver the final answer — in the exact format the user's message \
         asked for.]"
    ))
}

impl Agent {
    /// Whether the same `(tool, arguments)` pair later in this turn cannot mean
    /// anything new.
    ///
    /// The duplicate guard exists to stop a model looping on a failing
    /// `grep`. It is only sound for tools whose result depends on nothing but
    /// their arguments. A desktop tool's arguments do not describe the screen
    /// it acts on — the screen is the hidden input, and the tool's own earlier
    /// calls change it. So a click that repeats is a second click, a second
    /// `screen_state` is a second screenshot, and the tool declares that in
    /// [`ToolCapabilities::deduplicate_identical_calls`] rather than every call
    /// site knowing the exception.
    ///
    /// [`ToolCapabilities::deduplicate_identical_calls`]: crate::tools::sdk::ToolCapabilities::deduplicate_identical_calls
    fn repeats_are_meaningless(&self, tool_name: &str) -> bool {
        self.tools
            .get_capabilities(tool_name)
            .deduplicate_identical_calls
    }

    /// Handle tool calls from the LLM
    pub(crate) async fn handle_tool_calls(
        &self,
        context: &mut Context,
        collector: Option<&mut TurnMetricsCollector>,
        original_response: &crate::providers::CompletionResponse,
        tool_calls: &[ToolCall],
        user_id: &str,
    ) -> crate::Result<crate::providers::CompletionResponse> {
        let cfg = self.config_snapshot();
        // Check iteration limit before processing
        if !context.increment_tool_iteration() {
            warn!(
                "Tool iteration limit reached ({}), running a final no-tool round",
                context.tool_iterations()
            );

            // Budget spent: do NOT execute this batch and do NOT return a canned
            // English message. Record the pending assistant message plus one
            // synthetic Tool result per call (1:1 id pairing so prune_if_needed
            // keeps the batch), then run one final LLM round with tools
            // suppressed so the agent writes a real user-facing summary.
            let mut pending_assistant = original_response.message.clone();
            pending_assistant.tool_calls = Some(tool_calls.to_vec());

            let not_executed = "[Not executed — tool-iteration budget exhausted. Provide your \
                                final answer now using results already gathered, in the format \
                                the user's message asked for.]";
            let mut batch = Vec::with_capacity(1 + tool_calls.len());
            batch.push(pending_assistant);
            for call in tool_calls {
                batch.push(Message {
                    role: Role::Tool,
                    content: not_executed.to_string(),
                    content_blocks: None,
                    reasoning_content: None,
                    name: None,
                    tool_calls: None,
                    tool_call_id: Some(call.id.clone()),
                    metadata: None,
                });
            }
            context.add_batch(batch);

            info!("handle_tool_calls: budget exhausted — requesting final summary round");
            return Box::pin(self.get_completion_inner(context, user_id, true)).await;
        }

        // Split the proposal into calls to run and 1:1 "not executed" results
        // for the rest (over the per-round cap / duplicate / out of scope).
        // Every proposed call_id gets a result message, so the assistant
        // message below can keep all its tool_calls and strict-pairing
        // providers accept the batch.
        let (filtered_tool_calls, skipped) =
            split_executable_calls(self, context, tool_calls, cfg.max_tools_per_round);

        if filtered_tool_calls.is_empty() {
            // Every proposed call was over the cap, a duplicate, or disallowed
            // in this scope. Returning the pending assistant message here would
            // hand the user a blank reply (a tool-call turn usually carries no
            // text content). Instead record the pending assistant message plus
            // one synthetic Tool result per call (1:1 id pairing so
            // prune_if_needed keeps the batch), then run one final no-tool
            // round so the model writes a real user-facing answer.
            let mut pending_assistant = original_response.message.clone();
            pending_assistant.tool_calls = Some(tool_calls.to_vec());

            let mut batch = Vec::with_capacity(1 + skipped.len());
            batch.push(pending_assistant);
            for (id, content) in skipped {
                batch.push(Message {
                    role: Role::Tool,
                    content,
                    content_blocks: None,
                    reasoning_content: None,
                    name: None,
                    tool_calls: None,
                    tool_call_id: Some(id),
                    metadata: None,
                });
            }
            context.add_batch(batch);

            info!(
                "handle_tool_calls: all {} proposed calls were filtered — running final no-tool round",
                tool_calls.len()
            );
            return Box::pin(self.get_completion_inner(context, user_id, true)).await;
        }

        // Execute tools FIRST, before adding the assistant message.
        // This avoids context.prune_if_needed() removing the assistant because
        // its tool_call IDs don't yet have matching tool results.
        let tool_context = self
            .build_tool_context(user_id, context.id(), context.delegation().cloned())
            .with_timeout(std::time::Duration::from_secs(120))
            // The running turn's controller, so a tool that waits on a person
            // can notice them typing instead of answering, and leave what they
            // said with the step it is about (see `attach_notices`).
            .with_steers(self.controller_for(context.id()).await)
            // And its trace, so a step the computer ladder took is replayable
            // from `full.json` rather than only readable as result text. The
            // non-progress path has no collector, and then there is no turn
            // file to write to.
            .with_trace(
                collector
                    .as_ref()
                    .map(|c| -> std::sync::Arc<dyn crate::tools::TurnTrace> {
                        c.trace(c.round_count().saturating_sub(1))
                    }),
            )
            // Mark the context when the tools advertised this turn were the
            // indexed surface, so the registry lets a `tool_call` dispatch the
            // bridge tools. Cheap: the decision is a size comparison already
            // computed for the advertisement.
            .with_indexed_tools(self.indexed_surface_active());

        let mut results = Vec::new();

        // A round's calls are an ordered program. `results` keeps that order
        // either way; the planner only decides *when* each call runs (see
        // `batch::plan`). A maximal run of two or more calls that all declared
        // they may run beside the others executes concurrently; a write,
        // approval or streaming tool is its own sequential segment and the
        // segments keep the model's order.
        let context_id = context.id().to_string();

        for (parallel, indices) in batch::plan(&self.tools, &filtered_tool_calls) {
            // Record each call just before it runs, not for the whole round up
            // front: a `file_write` clears the executed-call set, and
            // pre-recording the calls after it would erase their entries.
            for &i in &indices {
                let tool_call = &filtered_tool_calls[i];
                context.record_tool_call(&tool_call.function.name, &tool_call.function.arguments);
            }

            if parallel {
                debug!("Executing {} independent read-only tools concurrently", indices.len());
                let futures = indices.iter().map(|&i| {
                    self.run_buffered_call(&filtered_tool_calls[i], &tool_context, &context_id)
                });
                let done = futures::future::join_all(futures).await;
                for (&i, result) in indices.iter().zip(done) {
                    let tool_call = &filtered_tool_calls[i];
                    if !result.is_error.unwrap_or(false)
                        && tool_mutates_filesystem(&tool_call.function.name)
                    {
                        context.clear_executed_tool_calls();
                    }
                    results.push(result);
                }
            } else {
                for &i in &indices {
                    let tool_call = &filtered_tool_calls[i];
                    debug!("Executing tool: {}", tool_call.function.name);
                    let result = self
                        .run_buffered_call(tool_call, &tool_context, &context_id)
                        .await;
                    // Filesystem state changed: earlier identical reads/runs
                    // may now be re-run legitimately (edit → re-run same
                    // command).
                    if !result.is_error.unwrap_or(false)
                        && tool_mutates_filesystem(&tool_call.function.name)
                    {
                        context.clear_executed_tool_calls();
                    }
                    results.push(result);
                }
            }
        }

        attach_notices(&tool_context, &mut results);

        // Merge the skipped calls back in at their original positions, so the
        // batch carries one result for every proposed call in proposal order.
        let mut results = in_proposal_order(tool_calls, results, skipped);

        // Soft budget reminder, carried on the last result of the batch.
        if let Some(note) = budget_reminder(context) {
            if let Some(last) = results.last_mut() {
                last.content.push_str(&note);
            }
        }

        // NOW add assistant message carrying EVERY proposed call, immediately
        // followed by one tool result per call in proposal order: a strict
        // pairing provider requires every `tool_calls` id to have a matching
        // result. Calls that did not run (over the per-round cap, duplicate,
        // out of scope) carry a synthetic "not executed" result instead of
        // being dropped from the assistant message, so the model still sees
        // which ones it proposed and why each did not run.
        let mut assistant_msg = original_response.message.clone();
        assistant_msg.tool_calls = Some(tool_calls.to_vec());

        let mut batch = Vec::with_capacity(1 + results.len());
        batch.push(assistant_msg);
        for result in &results {
            batch.push(Message {
                role: Role::Tool,
                content: result.content.clone(),
                content_blocks: None,
                reasoning_content: None,
                name: None,
                tool_calls: None,
                tool_call_id: Some(result.tool_call_id.clone()),
                metadata: None,
            });
        }
        context.add_batch(batch);

        // Check execution controller before next iteration
        {
            let ctrl = self.controller_for(context.id()).await;
            if let Some(ctrl) = ctrl {
                // A steer that arrived during this iteration goes in *before*
                // the gate: the gate can park the turn, and a message sitting
                // behind a parked turn is a message the model never sees.
                // Appending it to the conversation keeps everything already
                // done — that is the difference between steering and
                // cancelling.
                let steers = ctrl.drain_steers();
                if let Some(text) = format_steers(&steers) {
                    context.add_batch(vec![Message {
                        role: Role::User,
                        content: text,
                        content_blocks: None,
                        reasoning_content: None,
                        name: None,
                        tool_calls: None,
                        tool_call_id: None,
                        metadata: None,
                    }]);
                }
                if let Err(reason) = ctrl.check_and_wait().await {
                    return Ok(crate::providers::CompletionResponse {
                        message: Message {
                            role: Role::Assistant,
                            content: format!("Execution halted: {}", reason),
                            content_blocks: None,
                            reasoning_content: None,
                            name: None,
                            tool_calls: None,
                            tool_call_id: None,
                            metadata: None,
                        },
                        usage: None,
                        model: "system".to_string(),
                        finish_reason: Some("cancelled".to_string()),
                    });
                }
            }
        }

        // Get final response (boxed to avoid recursive async issue)
        Box::pin(self.get_completion(context, user_id)).await
    }

    /// Handle tool calls with progress callbacks
    pub(crate) async fn handle_tool_calls_with_progress(
        &self,
        context: &mut Context,
        collector: &mut TurnMetricsCollector,
        original_response: &crate::providers::CompletionResponse,
        tool_calls: &[ToolCall],
        progress_cb: ProgressCallback,
        user_id: &str,
    ) -> crate::Result<crate::providers::CompletionResponse> {
        let cfg = self.config_snapshot();
        // Accumulate token usage from the LLM response that produced these tool calls
        if let Some(ref usage) = original_response.usage {
            context.accumulate_turn_token_usage(usage);
        }

        // Check iteration limit before processing
        if !context.increment_tool_iteration() {
            warn!(
                "Tool iteration limit reached ({}), running a final no-tool round",
                context.tool_iterations()
            );

            // The budget is spent. Do NOT execute this batch and do NOT return a
            // canned English message. Instead: record the pending assistant
            // message plus one synthetic Tool result per call (1:1 id pairing so
            // prune_if_needed keeps the batch), then run one final LLM round with
            // tools suppressed so the agent writes a real user-facing summary.
            let mut pending_assistant = original_response.message.clone();
            pending_assistant.tool_calls = Some(tool_calls.to_vec());

            let not_executed = "[Not executed — tool-iteration budget exhausted. Provide your \
                                final answer now using results already gathered, in the format \
                                the user's message asked for.]";
            let mut batch = Vec::with_capacity(1 + tool_calls.len());
            batch.push(pending_assistant);
            for call in tool_calls {
                batch.push(Message {
                    role: Role::Tool,
                    content: not_executed.to_string(),
                    content_blocks: None,
                    reasoning_content: None,
                    name: None,
                    tool_calls: None,
                    tool_call_id: Some(call.id.clone()),
                    metadata: None,
                });
            }
            context.add_batch(batch);

            info!(
                "handle_tool_calls_with_progress: budget exhausted — requesting final summary round"
            );
            return Box::pin(self.get_completion_with_progress_inner(
                context,
                &mut *collector,
                progress_cb,
                user_id,
                true,
            ))
            .await;
        }

        // Split the proposal into runs and 1:1 "not executed" notices (over the
        // per-round cap / duplicate / out of scope); see the plain path above.
        let (filtered_tool_calls, skipped) =
            split_executable_calls(self, context, tool_calls, cfg.max_tools_per_round);

        // Tell the progress subscriber about the skipped calls (each as a
        // zero-duration result) so a live client is not left waiting on a step
        // that will not produce a real one.
        for (_, note) in &skipped {
            let cb = progress_cb.clone();
            let name = "skipped".to_string();
            let result = note.clone();
            tokio::spawn(async move {
                (cb)(ProgressEvent::ToolResult {
                    name,
                    result,
                    data: None,
                    execution_time_ms: 0,
                })
                .await;
            });
        }

        if filtered_tool_calls.is_empty() {
            // Every proposed call was over the cap, a duplicate, or disallowed
            // in this scope. Do NOT end the turn on the (usually content-less)
            // pending assistant message: append it plus one synthetic Tool
            // result per call (1:1 id pairing so prune_if_needed keeps the
            // batch) and run one final no-tool round so the model writes a
            // real user-facing answer instead of returning a blank reply.
            let mut pending_assistant = original_response.message.clone();
            pending_assistant.tool_calls = Some(tool_calls.to_vec());

            let mut batch = Vec::with_capacity(1 + skipped.len());
            batch.push(pending_assistant);
            for (id, content) in skipped {
                batch.push(Message {
                    role: Role::Tool,
                    content,
                    content_blocks: None,
                    reasoning_content: None,
                    name: None,
                    tool_calls: None,
                    tool_call_id: Some(id),
                    metadata: None,
                });
            }
            context.add_batch(batch);

            info!(
                "handle_tool_calls_with_progress: all {} proposed calls were filtered — running final no-tool round",
                tool_calls.len()
            );
            return Box::pin(self.get_completion_with_progress_inner(
                context,
                &mut *collector,
                progress_cb,
                user_id,
                true,
            ))
            .await;
        }

        // Execute tools with progress FIRST, before adding the assistant message.
        // This avoids a critical issue: context.prune_if_needed() removes any
        // assistant message whose tool_call IDs don't yet appear in tool results.
        // By adding the assistant AFTER execution and immediately followed by
        // tool results, the tool_call/tool_result pairing is preserved.
        let tool_context = self
            .build_tool_context(user_id, context.id(), context.delegation().cloned())
            .with_timeout(std::time::Duration::from_secs(120))
            // The running turn's controller, so a tool that waits on a person
            // can notice them typing instead of answering, and leave what they
            // said with the step it is about (see `attach_notices`).
            .with_steers(self.controller_for(context.id()).await)
            // And its trace, so a step the computer ladder took is replayable
            // from `full.json` rather than only readable as result text.
            .with_trace(Some(collector.trace(collector.round_count().saturating_sub(1))))
            // Same indexed-surface marker as the plain path (see above).
            .with_indexed_tools(self.indexed_surface_active());

        let mut results = Vec::new();

        // Same planning as the plain path. The progress callback is called
        // concurrently inside a concurrent segment (notifications interleave);
        // that is only honest because every call in one is read-only, so no
        // call needs the ordered side-effect boundary that keeps writers
        // sequential.
        let context_id = context.id().to_string();

        for (parallel, indices) in batch::plan(&self.tools, &filtered_tool_calls) {
            // Record each call just before it runs (same reason as the plain
            // path: a `file_write` clears the executed-call set).
            for &i in &indices {
                let tool_call = &filtered_tool_calls[i];
                context.record_tool_call(&tool_call.function.name, &tool_call.function.arguments);
            }

            if parallel {
                debug!(
                    "handle_tool_calls_with_progress: executing {} independent read-only tools \
                     concurrently",
                    indices.len()
                );
                let futures = indices.iter().map(|&i| {
                    self.run_progress_call(
                        &filtered_tool_calls[i],
                        &tool_context,
                        &progress_cb,
                        &context_id,
                    )
                });
                let done = futures::future::join_all(futures).await;
                for (&i, (result, record)) in indices.iter().zip(done) {
                    let tool_call = &filtered_tool_calls[i];
                    if !result.is_error.unwrap_or(false)
                        && tool_mutates_filesystem(&tool_call.function.name)
                    {
                        context.clear_executed_tool_calls();
                    }
                    collector.record_tool(&record);
                    context.push_tool_call_record(record);
                    results.push(result);
                }
            } else {
                for &i in &indices {
                    let tool_call = &filtered_tool_calls[i];
                    let tool_name = tool_call.function.name.clone();
                    let tool_args = tool_call.function.arguments.clone();

                    // Notify tool calling
                    (progress_cb)(ProgressEvent::ToolCalling {
                        name: tool_name.clone(),
                        arguments: tool_args,
                    })
                    .await;

                    debug!("Executing tool: {}", tool_name);

                    let _start = std::time::Instant::now();
                    let result = self
                        .execute_single_tool(tool_call, &tool_context, &progress_cb, context.id())
                        .await;

                    info!(
                        "handle_tool_calls_with_progress: tool={} executed in {:?}",
                        tool_name,
                        _start.elapsed()
                    );

                    // Filesystem state changed on success: earlier identical
                    // reads/runs may now be re-run legitimately.
                    if !result.is_error.unwrap_or(false) && tool_mutates_filesystem(&tool_name) {
                        context.clear_executed_tool_calls();
                    }

                    let rec = ToolCallRecord {
                        name: tool_name.clone(),
                        args: tool_call.function.arguments.to_string(),
                        result: result.content.clone(),
                        success: !result.is_error.unwrap_or(false),
                        duration_ms: _start.elapsed().as_millis() as u64,
                    };
                    collector.record_tool(&rec);
                    context.push_tool_call_record(rec);

                    results.push(result);
                }
            }
        }

        // Merge the skipped calls back in at their original positions, so the
        // batch carries every proposed call in proposal order (see the plain
        // path).
        let mut results = in_proposal_order(tool_calls, results, skipped);

        // Build a map of tool_call_id -> result content for history
        // persistence, after the merge so a skipped call's notice is recorded
        // too (`call.result` then shows "not executed" instead of "running").
        let tool_result_map: std::collections::HashMap<String, String> = results
            .iter()
            .map(|r| (r.tool_call_id.clone(), r.content.clone()))
            .collect();

        // Soft budget reminder, carried on the last result of the batch.
        if let Some(note) = budget_reminder(context) {
            if let Some(last) = results.last_mut() {
                last.content.push_str(&note);
            }
        }

        // NOW add assistant message carrying EVERY proposed call, immediately
        // followed by one tool result per call (skipped calls carry a
        // "not executed" result — see the plain path for why the assistant
        // message keeps them).
        let mut assistant_msg = original_response.message.clone();
        assistant_msg.tool_calls = Some(tool_calls.to_vec());

        let mut batch = Vec::with_capacity(1 + results.len());
        batch.push(assistant_msg);
        for result in &results {
            batch.push(Message {
                role: Role::Tool,
                content: result.content.clone(),
                content_blocks: None,
                reasoning_content: None,
                name: None,
                tool_calls: None,
                tool_call_id: Some(result.tool_call_id.clone()),
                metadata: None,
            });
        }
        context.add_batch(batch);

        // Check execution controller before next iteration
        {
            let ctrl = self.controller_for(context.id()).await;
            if let Some(ctrl) = ctrl {
                if let Err(reason) = ctrl.check_and_wait().await {
                    return Ok(crate::providers::CompletionResponse {
                        message: Message {
                            role: Role::Assistant,
                            content: format!("Execution halted: {}", reason),
                            content_blocks: None,
                            reasoning_content: None,
                            name: None,
                            tool_calls: None,
                            tool_call_id: None,
                            metadata: None,
                        },
                        usage: None,
                        model: "system".to_string(),
                        finish_reason: Some("cancelled".to_string()),
                    });
                }
            }
        }

        // Get final response with progress (recursive LLM call)
        let recursive_llm_start = std::time::Instant::now();
        info!("handle_tool_calls_with_progress: calling recursive get_completion_with_progress ({} tools executed)", results.len());
        let mut final_response = Box::pin(self.get_completion_with_progress(
            context,
            &mut *collector,
            progress_cb,
            user_id,
        ))
        .await?;
        info!(
            "handle_tool_calls_with_progress: recursive get_completion_with_progress returned in {:?}",
            recursive_llm_start.elapsed()
        );

        // Accumulate token usage from this LLM completion in the tool loop
        if let Some(ref usage) = final_response.usage {
            context.accumulate_turn_token_usage(usage);
        }

        // Preserve tool calls from the original assistant message so that
        // downstream consumers (session_store, etc.) can see what tools were invoked.
        if let Some(ref original_calls) = original_response.message.tool_calls {
            match final_response.message.tool_calls {
                None => final_response.message.tool_calls = Some(original_calls.clone()),
                Some(ref mut existing) => {
                    let mut merged = original_calls.clone();
                    merged.append(existing);
                    final_response.message.tool_calls = Some(merged);
                }
            }
        }

        // Attach execution results to the preserved tool calls so that history
        // replay can show "Done" instead of "Running".
        if let Some(ref mut calls) = final_response.message.tool_calls {
            for call in calls.iter_mut() {
                if call.result.is_none() {
                    if let Some(result_content) = tool_result_map.get(&call.id) {
                        call.result = Some(result_content.clone());
                    }
                }
            }
        }

        Ok(final_response)
    }
}

/// Turn steers into the message the model sees, or `None` when there are none.
///
/// The framing is the whole point: a mid-turn instruction must read as an
/// amendment — "applies from here" — not as a new request, or the model
/// re-does work it has already finished. Split out from the loop so that
/// wording is testable without a running turn.
fn format_steers(steers: &[String]) -> Option<String> {
    match steers {
        [] => None,
        [one] => Some(format!(
            "[The user sent this while you were working — it changes nothing already done, \
             and applies from here] {one}"
        )),
        many => Some(format!(
            "[The user sent {} more instructions while you were working — they change nothing \
             already done, and apply from here]\n{}",
            many.len(),
            many.iter()
                .map(|s| format!("- {s}"))
                .collect::<Vec<_>>()
                .join("\n")
        )),
    }
}

/// Fold notes a tool left on its context into the tool results.
///
/// A tool that blocked on a person (`android_hand_to_user`) collected what
/// they said while it waited, and there is nowhere else to put it: the
/// controller's steer queue is drained only *between* iterations, so a steer
/// that arrives mid-handoff would reach the model after the handoff's result.
/// Attaching it to the handoff's own result puts it in the right order — the
/// person's remark belongs with the step it happened during.
///
/// The note goes on the last result of the batch, which is where the handoff
/// put it in every real call: a batch runs its tools in order, and a tool that
/// waits on a human runs alone.
fn attach_notices(tool_context: &crate::tools::ToolContext, results: &mut [ToolResult]) {
    let notices = tool_context.drain_notices();
    if notices.is_empty() {
        return;
    }
    let Some(last) = results.last_mut() else {
        return;
    };
    let mut text = String::from(
        "\n\n[Sent while this step was waiting on you; it came after the question was \
         answered:]",
    );
    for notice in &notices {
        text.push_str("\n- ");
        text.push_str(notice);
    }
    last.content.push_str(&text);
}

/// Split one round's proposed calls into the calls to run and the 1:1
/// tool-result messages for the ones that will not run.
///
/// Three reasons a call does not run, and each produces a distinct message so
/// the model can act on it:
///
/// - **over the per-round cap** ([`over_cap_note`]) — the call is deferred, and
///   saying so is the whole point: the model re-proposes it next round. This
///   used to be a bare `.take()`: the over-cap calls vanished from the batch,
///   no result was emitted, and a model that believed it had made four reads
///   got three with no way to know which.
/// - **a duplicate** — the identical `(tool, args)` pair already ran this turn
///   and is meaningless to repeat; the note is what stops a looping model from
///   re-proposing it.
/// - **not allowed in this delegation scope** — a narrowing rule, named as such.
///
/// The returned messages are kept 1:1 with the *original* proposal so strict
/// pairing providers (DeepSeek) accept the assistant message that still
/// carries all the `tool_calls` ids. A skipped call is recorded in
/// `skipped` (by `tool_call_id`) so the caller can attach its result after the
/// real results, in proposal order.
fn split_executable_calls(
    agent: &Agent,
    context: &Context,
    tool_calls: &[ToolCall],
    max_tools_per_round: usize,
) -> (Vec<ToolCall>, Vec<(String, String)>) {
    let mut runnable = Vec::new();
    let mut skipped: Vec<(String, String)> = Vec::new();
    let cap = max_tools_per_round;

    for (index, call) in tool_calls.iter().enumerate() {
        let name = &call.function.name;
        if index >= cap {
            skipped.push((call.id.clone(), over_cap_note(cap)));
            continue;
        }
        if agent.repeats_are_meaningless(name)
            && context.is_tool_call_duplicate(name, &call.function.arguments)
        {
            warn!("Duplicate tool call detected: {} with same args, skipping", name);
            skipped.push((
                call.id.clone(),
                "[Not executed — an identical call already ran this turn; repeating it would \
                 return the same result. Use that result.]"
                    .to_string(),
            ));
            continue;
        }
        if !context.is_tool_allowed(name) {
            warn!("Tool '{}' is not allowed in this delegation scope, skipping", name);
            skipped.push((
                call.id.clone(),
                "[Not executed — this tool is not allowed in the current delegation scope.]"
                    .to_string(),
            ));
            continue;
        }
        runnable.push(call.clone());
    }

    (runnable, skipped)
}

/// Merge the real tool results and the skipped-call notices back into the
/// proposal's original order.
///
/// `results` are the outcomes of `runnable` calls; `skipped` are the notices
/// for the rest. Each is keyed by `tool_call_id`, so ordering by the original
/// proposal is what puts every result next to the call it answers — the shape
/// the provider requires, regardless of how the two lists interleaved.
fn in_proposal_order(
    tool_calls: &[ToolCall],
    mut results: Vec<ToolResult>,
    mut skipped: Vec<(String, String)>,
) -> Vec<ToolResult> {
    let mut by_id: std::collections::HashMap<String, ToolResult> = results
        .drain(..)
        .map(|result| (result.tool_call_id.clone(), result))
        .collect();
    for (id, content) in skipped.drain(..) {
        by_id.insert(id.clone(), ToolResult::error(&id, content));
    }
    tool_calls
        .iter()
        .filter_map(|call| by_id.remove(&call.id))
        .collect()
}

#[cfg(test)]
mod steer_format_tests {
    use super::{attach_notices, format_steers};
    use crate::providers::ToolResult;

    #[test]
    fn no_steers_means_no_message() {
        assert_eq!(format_steers(&[]), None);
    }

    #[test]
    fn one_steer_says_what_it_does_not_change() {
        let text = format_steers(&["use the other tab".to_string()]).expect("message");
        assert!(text.contains("use the other tab"), "{text}");
        // The two clauses that keep the turn from starting over.
        assert!(text.contains("changes nothing already done"), "{text}");
        assert!(text.contains("applies from here"), "{text}");
    }

    #[test]
    fn several_steers_are_listed_in_order() {
        let text = format_steers(&["first".to_string(), "second".to_string()]).expect("message");
        assert!(text.contains("2 more instructions"), "{text}");
        let first = text.find("- first").expect("first listed");
        let second = text.find("- second").expect("second listed");
        assert!(first < second, "{text}");
    }

    #[test]
    fn the_users_words_are_not_reworded() {
        let original = "别管那个了，先存草稿";
        let text = format_steers(&[original.to_string()]).expect("message");
        assert!(text.contains(original), "{text}");
    }

    // ── Notices: what a person said while a tool waited ────────────────

    fn tool_result(id: &str, content: &str) -> ToolResult {
        ToolResult {
            tool_call_id: id.to_string(),
            role: crate::providers::Role::Tool,
            content: content.to_string(),
            is_error: None,
        }
    }

    #[test]
    fn a_note_rides_with_the_result_of_the_tool_that_waited() {
        let controller = crate::acp::ExecutionController::new();
        controller.note("actually, log in with the other account");
        let context = crate::tools::ToolContext::new("u", "conv").with_steers(Some(controller));
        let mut results = vec![tool_result(
            "call-1",
            "User said \"Done\"; the screen changed.",
        )];
        attach_notices(&context, &mut results);
        assert!(results[0].content.contains("the other account"), "{}", results[0].content);
        // The remark has to read as *part of the handoff*, not as something
        // that happened after it.
        assert!(
            results[0].content.contains("while this step was waiting"),
            "{}",
            results[0].content
        );
    }

    #[test]
    fn a_note_is_not_repeated_on_the_next_tool_result() {
        let controller = crate::acp::ExecutionController::new();
        controller.note("one remark");
        let context = crate::tools::ToolContext::new("u", "conv").with_steers(Some(controller));
        let mut first = vec![tool_result("call-1", "done")];
        attach_notices(&context, &mut first);
        let mut second = vec![tool_result("call-2", "done")];
        attach_notices(&context, &mut second);
        assert_eq!(second[0].content, "done");
    }

    #[test]
    fn a_turn_with_no_controller_leaves_its_results_alone() {
        // Outside an agent turn nothing can collect a note; the result must be
        // byte-for-byte what the tool produced.
        let context = crate::tools::ToolContext::new("u", "conv");
        let mut results = vec![tool_result("call-1", "Tapped (1, 2).")];
        attach_notices(&context, &mut results);
        assert_eq!(results[0].content, "Tapped (1, 2).");
    }
}
