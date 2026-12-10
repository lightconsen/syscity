//! Anthropic provider implementation for Syscity
//!
//! Supports Claude 3/3.5 models with native Anthropic API format.

use std::time::Duration;

use async_trait::async_trait;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, CONTENT_TYPE};
use serde::{Deserialize, Serialize};
use tracing::{debug, error, instrument, warn};

use super::{
    stream_wrappers::ProviderStreamFamily, CompletionChunk, CompletionRequest, CompletionResponse,
    CompletionStream, FunctionCall, FunctionDefinition, Message, Provider, ProviderInstanceConfig,
    Role, ToolCall, Usage,
};
use crate::model_router::gateway_client::GatewayClient;
use crate::model_router::HttpGatewayClient;

/// Anthropic API client
#[derive(Debug, Clone)]
pub struct AnthropicProvider {
    /// Base URL
    base_url: String,
    /// Default model
    default_model: String,
    /// Unified HTTP client with retry/backoff, auth, and rate limiting
    gateway_client: std::sync::Arc<HttpGatewayClient>,
    /// Optional stream family override (e.g. for Kimi Anthropic endpoint)
    stream_family_override: Option<ProviderStreamFamily>,
    /// Maximum context length (0 = use model-based estimate).
    max_context: usize,
    /// Prompt-cache TTL tier (`FiveMinutes` by default). Set from
    /// `ProviderConfig.cache_ttl`; only the five-minute tier is exposed via
    /// config today, but the one-hour tier parses and is used when configured.
    cache_ttl: super::anthropic_cache::CacheTtl,
}

/// Anthropic API request body
#[derive(Debug, Serialize)]
struct AnthropicRequest {
    model: String,
    max_tokens: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    system: Option<String>,
    messages: Vec<AnthropicMessage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<Vec<AnthropicTool>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream: Option<bool>,
}

/// Anthropic message format
#[derive(Debug, Serialize, Deserialize)]
struct AnthropicMessage {
    role: String,
    content: Vec<ContentBlock>,
}

/// Content block (text, image, or tool use)
///
/// `Thinking` and `Unknown` exist to keep the *response* parse from failing on
/// block types this client does not model. A non-streaming reply is parsed as
/// all-or-nothing, so one unrecognised block used to fail the whole request —
/// and extended-thinking endpoints hit that immediately: with a small
/// `max_tokens` the reply can be *only* a `thinking` block, which is exactly
/// what the 1-token health probe produces. Every probe then read as a failure
/// and the circuit breaker opened on a provider that was answering fine.
///
/// The streaming path never had this problem because it ignores unknown event
/// and delta types. `Unknown` (serde's catch-all) keeps that tolerance for
/// block types that are added upstream later.
#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ContentBlock {
    Text {
        text: String,
    },
    Image {
        source: ImageSource,
    },
    ToolUse {
        id: String,
        name: String,
        input: serde_json::Value,
    },
    ToolResult {
        tool_use_id: String,
        content: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        is_error: Option<bool>,
    },
    Thinking {
        #[serde(default)]
        thinking: String,
        /// Anthropic returns an opaque signature that must be echoed back when
        /// a thinking block is replayed in a later turn. Kept so the block
        /// round-trips; nothing here sends it yet.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
    /// A block type this client does not model. Dropped rather than fatal —
    /// see the note above.
    #[serde(other)]
    Unknown,
}

/// Anthropic image source format
#[derive(Debug, Serialize, Deserialize, Clone)]
struct ImageSource {
    #[serde(rename = "type")]
    source_type: String,
    media_type: String,
    data: String,
}

/// Anthropic tool definition
#[derive(Debug, Serialize)]
struct AnthropicTool {
    name: String,
    description: String,
    input_schema: serde_json::Value,
}

/// Anthropic API response
#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct AnthropicResponse {
    id: String,
    #[serde(rename = "type")]
    response_type: String,
    role: String,
    content: Vec<ContentBlock>,
    model: String,
    stop_reason: Option<String>,
    usage: AnthropicUsage,
}

/// Anthropic usage statistics
#[derive(Debug, Deserialize, Default)]
struct AnthropicUsage {
    input_tokens: u32,
    output_tokens: u32,
    cache_creation_input_tokens: Option<u32>,
    cache_read_input_tokens: Option<u32>,
}

impl AnthropicUsage {
    /// Anything that reached the model's context this request: fresh input,
    /// plus whatever was served from or written to the prompt cache.
    ///
    /// Anthropic's `input_tokens` **excludes** the cache fields — a request
    /// with a 10 000-token cached prefix and a 100-token new turn reports
    /// `input_tokens: 100`. Reporting that as `prompt_tokens` (as this used to)
    /// made the cache-hit-rate formula `cache_read / prompt` exceed 1 and left
    /// the cache-write cost out of every budget calculation. The cost is not
    /// uniform (a cache read bills at 0.1×, a write at 1.25×), so callers that
    /// need a dollar figure read the two cache fields themselves; this is the
    /// *token* total the context window sees.
    fn total_input_tokens(&self) -> u32 {
        self.input_tokens
            .saturating_add(self.cache_creation_input_tokens.unwrap_or(0))
            .saturating_add(self.cache_read_input_tokens.unwrap_or(0))
    }

    fn to_usage(&self) -> Usage {
        let input = self.total_input_tokens();
        Usage {
            prompt_tokens: input,
            completion_tokens: self.output_tokens,
            total_tokens: input.saturating_add(self.output_tokens),
            cache_read_tokens: self.cache_read_input_tokens.unwrap_or(0),
            cache_creation_tokens: self.cache_creation_input_tokens.unwrap_or(0),
            x_credits_used: None,
            x_credit_balance: None,
        }
    }
}

/// Anthropic error response
#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct AnthropicError {
    #[serde(rename = "type")]
    error_type: String,
    message: String,
}

/// Anthropic streaming event
#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct StreamEvent {
    #[serde(rename = "type")]
    event_type: String,
    #[serde(default)]
    delta: Option<StreamDelta>,
    #[serde(default)]
    message: Option<StreamMessage>,
    #[serde(default)]
    usage: Option<StreamUsage>,
    #[serde(default)]
    content_block: Option<StreamContentBlock>,
}

/// Content block in content_block_start streaming event
#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct StreamContentBlock {
    #[serde(rename = "type")]
    block_type: String,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    input: Option<serde_json::Value>,
}

/// Delta in streaming response
#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct StreamDelta {
    #[serde(rename = "type")]
    delta_type: Option<String>,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    partial_json: Option<String>,
    #[serde(default)]
    stop_reason: Option<String>,
}

/// Message start in streaming
#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct StreamMessage {
    usage: Option<StreamUsage>,
}

/// Usage in streaming
#[derive(Debug, Deserialize, Default)]
#[allow(dead_code)]
struct StreamUsage {
    input_tokens: Option<u32>,
    output_tokens: Option<u32>,
    cache_creation_input_tokens: Option<u32>,
    cache_read_input_tokens: Option<u32>,
}

/// Accumulates usage across a stream's SSE events. `message_start` carries
/// input (and cache) tokens; `message_delta` carries output tokens; the final
/// `message_stop` chunk reports the merged total.
#[derive(Debug, Default)]
struct UsageAccum {
    input_tokens: Option<u32>,
    output_tokens: Option<u32>,
    cache_creation_input_tokens: Option<u32>,
    cache_read_input_tokens: Option<u32>,
}

/// A tool block being streamed, accumulated across `content_block_delta`s.
struct ToolAccum {
    id: String,
    name: String,
    input: String,
}

/// Everything that must survive from one `parse_sse_chunk` to the next.
///
/// SSE state is *not* per-buffer: a tool block's start, its argument deltas and
/// its stop arrive in separate TCP chunks. Keeping the open tool here (rather
/// than as a local in `parse_sse_events`) is what lets the stop close a tool the
/// start opened in an earlier call. Usage counters were already carried the same
/// way; the tool was the one piece still reset each call.
#[derive(Default)]
struct SseAccum {
    usage: UsageAccum,
    tool: Option<ToolAccum>,
}

impl UsageAccum {
    fn merge(&mut self, u: &StreamUsage) {
        if let Some(v) = u.input_tokens {
            self.input_tokens = Some(v);
        }
        if let Some(v) = u.output_tokens {
            self.output_tokens = Some(v);
        }
        if let Some(v) = u.cache_creation_input_tokens {
            self.cache_creation_input_tokens = Some(v);
        }
        if let Some(v) = u.cache_read_input_tokens {
            self.cache_read_input_tokens = Some(v);
        }
    }

    fn to_usage(&self) -> Option<Usage> {
        let input = self.input_tokens?;
        // Same total as the non-streaming path: `input_tokens` excludes the
        // cache fields, so the context window's own count is the sum.
        let total_input = input
            .saturating_add(self.cache_creation_input_tokens.unwrap_or(0))
            .saturating_add(self.cache_read_input_tokens.unwrap_or(0));
        Some(Usage {
            prompt_tokens: total_input,
            completion_tokens: self.output_tokens.unwrap_or(0),
            total_tokens: total_input.saturating_add(self.output_tokens.unwrap_or(0)),
            cache_read_tokens: self.cache_read_input_tokens.unwrap_or(0),
            cache_creation_tokens: self.cache_creation_input_tokens.unwrap_or(0),
            x_credits_used: None,
            x_credit_balance: None,
        })
    }
}

impl AnthropicProvider {
    /// Create a new Anthropic provider from an API key string
    /// (backward-compatible).
    pub fn new(api_key: impl Into<String>) -> crate::Result<Self> {
        Self::with_credential(crate::model_router::Credential::api_key(api_key))
    }

    /// Create with custom base URL from an API key string
    /// (backward-compatible).
    pub fn with_base_url(
        api_key: impl Into<String>,
        base_url: impl Into<String>,
    ) -> crate::Result<Self> {
        let mut this = Self::with_credential(crate::model_router::Credential::api_key(api_key))?;
        this.base_url = base_url.into();
        Ok(this)
    }

    /// Create with a full `Credential` (supports OAuth2, Bearer token, API
    /// key).
    pub fn with_credential(credential: crate::model_router::Credential) -> crate::Result<Self> {
        Self::with_credential_and_headers(credential, HeaderMap::new())
    }

    /// Create with a `Credential` plus caller-supplied headers, merged after
    /// the protocol's fixed ones (`anthropic-version`, `Content-Type`).
    ///
    /// Relays fronting the Anthropic protocol may require their own routing
    /// headers; the resolver feeds these from
    /// `SYSCITY_PROVIDER_EXTRA_HEADERS`.
    pub fn with_credential_and_headers(
        credential: crate::model_router::Credential,
        extra: HeaderMap,
    ) -> crate::Result<Self> {
        let mut extra_headers = HeaderMap::new();
        extra_headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
        extra_headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        // Caller headers win on collision: they are the more specific claim.
        for (name, value) in extra {
            if let Some(name) = name {
                extra_headers.insert(name, value);
            }
        }

        let gateway_client = std::sync::Arc::new(
            HttpGatewayClient::new(
                "https://api.anthropic.com",
                credential,
                Duration::from_secs(120),
            )?
            .with_api_key_header("x-api-key")
            .with_extra_headers(extra_headers),
        );

        Ok(Self {
            base_url: "https://api.anthropic.com".to_string(),
            default_model: crate::providers::DEFAULT_MODEL.to_string(),
            gateway_client,
            stream_family_override: None,
            max_context: 0,
            cache_ttl: super::anthropic_cache::CacheTtl::FiveMinutes,
        })
    }

    /// Create from a fully-resolved `ProviderInstanceConfig`.
    ///
    /// This is the primary constructor used by the resolver; it sets all fields
    /// including protocol-variant-specific stream families (e.g., Kimi
    /// Anthropic).
    pub fn from_config(config: &ProviderInstanceConfig) -> crate::Result<Self> {
        let credential =
            crate::model_router::Credential::api_key(config.api_key.clone().unwrap_or_default());
        let mut extra = HeaderMap::new();
        for (name, value) in &config.extra_headers {
            match (name.parse::<HeaderName>(), HeaderValue::from_str(value)) {
                (Ok(n), Ok(v)) => {
                    extra.insert(n, v);
                }
                _ => tracing::warn!(
                    "Skipping invalid extra header '{name}' for the anthropic provider"
                ),
            }
        }
        let mut this = Self::with_credential_and_headers(credential, extra)?;
        this.base_url = config.base_url.clone();
        this.default_model = config.model.clone();
        this.stream_family_override = Some(config.stream_family);
        this.max_context = config.max_context;
        this.cache_ttl = config
            .cache_ttl
            .as_deref()
            .map(super::anthropic_cache::CacheTtl::parse)
            .unwrap_or(super::anthropic_cache::CacheTtl::FiveMinutes);
        Ok(this)
    }

    /// Set the default model
    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.default_model = model.into();
        self
    }

    /// Build the request URL
    fn url(&self, path: &str) -> String {
        format!("{}/{}", self.base_url.trim_end_matches('/'), path.trim_start_matches('/'))
    }

    /// Convert internal messages to Anthropic format
    fn to_anthropic_messages(messages: &[Message]) -> (Option<String>, Vec<AnthropicMessage>) {
        let mut system_prompt: Option<String> = None;
        let mut anthropic_messages = Vec::new();

        for msg in messages {
            match msg.role {
                Role::System => {
                    // System messages go in the system field, not messages array
                    system_prompt = Some(msg.content.clone());
                }
                Role::User => {
                    let content = if let Some(ref blocks) = msg.content_blocks {
                        blocks
                            .iter()
                            .map(|b| match b {
                                super::ContentBlock::Text { text } => {
                                    ContentBlock::Text { text: text.clone() }
                                }
                                super::ContentBlock::Image { base64, mime_type } => {
                                    ContentBlock::Image {
                                        source: ImageSource {
                                            source_type: "base64".to_string(),
                                            media_type: mime_type.clone(),
                                            data: base64.clone(),
                                        },
                                    }
                                }
                            })
                            .collect()
                    } else {
                        vec![ContentBlock::Text { text: msg.content.clone() }]
                    };
                    anthropic_messages.push(AnthropicMessage {
                        role: "user".to_string(),
                        content,
                    });
                }
                Role::Assistant => {
                    let mut content = if let Some(ref blocks) = msg.content_blocks {
                        blocks
                            .iter()
                            .map(|b| match b {
                                super::ContentBlock::Text { text } => {
                                    ContentBlock::Text { text: text.clone() }
                                }
                                super::ContentBlock::Image { base64, mime_type } => {
                                    ContentBlock::Image {
                                        source: ImageSource {
                                            source_type: "base64".to_string(),
                                            media_type: mime_type.clone(),
                                            data: base64.clone(),
                                        },
                                    }
                                }
                            })
                            .collect()
                    } else {
                        vec![ContentBlock::Text { text: msg.content.clone() }]
                    };

                    // Add tool calls if present
                    if let Some(tool_calls) = &msg.tool_calls {
                        for tc in tool_calls {
                            content.push(ContentBlock::ToolUse {
                                id: tc.id.clone(),
                                name: tc.function.name.clone(),
                                input: serde_json::from_str(&tc.function.arguments)
                                    .unwrap_or_default(),
                            });
                        }
                    }

                    anthropic_messages.push(AnthropicMessage {
                        role: "assistant".to_string(),
                        content,
                    });
                }
                Role::Tool => {
                    // Tool results are separate messages in Anthropic
                    anthropic_messages.push(AnthropicMessage {
                        role: "user".to_string(),
                        content: vec![ContentBlock::ToolResult {
                            tool_use_id: msg.tool_call_id.clone().unwrap_or_default(),
                            content: msg.content.clone(),
                            is_error: None,
                        }],
                    });
                }
            }
        }

        (system_prompt, anthropic_messages)
    }

    /// Convert Anthropic response to internal format
    fn from_anthropic_response(response: AnthropicResponse) -> CompletionResponse {
        let mut text_content = String::new();
        let mut reasoning_content = String::new();
        let mut tool_calls = Vec::new();

        for block in &response.content {
            match block {
                ContentBlock::Text { text } => {
                    text_content.push_str(text);
                }
                ContentBlock::Thinking { thinking, .. } => {
                    reasoning_content.push_str(thinking);
                }
                ContentBlock::ToolUse { id, name, input } => {
                    tool_calls.push(ToolCall {
                        id: id.clone(),
                        call_type: "tool_use".to_string(),
                        function: super::FunctionCall {
                            name: name.clone(),
                            arguments: input.to_string(),
                        },
                        index: None,
                        result: None,
                    });
                }
                _ => {}
            }
        }

        CompletionResponse {
            message: Message {
                role: Role::Assistant,
                content: text_content,
                content_blocks: None,
                reasoning_content: if reasoning_content.is_empty() {
                    None
                } else {
                    Some(reasoning_content)
                },
                name: None,
                tool_calls: if tool_calls.is_empty() {
                    None
                } else {
                    Some(tool_calls)
                },
                tool_call_id: None,
                metadata: None,
            },
            usage: Some(response.usage.to_usage()),
            model: response.model,
            finish_reason: response.stop_reason,
        }
    }

    /// Convert FunctionDefinition to Anthropic tool
    fn to_anthropic_tool(func: &FunctionDefinition) -> AnthropicTool {
        AnthropicTool {
            name: func.name.clone(),
            description: func.description.clone(),
            input_schema: func.parameters.clone(),
        }
    }

    /// Parse Server-Sent Events (SSE) from a complete chunk of SSE data.
    ///
    /// Handles text deltas, tool_use start/delta/stop events, and message_stop.
    /// Tool-call accumulation is **stateful across calls**: a `tool_use` block's
    /// `content_block_start`, its `input_json_delta`s, and its
    /// `content_block_stop` routinely arrive in different TCP chunks, so the
    /// open tool must live in [`SseAccum`] alongside the usage counters rather
    /// than in a local. (It used to be a local: the start and stop landed in
    /// different `parse_sse_chunk` calls, `current_tool_call` reset between
    /// them, and every streamed tool call was silently dropped — the model
    /// called `file_read` correctly and the agent saw an empty reply.)
    fn parse_sse_events(text: &str, accum: &mut SseAccum) -> Vec<CompletionChunk> {
        let mut chunks = Vec::new();
        let usage_accum = &mut accum.usage;
        let mut current_tool_call = accum.tool.take();

        for line in text.lines() {
            let line = line.trim();

            // SSE data lines are `data: <json>` on Anthropic's own host, but
            // relays that front the same protocol (Aliyun's token-plan one, for
            // instance) emit `data:<json>` with no space. Accept both: strip a
            // `data:` prefix and then any leading whitespace, rather than
            // requiring the space and silently dropping every event from a
            // conforming-but-space-less relay.
            if let Some(data) = line.strip_prefix("data:").map(str::trim_start) {
                // Handle completion
                if data == "[DONE]" {
                    chunks.push(CompletionChunk {
                        content: None,
                        reasoning_content: None,
                        tool_calls: None,
                        is_done: true,
                        error: None,
                        usage: None,
                    });
                    break;
                }

                // Parse the event JSON
                match serde_json::from_str::<StreamEvent>(data) {
                    Ok(event) => {
                        match event.event_type.as_str() {
                            "content_block_delta" => {
                                if let Some(delta) = event.delta {
                                    match delta.delta_type.as_deref() {
                                        Some("text_delta") => {
                                            if let Some(text) = delta.text {
                                                chunks.push(CompletionChunk {
                                                    content: Some(text),
                                                    reasoning_content: None,
                                                    tool_calls: None,
                                                    is_done: false,
                                                    error: None,
                                                    usage: None,
                                                });
                                            }
                                        }
                                        Some("input_json_delta") => {
                                            if let Some(partial_json) = delta.partial_json {
                                                if let Some(ref mut tool) = current_tool_call {
                                                    tool.input.push_str(&partial_json);
                                                }
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                            }
                            "content_block_start" => {
                                if let Some(content_block) = &event.content_block {
                                    if content_block.block_type == "tool_use" {
                                        current_tool_call = Some(ToolAccum {
                                            id: content_block.id.clone().unwrap_or_default(),
                                            name: content_block.name.clone().unwrap_or_default(),
                                            input: String::new(),
                                        });
                                    }
                                }
                                // Text content blocks don't have a start delta;
                                // text comes through content_block_delta
                            }
                            "content_block_stop" => {
                                if let Some(tool) = current_tool_call.take() {
                                    let args =
                                        serde_json::from_str(&tool.input).unwrap_or_else(|e| {
                                            warn!("Failed to parse tool input JSON: {}", e);
                                            serde_json::Value::Object(serde_json::Map::new())
                                        });
                                    chunks.push(CompletionChunk {
                                        content: None,
                                        reasoning_content: None,
                                        tool_calls: Some(vec![ToolCall {
                                            id: tool.id,
                                            call_type: "function".to_string(),
                                            function: FunctionCall {
                                                name: tool.name,
                                                arguments: serde_json::to_string(&args)
                                                    .unwrap_or_default(),
                                            },
                                            index: None,
                                            result: None,
                                        }]),
                                        is_done: false,
                                        error: None,
                                        usage: None,
                                    });
                                }
                            }
                            "message_stop" => {
                                chunks.push(CompletionChunk {
                                    content: None,
                                    reasoning_content: None,
                                    tool_calls: None,
                                    is_done: true,
                                    error: None,
                                    usage: usage_accum.to_usage(),
                                });
                            }
                            "message_start" => {
                                if let Some(message) = &event.message {
                                    if let Some(u) = &message.usage {
                                        usage_accum.merge(u);
                                    }
                                }
                            }
                            "message_delta" => {
                                // Carries output_tokens (and stop_reason)
                                if let Some(u) = &event.usage {
                                    usage_accum.merge(u);
                                }
                            }
                            _ => {
                                // Ignore other event types (message_start,
                                // ping, etc.)
                            }
                        }
                    }
                    Err(e) => {
                        debug!("Failed to parse stream event: {} - {}", e, data);
                    }
                }
            }
        }

        // Carry a still-open tool block into the next call: its
        // `content_block_stop` is in a later TCP chunk.
        accum.tool = current_tool_call;

        chunks
    }

    /// Parse a raw byte chunk from the HTTP response body, buffering partial
    /// SSE lines across calls. Returns completed SSE lines.
    fn parse_sse_chunk(
        incoming: &str,
        buffer: &mut String,
        accum: &mut SseAccum,
    ) -> Vec<CompletionChunk> {
        buffer.push_str(incoming);

        // Find the last complete SSE event boundary (ends with "\n\n" or "\n")
        // SSE events end with a blank line, but each data line is "\ndata: ..."
        let last_boundary = buffer.rfind("\n\n").map(|i| i + 2).unwrap_or(0);

        // Also handle the case where we have a complete line ending with \n
        // but no blank line yet — process any complete data lines
        let complete = if last_boundary > 0 {
            let ready = buffer[..last_boundary].to_string();
            buffer.drain(..last_boundary);
            ready
        } else {
            // No complete SSE event yet; check for a complete data line
            let mut ready = String::new();
            while let Some(newline_pos) = buffer.find('\n') {
                let line = buffer[..newline_pos].to_string();
                buffer.drain(..=newline_pos);
                if line.starts_with("data:") {
                    ready.push_str(&line);
                    ready.push('\n');
                }
            }
            ready
        };

        if complete.is_empty() {
            Vec::new()
        } else {
            Self::parse_sse_events(&complete, accum)
        }
    }
}

#[async_trait]
impl Provider for AnthropicProvider {
    fn name(&self) -> &str {
        "anthropic"
    }

    fn default_model(&self) -> &str {
        &self.default_model
    }

    fn stream_family(&self) -> ProviderStreamFamily {
        if let Some(family) = self.stream_family_override {
            return family;
        }
        if self.default_model.contains("thinking") {
            ProviderStreamFamily::AnthropicThinking
        } else {
            ProviderStreamFamily::Anthropic
        }
    }

    #[instrument(skip(self, request))]
    async fn complete(&self, request: CompletionRequest) -> crate::Result<CompletionResponse> {
        self.gateway_client.refresh_credential_if_needed().await?;

        let (system, messages) = Self::to_anthropic_messages(&request.messages);

        let tools = request.tools.as_ref().map(|tools| {
            tools
                .iter()
                .map(|t| Self::to_anthropic_tool(&t.function))
                .collect::<Vec<_>>()
        });

        let anthropic_request = AnthropicRequest {
            model: request.model.unwrap_or_else(|| self.default_model.clone()),
            max_tokens: request.max_tokens.unwrap_or(4096),
            system,
            messages,
            tools,
            temperature: request.temperature,
            stream: Some(request.stream),
        };

        // Merge provider-specific extra parameters
        let mut body_value = serde_json::to_value(&anthropic_request)?;
        crate::providers::merge_extra(&mut body_value, request.extra);

        let request_url = self.url("/v1/messages");

        // Explicit `cache_control` breakpoints — see `anthropic_cache`. Applied
        // after `merge_extra` so a provider override cannot drop them, and only
        // on Anthropic's own host: the same wire protocol on a Moonshot or
        // DashScope endpoint is not guaranteed to accept the extension. The TTL
        // is the five-minute default: Syscity has no idle-gap measurement to
        // justify the 2x write cost of the one-hour tier.
        let _breakpoints = if super::anthropic_cache::endpoint_honours_cache_control(&request_url) {
            super::anthropic_cache::apply_cache_control(&mut body_value, self.cache_ttl)
        } else {
            0
        };

        debug!("Sending request to Anthropic API");

        let body = self
            .gateway_client
            .post_json_text(&request_url, &body_value)
            .await?;

        debug!("Received response from Anthropic API");

        let anthropic_response: AnthropicResponse = serde_json::from_str(&body).map_err(|e| {
            crate::error::SyscityError::ExternalService {
                source: format!("Failed to parse Anthropic response: {}", e),
                cause: Some(Box::new(e)),
            }
        })?;

        Ok(Self::from_anthropic_response(anthropic_response))
    }

    async fn stream(&self, request: CompletionRequest) -> crate::Result<CompletionStream> {
        self.gateway_client.refresh_credential_if_needed().await?;

        let (system, messages) = Self::to_anthropic_messages(&request.messages);

        let anthropic_request = AnthropicRequest {
            model: request.model.unwrap_or_else(|| self.default_model.clone()),
            max_tokens: request.max_tokens.unwrap_or(4096),
            system,
            messages,
            tools: request.tools.as_ref().map(|tools| {
                tools
                    .iter()
                    .map(|t| Self::to_anthropic_tool(&t.function))
                    .collect::<Vec<_>>()
            }),
            temperature: request.temperature,
            stream: Some(true),
        };

        // Merge provider-specific extra parameters
        let mut body_value = serde_json::to_value(&anthropic_request)?;
        crate::providers::merge_extra(&mut body_value, request.extra);
        let request_url = format!("{}/v1/messages", self.base_url);

        // Same breakpoints as the non-streaming path, under the same host gate:
        // a streamed turn is where the prefix is most reused (each tool round
        // re-sends it), so leaving it unmarked would cache nothing in the common
        // case.
        let _breakpoints = if super::anthropic_cache::endpoint_honours_cache_control(&request_url) {
            super::anthropic_cache::apply_cache_control(&mut body_value, self.cache_ttl)
        } else {
            0
        };

        let response = self
            .gateway_client
            .post_json_streaming(&request_url, &body_value)
            .await?;

        // Process the stream as SSE events with line buffering
        // to handle TCP fragmentation.
        let body_stream = response.bytes_stream();
        let stream = async_stream::stream! {
            let mut line_buffer = String::new();
            let mut usage_accum = SseAccum::default();
            for await chunk in body_stream {
                match chunk {
                    Ok(bytes) => {
                        let text = String::from_utf8_lossy(&bytes);
                        for event in Self::parse_sse_chunk(&text, &mut line_buffer, &mut usage_accum) {
                            yield event;
                        }
                    }
                    Err(e) => {
                        error!("Stream error: {}", e);
                        // The failure has a channel of its own now: writing it
                        // into `content` made it assistant text, so it landed
                        // in the transcript as something the model "said".
                        yield CompletionChunk {
                            content: None,
                            reasoning_content: None,
                            tool_calls: None,
                            is_done: true,
                            error: Some(e.to_string()),
                            usage: None,
                        };
                    }
                }
            }
            // Process any remaining data in the buffer
            if !line_buffer.is_empty() {
                for event in Self::parse_sse_events(&line_buffer, &mut usage_accum) {
                    yield event;
                }
            }
        };

        return Ok(Box::pin(stream));
    }

    fn supports_tools(&self) -> bool {
        true
    }

    fn max_context(&self) -> usize {
        if self.max_context > 0 {
            self.max_context
        } else {
            200000 // Claude 3.5 Sonnet context window
        }
    }

    async fn health_check(&self) -> crate::Result<bool> {
        // Simple health check by making a minimal request
        let request = CompletionRequest {
            messages: vec![Message::user("Hi")],
            model: Some(self.default_model.clone()),
            max_tokens: Some(1),
            temperature: None,
            stream: false,
            tools: None,
            stop: None,
            extra: None,
            ..Default::default()
        };

        match self.complete(request).await {
            Ok(_) => Ok(true),
            Err(_) => Ok(false),
        }
    }

    async fn set_credential(
        &self,
        credential: crate::model_router::Credential,
    ) -> crate::Result<()> {
        self.gateway_client.set_credential(credential).await;
        Ok(())
    }

    async fn set_oauth_refresh_target(&self, target: crate::model_router::OAuthRefreshTarget) {
        self.gateway_client.set_oauth_refresh_target(target).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tool call whose start, argument deltas and stop arrive in *separate*
    /// TCP chunks must still be assembled into one `tool_calls` chunk.
    ///
    /// This is the regression the `SseAccum` fix closes: the open tool used to
    /// be a local in `parse_sse_events`, reset on every `parse_sse_chunk`, so
    /// the `content_block_stop` in a later buffer found no open tool and every
    /// streamed tool call was silently dropped — the model called `file_read`
    /// correctly and the agent saw an empty reply. Relays that front the
    /// Anthropic protocol deliver exactly this way.
    #[test]
    fn a_tool_call_split_across_chunks_is_still_emitted() {
        let mut accum = SseAccum::default();
        let mut buffer = String::new();
        // buffer 1: the tool_use block opens
        let c1 = AnthropicProvider::parse_sse_chunk(
            "event:content_block_start\ndata:{\"type\": \"content_block_start\", \"index\": 1, \"content_block\": {\"type\": \"tool_use\", \"id\": \"toolu_1\", \"name\": \"file_read\", \"input\": {}}}\n\n",
            &mut buffer,
            &mut accum,
        );
        assert!(c1.is_empty(), "an opening block emits nothing yet");
        // buffer 2: the arguments stream in
        let c2 = AnthropicProvider::parse_sse_chunk(
            "event:content_block_delta\ndata:{\"type\": \"content_block_delta\", \"index\": 1, \"delta\": {\"type\": \"input_json_delta\", \"partial_json\": \"{\\\"path\\\": \\\"/tmp/x\\\"}\"}}\n\n",
            &mut buffer,
            &mut accum,
        );
        assert!(c2.is_empty(), "argument deltas emit nothing yet");
        // buffer 3: the block closes — now the tool call is emitted
        let c3 = AnthropicProvider::parse_sse_chunk(
            "event:content_block_stop\ndata:{\"type\": \"content_block_stop\", \"index\": 1}\n\n",
            &mut buffer,
            &mut accum,
        );
        let tools: Vec<_> = c3
            .iter()
            .filter_map(|c| c.tool_calls.clone())
            .flatten()
            .collect();
        assert_eq!(tools.len(), 1, "the split tool call must be emitted at stop");
        assert_eq!(tools[0].function.name, "file_read");
        assert!(tools[0].function.arguments.contains("\"/tmp/x\""));
    }

    #[test]
    fn test_anthropic_provider_creation() {
        let provider = AnthropicProvider::new("test-key").unwrap();
        assert_eq!(provider.name(), "anthropic");
        assert!(provider.supports_tools());
    }

    /// A reply made only of a `thinking` block must still parse.
    ///
    /// This is the health-probe shape: `max_tokens: 1` on an
    /// extended-thinking model spends the whole budget thinking, so the reply
    /// carries no text block at all. Before `ContentBlock::Thinking` existed
    /// the parse failed, `health_check` reported `Ok(false)`, and five probes
    /// opened the circuit breaker on a provider that was answering normally.
    #[test]
    fn thinking_only_response_parses() {
        let body = r#"{
            "id": "msg_probe",
            "type": "message",
            "role": "assistant",
            "model": "deepseek-v4.1-flash",
            "content": [
                {"type": "thinking", "thinking": "We", "signature": ""}
            ],
            "stop_reason": "max_tokens",
            "stop_sequence": null,
            "usage": {"input_tokens": 31, "output_tokens": 1}
        }"#;

        let parsed: AnthropicResponse =
            serde_json::from_str(body).expect("a thinking-only reply must parse");

        let response = AnthropicProvider::from_anthropic_response(parsed);
        assert_eq!(response.message.content, "");
        assert_eq!(response.message.reasoning_content.as_deref(), Some("We"));
        assert_eq!(response.finish_reason.as_deref(), Some("max_tokens"));
    }

    /// A block type this client does not model is dropped, not fatal.
    ///
    /// Vendor-compatible endpoints add block types ahead of this client; one
    /// unknown type must not fail a reply whose text is perfectly usable.
    #[test]
    fn unknown_content_block_is_dropped() {
        let body = r#"{
            "id": "msg_1",
            "type": "message",
            "role": "assistant",
            "model": "m",
            "content": [
                {"type": "redacted_thinking", "data": "opaque"},
                {"type": "text", "text": "hello"}
            ],
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 1, "output_tokens": 1}
        }"#;

        let parsed: AnthropicResponse =
            serde_json::from_str(body).expect("an unknown block must not fail the parse");

        let response = AnthropicProvider::from_anthropic_response(parsed);
        assert_eq!(response.message.content, "hello");
        assert!(response.message.reasoning_content.is_none());
    }

    /// Text and thinking in one reply keep their separation.
    #[test]
    fn thinking_and_text_are_split() {
        let body = r#"{
            "id": "msg_2",
            "type": "message",
            "role": "assistant",
            "model": "m",
            "content": [
                {"type": "thinking", "thinking": "let me think"},
                {"type": "text", "text": "the answer"}
            ],
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 5, "output_tokens": 3}
        }"#;

        let parsed: AnthropicResponse = serde_json::from_str(body).expect("parse");
        let response = AnthropicProvider::from_anthropic_response(parsed);

        assert_eq!(response.message.content, "the answer");
        assert_eq!(response.message.reasoning_content.as_deref(), Some("let me think"));
    }

    /// The wire body a real conversation produces carries breakpoints on the
    /// system prompt, the tool block and the newest messages — and never more
    /// than Anthropic allows.
    #[test]
    fn a_real_conversation_body_gets_four_breakpoints() {
        let messages = vec![
            Message::system("You are Syscity"),
            Message::user("first"),
            Message::assistant("second"),
            Message::user("third"),
        ];
        let (system, anthropic_messages) = AnthropicProvider::to_anthropic_messages(&messages);
        let request = AnthropicRequest {
            model: "claude-test".to_string(),
            max_tokens: 1024,
            system,
            messages: anthropic_messages,
            tools: Some(vec![
                AnthropicTool {
                    name: "file_read".to_string(),
                    description: "read a file".to_string(),
                    input_schema: serde_json::json!({"type": "object"}),
                },
                AnthropicTool {
                    name: "grep".to_string(),
                    description: "search".to_string(),
                    input_schema: serde_json::json!({"type": "object"}),
                },
            ]),
            temperature: None,
            stream: Some(false),
        };

        let mut body = serde_json::to_value(&request).expect("serialize");
        let written = super::super::anthropic_cache::apply_cache_control(
            &mut body,
            super::super::anthropic_cache::CacheTtl::FiveMinutes,
        );

        assert_eq!(written, 4, "system + tool block + last two messages");
        assert_eq!(body["system"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(body["tools"][1]["cache_control"]["type"], "ephemeral");
        assert!(body["tools"][0].get("cache_control").is_none());
        // The last two of three conversational messages carry the rolling window.
        let conv = body["messages"].as_array().unwrap();
        assert_eq!(conv.len(), 3);
        assert!(conv[0]["content"][0].get("cache_control").is_none());
        assert_eq!(conv[1]["content"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(conv[2]["content"][0]["cache_control"]["type"], "ephemeral");
    }

    #[test]
    fn test_to_anthropic_messages() {
        let messages = vec![
            Message::system("You are helpful"),
            Message::user("Hello"),
            Message::assistant("Hi there!"),
        ];

        let (system, anthropic_msgs) = AnthropicProvider::to_anthropic_messages(&messages);

        assert_eq!(system, Some("You are helpful".to_string()));
        assert_eq!(anthropic_msgs.len(), 2);
        assert_eq!(anthropic_msgs[0].role, "user");
        assert_eq!(anthropic_msgs[1].role, "assistant");
    }

    #[test]
    fn test_to_anthropic_messages_with_image() {
        let messages = vec![Message::user("").with_content_blocks(vec![
            crate::providers::ContentBlock::text("What is this?"),
            crate::providers::ContentBlock::image_base64("abc123", "image/png"),
        ])];

        let (system, anthropic_msgs) = AnthropicProvider::to_anthropic_messages(&messages);

        assert_eq!(system, None);
        assert_eq!(anthropic_msgs.len(), 1);
        assert_eq!(anthropic_msgs[0].role, "user");
        assert_eq!(anthropic_msgs[0].content.len(), 2);
        assert!(matches!(
            &anthropic_msgs[0].content[0],
            ContentBlock::Text { text } if text == "What is this?"
        ));
        assert!(matches!(
            &anthropic_msgs[0].content[1],
            ContentBlock::Image { source } if source.source_type == "base64" && source.media_type == "image/png" && source.data == "abc123"
        ));
    }

    #[tokio::test]
    async fn test_set_credential_updates_api_key() {
        let provider = AnthropicProvider::new("first-key").unwrap();
        provider
            .set_credential(crate::model_router::Credential::api_key("rotated-key"))
            .await
            .unwrap();

        let cred = provider.gateway_client.credential.read().await;
        let (header_name, header_value) = provider.gateway_client.auth_for_credential(&cred);
        assert_eq!(header_name, "x-api-key");
        assert_eq!(header_value, "rotated-key");
    }

    #[tokio::test]
    async fn test_set_credential_to_bearer_token() {
        let provider = AnthropicProvider::new("first-key").unwrap();
        provider
            .set_credential(crate::model_router::Credential::bearer_token("oauth-token"))
            .await
            .unwrap();

        let cred = provider.gateway_client.credential.read().await;
        let (header_name, header_value) = provider.gateway_client.auth_for_credential(&cred);
        assert_eq!(header_name, "Authorization");
        assert_eq!(header_value, "Bearer oauth-token");
    }

    // ------------------------------------------------------------------
    // parse_sse_events tests
    // ------------------------------------------------------------------

    #[test]
    fn test_parse_sse_text_delta() {
        let sse = "data: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"Hello\"}}\n\n";
        let chunks = AnthropicProvider::parse_sse_events(sse, &mut SseAccum::default());
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].content, Some("Hello".to_string()));
        assert!(!chunks[0].is_done);
    }

    #[test]
    fn test_parse_sse_message_stop() {
        let sse = "data: {\"type\":\"message_stop\"}\n\n";
        let chunks = AnthropicProvider::parse_sse_events(sse, &mut SseAccum::default());
        assert_eq!(chunks.len(), 1);
        assert!(chunks[0].is_done);
        assert!(chunks[0].content.is_none());
    }

    #[test]
    fn test_parse_sse_done_signal() {
        let sse = "data: [DONE]\n\n";
        let chunks = AnthropicProvider::parse_sse_events(sse, &mut SseAccum::default());
        assert_eq!(chunks.len(), 1);
        assert!(chunks[0].is_done);
    }

    #[test]
    fn test_parse_sse_unknown_event_ignored() {
        let sse = "data: {\"type\":\"ping\"}\n\n";
        let chunks = AnthropicProvider::parse_sse_events(sse, &mut SseAccum::default());
        assert!(chunks.is_empty());
    }

    #[test]
    fn test_parse_sse_malformed_json_ignored() {
        let sse = "data: not-json\n\n";
        let chunks = AnthropicProvider::parse_sse_events(sse, &mut SseAccum::default());
        assert!(chunks.is_empty());
    }

    #[test]
    fn test_parse_sse_tool_use_full_flow() {
        let sse = "\
data: {\"type\":\"content_block_start\",\"content_block\":{\"type\":\"tool_use\",\"id\":\"tu_1\",\"name\":\"read_file\"}}\n\n
data: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\\\"/tmp\\\"\"}}\n\n
data: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"}\"}}\n\n
data: {\"type\":\"content_block_stop\"}\n\n
data: {\"type\":\"message_stop\"}\n\n";
        let chunks = AnthropicProvider::parse_sse_events(sse, &mut SseAccum::default());
        // Content_block_stop yields a tool call chunk, message_stop yields a done chunk
        let tool_chunks: Vec<_> = chunks.iter().filter(|c| c.tool_calls.is_some()).collect();
        assert_eq!(tool_chunks.len(), 1);
        let calls = tool_chunks[0].tool_calls.as_ref().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "tu_1");
        assert_eq!(calls[0].function.name, "read_file");
        // Arguments should be valid JSON after accumulation
        let args: serde_json::Value = serde_json::from_str(&calls[0].function.arguments).unwrap();
        assert_eq!(args["path"], "/tmp");

        let done_chunks: Vec<_> = chunks.iter().filter(|c| c.is_done).collect();
        assert_eq!(done_chunks.len(), 1);
    }

    #[test]
    fn test_parse_sse_multiple_text_deltas() {
        let sse = "\
data: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"Hello \"}}\n\n
data: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"world\"}}\n\n
data: {\"type\":\"message_stop\"}\n\n";
        let chunks = AnthropicProvider::parse_sse_events(sse, &mut SseAccum::default());
        let text_chunks: Vec<_> = chunks.iter().filter_map(|c| c.content.clone()).collect();
        assert_eq!(text_chunks, vec!["Hello ".to_string(), "world".to_string()]);
    }

    #[test]
    fn test_parse_sse_message_delta_ignored() {
        let sse = "data: {\"type\":\"message_delta\"}\n\n";
        let chunks = AnthropicProvider::parse_sse_events(sse, &mut SseAccum::default());
        assert!(chunks.is_empty());
    }

    #[test]
    fn test_parse_sse_streaming_usage_with_cache() {
        let sse = "\
data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":100,\"cache_read_input_tokens\":60,\"cache_creation_input_tokens\":10}}}\n\n
data: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"Hi\"}}\n\n
data: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":20}}\n\n
data: {\"type\":\"message_stop\"}\n\n";
        let mut accum = SseAccum::default();
        let chunks = AnthropicProvider::parse_sse_events(sse, &mut accum);
        let done = chunks.iter().find(|c| c.is_done).unwrap();
        let usage = done.usage.expect("message_stop should carry usage");
        // Anthropic's `input_tokens` excludes the cache fields; the context
        // window saw 100 fresh + 60 read + 10 written = 170 input tokens.
        assert_eq!(usage.prompt_tokens, 170);
        assert_eq!(usage.completion_tokens, 20);
        assert_eq!(usage.total_tokens, 190);
        assert_eq!(usage.cache_read_tokens, 60);
        assert_eq!(usage.cache_creation_tokens, 10);
    }

    #[test]
    fn test_parse_sse_usage_split_across_calls() {
        // Usage accumulates across separate parse calls (TCP fragmentation).
        let mut accum = SseAccum::default();
        AnthropicProvider::parse_sse_events(
            "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":42,\"cache_read_input_tokens\":42}}}\n\n",
            &mut accum,
        );
        let chunks = AnthropicProvider::parse_sse_events(
            "data: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":7}}\n\ndata: {\"type\":\"message_stop\"}\n\n",
            &mut accum,
        );
        let done = chunks.iter().find(|c| c.is_done).unwrap();
        let usage = done.usage.unwrap();
        assert_eq!(usage.prompt_tokens, 84);
        assert_eq!(usage.completion_tokens, 7);
        assert_eq!(usage.cache_read_tokens, 42);
    }

    /// The non-streaming path carries the same corrected total.
    #[test]
    fn non_streaming_usage_sums_cache_tokens_into_the_prompt() {
        let usage = AnthropicUsage {
            input_tokens: 100,
            output_tokens: 20,
            cache_creation_input_tokens: Some(10),
            cache_read_input_tokens: Some(60),
        }
        .to_usage();
        assert_eq!(usage.prompt_tokens, 170);
        assert_eq!(usage.total_tokens, 190);
    }
}
