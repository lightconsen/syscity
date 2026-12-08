//! LLM completion calls, model resolution, context compaction, and request snapshots.
//! (Split out of the former single-file `agent_engine.rs`; same `impl Agent`.)

use tokio_stream::StreamExt;

use crate::observe::TurnMetricsCollector;
use crate::providers::{CompletionRequest, Message, Role, ToolCall};
use tracing::{debug, info, warn};

use super::super::*;

/// Injected once when an LLM round ends with neither text nor tool calls —
/// e.g. a reasoning-only stream that exhausted its output budget, or a
/// provider that silently stops. Pushes the model to actually answer instead
/// of completing the turn with a blank reply.
const EMPTY_REPLY_NUDGE: &str = "你的上一条回复内容为空（没有生成任何文字，也没有调用工具）。请直接继续：要么基于已有信息给出最终回答，要么执行下一步操作，不要返回空内容。\n\
Your previous reply was empty (no text and no tool calls were produced). Continue directly: give your final answer based on what you already have, or take the next concrete step — do not reply with empty content.";

/// Some providers (deepseek-v4-pro via a relay) stream tool-call intent as
/// template markup in the content channel — `<｜DSML｜tool_calls>`,
/// `<｜｜DSML｜｜invoke ...>` — expecting a structured `tool_calls` sidecar
/// that never arrives. A round whose whole output is such markup carries no
/// answer, so it must not complete the turn: the markup would be stored and
/// displayed verbatim as the reply (observed in real turns). Half- and
/// full-width pipe forms are both listed because the mangling happens
/// upstream of this repo.
const UNPARSED_TOOL_MARKERS: &[&str] = &[
    "|tool_calls",
    "｜tool_calls",
    "|DSML",
    "｜DSML",
    "|invoke",
    "｜invoke",
    "<tool_call>",
    "<function_calls>",
];

/// Whether this content is (mostly) unparsed tool-call markup rather than an
/// answer. A template leak puts a marker within the first few characters —
/// including the leading `<` the mangled forms carry — so the check scans
/// only the head of the content, and an answer that merely mentions the
/// syntax later on is still delivered.
pub(crate) fn looks_like_unparsed_tool_markup(content: &str) -> bool {
    let head: String = content.trim_start().chars().take(200).collect();
    UNPARSED_TOOL_MARKERS
        .iter()
        .any(|marker| head.contains(marker))
}

/// Remove unparsed tool-call markup from a reply that also carries prose.
///
/// Returns `None` when there is nothing to strip, and `Some("")` when the
/// reply was nothing but markup and no answer survives. The markup arrives in
/// two shapes: whole `<…DSML…>` elements, and the closing tag fragments a
/// truncated stream leaves behind (`</｜｜DSML｜｜ calls>`, seen verbatim as a
/// GAIA answer). Everything from the first marker to the end of its line is
/// dropped, along with any line that is only tag punctuation.
pub(crate) fn strip_tool_markup(content: &str) -> Option<String> {
    if !UNPARSED_TOOL_MARKERS
        .iter()
        .any(|marker| content.contains(marker))
    {
        return None;
    }
    let kept: Vec<&str> = content
        .lines()
        .filter(|line| {
            !UNPARSED_TOOL_MARKERS
                .iter()
                .any(|marker| line.contains(marker))
        })
        .filter(|line| {
            let trimmed = line.trim();
            !(trimmed.starts_with('<') && trimmed.ends_with('>') && trimmed.len() < 120)
        })
        .collect();
    let joined = kept.join("\n");
    // Collapse the blank runs a removed block leaves behind, so the answer
    // reads as the prose that was around it.
    let mut out = String::with_capacity(joined.len());
    let mut blanks = 0usize;
    for line in joined.lines() {
        if line.trim().is_empty() {
            blanks += 1;
            if blanks > 1 {
                continue;
            }
        } else {
            blanks = 0;
        }
        out.push_str(line);
        out.push('\n');
    }
    Some(out.trim().to_string())
}

/// Injected when a round's only output is unparsed tool-call markup (see
/// [`looks_like_unparsed_tool_markup`]). The next round runs without tools,
/// so whatever the model wanted to call, the honest move is to answer with
/// what it already gathered.
const MARKUP_NUDGE: &str = "你的上一条回复只包含未解析的工具调用标记文本，没有真正的回答。不要再尝试调用工具：请直接基于已有的工具结果给出给用户的最终回答。\n\
Your previous reply contained only unparsed tool-call markup text, not an answer. Do not try to call tools again: give your final answer to the user directly based on the tool results you already have.";

impl Agent {
    /// Whether this agent's tool manifest has crossed the indexed-surface
    /// tripwire (`docs/modules/tools.md`).
    ///
    /// One decision point, asked both by the advertisement (what to send) and
    /// by the execution path (whether `tool_call` may dispatch the bridge).
    /// Computed from the flat manifest the *advertisement* would carry, so the
    /// two cannot disagree — a turn whose bridge was advertised is exactly a
    /// turn where `indexed_tools` is set on the execution context.
    ///
    /// The decision requires a full `get_available()` + serialise pass over
    /// every tool, and is asked more than once per round (the advertisement,
    /// then the execution gate). It is cached keyed by the registry's
    /// [`ToolRegistry::epoch`](crate::tools::ToolRegistry::epoch): a registry
    /// whose tool set has not changed (MCP connect/disconnect, plugin load,
    /// breaker trip) yields the cached answer instead of rescanning.
    pub(crate) fn indexed_surface_active(&self) -> bool {
        let epoch = self.tools.epoch();
        if let Ok(cache) = self.indexed_surface_cache.lock() {
            if let Some((cached_epoch, decision)) = *cache {
                if cached_epoch == epoch {
                    return decision;
                }
            }
        }

        let context = self.build_tool_context("", "", None);
        let manifest_bytes: usize = self
            .tools
            .get_available(&context)
            .iter()
            .map(|def| serde_json::to_string(def).map(|s| s.len()).unwrap_or(0))
            .sum();
        let decision =
            crate::tools::tool_search::should_degrade(manifest_bytes, self.provider.max_context());

        if let Ok(mut cache) = self.indexed_surface_cache.lock() {
            *cache = Some((epoch, decision));
        }
        decision
    }

    /// The tools to advertise this request: the full manifest, or the indexed
    /// surface when that manifest has crossed the tripwire.
    ///
    /// Below the threshold (`docs/modules/tools.md`: 32 KiB or 10% of the
    /// model's window) the ordinary per-request exclusion filter decides, as
    /// before. Above it, advertising every schema is what makes the request
    /// expensive, so the model is offered `tool_search` / `tool_describe` /
    /// `tool_call` plus nothing else — a few hundred bytes instead of the
    /// manifest. The bridge runs the named tool through the same registry gate
    /// as a direct call, so this changes *visibility*, never permission.
    pub(crate) fn preferred_tool_definitions(
        &self,
        tool_context: &crate::tools::ToolContext,
    ) -> Vec<crate::providers::FunctionDefinition> {
        let flat = self.tools.get_available(tool_context);
        let manifest_bytes: usize = flat
            .iter()
            .map(|def| serde_json::to_string(def).map(|s| s.len()).unwrap_or(0))
            .sum();
        let window = self.provider.max_context();
        if !crate::tools::tool_search::should_degrade(manifest_bytes, window) {
            return flat;
        }

        tracing::info!(
            manifest_bytes,
            window,
            tools = flat.len(),
            "tool manifest over the indexed-surface threshold — advertising \
             tool_search/tool_describe/tool_call instead"
        );

        // The bridge tools' `is_available` reads `indexed_tools`, so a context
        // carrying it is the one on which they are advertised *and* on which
        // the registry will let `tool_call` dispatch. The bridge is built from
        // the same live registry, so the catalogue it searches is exactly the
        // manifest that is being withheld here.
        let indexed_context = tool_context.clone().with_indexed_tools(true);
        crate::tools::tool_search::bridge_tools(self.tools.clone())
            .into_iter()
            .filter(|tool| tool.is_available(&indexed_context))
            .map(|tool| crate::providers::FunctionDefinition {
                name: tool.name().to_string(),
                description: tool.description().to_string(),
                parameters: tool.parameters_schema(),
            })
            .collect()
    }

    /// Resolve the effective model id for a conversation, using the same
    /// precedence as the send path: per-session binding > temporary override >
    /// agent default > provider default.
    pub(crate) async fn resolve_model_id(&self, conversation_id: &str) -> String {
        let session_model = self
            .session_models
            .read()
            .await
            .get(conversation_id)
            .cloned();
        let override_model = self.model_override.read().await.clone();
        session_model
            .or(override_model)
            .or(self.model.clone())
            .unwrap_or_else(|| self.provider.default_model().to_string())
    }

    /// Persist a compact snapshot of one outgoing LLM request — resolved model
    /// id, system prompt, and the tool names/schemas offered — into the
    /// `request_snapshots` side table, for post-hoc debugging of turns where
    /// the model behaved oddly. Fire-and-forget: insert failures are logged,
    /// never propagated. Only the first send attempt of a request is
    /// snapshotted (a compaction retry changes the messages, not the header).
    pub(crate) fn persist_request_snapshot(
        &self,
        context: &Context,
        model_id: &str,
        tools: &[crate::providers::ToolDefinition],
    ) {
        let Some(store) = self.session_store.clone() else {
            return;
        };
        // Copy everything the snapshot needs into owned data before spawning:
        // `RequestSnapshot` borrows, and borrowed locals cannot escape into a
        // `'static` task.
        let session_id = self.session_id.clone();
        let conversation_id = context.id().to_string();
        let agent_id = self.agent_id.clone();
        let model = model_id.to_string();
        let system_prompt = context.system_prompt().to_string();
        let tools_json = super::super::session_store::compact_tools_json(tools);
        tokio::spawn(async move {
            // Counted: shutdown waits for this write before closing storage.
            let _owed = crate::agent::writes::pending().guard();
            let snapshot = super::super::session_store::RequestSnapshot {
                session_id: session_id.as_deref(),
                conversation_id: Some(&conversation_id),
                agent_id: Some(&agent_id),
                model: &model,
                system_prompt: &system_prompt,
                tools_json: &tools_json,
            };
            if let Err(e) = store.save_request_snapshot(&snapshot).await {
                warn!("Failed to save request snapshot: {}", e);
            }
        });
    }

    /// Get a completion from the LLM, handling tool calls.
    ///
    /// Thin wrapper over [`Agent::get_completion_inner`] with `final_round = false`.
    pub(crate) async fn get_completion(
        &self,
        context: &mut Context,
        user_id: &str,
    ) -> crate::Result<crate::providers::CompletionResponse> {
        // An LLM round can end with neither text nor tool calls (e.g. a
        // reasoning-only stream that exhausted its output budget, or the
        // provider silently stopping). That must not complete the turn as a
        // blank reply — nudge once toward a real answer, then surface
        // whatever comes back (honest even if still empty).
        let mut nudged_empty = false;
        loop {
            let response = self.get_completion_inner(context, user_id, false).await?;
            let has_output = !response.message.content.trim().is_empty()
                || response
                    .message
                    .tool_calls
                    .as_ref()
                    .is_some_and(|c| !c.is_empty());
            if has_output || nudged_empty {
                return Ok(response);
            }
            nudged_empty = true;
            warn!(
                "LLM returned an empty reply (no text, no tool calls); nudging once toward a response"
            );
            context.add_message(Message {
                role: Role::User,
                content: EMPTY_REPLY_NUDGE.to_string(),
                content_blocks: None,
                reasoning_content: None,
                name: None,
                tool_calls: None,
                tool_call_id: None,
                metadata: None,
            });
        }
    }

    /// Get a completion from the LLM, handling tool calls.
    ///
    /// When `final_round == true` the model is NOT offered tools and residual
    /// tool calls are discarded, so it can only write a text answer — used to
    /// close a turn with a real summary after the tool budget is exhausted.
    pub(crate) async fn get_completion_inner(
        &self,
        context: &mut Context,
        user_id: &str,
        final_round: bool,
    ) -> crate::Result<crate::providers::CompletionResponse> {
        let cfg = self.config_snapshot();
        // If the context is over-budget, reduce it before sending (persisting
        // the compaction mask so a restart can rehydrate the same boundary).
        // No observability collector exists on this (non-progress) path, so
        // compression events here are not recorded.
        self.compact_context_if_needed(context, &cfg, None).await;

        // Attachment refs in tool results: current turn materializes to
        // images, older turns degrade to placeholders (request clone only).
        let mut messages = context.to_messages();
        crate::attachments::materialize_history(&mut messages);

        // Get available tools (skipped on the final round so the model can no
        // longer request more tools — it must write its closing summary).
        let tools: Vec<crate::providers::ToolDefinition> = if final_round {
            Vec::new()
        } else {
            let tool_context =
                self.build_tool_context(user_id, context.id(), context.delegation().cloned());
            let tool_defs = self.preferred_tool_definitions(&tool_context);
            let has_tools = !tool_defs.is_empty();
            // Convert FunctionDefinition to ToolDefinition. Kept owned so the
            // request can be re-armed after a compaction retry below.
            if has_tools && self.provider.supports_tools() {
                tool_defs
                    .into_iter()
                    .map(|f| crate::providers::ToolDefinition {
                        tool_type: "function".to_string(),
                        function: f,
                    })
                    .collect()
            } else {
                Vec::new()
            }
        };

        let extra = self.extra_params_for(context.id()).await;
        let mut request = CompletionRequest {
            model: self.model.clone(),
            messages,
            temperature: Some(cfg.temperature),
            max_tokens: Some(cfg.max_tokens),
            stream: false,
            extra,
            ..Default::default()
        };
        self.patch_request_for_reasoning(&mut request);
        if !tools.is_empty() {
            request.tools = Some(tools.clone());
        }

        // Check live cost guard before calling provider. Scoped per agent, so
        // one person's runaway loop cannot exhaust the shared hourly allowance
        // and refuse everybody else.
        if let Some(ref guard) = self.cost_guard {
            if guard.is_exceeded_for(&self.agent_id) {
                return Err(crate::error::SyscityError::Validation(
                    "Budget limit exceeded — refusing provider call. Adjust daily_limit_cents or \
                     hourly_action_limit in config."
                        .to_string(),
                ));
            }
        }

        // Snapshot what is about to be sent (one row per LLM request). The
        // routing ref may carry a `cloud/` qualifier; store the bare model id.
        let model_id = self.resolve_model_id(context.id()).await;
        let snapshot_model = crate::model_router::parse_model_ref(&model_id).1;
        self.persist_request_snapshot(context, snapshot_model, &tools);

        // Get completion — use model router when available for key rotation /
        // fallback. If the provider rejects the request as over its context
        // window, compact the context and retry once instead of failing.
        //
        // Sampling knobs are pinned on the router call rather than left on
        // `request`: the router builds its own request, so anything it is not
        // told explicitly is dropped. `temperature` / `max_tokens` come from the
        // agent config, which is what `config.set` and the scalar optimizer
        // change — a drop here would make both silently inert.
        let sampling = crate::model_router::CompletionParams {
            temperature: Some(cfg.temperature),
            max_tokens: Some(cfg.max_tokens),
            // Carried explicitly: `build_request` sets `extra: None`, so on the
            // router path (the one the gateway takes) the thinking budget and
            // any reasoning patch would otherwise be dropped.
            extra: request.extra.clone(),
        };
        let mut retried = false;
        let response = loop {
            let outcome = if let Some(ref router) = self.model_router {
                let req_tools = request.tools.take();
                match router
                    .complete_with_route_and_params(
                        &model_id,
                        request.messages,
                        req_tools,
                        sampling.clone(),
                    )
                    .await
                {
                    Ok((resp, rec)) => {
                        // Non-progress path has no turn collector; surface the
                        // route decision at debug level for replay/debugging.
                        debug!(
                            "[observe] route record: {}",
                            serde_json::to_string(&rec).unwrap_or_default()
                        );
                        Ok(resp)
                    }
                    Err(e) => Err(e),
                }
            } else {
                self.provider.complete(request.clone()).await
            };

            match outcome {
                Ok(r) => break r,
                Err(e)
                    if !retried
                        && crate::model_router::FailureClass::from_error(&e, None)
                            == crate::model_router::FailureClass::ContextLength =>
                {
                    retried = true;
                    info!(
                        "[compaction] provider rejected context as too long — compacting and \
                         retrying once"
                    );
                    self.compact_context_forced(context, &cfg, None).await;
                    let mut messages = context.to_messages();
                    crate::attachments::materialize_history(&mut messages);
                    request.messages = messages;
                    if !tools.is_empty() {
                        request.tools = Some(tools.clone());
                    }
                }
                Err(e) => return Err(e),
            }
        };

        // Record token usage in cost guard — against this agent's own share as
        // well as the gateway's, so the per-agent limit has something to read.
        // The whole `Usage` goes in, not two counts, because the prompt cache
        // bills a hit (0.1×) and a write (1.25×) differently from fresh input.
        if let Some(ref guard) = self.cost_guard {
            if let Some(ref usage) = response.usage {
                guard.record_usage_details(
                    Some(self.agent_id.as_str()),
                    usage,
                    response.model.as_str(),
                );
            }
        }

        // Handle tool calls if present — unless this is the final round, in
        // which case residual tool calls are discarded so the agent cannot loop
        // back into the tool-iteration guard.
        if !final_round {
            if let Some(tool_calls) = &response.message.tool_calls {
                if !tool_calls.is_empty() {
                    debug!("Processing {} tool calls", tool_calls.len());
                    return self
                        .handle_tool_calls(context, None, &response, tool_calls, user_id)
                        .await;
                }
            }

            // A reply that is only unparsed tool-call markup is not an
            // answer: the model wrote the tool-call template as plain text
            // and no structured calls arrived. Recording it and closing the
            // turn would store the template as the reply. Record the round
            // (strict-pairing providers need the assistant turn between tool
            // results and the next request), nudge the model to summarize,
            // then run one no-tools round so the turn ends with a real
            // answer. `final_round` keeps this from re-firing: one extra
            // round, never a loop.
            if looks_like_unparsed_tool_markup(&response.message.content) {
                warn!(
                    "LLM reply was only unparsed tool-call markup; forcing a no-tools summary round"
                );
                context.add_message(response.message.clone());
                context.add_message(Message::user(MARKUP_NUDGE.to_string()));
                return Box::pin(self.get_completion_inner(context, user_id, true)).await;
            }
        } else if let Some(cleaned) = strip_tool_markup(&response.message.content) {
            // The final round is reached precisely when the budget is spent,
            // which is when a model is most likely to try one more call it is
            // no longer allowed to make — and some providers (deepseek-v4 via
            // a relay) emit that attempt as template text. There is no round
            // left to nudge, so strip the markup instead of storing it as the
            // answer: two GAIA trials answered with `</｜｜DSML｜｜ calls>`.
            warn!("LLM's final-round reply carried unparsed tool-call markup; stripped it");
            let mut cleaned_response = response;
            cleaned_response.message.content = cleaned;
            cleaned_response.message.tool_calls = None;
            context.add_message(cleaned_response.message.clone());
            return Ok(cleaned_response);
        }

        // Add assistant message to context (final round never carries dangling
        // tool calls into history).
        let mut final_message = response.message.clone();
        if final_round {
            final_message.tool_calls = None;
        }
        context.add_message(final_message);

        Ok(response)
    }

    /// If `context` is over-budget, compact it and persist a durable
    /// compaction record so a later restart can rehydrate `[summary] + tail`
    /// instead of replaying the full history.
    pub(crate) async fn compact_context_if_needed(
        &self,
        context: &mut Context,
        cfg: &crate::agent::AgentConfig,
        collector: Option<&mut TurnMetricsCollector>,
    ) {
        // If the context is over-budget, try to reduce it before sending.
        if context.needs_pruning() {
            self.compact_context_forced(context, cfg, collector).await;
        }
    }

    /// Force a compaction regardless of the local token budget, then persist
    /// the boundary. Used by the overflow retry: when the provider rejects the
    /// request as over its real context window, `needs_pruning()` may still be
    /// false (our estimate is larger than the model's limit), so compaction
    /// must not be gated on it.
    /// The one place that looks at both budget levers before a request goes out.
    ///
    /// Two mechanisms act on budget today and neither knows about the other:
    /// context compaction (driven by `Context::needs_pruning`, an absolute
    /// token budget) and the router's cost-aware steering (driven by its own
    /// spend against its own limit). This decides what *this* loop should do,
    /// and records what it saw — including the lever it deliberately leaves
    /// alone.
    ///
    /// Compaction wins when both apply, and it is the only lever the agent
    /// pulls: freeing context is local and immediate, and it makes the request
    /// cheaper without changing which model answers. The model choice belongs
    /// to the router, which already steers to its cheapest candidate once its
    /// own budget is spent — a second place deciding it here would be the
    /// opposite of unifying the two.
    fn decide_session_budget(
        &self,
        context: &Context,
        collector: &mut TurnMetricsCollector,
    ) -> bool {
        let tokens = context.token_count();
        let max_tokens = context.max_context_tokens();
        let pressured = context.needs_pruning();

        // Recorded per agent: the turn record is this agent's, and the
        // gateway-wide figure would read as "spend 300c of 500c" on every one
        // of a hundred agents.
        let (spend_cents, limit_cents) = match self.cost_guard.as_ref() {
            Some(guard) => (
                guard.agent_spend(&self.agent_id).daily_spend_cents,
                guard.agent_daily_limit_cents(&self.agent_id),
            ),
            None => (0, 0),
        };
        // The routing lever's state, so one record explains both.
        let routing = self.model_router.as_ref().map(|_| {
            if limit_cents == 0 {
                "router attached; no daily cost limit configured".to_string()
            } else {
                format!("router attached; spend {spend_cents}c of {limit_cents}c daily limit")
            }
        });

        collector.record_budget_decision(crate::observe::record::BudgetDecisionRecord {
            tokens,
            max_tokens,
            spend_cents,
            limit_cents,
            decision: if pressured { "compact" } else { "none" }.to_string(),
            routing,
        });
        pressured
    }

    pub(crate) async fn compact_context_forced(
        &self,
        context: &mut Context,
        cfg: &crate::agent::AgentConfig,
        collector: Option<&mut TurnMetricsCollector>,
    ) {
        let tokens_before = context.token_count();
        // Which model summarises: the agent's explicit `compaction_model` first,
        // then the router's `compaction` role. Only a named model turns on the
        // LLM round — an unconfigured deployment keeps the free heuristic path,
        // so nothing starts spending a model call it did not ask for.
        let compaction_model = match (&cfg.compaction_model, &self.model_router) {
            (Some(model), _) => Some(model.clone()),
            (None, Some(router)) => {
                router
                    .role_model(crate::model_router::roles::ROLE_COMPACTION)
                    .await
            }
            (None, None) => None,
        };
        if let Some(compaction_model) = compaction_model {
            // LLM-assisted compaction: produce a high-quality summary.
            let compressor =
                crate::agent::compressor::ContextCompressor::new(cfg.max_context_tokens);
            let history = context.history().to_vec();
            let compacted = compressor
                .compact_with_llm(&history, &self.provider, Some(compaction_model.as_str()), 2, 6)
                .await;
            context.replace_messages(compacted);
            if let Some(c) = collector {
                c.record_compression(tokens_before, context.token_count(), "llm_summary");
            }
        } else {
            // Fallback: drop middle messages and insert a placeholder summary.
            // This keeps the context coherent without an extra LLM call.
            context.summarize();
            if let Some(c) = collector {
                c.record_compression(tokens_before, context.token_count(), "heuristic_summary");
            }
        }
        self.record_compaction_boundary(context).await;
    }

    /// Persist the current compaction mask.
    ///
    /// The boundary anchor is the first message after the summary that is safe
    /// to replay from persistence: a user message or an assistant message
    /// without tool calls. Tool results and tool-calling assistant turns are
    /// not stored in `chat_messages`, so anchoring on them would leave a broken
    /// pair on rehydration.
    pub(crate) async fn record_compaction_boundary(&self, context: &Context) {
        let Some(summary_idx) = context
            .history()
            .iter()
            .position(|m| m.name.as_deref() == Some("compaction_summary"))
        else {
            return;
        };
        let summary = context.history()[summary_idx].content.clone();
        let Some(boundary) = context.history()[summary_idx + 1..].iter().find(|m| {
            m.role != crate::providers::Role::Tool
                && !(m.role == crate::providers::Role::Assistant && m.tool_calls.is_some())
        }) else {
            return;
        };
        let Some(store) = self.chat_history() else {
            return;
        };
        if let Err(e) = store
            .record_compaction(
                context.id(),
                &boundary.role.to_string(),
                &boundary.content,
                &summary,
            )
            .await
        {
            warn!("[compaction] failed to persist compaction boundary: {}", e);
        }
    }

    /// Get a completion from the LLM with progress callbacks.
    ///
    /// Thin wrapper over [`Agent::get_completion_with_progress_inner`] with
    /// `final_round = false` — ordinary rounds may request tools.
    pub(crate) async fn get_completion_with_progress(
        &self,
        context: &mut Context,
        collector: &mut TurnMetricsCollector,
        progress_cb: ProgressCallback,
        user_id: &str,
    ) -> crate::Result<crate::providers::CompletionResponse> {
        // Same empty-reply guard as [`Agent::get_completion`]: a round that
        // yields neither text nor tool calls must not complete the turn blank.
        let mut nudged_empty = false;
        loop {
            let response = self
                .get_completion_with_progress_inner(
                    context,
                    collector,
                    progress_cb.clone(),
                    user_id,
                    false,
                )
                .await?;
            let has_output = !response.message.content.trim().is_empty()
                || response
                    .message
                    .tool_calls
                    .as_ref()
                    .is_some_and(|c| !c.is_empty());
            if has_output || nudged_empty {
                return Ok(response);
            }
            nudged_empty = true;
            warn!(
                "LLM round returned an empty reply (no text, no tool calls); nudging once toward a response"
            );
            context.add_message(Message {
                role: Role::User,
                content: EMPTY_REPLY_NUDGE.to_string(),
                content_blocks: None,
                reasoning_content: None,
                name: None,
                tool_calls: None,
                tool_call_id: None,
                metadata: None,
            });
        }
    }

    /// Get a completion from the LLM with progress callbacks.
    ///
    /// When `final_round == true` the model is NOT offered any tools and any
    /// residual tool calls in its reply are discarded — it can only write a
    /// text answer. Used after the tool-iteration budget is exhausted so the
    /// agent always closes with a real user-facing summary instead of a canned
    /// "reached the maximum number of tool calls" message.
    pub(crate) async fn get_completion_with_progress_inner(
        &self,
        context: &mut Context,
        collector: &mut TurnMetricsCollector,
        progress_cb: ProgressCallback,
        user_id: &str,
        final_round: bool,
    ) -> crate::Result<crate::providers::CompletionResponse> {
        let cfg = self.config_snapshot();
        // Attachment refs in tool results: current turn materializes to
        // images, older turns degrade to placeholders (request clone only).
        let mut messages = context.to_messages();
        crate::attachments::materialize_history(&mut messages);
        let user_msg_count = messages.iter().filter(|m| m.role == Role::User).count();
        let assistant_msg_count = messages
            .iter()
            .filter(|m| m.role == Role::Assistant)
            .count();
        let tool_msg_count = messages.iter().filter(|m| m.role == Role::Tool).count();
        info!(
            "get_completion_with_progress: entry — msgs={} (user={}, asst={}, tool={})",
            messages.len(),
            user_msg_count,
            assistant_msg_count,
            tool_msg_count
        );

        // Get available tools (skipped on the final round so the model can no
        // longer request more tools — it must write its closing summary).
        let tools: Vec<crate::providers::ToolDefinition> = if final_round {
            Vec::new()
        } else {
            let tool_context =
                self.build_tool_context(user_id, context.id(), context.delegation().cloned());
            let tool_defs = self.preferred_tool_definitions(&tool_context);
            let has_tools = !tool_defs.is_empty();
            // Convert FunctionDefinition to ToolDefinition. Kept owned so the
            // request can be re-armed after a compaction retry below.
            if has_tools && self.provider.supports_tools() {
                tool_defs
                    .into_iter()
                    .map(|f| crate::providers::ToolDefinition {
                        tool_type: "function".to_string(),
                        function: f,
                    })
                    .collect()
            } else {
                Vec::new()
            }
        };

        let extra = self.extra_params_for(context.id()).await;
        let mut request = CompletionRequest {
            model: self.model.clone(),
            messages,
            temperature: Some(cfg.temperature),
            max_tokens: Some(cfg.max_tokens),
            stream: true,
            extra,
            ..Default::default()
        };
        self.patch_request_for_reasoning(&mut request);
        if !tools.is_empty() {
            request.tools = Some(tools.clone());
        }

        // What should this session do before the request goes out? Compaction
        // is the lever here; the model choice is the router's. Asked before the
        // cost guard so a context that needs room gets it either way.
        if self.decide_session_budget(context, collector) {
            self.compact_context_forced(context, &cfg, Some(collector))
                .await;
        }

        // Check live cost guard before calling provider (this agent's share).
        if let Some(ref guard) = self.cost_guard {
            if guard.is_exceeded_for(&self.agent_id) {
                return Err(crate::error::SyscityError::Validation(
                    "Budget limit exceeded — refusing provider call. Adjust daily_limit_cents or \
                     hourly_action_limit in config."
                        .to_string(),
                ));
            }
        }

        // Notify generating (starting)
        (progress_cb)(ProgressEvent::Generating { content: None }).await;

        // Snapshot what is about to be sent (one row per LLM request). The
        // routing ref may carry a `cloud/` qualifier; store/emit the bare id.
        let model_id = self.resolve_model_id(context.id()).await;
        let bare_model = crate::model_router::parse_model_ref(&model_id)
            .1
            .to_string();
        self.persist_request_snapshot(context, &bare_model, &tools);

        // Snapshot the full request messages (untruncated) for the observability
        // full-trace input. Captured before the stream-setup loop below because
        // the model-router branch moves `request.messages`.
        let input_json = serde_json::to_string(&request.messages).map_err(|e| {
            crate::error::SyscityError::Internal(format!(
                "Failed to serialize request messages: {}",
                e
            ))
        })?;

        // Get streaming completion — use model router when available. If the
        // provider rejects the request as over its context window at stream
        // setup (before any bytes are emitted), compact and retry once.
        //
        // The sampling knobs are pinned on the router call: this is the path
        // the agent normally takes, and the router builds its own request, so
        // `temperature` / `max_tokens` from the agent config would not survive
        // the boundary otherwise. `extra` is pinned for the same reason — it
        // carries the per-session thinking budget.
        let sampling = crate::model_router::CompletionParams {
            temperature: Some(cfg.temperature),
            max_tokens: Some(cfg.max_tokens),
            extra: request.extra.clone(),
        };
        let mut retried = false;
        let (raw_stream, family, round_model, round_provider, route_record) = loop {
            let setup = if let Some(ref router) = self.model_router {
                let req_tools = request.tools.take();
                let stream = router
                    .stream_with_route_and_params(
                        &model_id,
                        request.messages,
                        req_tools,
                        sampling.clone(),
                    )
                    .await;
                let provider = router
                    .provider_for_model(&model_id)
                    .await
                    .unwrap_or_else(|| "router".to_string());
                // Capture the route decision from the successful setup attempt.
                let route_record = stream.as_ref().ok().map(|(_, rec)| rec.clone());
                let stream = stream.map(|(s, _)| s);
                // When using model router, fall back to Generic stream family
                (
                    stream,
                    crate::providers::stream_wrappers::ProviderStreamFamily::Generic,
                    bare_model.clone(),
                    provider,
                    route_record,
                )
            } else {
                let round_model = request
                    .model
                    .clone()
                    .unwrap_or_else(|| self.provider.default_model().to_string());
                let round_provider = self.provider.name().to_string();
                (
                    self.provider.stream(request.clone()).await,
                    self.provider.stream_family(),
                    round_model,
                    round_provider,
                    None,
                )
            };

            match setup {
                (Ok(stream), family, round_model, round_provider, route_record) => {
                    break (stream, family, round_model, round_provider, route_record);
                }
                (Err(e), _, _, _, _)
                    if !retried
                        && crate::model_router::FailureClass::from_error(&e, None)
                            == crate::model_router::FailureClass::ContextLength =>
                {
                    retried = true;
                    info!(
                        "[compaction] provider rejected streaming context as too long — \
                         compacting and retrying once"
                    );
                    self.compact_context_forced(context, &cfg, Some(&mut *collector))
                        .await;
                    let mut messages = context.to_messages();
                    crate::attachments::materialize_history(&mut messages);
                    request.messages = messages;
                    if !tools.is_empty() {
                        request.tools = Some(tools.clone());
                    }
                }
                (Err(e), _, _, _, _) => return Err(e),
            }
        };
        let registry = crate::providers::stream_wrappers::StreamFamilyRegistry::default();
        let mut stream = registry.apply(family, raw_stream);

        // Begin an observability round for this LLM call.
        // The estimate recorded here is the same one the budget, pruning and
        // cost decisions use — which is what makes it comparable with the
        // provider's own count on the same record.
        collector.begin_round(
            &round_provider,
            &round_model,
            Some(input_json),
            Some(context.token_count().min(u32::MAX as usize) as u32),
        );
        // Persist the route decision on the turn record.
        if let Some(rec) = route_record {
            collector.record_route(rec);
        }

        let mut accumulated_text = String::new();
        let mut accumulated_reasoning = String::new();
        let mut accumulated_tool_calls: Vec<ToolCall> = Vec::new();
        let mut finish_reason: Option<String> = None;
        let mut usage: Option<crate::providers::Usage> = None;

        let controller = self.controller_for(context.id()).await;

        while let Some(chunk) = stream.next().await {
            // Stop between chunks, not only between tool iterations: a long
            // generation is one iteration, so without this a `chat.abort` (or a
            // pause) had nothing to interrupt — the turn kept consuming the
            // provider's stream to the end. Dropping out of the loop drops the
            // stream, which is what closes the HTTP body.
            if let Some(ref ctrl) = controller {
                if let Err(reason) = ctrl.wait_until_resumed().await {
                    collector.end_round(usage.as_ref(), Some("aborted".to_string()));
                    let content = if accumulated_text.is_empty() {
                        format!("Execution halted: {reason}")
                    } else {
                        format!("{accumulated_text}\n\n[Execution halted: {reason}]")
                    };
                    return Ok(crate::providers::CompletionResponse {
                        message: Message {
                            role: Role::Assistant,
                            content,
                            content_blocks: None,
                            reasoning_content: None,
                            name: None,
                            tool_calls: None,
                            tool_call_id: None,
                            metadata: None,
                        },
                        usage,
                        model: String::new(),
                        finish_reason: Some("aborted".to_string()),
                    });
                }
            }

            // A chunk that carries a failure ends the round as a failure. The
            // providers used to either end the stream as if it had finished
            // (a truncated reply that looks complete) or write the error into
            // the content (so it became assistant text); this is the one place
            // that decides what a failed stream means.
            if let Some(err) = chunk.error {
                collector.end_round(usage.as_ref(), Some("error".to_string()));
                return Err(crate::error::SyscityError::ExternalService {
                    source: format!("stream failed: {err}"),
                    cause: None,
                });
            }

            // Emit reasoning delta
            if let Some(ref reasoning_delta) = chunk.reasoning_content {
                if !reasoning_delta.is_empty() {
                    collector.round_first_token();
                    collector.push_reasoning_delta(reasoning_delta);
                    accumulated_reasoning.push_str(reasoning_delta);
                    (progress_cb)(ProgressEvent::Generating {
                        content: Some(reasoning_delta.clone()),
                    })
                    .await;
                }
            }

            // Emit text delta
            if let Some(ref text_delta) = chunk.content {
                if !text_delta.is_empty() {
                    collector.round_first_token();
                    collector.push_text_delta(text_delta);
                    accumulated_text.push_str(text_delta);
                    (progress_cb)(ProgressEvent::ContentDelta { text: text_delta.clone() }).await;
                }
            }

            // Accumulate tool calls from stream
            if let Some(ref calls) = chunk.tool_calls {
                for call in calls {
                    // Merge partial tool calls by index (streaming deltas use index as key)
                    let key = call.index.unwrap_or(0);
                    if let Some(existing) = accumulated_tool_calls
                        .iter_mut()
                        .find(|c| c.index == Some(key) || (c.index.is_none() && c.id == call.id))
                    {
                        // Fill in id/type/name from first chunk if they were empty.
                        // Note: some providers (DeepSeek) send the function name
                        // in every delta chunk; unconditionally appending with
                        // push_str would duplicate it (file_readfile_read).
                        if existing.id.is_empty() && !call.id.is_empty() {
                            existing.id = call.id.clone();
                        }
                        if existing.call_type.is_empty() && !call.call_type.is_empty() {
                            existing.call_type = call.call_type.clone();
                        }
                        if existing.function.name.is_empty() && !call.function.name.is_empty() {
                            existing.function.name = call.function.name.clone();
                        }
                        // Some providers (DeepSeek) send the complete JSON
                        // arguments in every delta chunk. If the incoming
                        // chunk looks like a complete JSON value (starts
                        // with `{`/`[` and ends with `}`/`]`), replace the
                        // existing arguments rather than appending.
                        let incoming = &call.function.arguments;
                        let is_complete_json =
                            incoming.starts_with(['{', '[']) && incoming.ends_with(['}', ']']);
                        if is_complete_json && !existing.function.arguments.is_empty() {
                            existing.function.arguments = incoming.clone();
                        } else {
                            existing.function.arguments.push_str(incoming);
                        }
                    } else {
                        accumulated_tool_calls.push(call.clone());
                    }
                }
            }

            if chunk.is_done {
                finish_reason = Some("stop".to_string());
                usage = chunk.usage;
                break;
            }
        }

        // Close the observability round with usage and an accurate finish reason.
        let round_finish_reason = if accumulated_tool_calls.is_empty() {
            "stop".to_string()
        } else {
            "tool_calls".to_string()
        };
        collector.end_round(usage.as_ref(), Some(round_finish_reason));

        // Build the final message
        let final_message = Message {
            role: Role::Assistant,
            content: accumulated_text.clone(),
            content_blocks: None,
            reasoning_content: if accumulated_reasoning.is_empty() {
                None
            } else {
                Some(accumulated_reasoning.clone())
            },
            name: None,
            tool_calls: if accumulated_tool_calls.is_empty() {
                None
            } else {
                Some(accumulated_tool_calls.clone())
            },
            tool_call_id: None,
            metadata: None,
        };

        let response = crate::providers::CompletionResponse {
            message: final_message,
            usage,
            model: self
                .model
                .clone()
                .unwrap_or_else(|| self.provider.default_model().to_string()),
            finish_reason,
        };

        // Record token usage in cost guard. Prefer the provider's own counts —
        // they are the only source that knows which tokens were cache reads or
        // writes. Only when the provider reported nothing do we fall back to
        // the local estimate, which cannot.
        if let Some(ref guard) = self.cost_guard {
            if let Some(ref usage) = response.usage {
                guard.record_usage_details(
                    Some(self.agent_id.as_str()),
                    usage,
                    response.model.as_str(),
                );
            } else {
                let prompt_tokens = context
                    .to_messages()
                    .iter()
                    .map(|m| crate::utils::text::estimate_tokens(&m.content) as u64)
                    .sum::<u64>();
                let completion_tokens = crate::utils::text::estimate_tokens(&accumulated_text)
                    + crate::utils::text::estimate_tokens(&accumulated_reasoning);
                guard.record_usage_for(
                    &self.agent_id,
                    prompt_tokens,
                    completion_tokens as u64,
                    response.model.as_str(),
                );
            }
        }

        // Report the round's usage to progress subscribers (the gateway turns
        // it into `agent.usage` events). One emission site for every round:
        // tool rounds, the forced no-tools round, and the final round all pass
        // through here, and the tool recursion re-enters this function for the
        // next round. The `turn_token_usage` accumulate sites (completion.rs
        // and tools.rs) must NOT also emit — the final round's usage already
        // reaches turn_token_usage twice by design, and a second emission
        // would double-count the event stream too.
        if let Some(usage) = response.usage {
            (progress_cb)(ProgressEvent::RoundUsage { usage }).await;
        }

        // Handle tool calls if present — unless this is the final round, in
        // which case residual tool calls are discarded so the agent cannot loop
        // back into the tool-iteration guard.
        if !final_round {
            if let Some(ref tool_calls) = response.message.tool_calls {
                if !tool_calls.is_empty() {
                    debug!("Processing {} tool calls with progress", tool_calls.len());
                    return self
                        .handle_tool_calls_with_progress(
                            context,
                            &mut *collector,
                            &response,
                            tool_calls,
                            progress_cb,
                            user_id,
                        )
                        .await;
                }
            }

            // A reply that is only unparsed tool-call markup is not an
            // answer — same guard as the plain path: record the round,
            // nudge, then close with one no-tools round. The collector's
            // round was already closed with its finish reason above; the
            // forced round opens its own.
            if looks_like_unparsed_tool_markup(&response.message.content) {
                warn!(
                    "LLM reply was only unparsed tool-call markup; forcing a no-tools summary round"
                );
                context.add_message(response.message.clone());
                context.add_message(Message::user(MARKUP_NUDGE.to_string()));
                return Box::pin(self.get_completion_with_progress_inner(
                    context,
                    collector,
                    progress_cb,
                    user_id,
                    true,
                ))
                .await;
            }
        } else if let Some(cleaned) = strip_tool_markup(&response.message.content) {
            // Same final-round strip as the plain path: with the budget spent
            // there is no round left to nudge, and storing the markup would
            // hand the caller a template as the answer.
            warn!("LLM's final-round reply carried unparsed tool-call markup; stripped it");
            let mut cleaned_response = response;
            cleaned_response.message.content = cleaned;
            cleaned_response.message.tool_calls = None;
            context.add_message(cleaned_response.message.clone());
            return Ok(cleaned_response);
        }

        // Add assistant message to context (final round never carries dangling
        // tool calls into history).
        let mut final_message = response.message.clone();
        if final_round {
            final_message.tool_calls = None;
        }
        context.add_message(final_message);

        // Accumulate token usage for non-tool-call responses
        if let Some(ref usage) = response.usage {
            context.accumulate_turn_token_usage(usage);
        }

        Ok(response)
    }
}
