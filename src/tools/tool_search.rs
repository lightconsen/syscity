//! Indexed tool surface — `tool_search` / `tool_describe` / `tool_call`.
//!
//! The registry advertises every visible tool's full schema in every request.
//! That is fine at forty tools and wasteful at four hundred: an MCP-heavy
//! deployment pays for the whole manifest on every turn. `docs/modules/tools.md`
//! records the tripwire — when the serialised manifest exceeds **32 KiB or 10%
//! of the target context window**, the request degrades to an indexed surface.
//!
//! This module is that surface. Instead of the manifest, the model is offered
//! three small bridge tools and a name+description catalogue:
//!
//! - `tool_search {query}` — rank the catalogue, return the best matches'
//!   names and one-line descriptions (never the schema).
//! - `tool_describe {name}` — return one tool's full schema, so the model can
//!   call it correctly. Visibility is re-checked, so this cannot leak a
//!   schema the advertisement withheld.
//! - `tool_call {name, arguments}` — run a named tool through the ordinary
//!   registry path (gate, approval, fence, audit all apply; this is not a
//!   bypass).
//!
//! Like [`crate::tools::tiering`], this is a *visibility* measure. A tool
//! reached by name through `tool_call` runs through `ToolRegistry::execute`,
//! which enforces the same gates as a direct call — hiding a schema must never
//! be the thing standing between an approved action and its execution.
//!
//! Degradation is off by default. It switches on only when the manifest crosses
//! the tripwire (or the operator forces it), so a small deployment keeps the
//! simpler flat surface it has today.

use async_trait::async_trait;
use serde::Serialize;
use serde_json::Value;

use crate::tools::registry::ToolRegistry;
use crate::tools::sdk::ToolCapabilities;
use crate::tools::{create_schema, Tool, ToolContext, ToolExecutionResult};
use std::sync::Arc;
/// One row of the catalogue `tool_search` ranks over.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ToolCatalogueEntry {
    /// The tool's name.
    pub name: String,
    /// Its one-line description (the effective, possibly-overridden one).
    pub description: String,
}

/// How many matches `tool_search` returns by default.
///
/// Small on purpose: the whole reason for the indexed surface is that schemas
/// left the context, and dumping fifty descriptions back in would undo it.
const DEFAULT_SEARCH_LIMIT: usize = 8;

/// The three bridge tools share a handle to the live registry so they see
/// tools registered after they were built (MCP connects, plugin loads).
#[derive(Clone)]
pub struct ToolSurface {
    registry: Arc<ToolRegistry>,
}

impl ToolSurface {
    pub fn new(registry: Arc<ToolRegistry>) -> Self {
        Self { registry }
    }
}

impl std::fmt::Debug for ToolSurface {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolSurface").finish()
    }
}

// ── tool_search ─────────────────────────────────────────────────────────

/// Search the tool catalogue by name or description.
pub struct ToolSearchTool {
    surface: ToolSurface,
}

impl ToolSearchTool {
    pub fn new(registry: Arc<ToolRegistry>) -> Self {
        Self {
            surface: ToolSurface::new(registry),
        }
    }
}

#[async_trait]
impl Tool for ToolSearchTool {
    fn name(&self) -> &str {
        "tool_search"
    }

    /// The bridge tools only make sense when the indexed surface is in use, so
    /// they are not advertised alongside a full flat manifest. The registry
    /// consults this to keep them out of the ordinary toolset; the agent
    /// advertises them directly when it degrades (see
    /// [`Agent::preferred_tool_definitions`](crate::agent::Agent)).
    fn is_available(&self, context: &ToolContext) -> bool {
        context.indexed_tools()
    }

    fn description(&self) -> &str {
        "Search the available tools by name or description and return the best matches' names \
         with a one-line summary. The full tool schemas are not loaded into this conversation — \
         use this to find a tool, `tool_describe` to read its parameters, then `tool_call` to run \
         it. Use it when you need a capability but cannot see its tool directly."
    }

    fn parameters_schema(&self) -> Value {
        create_schema(
            "Search available tools by name or description",
            serde_json::json!({
                "query": {
                    "type": "string",
                    "description": "Words describing what you want to do, e.g. \"read file\" or \
                                    \"github issue\"."
                },
                "limit": {
                    "type": "integer",
                    "description": format!(
                        "Maximum matches to return (default {DEFAULT_SEARCH_LIMIT})."
                    )
                }
            }),
            vec!["query".to_string()],
        )
    }

    fn capabilities(&self) -> ToolCapabilities {
        ToolCapabilities {
            read_only: true,
            requires_approval: false,
            risk_level: crate::tools::approval::RiskLevel::Low,
            categories: vec!["system".to_string(), "info".to_string()],
            idempotent: true,
            may_run_concurrently: true,
            ..Default::default()
        }
    }

    async fn execute(
        &self,
        args: Value,
        context: &ToolContext,
    ) -> crate::Result<ToolExecutionResult> {
        let query = args
            .get("query")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default();
        if query.is_empty() {
            return Ok(ToolExecutionResult::error("`query` must be non-empty"));
        }
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .map(|n| n.clamp(1, 50) as usize)
            .unwrap_or(DEFAULT_SEARCH_LIMIT);

        let matches = self
            .surface
            .registry
            .search_catalogue(context, query, limit);
        if matches.is_empty() {
            return Ok(ToolExecutionResult::success(format!(
                "No tool matches {query:?}. Try broader words, or call `list_capabilities` to \
                 open a capability group that may hold it."
            )));
        }
        let json = serde_json::to_string_pretty(&matches)
            .map_err(crate::error::SyscityError::Serialization)?;
        Ok(ToolExecutionResult::success(json).with_data(serde_json::to_value(&matches)?))
    }
}

// ── tool_describe ───────────────────────────────────────────────────────

/// Return one tool's full schema.
pub struct ToolDescribeTool {
    surface: ToolSurface,
}

impl ToolDescribeTool {
    pub fn new(registry: Arc<ToolRegistry>) -> Self {
        Self {
            surface: ToolSurface::new(registry),
        }
    }
}

#[async_trait]
impl Tool for ToolDescribeTool {
    fn name(&self) -> &str {
        "tool_describe"
    }

    fn is_available(&self, context: &ToolContext) -> bool {
        context.indexed_tools()
    }

    fn description(&self) -> &str {
        "Show one tool's full parameters schema, so you can call it correctly with `tool_call`. \
         Pass a name returned by `tool_search`."
    }

    fn parameters_schema(&self) -> Value {
        create_schema(
            "Show one tool's full schema",
            serde_json::json!({
                "name": {
                    "type": "string",
                    "description": "The tool name, as returned by `tool_search`."
                }
            }),
            vec!["name".to_string()],
        )
    }

    fn capabilities(&self) -> ToolCapabilities {
        ToolCapabilities {
            read_only: true,
            requires_approval: false,
            risk_level: crate::tools::approval::RiskLevel::Low,
            categories: vec!["system".to_string(), "info".to_string()],
            idempotent: true,
            may_run_concurrently: true,
            ..Default::default()
        }
    }

    async fn execute(
        &self,
        args: Value,
        context: &ToolContext,
    ) -> crate::Result<ToolExecutionResult> {
        let name = args
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default();
        if name.is_empty() {
            return Ok(ToolExecutionResult::error("`name` must be non-empty"));
        }
        match self.surface.registry.describe_for(context, name) {
            Some(def) => {
                let json = serde_json::to_string_pretty(&def)
                    .map_err(crate::error::SyscityError::Serialization)?;
                Ok(ToolExecutionResult::success(json).with_data(serde_json::to_value(&def)?))
            }
            None => Ok(ToolExecutionResult::error(format!(
                "No tool named {name:?} is available in this context. Use `tool_search` to get \
                 an exact name."
            ))),
        }
    }
}

// ── tool_call ───────────────────────────────────────────────────────────

/// Run a named tool through the ordinary registry execution path.
pub struct ToolCallTool {
    surface: ToolSurface,
}

impl ToolCallTool {
    pub fn new(registry: Arc<ToolRegistry>) -> Self {
        Self {
            surface: ToolSurface::new(registry),
        }
    }
}

#[async_trait]
impl Tool for ToolCallTool {
    fn name(&self) -> &str {
        "tool_call"
    }

    fn is_available(&self, context: &ToolContext) -> bool {
        context.indexed_tools()
    }

    fn description(&self) -> &str {
        "Run any available tool by name with the given arguments. Use `tool_search` to find the \
         name and `tool_describe` to read its parameters first. The named tool runs through the \
         ordinary permission gate — approval, sandbox and audit all apply."
    }

    fn parameters_schema(&self) -> Value {
        create_schema(
            "Run a named tool with the given arguments",
            serde_json::json!({
                "name": {
                    "type": "string",
                    "description": "The tool to run, as returned by `tool_search`."
                },
                "arguments": {
                    "type": "object",
                    "description": "The arguments object the tool expects (see `tool_describe`)."
                }
            }),
            vec!["name".to_string()],
        )
    }

    // Not `read_only` (so it is never batched concurrently), but not
    // `requires_approval` either: the *inner* tool's own approval gate runs
    // inside `execute` (through `ToolRegistry::execute`), so asking here too
    // would ask twice. If no human is reachable, the inner gate fails closed —
    // the safety is preserved, just not duplicated.
    fn capabilities(&self) -> ToolCapabilities {
        ToolCapabilities {
            read_only: false,
            requires_approval: false,
            risk_level: crate::tools::approval::RiskLevel::Medium,
            categories: vec!["system".to_string()],
            ..Default::default()
        }
    }

    async fn execute(
        &self,
        args: Value,
        context: &ToolContext,
    ) -> crate::Result<ToolExecutionResult> {
        let name = args
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .to_string();
        if name.is_empty() {
            return Ok(ToolExecutionResult::error("`name` must be non-empty"));
        }
        if name == self.name() {
            return Ok(ToolExecutionResult::error("`tool_call` cannot call itself"));
        }
        let arguments = args
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| Value::Object(serde_json::Map::new()));

        // The named tool runs exactly as if the model had called it directly:
        // `execute` applies the allowlist, permission engine, approval, fence,
        // hooks and audit. An unknown name and a refused call both come back
        // as an error result rather than a panic.
        match self
            .surface
            .registry
            .execute(&name, arguments, context)
            .await
        {
            Some(Ok(result)) => Ok(result),
            Some(Err(e)) => Ok(ToolExecutionResult::error(format!("Tool {name:?} failed: {e}"))),
            None => Ok(ToolExecutionResult::error(format!(
                "No tool named {name:?} is available. Use `tool_search` to find one."
            ))),
        }
    }
}

/// Build the three bridge tools against one registry.
pub fn bridge_tools(registry: Arc<ToolRegistry>) -> [Box<dyn Tool>; 3] {
    [
        Box::new(ToolSearchTool::new(registry.clone())),
        Box::new(ToolDescribeTool::new(registry.clone())),
        Box::new(ToolCallTool::new(registry)),
    ]
}

/// Whether `name` is one of the three bridge tools.
pub fn is_bridge_tool(name: &str) -> bool {
    matches!(name, "tool_search" | "tool_describe" | "tool_call")
}

/// Whether the manifest has crossed the degradation tripwire.
///
/// `docs/modules/tools.md` fixes the number: 32 KiB, or 10% of the target
/// context window, whichever is smaller. `context_window` is the model's
/// window in tokens; the 10% branch assumes ~4 bytes per token, the same
/// heuristic the rest of the codebase uses.
pub fn should_degrade(manifest_bytes: usize, context_window_tokens: usize) -> bool {
    const HARD_BYTES: usize = 32 * 1024;
    let window_bytes = context_window_tokens.saturating_mul(4) / 10;
    let threshold = if window_bytes == 0 {
        HARD_BYTES
    } else {
        HARD_BYTES.min(window_bytes)
    };
    manifest_bytes > threshold
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::{ToolExecutionResult as R, ToolRegistry};

    struct EchoTool;

    #[async_trait]
    impl Tool for EchoTool {
        fn name(&self) -> &str {
            "echo_thing"
        }
        fn description(&self) -> &str {
            "Echoes a value back; useful for testing the github issue flow"
        }
        fn parameters_schema(&self) -> Value {
            create_schema(
                "echo",
                serde_json::json!({ "value": { "type": "string" } }),
                vec!["value".to_string()],
            )
        }
        async fn execute(&self, args: Value, _ctx: &ToolContext) -> crate::Result<R> {
            Ok(R::success(format!("echo: {}", args["value"].as_str().unwrap_or(""))))
        }
    }

    fn registry_with_tools() -> Arc<ToolRegistry> {
        let mut registry = ToolRegistry::new();
        registry.register(Box::new(EchoTool));
        Arc::new(registry)
    }

    #[tokio::test]
    async fn search_finds_a_tool_by_name_and_description() {
        let registry = registry_with_tools();
        let tool = ToolSearchTool::new(registry);
        let ctx = ToolContext::new("u", "c");

        let by_name = tool
            .execute(serde_json::json!({ "query": "echo" }), &ctx)
            .await
            .unwrap();
        assert!(by_name.success);
        assert!(by_name.output.contains("echo_thing"), "{}", by_name.output);

        let by_desc = tool
            .execute(serde_json::json!({ "query": "github issue" }), &ctx)
            .await
            .unwrap();
        assert!(by_desc.output.contains("echo_thing"), "{}", by_desc.output);
    }

    #[tokio::test]
    async fn describe_returns_the_schema_and_refuses_unknown_names() {
        let registry = registry_with_tools();
        let tool = ToolDescribeTool::new(registry);
        let ctx = ToolContext::new("u", "c");

        let ok = tool
            .execute(serde_json::json!({ "name": "echo_thing" }), &ctx)
            .await
            .unwrap();
        assert!(ok.success);
        assert!(ok.output.contains("\"value\""), "{}", ok.output);

        let missing = tool
            .execute(serde_json::json!({ "name": "ghost" }), &ctx)
            .await
            .unwrap();
        assert!(!missing.success);
    }

    #[tokio::test]
    async fn call_runs_the_named_tool_and_refuses_itself() {
        let registry = registry_with_tools();
        let tool = ToolCallTool::new(registry);
        let ctx = ToolContext::new("u", "c");

        let ok = tool
            .execute(
                serde_json::json!({ "name": "echo_thing", "arguments": { "value": "hi" } }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(ok.success);
        assert_eq!(ok.output, "echo: hi");

        let recursive = tool
            .execute(serde_json::json!({ "name": "tool_call" }), &ctx)
            .await
            .unwrap();
        assert!(!recursive.success);
    }

    #[tokio::test]
    async fn describe_does_not_leak_a_hidden_tool() {
        // An agent allowlist that excludes the tool must also block describe:
        // the indexed surface re-checks visibility, it does not bypass it.
        let registry = registry_with_tools();
        let tool = ToolDescribeTool::new(registry);
        let ctx = ToolContext::new("u", "c").with_allowed_tools(vec!["other".to_string()]);
        let hidden = tool
            .execute(serde_json::json!({ "name": "echo_thing" }), &ctx)
            .await
            .unwrap();
        assert!(!hidden.success, "a tool outside the allowlist must not be describable");
    }

    #[test]
    fn degrade_tripwire_is_the_documented_threshold() {
        // Under 32 KiB and under 10% of a big window: keep the flat surface.
        assert!(!should_degrade(10_000, 200_000));
        // Over 32 KiB on a big window: degrade.
        assert!(should_degrade(33_000, 200_000));
        // A small window trips 10% first: a 1k-token window is 400 bytes.
        assert!(should_degrade(500, 1_000));
    }

    #[test]
    fn bridge_tools_are_recognised_by_name() {
        assert!(is_bridge_tool("tool_search"));
        assert!(is_bridge_tool("tool_describe"));
        assert!(is_bridge_tool("tool_call"));
        assert!(!is_bridge_tool("file_read"));
    }

    #[tokio::test]
    async fn the_registry_dispatch_gate_follows_the_indexed_flag() {
        // `tool_call` is registered so the gate — not a missing tool — is what
        // decides. Off the indexed surface the registry treats it as unknown
        // (`None`); on it, it dispatches (`Some`).
        let mut registry = ToolRegistry::new();
        registry.register(Box::new(EchoTool));
        registry.register(Box::new(ToolCallTool::new(Arc::new(ToolRegistry::new()))));

        let flat = ToolContext::new("u", "c");
        let off = registry
            .execute(
                "tool_call",
                serde_json::json!({ "name": "echo_thing", "arguments": {} }),
                &flat,
            )
            .await;
        assert!(
            off.is_none(),
            "off the indexed surface the bridge must not be dispatched, got {off:?}"
        );

        let indexed = ToolContext::new("u", "c").with_indexed_tools(true);
        let on = registry
            .execute(
                "tool_call",
                serde_json::json!({ "name": "echo_thing", "arguments": {} }),
                &indexed,
            )
            .await;
        assert!(on.is_some(), "on the indexed surface the bridge must dispatch, got {on:?}");
    }
}
