//! Record/replay provider — deterministic eval without a live model.
//!
//! The release gate used to bind "may we publish" to a live model provider:
//! `eval-gate.yml` ran the suite against a real endpoint, so a provider that was
//! out of credit failed the gate and blocked the release — which is what
//! happened to v0.3.27. That conflates two different questions:
//!
//! - *did the prompt / tool contract / scoring change?* (a **regression**
//!   question, deterministic, and the one a release gate should ask), and
//! - *is the model answering well this week?* (a **quality drift** question,
//!   needs a live endpoint, and does not belong in a per-tag gate).
//!
//! This module answers the first. A [`ReplayProvider`] is a `Provider` that
//! holds a **cassette** — a set of `(request fingerprint → response)` pairs
//! recorded once from a live run — and serves them back. The agent and the
//! `Critic` (LLM judge) both speak to it through the ordinary `Provider` trait,
//! so nothing above them changes: same prompts, same tool loop, same scoring.
//! Only the network call is replaced by a lookup.
//!
//! ## Why a fingerprint and not a positional index
//!
//! A cassette keyed by call *order* would pass as long as the number of calls
//! matched — a changed prompt that still made the same number of calls would go
//! unnoticed. Keying by the **serialised request** means a changed prompt, a
//! changed tool schema, or a changed system message computes a different
//! fingerprint, misses the cassette, and fails the replay — which is exactly the
//! regression signal the gate exists to catch. A miss is reported as a
//! [`SyscityError::Validation`] naming the call, never silently answered.
//!
//! ## Recording
//!
//! [`Cassette`] is plain JSON: `Vec<CassetteEntry>` of `{ fingerprint,
//! request, response }`. `SYSCITY_EVAL_RECORD=<path>` wraps a live provider so
//! every `complete`/`stream` appends its request and response to that file
//! (see [`RecordingProvider`]); `SYSCITY_EVAL_REPLAY=<path>` loads it into a
//! [`ReplayProvider`]. Record once against a working endpoint, commit the file,
//! and the gate runs forever after without one.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use crate::providers::{
    CompletionChunk, CompletionRequest, CompletionResponse, CompletionStream, Message, Provider,
    Usage,
};

/// One recorded exchange: the request that was sent and the response returned.
///
/// The request is **optional and omitted by default**. It is 18 KB of system
/// prompt and tool schemas per entry, which takes a real suite's cassette to
/// megabytes — and it is only read when a replay **misses**, to see *what*
/// changed. Set `SYSCITY_EVAL_RECORD_FULL=1` while recording to keep it; the
/// committed cassette is compact (fingerprint + response), and a miss names the
/// fingerprint either way.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CassetteEntry {
    /// Stable hash of the request (see [`fingerprint`]).
    pub fingerprint: String,
    /// The request, kept only when recording with `SYSCITY_EVAL_RECORD_FULL`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request: Option<CompletionRequest>,
    /// The response the live provider returned.
    pub response: CompletionResponse,
}

/// A recorded set of exchanges, keyed by request fingerprint.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Cassette {
    /// Bumped when the fingerprint scheme changes, so an old cassette is
    /// rejected rather than silently mis-keyed.
    #[serde(default = "cassette_version")]
    pub version: u32,
    /// The recorded exchanges.
    #[serde(default)]
    pub entries: Vec<CassetteEntry>,
}

fn cassette_version() -> u32 {
    // 2: the fingerprint stopped including the request `model` (routing is not
    // the contract), so a v1 cassette's fingerprints no longer match and must
    // be re-recorded. Bumping the version makes that a loud, named error
    // instead of a silent miss.
    2
}

impl Cassette {
    /// Load a cassette from a JSON file.
    pub fn load(path: &Path) -> crate::Result<Self> {
        let text = std::fs::read_to_string(path).map_err(|e| {
            crate::error::SyscityError::Validation(format!(
                "replay: cannot read cassette {}: {}",
                path.display(),
                e
            ))
        })?;
        let cassette: Cassette = serde_json::from_str(&text).map_err(|e| {
            crate::error::SyscityError::Validation(format!(
                "replay: cassette {} is not valid JSON: {}",
                path.display(),
                e
            ))
        })?;
        if cassette.version != cassette_version() {
            return Err(crate::error::SyscityError::Validation(format!(
                "replay: cassette {} has version {}, this build expects {}",
                path.display(),
                cassette.version,
                cassette_version()
            )));
        }
        Ok(cassette)
    }
}

/// A stable fingerprint of a request.
///
/// What reaches the wire that a regression would change — the system prompt,
/// the history, the tools (**the contract**), and the sampling parameters. The
/// request is serialised and hashed, so a changed prompt, a changed tool schema
/// or a changed sampling call produces a different fingerprint and a replay
/// *miss* rather than a silent pass.
///
/// Three fields are normalised, and only these:
///
/// - **`model`** — which model id answered is a *routing* choice, not the
///   prompt or the contract. Including it would tie a cassette to the machine
///   that recorded it (recorded with `qwen4-max`, replayed where CI routes to
///   `deepseek-v4-pro` → every request a false miss for a reason no regression
///   produced). Replay checks *what we send*, not *which model takes it*; the
///   model's quality is exactly the question replay cannot answer, and the one
///   `mode: live` exists for.
///
/// - **`tools` order** — `ToolRegistry::iter_tools` already sorts at the
///   source, but a request assembled elsewhere may carry them in map order;
///   sorting by name here makes the fingerprint depend on *which* tools are
///   present, not the order they arrived in.
/// - **`Role::Tool` message content** — a tool result is the environment's
///   output, not our prompt. Re-running a `shell` tool during replay yields a
///   different number, a different tmp path, a different timestamp; hashing
///   that makes every turn after the first tool a miss for a reason that is not
///   a regression. The *assistant* `tool_calls` (name + arguments) stay in the
///   hash — those are the contract — and a Tool message still contributes its
///   role and presence, so adding or dropping a tool result is still a change;
///   only its bytes are ignored.
/// - **`state_snapshot` message content** — the per-request date line. It is
///   appended per call (not in the system prompt, for cache stability), and a
///   cassette recorded one day must replay the next. The message's presence and
///   name stay in the hash; only the date is blanked.
/// - **`compaction_summary` message content** — a summary *derived from tool
///   results* (the heuristic path previews each result's first 200 chars), so
///   it varies for the same reason the results do. The message's position and
///   name stay in the hash; only the text is blanked.
pub fn fingerprint(request: &CompletionRequest) -> String {
    use sha2::{Digest, Sha256};
    let mut normalised = request.clone();
    // Routing, not contract — see the doc comment above.
    normalised.model = None;
    // Transport, not contract: `stream: true` asks the same model the same
    // question over a different wire format and produces the same answer. If
    // it were hashed, turning streaming on would miss every cassette recorded
    // with the non-streaming call (and vice versa) for a change no prompt
    // regression produced. Pinned to the historical `false` so cassettes
    // recorded before this normalisation keep matching.
    normalised.stream = false;
    if let Some(tools) = normalised.tools.as_mut() {
        tools.sort_by(|a, b| a.function.name.cmp(&b.function.name));
    }
    for msg in &mut normalised.messages {
        if msg.role == crate::providers::Role::Tool {
            msg.content = "<tool-result>".to_string();
            msg.content_blocks = None;
        }
        // The per-request `[state snapshot]` carries today's date. It is
        // deliberately out of the system prompt (cache stability) and appended
        // per call instead — but it must not expire the cassette: a run
        // recorded on the 10th must replay on the 11th. Keep the message (its
        // presence and name are part of the request shape) and blank only the
        // date inside it.
        if msg.name.as_deref() == Some("state_snapshot") {
            msg.content = "<state-snapshot>".to_string();
        }
        // A compaction summary is *derived from tool results* (the heuristic
        // path takes the first 200 chars of each). Tool results are live, so
        // the summary differs run to run for the same reason they do, and the
        // post-compaction request would miss. Its attachment point is still in
        // the hash (index, role, name).
        if msg.name.as_deref() == Some("compaction_summary") {
            msg.content = "<compaction-summary>".to_string();
        }
        // The `## Host Environment` section names the machine the run is on —
        // `Host: macos (aarch64)` and which capability sets are available,
        // appended to the system prompt last. That is the *environment*, not
        // the prompt contract: a cassette recorded on a developer's macOS must
        // replay on the Linux CI runner, or every task whose system prompt
        // carries the section is a false miss for a difference no regression
        // produced. Blank the section but keep its presence, like the others.
        if msg.role == crate::providers::Role::System {
            if let Some(head) = msg.content.split("## Host Environment").next() {
                if head.len() != msg.content.len() {
                    msg.content = format!("{head}## Host Environment\n<host-environment>");
                }
            }
        }
    }
    let canonical =
        serde_json::to_string(&normalised).unwrap_or_else(|_| String::from("<unserialisable>"));
    let mut hasher = Sha256::new();
    hasher.update(canonical.as_bytes());
    // sha2 0.11's digest is a generic array without `LowerHex`; hex it by hand.
    hasher
        .finalize()
        .iter()
        .fold(String::with_capacity(64), |mut acc, byte| {
            use std::fmt::Write;
            let _ = write!(acc, "{byte:02x}");
            acc
        })
}

/// A `Provider` that answers from a recorded [`Cassette`].
///
/// A request whose fingerprint is not in the cassette is an error, not a guess:
/// it means the prompt, a tool schema, or the loop changed since the cassette
/// was recorded, and the gate must see that as a failure.
#[derive(Debug)]
pub struct ReplayProvider {
    cassette: Cassette,
    lookup: HashMap<String, CompletionResponse>,
    model: String,
    source: PathBuf,
}

impl ReplayProvider {
    /// Build a replay provider from a cassette file.
    pub fn load(path: impl AsRef<Path>) -> crate::Result<Self> {
        let path = path.as_ref().to_path_buf();
        let cassette = Cassette::load(&path)?;
        let lookup = cassette
            .entries
            .iter()
            .map(|e| (e.fingerprint.clone(), e.response.clone()))
            .collect();
        // The recorded model id, so `default_model()` is honest rather than a
        // placeholder the agent would otherwise route by.
        let model = cassette
            .entries
            .first()
            .map(|e| e.response.model.clone())
            .filter(|m| !m.is_empty())
            .unwrap_or_else(|| "replay".to_string());
        Ok(Self {
            cassette,
            lookup,
            model,
            source: path,
        })
    }

    /// Number of recorded exchanges.
    pub fn len(&self) -> usize {
        self.cassette.entries.len()
    }

    /// Whether the cassette is empty (which would make every request miss).
    pub fn is_empty(&self) -> bool {
        self.cassette.entries.is_empty()
    }

    fn lookup_or_err(&self, request: &CompletionRequest) -> crate::Result<CompletionResponse> {
        let fp = fingerprint(request);
        match self.lookup.get(&fp) {
            Some(response) => Ok(response.clone()),
            None => {
                // Diagnosis aid: when a miss is being investigated, dump the
                // canonical request so it can be diffed against a recorded one.
                if let Ok(dir) = std::env::var("SYSCITY_EVAL_REPLAY_DUMP") {
                    let canonical =
                        serde_json::to_string_pretty(request).unwrap_or_else(|_| "{}</>".into());
                    let _ = std::fs::write(
                        std::path::Path::new(&dir).join(format!("miss-{}.json", &fp[..16])),
                        canonical,
                    );
                }
                Err(crate::error::SyscityError::Validation(format!(
                    "replay: no recorded response in {} for request {}\n\
                 The prompt, a tool schema, or the loop changed since this cassette was \
                 recorded. Re-record it (SYSCITY_EVAL_RECORD=<path> against a live \
                 provider) and commit the new cassette.",
                    self.source.display(),
                    &fp[..16.min(fp.len())]
                )))
            }
        }
    }
}

#[async_trait]
impl Provider for ReplayProvider {
    fn name(&self) -> &str {
        "replay"
    }

    fn default_model(&self) -> &str {
        &self.model
    }

    fn supports_tools(&self) -> bool {
        true
    }

    fn max_context(&self) -> usize {
        128_000
    }

    async fn complete(&self, request: CompletionRequest) -> crate::Result<CompletionResponse> {
        self.lookup_or_err(&request)
    }

    async fn stream(&self, request: CompletionRequest) -> crate::Result<CompletionStream> {
        // The recorded response is served as a one-chunk stream, shaped exactly
        // like the MockProvider's so nothing downstream distinguishes them.
        let response = self.lookup_or_err(&request)?;
        let message = response.message.clone();
        let usage = response.usage;
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let _ = tx.send(CompletionChunk {
            content: Some(message.content.clone()),
            reasoning_content: message.reasoning_content.clone(),
            tool_calls: message.tool_calls.clone(),
            is_done: false,
            error: None,
            usage: None,
        });
        let _ = tx.send(CompletionChunk {
            content: None,
            reasoning_content: None,
            tool_calls: None,
            is_done: true,
            error: None,
            usage: usage.or(Some(Usage::default())),
        });
        Ok(Box::pin(tokio_stream::wrappers::UnboundedReceiverStream::new(rx)))
    }

    async fn health_check(&self) -> crate::Result<bool> {
        Ok(!self.is_empty())
    }

    async fn set_credential(
        &self,
        _credential: crate::model_router::Credential,
    ) -> crate::Result<()> {
        Ok(())
    }
}

/// Wrap a live provider so every exchange is written to a cassette file.
///
/// Used once, offline, with a working endpoint: `SYSCITY_EVAL_RECORD=<path>`
/// makes the standalone eval wrap whatever provider it built. The file is
/// flushed after every call, so a run that dies partway still leaves the
/// exchanges it completed — enough to start replaying while the rest is still
/// missing (the misses say exactly which).
pub struct RecordingProvider {
    inner: Arc<dyn Provider>,
    path: PathBuf,
    written: Mutex<HashMap<String, ()>>,
}

impl std::fmt::Debug for RecordingProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RecordingProvider")
            .field("inner", &self.inner.name())
            .field("path", &self.path)
            .finish()
    }
}

impl RecordingProvider {
    /// Wrap `inner`, appending to `path`.
    pub fn new(inner: Arc<dyn Provider>, path: impl Into<PathBuf>) -> Self {
        Self {
            inner,
            path: path.into(),
            written: Mutex::new(HashMap::new()),
        }
    }

    async fn record(&self, request: &CompletionRequest, response: &CompletionResponse) {
        let fp = fingerprint(request);
        {
            let mut written = self.written.lock().await;
            // A fingerprint already recorded (the same prompt sent twice, e.g.
            // a retried round) is not duplicated — replay serves one answer per
            // fingerprint, so the first record wins.
            if written.insert(fp.clone(), ()).is_some() {
                return;
            }
        }
        let mut cassette = std::fs::read_to_string(&self.path)
            .ok()
            .and_then(|t| serde_json::from_str::<Cassette>(&t).ok())
            .unwrap_or_default();
        if cassette.version == 0 {
            cassette.version = cassette_version();
        }
        cassette.entries.push(CassetteEntry {
            fingerprint: fp,
            // Full request only on opt-in: it is the bulk of a cassette and is
            // read only to debug a miss (see `CassetteEntry`).
            request: std::env::var_os("SYSCITY_EVAL_RECORD_FULL")
                .is_some()
                .then(|| request.clone()),
            response: response.clone(),
        });
        match serde_json::to_string_pretty(&cassette) {
            Ok(json) => {
                if let Err(e) = std::fs::write(&self.path, json) {
                    tracing::warn!(
                        "replay: failed to write cassette {}: {}",
                        self.path.display(),
                        e
                    );
                }
            }
            Err(e) => tracing::warn!("replay: failed to serialise cassette: {}", e),
        }
    }
}

#[async_trait]
impl Provider for RecordingProvider {
    fn name(&self) -> &str {
        self.inner.name()
    }
    fn default_model(&self) -> &str {
        self.inner.default_model()
    }
    fn supports_tools(&self) -> bool {
        self.inner.supports_tools()
    }
    fn max_context(&self) -> usize {
        self.inner.max_context()
    }

    async fn complete(&self, request: CompletionRequest) -> crate::Result<CompletionResponse> {
        let response = self.inner.complete(request.clone()).await?;
        self.record(&request, &response).await;
        Ok(response)
    }

    async fn stream(&self, request: CompletionRequest) -> crate::Result<CompletionStream> {
        // Streaming cannot be replayed chunk-by-chunk without recording the
        // whole chunk sequence, so record the *aggregated* response and let
        // replay serve it as one chunk. Eval tasks run non-streaming for
        // exactly this reason; a streaming caller here still records, it just
        // buffers.
        let mut stream = self.inner.stream(request.clone()).await?;
        use tokio_stream::StreamExt;
        let mut text = String::new();
        let mut reasoning = String::new();
        let mut tool_calls = Vec::new();
        let mut usage = None;
        while let Some(chunk) = stream.next().await {
            if let Some(e) = chunk.error {
                return Err(crate::error::SyscityError::ExternalService { source: e, cause: None });
            }
            if let Some(t) = chunk.content {
                text.push_str(&t);
            }
            if let Some(r) = chunk.reasoning_content {
                reasoning.push_str(&r);
            }
            if let Some(c) = chunk.tool_calls {
                tool_calls.extend(c);
            }
            if let Some(u) = chunk.usage {
                usage = Some(u);
            }
        }
        let response = CompletionResponse {
            message: Message {
                role: crate::providers::Role::Assistant,
                content: text,
                content_blocks: None,
                reasoning_content: (!reasoning.is_empty()).then_some(reasoning),
                name: None,
                tool_calls: (!tool_calls.is_empty()).then_some(tool_calls),
                tool_call_id: None,
                metadata: None,
            },
            usage,
            model: self.inner.default_model().to_string(),
            finish_reason: Some("stop".to_string()),
        };
        self.record(&request, &response).await;
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let _ = tx.send(CompletionChunk {
            content: Some(response.message.content.clone()),
            reasoning_content: response.message.reasoning_content.clone(),
            tool_calls: response.message.tool_calls.clone(),
            is_done: true,
            error: None,
            usage: response.usage,
        });
        Ok(Box::pin(tokio_stream::wrappers::UnboundedReceiverStream::new(rx)))
    }

    async fn health_check(&self) -> crate::Result<bool> {
        self.inner.health_check().await
    }

    async fn set_credential(
        &self,
        credential: crate::model_router::Credential,
    ) -> crate::Result<()> {
        self.inner.set_credential(credential).await
    }
}

/// If `SYSCITY_EVAL_REPLAY` is set, build and return the replay provider.
///
/// Called **before** the standalone eval resolves a real provider, so a replay
/// run needs no API key, no base URL and no model name — it does not construct
/// a live provider at all. Returns `Ok(None)` when not replaying, and the caller
/// then builds the live provider as usual.
pub fn replay_if_requested(role: &str) -> crate::Result<Option<Arc<dyn Provider>>> {
    let Ok(path) = std::env::var("SYSCITY_EVAL_REPLAY") else {
        return Ok(None);
    };
    let replay = ReplayProvider::load(&path)?;
    tracing::info!(
        "eval {}: replaying {} recorded exchanges from {} (no provider, no key)",
        role,
        replay.len(),
        path
    );
    Ok(Some(Arc::new(replay)))
}

/// Wrap `built` according to `SYSCITY_EVAL_REPLAY` / `SYSCITY_EVAL_RECORD`.
///
/// - `REPLAY` set → return a [`ReplayProvider`] loaded from that path (no
///   network, no key needed). Callers that can short-circuit before building a
///   live provider should prefer [`replay_if_requested`].
/// - `RECORD` set → return a [`RecordingProvider`] around `built` (live, writes
///   the cassette).
/// - neither → `built` unchanged (the historical live behaviour).
///
/// Replay wins when both are set, because a run that is replaying cannot also
/// be recording without contradicting itself.
pub fn apply_eval_transport(
    built: Arc<dyn Provider>,
    role: &str,
) -> crate::Result<Arc<dyn Provider>> {
    if let Some(replay) = replay_if_requested(role)? {
        return Ok(replay);
    }
    if let Ok(path) = std::env::var("SYSCITY_EVAL_RECORD") {
        tracing::info!("eval {}: recording exchanges to {}", role, path);
        return Ok(Arc::new(RecordingProvider::new(built, path)));
    }
    Ok(built)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::Role;

    fn request(prompt: &str) -> CompletionRequest {
        CompletionRequest {
            messages: vec![Message::user(prompt)],
            model: Some("m".into()),
            ..Default::default()
        }
    }

    fn response(text: &str) -> CompletionResponse {
        CompletionResponse {
            message: Message::assistant(text),
            usage: Some(Usage::default()),
            model: "m".into(),
            finish_reason: Some("stop".into()),
        }
    }

    #[test]
    fn fingerprint_ignores_nothing_that_matters() {
        assert_eq!(fingerprint(&request("a")), fingerprint(&request("a")));
        assert_ne!(fingerprint(&request("a")), fingerprint(&request("b")));
        // A different model is the SAME request: routing is not the contract.
        // This is what lets a cassette recorded on one model replay against a
        // config that routes to another (CI's `EVAL_MODEL`).
        let mut other = request("a");
        other.model = Some("n".into());
        assert_eq!(fingerprint(&request("a")), fingerprint(&other));
    }

    /// `stream` is a transport choice, not part of the prompt contract: the
    /// same request asked over the streaming or non-streaming wire must hit
    /// the same cassette entry, or turning streaming on would fail every
    /// recorded eval for a reason no regression produced.
    #[test]
    fn fingerprint_ignores_stream_transport_and_still_catches_prompt_changes() {
        let mut streamed = request("a");
        streamed.stream = true;
        assert_eq!(
            fingerprint(&request("a")),
            fingerprint(&streamed),
            "streaming is transport, not contract"
        );
        // The normalisation must not blunt the hash: a real prompt change still
        // moves it in both modes.
        let mut changed = request("b");
        changed.stream = true;
        assert_ne!(fingerprint(&streamed), fingerprint(&changed));
    }

    /// The `## Host Environment` block names the machine the run is on
    /// (`Host: macos (aarch64)` plus whichever capability sets are available).
    /// A cassette recorded on a developer's macOS must replay on the Linux CI
    /// runner, so that block is the environment, not the prompt contract: two
    /// requests that differ only there must hash the same.
    #[test]
    fn host_environment_does_not_change_the_fingerprint() {
        let with_system = |sys: &str| CompletionRequest {
            messages: vec![Message::system(sys), Message::user("do the thing")],
            ..Default::default()
        };
        let macos = "\
# Syscity AI Assistant

You are helpful.

## Host Environment

Host: macos (aarch64)
Available capabilities:
  - macOS Control (macos)
  - iOS Device Bridge (ios)
";
        let linux = "\
# Syscity AI Assistant

You are helpful.

## Host Environment

Host: linux (x86_64)
";
        assert_eq!(
            fingerprint(&with_system(macos)),
            fingerprint(&with_system(linux)),
            "the host block is the environment, not the request"
        );

        // But the rest of the system prompt still matters: drop a real line and
        // the fingerprint must change.
        let different_prompt = macos.replace("You are helpful.", "You are terse.");
        assert_ne!(
            fingerprint(&with_system(macos)),
            fingerprint(&with_system(&different_prompt)),
            "the prompt above the host block is still part of the contract"
        );
    }

    /// A tool *result* is re-executed live during replay and may differ (a new
    /// number, a tmp path, a timestamp). It must not change the fingerprint, or
    /// every turn after the first tool is a false miss. The assistant's
    /// `tool_calls` (the contract) still do.
    #[test]
    fn a_tool_result_does_not_change_the_fingerprint_but_a_tool_call_does() {
        let with_tool = |content: &str| CompletionRequest {
            messages: vec![
                Message::user("run it"),
                Message {
                    role: crate::providers::Role::Tool,
                    content: content.into(),
                    content_blocks: None,
                    reasoning_content: None,
                    name: None,
                    tool_calls: None,
                    tool_call_id: Some("c1".into()),
                    metadata: None,
                },
            ],
            ..Default::default()
        };
        // Different tool output, same request → same fingerprint.
        assert_eq!(
            fingerprint(&with_tool("76")),
            fingerprint(&with_tool("12")),
            "tool-result bytes are the environment, not the request"
        );

        // A different tool call argument is a real change.
        let call = |args: &str| CompletionRequest {
            messages: vec![
                Message::user("run it"),
                Message {
                    role: crate::providers::Role::Assistant,
                    content: String::new(),
                    content_blocks: None,
                    reasoning_content: None,
                    name: None,
                    tool_calls: Some(vec![crate::providers::ToolCall {
                        id: "c1".into(),
                        call_type: "function".into(),
                        function: crate::providers::FunctionCall {
                            name: "shell".into(),
                            arguments: args.into(),
                        },
                        index: None,
                        result: None,
                    }]),
                    tool_call_id: None,
                    metadata: None,
                },
            ],
            ..Default::default()
        };
        assert_ne!(
            fingerprint(&call("{\"command\":\"ls\"}")),
            fingerprint(&call("{\"command\":\"rm\"}"))
        );
    }

    #[tokio::test]
    async fn replay_serves_a_recorded_response_and_misses_loudly() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("cassette.json");
        let mut cassette = Cassette::default();
        cassette.version = cassette_version();
        cassette.entries.push(CassetteEntry {
            fingerprint: fingerprint(&request("hello")),
            request: Some(request("hello")),
            response: response("world"),
        });
        std::fs::write(&path, serde_json::to_string(&cassette).unwrap()).unwrap();

        let replay = ReplayProvider::load(&path).unwrap();
        assert_eq!(replay.len(), 1);
        let hit = replay.complete(request("hello")).await.unwrap();
        assert_eq!(hit.message.content, "world");
        assert_eq!(hit.message.role, Role::Assistant);

        let miss = replay.complete(request("goodbye")).await;
        assert!(miss.is_err(), "an unrecorded request must fail, not guess");
        assert!(miss
            .unwrap_err()
            .to_string()
            .contains("no recorded response"));
    }

    #[tokio::test]
    async fn record_then_replay_round_trips() {
        // A recording provider over a scripted mock, written to a cassette,
        // then replayed with no inner provider at all.
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("cassette.json");

        let inner: Arc<dyn Provider> = Arc::new(
            crate::providers::mock::MockProvider::new()
                .with_responses(vec![Message::assistant("hi")]),
        );
        let recorder = RecordingProvider::new(inner, &path);
        let out = recorder.complete(request("ping")).await.unwrap();
        assert_eq!(out.message.content, "hi");

        let replay = ReplayProvider::load(&path).unwrap();
        let replayed = replay.complete(request("ping")).await.unwrap();
        assert_eq!(replayed.message.content, "hi");
        // And the request it did not see misses.
        assert!(replay.complete(request("other")).await.is_err());
    }

    #[test]
    fn a_wrong_version_cassette_is_rejected() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("old.json");
        let mut cassette = Cassette::default();
        cassette.version = 999;
        std::fs::write(&path, serde_json::to_string(&cassette).unwrap()).unwrap();
        let err = ReplayProvider::load(&path).unwrap_err().to_string();
        assert!(err.contains("version"), "{err}");
    }
}
