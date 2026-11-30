//! Controller-parameterised turn entry points and single-tool execution.
//! (Split out of the former single-file `agent_engine.rs`; same `impl Agent`.)

use std::sync::Arc;

use crate::agent::turns::ToolCallRecord;
use crate::channels::{IncomingMessage, OutgoingMessage};
use crate::providers::{ToolCall, ToolResult};
use crate::tools::{ToolContext, ToolExecutionChunk};
use tracing::{error, info};

use super::super::*;

impl Agent {
    /// Process a message in persistent session mode with an execution
    /// controller.
    ///
    /// The controller is attached before processing and detached afterward,
    /// enabling pause/resume/step/cancel during the tool-call loop.
    pub async fn process_message_with_controller(
        &self,
        message: IncomingMessage,
        controller: Arc<ExecutionController>,
        max_iterations: usize,
    ) -> crate::Result<OutgoingMessage> {
        let conversation_id = message.conversation_id.0.clone();
        self.attach_controller(&conversation_id, controller, max_iterations)
            .await;

        let result = self.process_message(message).await;

        self.detach_controller(&conversation_id).await;

        result
    }

    /// Install this turn's controller and iteration budget under its
    /// conversation id.
    ///
    /// Keyed by conversation because one agent runs many at once: a single
    /// slot let the second turn to start overwrite the first's, so
    /// `chat.abort` (and a steer) went to whichever conversation wrote last.
    async fn attach_controller(
        &self,
        conversation_id: &str,
        controller: Arc<ExecutionController>,
        max_iterations: usize,
    ) {
        self.execution_controller
            .write()
            .await
            .insert(conversation_id.to_string(), controller);
        self.max_tool_iterations_override
            .write()
            .await
            .insert(conversation_id.to_string(), max_iterations);
    }

    /// Remove this turn's controller and budget.
    ///
    /// Removes rather than clears to a `None`: another conversation's turn is
    /// still running in the same map and must survive this one finishing.
    async fn detach_controller(&self, conversation_id: &str) {
        self.execution_controller
            .write()
            .await
            .remove(conversation_id);
        self.max_tool_iterations_override
            .write()
            .await
            .remove(conversation_id);
    }

    /// The controller running `conversation_id`'s turn, if there is one.
    pub(crate) async fn controller_for(
        &self,
        conversation_id: &str,
    ) -> Option<Arc<ExecutionController>> {
        self.execution_controller
            .read()
            .await
            .get(conversation_id)
            .cloned()
    }

    /// The max-iteration override for `conversation_id`'s turn, if one was
    /// set.
    pub(crate) async fn max_iterations_for(&self, conversation_id: &str) -> Option<usize> {
        self.max_tool_iterations_override
            .read()
            .await
            .get(conversation_id)
            .copied()
    }

    /// Steer the running turn for `conversation_id`, if one is running.
    ///
    /// Returns `false` when no turn holds a controller — the caller then falls
    /// back to queueing the message for the next one. This is what
    /// `QueueMode::Steer` means: keep what the turn has already done and tell
    /// it the new thing, rather than throwing the turn away.
    pub async fn steer(&self, conversation_id: &str, message: impl Into<String>) -> bool {
        match self.controller_for(conversation_id).await {
            Some(controller) => {
                controller.steer(message);
                true
            }
            None => false,
        }
    }

    /// Execute a single tool call, using streaming when the tool advertises
    /// `capabilities.streaming`.
    pub(crate) async fn execute_single_tool(
        &self,
        tool_call: &ToolCall,
        tool_context: &ToolContext,
        progress_cb: &ProgressCallback,
        context_id: &str,
    ) -> ToolResult {
        let tool_name = tool_call.function.name.clone();
        let capabilities = self.tools.get_capabilities(&tool_name);

        if capabilities.streaming {
            self.execute_single_tool_stream(tool_call, tool_context, progress_cb, context_id)
                .await
        } else {
            self.execute_single_tool_buffered(tool_call, tool_context, progress_cb, context_id)
                .await
        }
    }

    /// Buffered execution path for tools that do not support streaming.
    pub(crate) async fn execute_single_tool_buffered(
        &self,
        tool_call: &ToolCall,
        tool_context: &ToolContext,
        progress_cb: &ProgressCallback,
        context_id: &str,
    ) -> ToolResult {
        let tool_name = tool_call.function.name.clone();

        let _start = std::time::Instant::now();
        let result = self
            .tools
            .execute_call(&tool_call.function, tool_context)
            .await;
        let execution_time_ms = _start.elapsed().as_millis() as u64;
        match result {
            Ok(exec_result) => {
                // Reset circuit-breaker on success
                self.tools.reset_failure(&tool_name);
                let tool_data = exec_result.data.clone();
                let tool_result = exec_result.to_tool_result(&tool_call.id);
                let result_str = tool_result.content.clone();

                // Extract artifacts from successful tool results
                self.extract_and_store_artifacts(context_id, &result_str, &tool_name);

                // Notify tool result
                (progress_cb)(ProgressEvent::ToolResult {
                    name: tool_name.clone(),
                    result: result_str.chars().take(200).collect(), // Truncate for display
                    data: tool_data,
                    execution_time_ms,
                })
                .await;

                info!("Tool {} executed successfully", tool_name);
                tool_result
            }
            Err(e) => {
                // Record failure for circuit-breaker
                self.tools.record_failure(&tool_name);
                let error_msg = format!("Tool execution failed: {}", e);

                // Notify tool error
                (progress_cb)(ProgressEvent::ToolResult {
                    name: tool_name.clone(),
                    result: error_msg.clone(),
                    data: None,
                    execution_time_ms,
                })
                .await;

                error!("Tool {} failed: {}", tool_name, e);
                ToolResult::error(&tool_call.id, error_msg)
            }
        }
    }

    /// Streaming execution path for tools that advertise streaming support.
    pub(crate) async fn execute_single_tool_stream(
        &self,
        tool_call: &ToolCall,
        tool_context: &ToolContext,
        progress_cb: &ProgressCallback,
        context_id: &str,
    ) -> ToolResult {
        let tool_name = tool_call.function.name.clone();
        let progress_cb = progress_cb.clone();

        let _start = std::time::Instant::now();
        let result = self
            .tools
            .execute_call_streaming(&tool_call.function, tool_context, |chunk| {
                let progress_cb = progress_cb.clone();
                let tool_name = tool_name.clone();
                async move {
                    let (chunk_text, is_error) = match chunk {
                        ToolExecutionChunk::Output(text) => (text, false),
                        ToolExecutionChunk::Error(text) => (text, true),
                        ToolExecutionChunk::Data(_) | ToolExecutionChunk::Done => return,
                    };
                    (progress_cb)(ProgressEvent::ToolResultDelta {
                        name: tool_name,
                        chunk: chunk_text,
                        is_error,
                    })
                    .await;
                }
            })
            .await;
        let execution_time_ms = _start.elapsed().as_millis() as u64;

        match result {
            Ok(exec_result) => {
                self.tools.reset_failure(&tool_name);
                let tool_data = exec_result.data.clone();
                let tool_result = exec_result.to_tool_result(&tool_call.id);
                let result_str = tool_result.content.clone();

                self.extract_and_store_artifacts(context_id, &result_str, &tool_name);

                (progress_cb)(ProgressEvent::ToolResult {
                    name: tool_name.clone(),
                    result: result_str.chars().take(200).collect(),
                    data: tool_data,
                    execution_time_ms,
                })
                .await;

                info!("Streaming tool {} executed successfully", tool_name);
                tool_result
            }
            Err(e) => {
                self.tools.record_failure(&tool_name);
                let error_msg = format!("Tool execution failed: {}", e);
                (progress_cb)(ProgressEvent::ToolResult {
                    name: tool_name.clone(),
                    result: error_msg.clone(),
                    data: None,
                    execution_time_ms,
                })
                .await;
                error!("Streaming tool {} failed: {}", tool_name, e);
                ToolResult::error(&tool_call.id, error_msg)
            }
        }
    }

    /// Execute one buffered call and turn the outcome into a [`ToolResult`].
    ///
    /// Shared by the sequential loop and the concurrent segments: what differs
    /// between them is only whether the futures are awaited one at a time or as
    /// a set. Circuit-breaker bookkeeping, artifact extraction and the error
    /// shape stay here so both paths report a failure the same way.
    pub(crate) async fn run_buffered_call(
        &self,
        tool_call: &ToolCall,
        tool_context: &ToolContext,
        context_id: &str,
    ) -> ToolResult {
        let tool_name = &tool_call.function.name;
        match self
            .tools
            .execute_call(&tool_call.function, tool_context)
            .await
        {
            Ok(exec_result) => {
                // Reset circuit-breaker on success
                self.tools.reset_failure(tool_name);
                let tool_result = exec_result.to_tool_result(&tool_call.id);
                // Extract artifacts from successful tool results
                self.extract_and_store_artifacts(context_id, &tool_result.content, tool_name);
                info!("Tool {} executed successfully", tool_name);
                tool_result
            }
            Err(e) => {
                // Record failure for circuit-breaker
                self.tools.record_failure(tool_name);
                error!("Tool {} failed: {}", tool_name, e);
                ToolResult::error(&tool_call.id, format!("Tool execution failed: {}", e))
            }
        }
    }

    /// Execute one call through the progress-reporting path, returning both the
    /// [`ToolResult`] the model sees and the [`ToolCallRecord`] the turn keeps.
    ///
    /// Used inside a concurrent segment so that a batch running together is not
    /// silent: `ToolCalling` and the per-tool result notification are emitted
    /// exactly as in the sequential loop. `record_tool_call` stays with the
    /// caller because it must happen for every call in a segment before any of
    /// them starts, and because a successful writer clears the recorded set.
    pub(crate) async fn run_progress_call(
        &self,
        tool_call: &ToolCall,
        tool_context: &ToolContext,
        progress_cb: &ProgressCallback,
        context_id: &str,
    ) -> (ToolResult, ToolCallRecord) {
        let tool_name = tool_call.function.name.clone();

        (progress_cb)(ProgressEvent::ToolCalling {
            name: tool_name.clone(),
            arguments: tool_call.function.arguments.clone(),
        })
        .await;

        let start = std::time::Instant::now();
        let result = self
            .execute_single_tool(tool_call, tool_context, progress_cb, context_id)
            .await;

        info!(
            "handle_tool_calls_with_progress: tool={} executed in {:?}",
            tool_name,
            start.elapsed()
        );

        let record = ToolCallRecord {
            name: tool_name,
            args: tool_call.function.arguments.to_string(),
            result: result.content.clone(),
            success: !result.is_error.unwrap_or(false),
            duration_ms: start.elapsed().as_millis() as u64,
        };
        (result, record)
    }

    /// Process a message with progress callbacks and an execution controller.
    pub async fn process_message_with_progress_and_controller(
        &self,
        message: IncomingMessage,
        progress_cb: ProgressCallback,
        controller: Arc<ExecutionController>,
        max_iterations: usize,
    ) -> crate::Result<OutgoingMessage> {
        let conversation_id = message.conversation_id.0.clone();
        self.attach_controller(&conversation_id, controller, max_iterations)
            .await;

        let result = self
            .process_message_with_progress(message, progress_cb)
            .await;

        self.detach_controller(&conversation_id).await;

        result
    }

    /// Run a message in one-shot mode (no persistence) with an execution
    /// controller.
    ///
    /// The thread context is discarded after execution completes.
    pub async fn run_message_with_controller(
        &self,
        message: IncomingMessage,
        controller: Arc<ExecutionController>,
        max_iterations: usize,
    ) -> crate::Result<OutgoingMessage> {
        let conversation_id = message.conversation_id.0.clone();

        self.attach_controller(&conversation_id, controller, max_iterations)
            .await;

        let result = self.process_message(message).await;

        self.detach_controller(&conversation_id).await;

        // Run mode: discard the thread after execution
        {
            let mut map = self.thread_map.lock().await;
            map.remove(&conversation_id);
        }

        result
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::super::super::Agent;
    use crate::acp::ExecutionController;

    fn test_agent() -> Agent {
        Agent::new(
            crate::agent::AgentConfig::default(),
            Arc::new(crate::providers::mock::MockProvider::new()),
            Arc::new(crate::tools::ToolRegistry::new()),
        )
    }

    /// A steer must reach the conversation it names and no other.
    ///
    /// The slot used to be a single `Option`, so the second turn to start
    /// overwrote the first's controller: `chat.abort` and a steer then went to
    /// whichever conversation happened to write last. On a shared gateway that
    /// is somebody else's turn.
    #[tokio::test]
    async fn steer_reaches_only_its_own_conversation() {
        let agent = test_agent();
        let alpha = ExecutionController::new();
        let beta = ExecutionController::new();
        agent.attach_controller("alpha", alpha.clone(), 10).await;
        agent.attach_controller("beta", beta.clone(), 10).await;

        assert!(agent.steer("alpha", "use the other tab").await);

        assert_eq!(
            alpha.drain_steers(),
            vec!["use the other tab".to_string()],
            "the steer belongs to the conversation that was named"
        );
        assert!(
            beta.drain_steers().is_empty(),
            "a steer must not leak into another conversation's turn"
        );
    }

    /// Detaching one conversation's turn leaves the other's in place.
    ///
    /// Clearing the whole map on completion would cancel the live turn the
    /// moment any other conversation finished.
    #[tokio::test]
    async fn detaching_one_turn_leaves_the_others_running() {
        let agent = test_agent();
        let alpha = ExecutionController::new();
        let beta = ExecutionController::new();
        agent.attach_controller("alpha", alpha.clone(), 10).await;
        agent.attach_controller("beta", beta.clone(), 10).await;

        agent.detach_controller("alpha").await;

        assert!(
            agent.controller_for("alpha").await.is_none(),
            "the finished turn's slot is gone"
        );
        assert!(
            agent.controller_for("beta").await.is_some(),
            "the other conversation is still running"
        );
        assert!(agent.steer("beta", "keep going").await);
        assert_eq!(beta.drain_steers(), vec!["keep going".to_string()]);
        assert!(!agent.steer("alpha", "too late").await);
    }

    /// With no turn running, a steer reports that it was not delivered so the
    /// caller can queue the message as the next turn instead.
    #[tokio::test]
    async fn steer_without_a_running_turn_reports_undelivered() {
        let agent = test_agent();
        assert!(!agent.steer("nobody-home", "hello").await);
    }

    /// The iteration budget is per-conversation for the same reason the
    /// controller is: it is a property of the turn that asked for it.
    #[tokio::test]
    async fn iteration_budgets_are_per_conversation() {
        let agent = test_agent();
        agent
            .attach_controller("alpha", ExecutionController::new(), 3)
            .await;
        agent
            .attach_controller("beta", ExecutionController::new(), 40)
            .await;

        assert_eq!(agent.max_iterations_for("alpha").await, Some(3));
        assert_eq!(agent.max_iterations_for("beta").await, Some(40));
        assert_eq!(agent.max_iterations_for("gamma").await, None);
    }
}
