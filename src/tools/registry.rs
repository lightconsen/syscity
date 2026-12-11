//! [`ToolRegistry`]: tool storage, execution, caching, and policy gating.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use tracing::{info, warn};

use super::permissions::{EngineDecision, PermissionMode, PermissionsRuntime};
use super::util::consume_stream;
use super::{
    ApprovalDecision, ApprovalQueue, AskQueue, BoxedTool, PendingApproval, PostExecuteDecision,
    SharedTool, SkillTrust, Tool, ToolContext, ToolExecutionChunk, ToolExecutionResult, ToolHooks,
    ToolPolicyDecision,
};
use crate::providers::{FunctionCall, FunctionDefinition};

#[derive(Debug, Clone)]
struct CacheEntry {
    result: ToolExecutionResult,
    timestamp: std::time::Instant,
}

/// Circuit-breaker state for one tool.
///
/// `tripped_at` is the half-open clock: `None` while closed, `Some(instant)`
/// once the count reaches the threshold. When the cooldown has elapsed since
/// `tripped_at` the tool is offered again (half-open) — a success clears the
/// entry, a failure re-arms with a fresh `tripped_at`.
#[derive(Debug, Clone, Default)]
struct FailureState {
    failures: u32,
    tripped_at: Option<std::time::Instant>,
}

/// Shared, mutable list of web search providers. Held by both WebSearchTool
/// and ToolRegistry so hot-reload can update providers without rebuilding
/// the registry.
pub type WebSearchProviders =
    std::sync::Arc<tokio::sync::RwLock<Vec<crate::tools::web::SearchProvider>>>;

/// Registry of tools with optional caching, circuit breaker, and trust-level
/// filtering.
pub struct ToolRegistry {
    tools: std::sync::RwLock<HashMap<String, SharedTool>>,
    /// Dynamically registered tools (e.g. MCP auto-discovered tools).
    /// Uses interior mutability so tools can be added through
    /// `Arc<ToolRegistry>`.
    dynamic_tools: std::sync::RwLock<HashMap<String, std::sync::Arc<dyn Tool>>>,
    /// Tool-name prefixes that have been logically deregistered (e.g. MCP
    /// server disconnect). Tools matching any blocked prefix are excluded
    /// from `get`, `list`, `has`, `get_definitions`, and `get_available`
    /// without requiring `&mut self` — allowing this to be called through an
    /// `Arc<ToolRegistry>`.
    blocked_prefixes: std::sync::RwLock<HashSet<String>>,
    cache: std::sync::Mutex<HashMap<String, CacheEntry>>,
    cache_ttl: Option<Duration>,
    cache_enabled: bool,
    /// Per-tool circuit-breaker state: consecutive failures plus when the
    /// breaker tripped (the half-open clock).
    failure_counts: std::sync::RwLock<HashMap<String, FailureState>>,
    /// How long a tripped tool stays hidden before it is offered again
    /// (half-open). A hidden tool that never re-appears cannot heal: the only
    /// thing that resets the breaker is a success, and a tool `get()` refuses
    /// to return can never succeed. At the end of the cooldown the tool is
    /// advertised once more; a success closes the breaker, a failure restarts
    /// the clock.
    breaker_cooldown: Duration,
    /// Tool names that require `SkillTrust::Trusted` access.
    /// When a context has `skill_trust == Community` these tools are hidden.
    privileged_tools: std::sync::RwLock<HashSet<String>>,
    /// Hooks for tool execution (before/after/policy).
    hooks: ToolHooks,
    /// Runtime-override hooks (set through `&self` via `set_hooks`).
    /// Allows tests to inject policy hooks through an `Arc<ToolRegistry>`.
    /// Takes precedence over `self.hooks` when `Some`.
    hooks_override: std::sync::Mutex<Option<ToolHooks>>,
    /// Approval queue for human-in-the-loop tool execution.
    /// When set, high-risk tool calls can be suspended pending human approval.
    approval_queue: Option<Arc<ApprovalQueue>>,
    /// Ask before the agent writes into the skills directory (see
    /// [`ToolRegistry::with_skills_write_approval`]).
    skills_write_approval: bool,
    /// Ask queue for the `ask_user` clarification tool. When set, the tool
    /// can suspend a turn and wait for a human answer.
    ask_queue: Option<Arc<AskQueue>>,
    /// Permission modes and allow/deny/ask rules, consulted before every
    /// tool execution and before the toolset is advertised. Shared with the
    /// gateway, which seeds it from config and applies session overrides.
    permissions: Arc<PermissionsRuntime>,
    /// The second-model reviewer for calls that reach human approval
    /// (`[security] guardian`). `None` means nobody is reviewing, which is
    /// the default.
    guardian: Option<Arc<super::guardian::Guardian>>,
    /// Content filter for scanning tool outputs for PII and secrets.
    content_filter: Option<Arc<crate::security::content_filter::ContentFilter>>,
    /// Session checkpoints: the pre-image of every file a write is about to
    /// replace, kept only while a checkpoint is open (`/snapshot`).
    checkpoints: Option<Arc<crate::agent::checkpoints::CheckpointStore>>,
    /// Audit logger for recording tool invocations and security events.
    audit_log: Option<Arc<dyn crate::security::runtime_audit::AuditLogger>>,
    /// Shared provider list for the web_search tool. Hot-reload updates this
    /// directly when `[search]` configuration changes.
    web_search_providers: Option<WebSearchProviders>,
    /// Shared todo state backing the `todo` tool. The agent engine reads
    /// this to clear a conversation's active plan at the start of each new
    /// user turn.
    todo_state: Option<Arc<super::todo_tool::TodoState>>,
    /// Oversized successful tool outputs above this many bytes are spilled
    /// to a workspace file and replaced with a head/tail preview.
    /// `None` disables spilling.
    spill_threshold: Option<usize>,
    /// Runtime versioned description overrides (§十一 工具描述成为可搜索的数据).
    /// When present for a tool, its `description` replaces the static
    /// `Tool::description()` in every emitted `FunctionDefinition`.
    metadata: std::sync::RwLock<HashMap<String, super::metadata::ToolDescriptionMeta>>,
    /// Which tools wait behind a closed capability group.
    ///
    /// Declared once from the platform sets; empty until then, and empty means
    /// nothing is hidden. Only the advertisement is filtered by it — a call by
    /// name still finds the tool (see [`ToolTiering`]).
    tiering: std::sync::Arc<super::tiering::ToolTiering>,
    /// Monotonic counter bumped on every registration/removal that can change
    /// which tools are advertised (static register, dynamic register/deregister,
    /// blocked-prefix change, degraded/breaker state).
    ///
    /// A cache that depends on the advertised manifest (the indexed-surface
    /// decision in `Agent::indexed_surface_active`) keys on this: an unchanged
    /// epoch means the manifest — and therefore the decision — is unchanged, so
    /// the O(tools) size scan need not run every round.
    mutation_epoch: std::sync::atomic::AtomicU64,
}

/// Whether this call overwrites a named file.
///
/// The same three tools that name what they write, and the same reason
/// `writes_into_skills_dir` names them: `shell` can overwrite anything without
/// ever saying which file, and a checkpoint that guessed would be worse than one
/// that says what it covers (see `crate::agent::checkpoints`).
fn writes_a_named_file(name: &str, args: &Value) -> Option<PathBuf> {
    if !matches!(name, "file_write" | "file_edit" | "apply_patch") {
        return None;
    }
    args.get("path").and_then(Value::as_str).map(PathBuf::from)
}

/// Whether this call writes into the skills directory.
///
/// Only the tools that take a `path` and write to it; the target is resolved
/// through the context so that an absolute path, a relative one and a `~` path
/// all answer the same question.
fn writes_into_skills_dir(name: &str, args: &Value, ctx: &ToolContext) -> bool {
    if !matches!(name, "file_write" | "file_edit" | "apply_patch") {
        return false;
    }
    let Some(path) = args.get("path").and_then(Value::as_str) else {
        return false;
    };
    let resolved = ctx.resolve_path(std::path::Path::new(path));
    crate::dirs::installed_paths().is_some_and(|paths| resolved.starts_with(paths.skills_dir()))
}

impl Default for ToolRegistry {
    fn default() -> Self {
        Self {
            tools: std::sync::RwLock::new(HashMap::new()),
            dynamic_tools: std::sync::RwLock::new(HashMap::new()),
            blocked_prefixes: std::sync::RwLock::new(HashSet::new()),
            cache: std::sync::Mutex::new(HashMap::new()),
            cache_ttl: None,
            cache_enabled: true,
            failure_counts: std::sync::RwLock::new(HashMap::new()),
            breaker_cooldown: Self::DEFAULT_BREAKER_COOLDOWN,
            privileged_tools: std::sync::RwLock::new(HashSet::new()),
            hooks: ToolHooks::new(),
            hooks_override: std::sync::Mutex::new(None),
            approval_queue: None,
            skills_write_approval: false,
            ask_queue: None,
            permissions: Arc::new(PermissionsRuntime::default()),
            guardian: None,
            content_filter: None,
            checkpoints: None,
            audit_log: None,
            web_search_providers: None,
            todo_state: None,
            spill_threshold: Some(Self::DEFAULT_SPILL_THRESHOLD),
            metadata: std::sync::RwLock::new(HashMap::new()),
            tiering: std::sync::Arc::new(super::tiering::ToolTiering::new()),
            mutation_epoch: std::sync::atomic::AtomicU64::new(0),
        }
    }
}

impl std::fmt::Debug for ToolRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolRegistry")
            .field(
                "tools",
                &self
                    .tools
                    .read()
                    .map(|m| m.keys().cloned().collect::<Vec<_>>())
                    .unwrap_or_default(),
            )
            .field("hooks", &self.hooks)
            .field("approval_queue", &self.approval_queue.is_some())
            .finish()
    }
}

/// The tools a desktop adapter reaches to observe or drive a screen.
///
/// Only these may inherit an approval. A grant is about *where the call came
/// from*, not a blanket permission for the turn: if it covered every tool, the
/// `computer` tool's approval would be a way for a model to reach `shell`.
///
/// Kept as one list rather than inline in the gate so the platform sweep can
/// assert it is complete — a new desktop tool added without a line here would
/// otherwise be refused on every step, which reads as "the engine is broken"
/// rather than "the list is stale".
pub(crate) const DESKTOP_INNER_TOOLS: &[&str] = &[
    "applescript",
    "macos_desktop_control",
    "macos_accessibility",
    "macos_screenshot",
    "windows_desktop_control",
    "windows_powershell",
    "windows_accessibility",
    "windows_screenshot",
    "windows_clipboard",
    "linux_x11_desktop_control",
    "linux_x11_accessibility",
    "linux_x11_screenshot",
    "linux_x11_clipboard",
    "linux_wayland_desktop_control",
    "linux_wayland_accessibility",
    "linux_wayland_screenshot",
    "linux_wayland_clipboard",
];

impl ToolRegistry {
    /// Number of consecutive failures before a tool is circuit-broken.
    pub const CIRCUIT_BREAKER_THRESHOLD: u32 = 3;

    /// Default cooldown before a tripped tool is offered again (half-open).
    ///
    /// Long enough that a persistent failure does not burn a call every
    /// second, short enough that a transient outage does not strand the tool
    /// for the rest of the process's life. The tool is retried once at the end
    /// of each window and re-armed on failure, so a genuinely dead tool costs
    /// one call per window rather than staying hidden forever.
    pub const DEFAULT_BREAKER_COOLDOWN: Duration = Duration::from_secs(60);

    /// Default byte budget above which a successful tool output is spilled
    /// to a workspace file and replaced with a head/tail preview.
    pub const DEFAULT_SPILL_THRESHOLD: usize = 32 * 1024;

    /// Create a new empty registry
    pub fn new() -> Self {
        Self {
            tools: std::sync::RwLock::new(HashMap::new()),
            dynamic_tools: std::sync::RwLock::new(HashMap::new()),
            blocked_prefixes: std::sync::RwLock::new(HashSet::new()),
            cache: std::sync::Mutex::new(HashMap::new()),
            cache_ttl: None,
            cache_enabled: false,
            failure_counts: std::sync::RwLock::new(HashMap::new()),
            breaker_cooldown: Self::DEFAULT_BREAKER_COOLDOWN,
            privileged_tools: std::sync::RwLock::new(HashSet::new()),
            hooks: ToolHooks::new(),
            hooks_override: std::sync::Mutex::new(None),
            approval_queue: None,
            skills_write_approval: false,
            ask_queue: None,
            permissions: Arc::new(PermissionsRuntime::default()),
            guardian: None,
            content_filter: None,
            checkpoints: None,
            audit_log: None,
            web_search_providers: None,
            todo_state: None,
            spill_threshold: Some(Self::DEFAULT_SPILL_THRESHOLD),
            metadata: std::sync::RwLock::new(HashMap::new()),
            tiering: std::sync::Arc::new(super::tiering::ToolTiering::new()),
            mutation_epoch: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// Override the circuit-breaker cooldown (mainly for tests, which would
    /// otherwise have to sleep a full minute to reach the half-open window).
    pub fn with_breaker_cooldown(mut self, cooldown: Duration) -> Self {
        self.breaker_cooldown = cooldown;
        self
    }

    /// Create a new registry with caching enabled
    pub fn with_cache(ttl: Duration) -> Self {
        Self {
            tools: std::sync::RwLock::new(HashMap::new()),
            dynamic_tools: std::sync::RwLock::new(HashMap::new()),
            blocked_prefixes: std::sync::RwLock::new(HashSet::new()),
            cache: std::sync::Mutex::new(HashMap::new()),
            cache_ttl: Some(ttl),
            cache_enabled: true,
            failure_counts: std::sync::RwLock::new(HashMap::new()),
            breaker_cooldown: Self::DEFAULT_BREAKER_COOLDOWN,
            privileged_tools: std::sync::RwLock::new(HashSet::new()),
            hooks: ToolHooks::new(),
            hooks_override: std::sync::Mutex::new(None),
            approval_queue: None,
            skills_write_approval: false,
            ask_queue: None,
            permissions: Arc::new(PermissionsRuntime::default()),
            guardian: None,
            content_filter: None,
            checkpoints: None,
            audit_log: None,
            web_search_providers: None,
            todo_state: None,
            spill_threshold: Some(Self::DEFAULT_SPILL_THRESHOLD),
            metadata: std::sync::RwLock::new(HashMap::new()),
            tiering: std::sync::Arc::new(super::tiering::ToolTiering::new()),
            mutation_epoch: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// Attach the shared web_search provider list so hot-reload can update it
    /// without rebuilding the registry.
    pub fn with_web_search_providers(mut self, providers: WebSearchProviders) -> Self {
        self.web_search_providers = Some(providers);
        self
    }

    /// Override the spill threshold (bytes). `None` disables spilling.
    pub fn with_spill_threshold(mut self, threshold: Option<usize>) -> Self {
        self.spill_threshold = threshold;
        self
    }

    /// Get a clone of the shared web_search provider list, if one was set.
    pub fn web_search_providers(&self) -> Option<WebSearchProviders> {
        self.web_search_providers.clone()
    }

    /// Attach the shared todo state so the agent engine can clear a
    /// conversation's active plan at the start of each new user turn. The
    /// registered `todo` tool must be built over the same handle
    /// ([`TodoTool::with_state`](super::todo_tool::TodoTool::with_state)).
    pub fn with_todo_state(mut self, state: Arc<super::todo_tool::TodoState>) -> Self {
        self.todo_state = Some(state);
        self
    }

    /// Get a clone of the shared todo state, if one was set.
    pub fn todo_state(&self) -> Option<Arc<super::todo_tool::TodoState>> {
        self.todo_state.clone()
    }

    // ── Circuit breaker ───────────────────────────────────────────────────────

    /// Record a failure for `name`. After `CIRCUIT_BREAKER_THRESHOLD`
    /// consecutive failures the tool is considered degraded and excluded from
    /// `get_available()`. `record_failure` also re-arms the half-open clock, so
    /// a tool that has just become available again and fails once more is
    /// hidden for another full cooldown.
    pub fn record_failure(&self, name: &str) {
        // A cassette miss during eval replay is not a health signal — see
        // `tools::replay::is_replaying`. Letting it trip the breaker would drop
        // the tool from the advertised list and desync every later request.
        if super::replay::is_replaying() {
            return;
        }
        if let Ok(mut counts) = self.failure_counts.write() {
            let entry = counts.entry(name.to_string()).or_default();
            entry.failures += 1;
            if entry.failures >= Self::CIRCUIT_BREAKER_THRESHOLD {
                entry.tripped_at = Some(std::time::Instant::now());
                tracing::warn!(
                    tool = name,
                    failures = entry.failures,
                    cooldown_secs = self.breaker_cooldown.as_secs(),
                    "Tool circuit-breaker tripped — marking as degraded"
                );
            }
        }
        self.bump_epoch();
    }

    /// Reset the failure count for `name` (e.g. after a successful execution).
    pub fn reset_failure(&self, name: &str) {
        if let Ok(mut counts) = self.failure_counts.write() {
            counts.remove(name);
        }
        self.bump_epoch();
    }

    /// Returns `true` if the tool has been circuit-broken due to repeated
    /// failures and is still inside its cooldown window.
    ///
    /// Once the cooldown elapses the tool is no longer degraded: it is
    /// advertised again (half-open) so a success can close the breaker. This
    /// is what makes the breaker self-healing — a *hidden* tool could never
    /// succeed, and the only thing that clears the breaker is a success.
    pub fn is_degraded(&self, name: &str) -> bool {
        let cooldown = self.breaker_cooldown;
        self.failure_counts
            .read()
            .map(|counts| {
                counts
                    .get(name)
                    .map(|state| {
                        state.failures >= Self::CIRCUIT_BREAKER_THRESHOLD
                            && state.tripped_at.is_some_and(|at| at.elapsed() < cooldown)
                    })
                    .unwrap_or(false)
            })
            .unwrap_or(false)
    }

    /// List all currently-degraded tool names (still inside their cooldown).
    pub fn degraded_tools(&self) -> Vec<String> {
        let cooldown = self.breaker_cooldown;
        self.failure_counts
            .read()
            .map(|counts| {
                counts
                    .iter()
                    .filter(|(_, state)| {
                        state.failures >= Self::CIRCUIT_BREAKER_THRESHOLD
                            && state.tripped_at.is_some_and(|at| at.elapsed() < cooldown)
                    })
                    .map(|(k, _)| k.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    // ── Privilege / trust-level filtering ────────────────────────────────────

    /// Mark `name` as a privileged tool (shell execution, file writes, etc.).
    /// Privileged tools are hidden when `context.skill_trust == Community`.
    pub fn mark_privileged(&mut self, name: &str) {
        if let Ok(mut set) = self.privileged_tools.write() {
            set.insert(name.to_string());
        }
    }

    /// Returns `true` if `name` is a privileged tool.
    pub fn is_privileged(&self, name: &str) -> bool {
        self.privileged_tools
            .read()
            .map(|set| set.contains(name))
            .unwrap_or(false)
    }

    /// Returns `true` if `name` matches any blocked prefix.
    fn is_blocked(&self, name: &str) -> bool {
        self.blocked_prefixes
            .read()
            .map(|set| set.iter().any(|p| name.starts_with(p.as_str())))
            .unwrap_or(false)
    }

    /// Returns `true` if the tool should be excluded from availability checks,
    /// considering blocked prefixes, circuit-breaker state, trust level, and
    /// plugin allowlists.
    fn is_excluded(&self, name: &str, context: &ToolContext) -> bool {
        if self.is_blocked(name) {
            return true;
        }
        if self.is_degraded(name) {
            return true;
        }
        // Per-agent allowlist: a tool this agent was not given is not
        // advertised, whatever the gateway-wide capability profile says.
        // `run_gate` refuses it as well, for a model that names it anyway.
        if !context.permits_tool(name) {
            return true;
        }
        if context.model.skill_trust < SkillTrust::Trusted && self.is_privileged(name) {
            return true;
        }

        // A tool waiting in a closed capability group is not advertised. It is
        // still callable by name — see `ToolTiering` for why this hides a
        // schema and nothing else.
        if self.tiering.is_dormant(name) {
            return true;
        }

        // Plan mode hides non-read-only tools from the advertised toolset;
        // the per-call gate below is the backstop for anything that was
        // advertised before the mode flipped mid-turn. An agent's own mode is
        // composed in, so an agent narrowed to `plan` is not offered writers
        // even while the gateway runs `default`.
        if self.mode_for(context) == PermissionMode::Plan && !self.tool_capabilities(name).read_only
        {
            return true;
        }

        // Determine registration provenance for source gating.
        let is_dynamic = self.is_dynamic_tool(name);

        // Plugin allowlist at the context level (runtime restriction).
        if is_dynamic && Self::is_plugin_like_name(name) {
            if let Some(allowlist) = context.plugin_allowlist() {
                let allowed = allowlist
                    .iter()
                    .any(|prefix| name == prefix || name.starts_with(prefix));
                if !allowed {
                    return true;
                }
            }
        }

        false
    }

    /// What a caller should know about a call whose outcome is unknown.
    ///
    /// A timeout is the one moment the gateway knows a tool *may* have taken
    /// effect and cannot say whether it did — and the shape of that doubt
    /// differs per tool: a read can be repeated, a send cannot. Quoting the
    /// tool's own [`ToolCapabilities`] is what the declaration is for.
    fn uncertainty_note(&self, tool_name: &str) -> String {
        let caps = self.get_capabilities(tool_name);
        if caps.idempotent {
            " The tool is idempotent: retrying it is safe.".to_string()
        } else {
            match caps.compensation {
                Some(compensation) => format!(
                    " It is not idempotent — the call may have taken effect. To undo it: \
                     {compensation}."
                ),
                None => " It is not idempotent and has no compensating action: retrying may \
                         duplicate the effect."
                    .to_string(),
            }
        }
    }

    /// Helper to look up tool capabilities from either registry.
    fn tool_capabilities(&self, name: &str) -> crate::tools::sdk::ToolCapabilities {
        self.tools
            .read()
            .ok()
            .and_then(|map| map.get(name).map(|t| t.capabilities()))
            .or_else(|| {
                self.dynamic_tools
                    .read()
                    .ok()
                    .and_then(|map| map.get(name).map(|t| t.capabilities()))
            })
            .unwrap_or_default()
    }

    /// Get the advertised capabilities for a tool by name.
    pub fn get_capabilities(&self, name: &str) -> crate::tools::sdk::ToolCapabilities {
        self.tool_capabilities(name)
    }

    // ── Versioned description metadata (§十一) ──────────────────────────────

    /// The capability groups this registry hides tools behind, shared with any
    /// context that needs to report or open them.
    ///
    /// Empty until [`declare_tiers`](Self::declare_tiers) is called, which
    /// means nothing is hidden — the behaviour a test or a registry with no
    /// platform sets gets for free. Cloned `Arc` because the handles outlive
    /// any one turn and `list_capabilities` runs off a `ToolContext`.
    pub fn tiering(&self) -> Arc<super::tiering::ToolTiering> {
        self.tiering.clone()
    }

    /// Read the capability groups out of the platform sets that are exported.
    ///
    /// A set's core tools are always offered; everything else it names in a
    /// group waits to be opened. A set that declares no groups is left alone —
    /// declaring nothing and declaring "everything is hidden" are the same
    /// silence otherwise, and only one of them is safe. A tool named in neither
    /// a group nor the core list also stays visible: something nobody has
    /// classified must not become invisible because of it. A set's completeness
    /// is a test's business, not the registry's, and asking every set to build
    /// its tools here would cost a device probe on every startup.
    pub fn declare_tiers(&self, sets: &[&dyn crate::computer::platform::PlatformToolSet]) {
        let mut groups = Vec::new();
        for set in sets {
            let specs = set.tool_groups();
            let core: std::collections::HashSet<&str> = set.core_tools().iter().copied().collect();
            for spec in specs {
                // A tool a set calls core is not hidden by a group that also
                // names it: the core list is the set's own statement about
                // what must be available.
                let tools: Vec<String> = spec
                    .tools
                    .iter()
                    .filter(|name| !core.contains(*name))
                    .map(|name| name.to_string())
                    .collect();
                if tools.is_empty() {
                    continue;
                }
                groups.push(super::tiering::ToolGroup {
                    set_id: set.id().to_string(),
                    id: spec.id.to_string(),
                    about: spec.about.to_string(),
                    tools,
                    open: false,
                });
            }
        }
        self.tiering.declare(groups);
    }

    /// Set (or replace) the runtime description override for `name`.
    ///
    /// The registry is shared with all running agents, so an override is picked
    /// up on the next turn without restart. When present, this description
    /// replaces the tool's static `Tool::description()` in `get_definitions()`
    /// and `get_available()`.
    pub fn set_metadata(&self, name: &str, meta: crate::tools::metadata::ToolDescriptionMeta) {
        if let Ok(mut map) = self.metadata.write() {
            map.insert(name.to_string(), meta);
        } else {
            warn!("Metadata RwLock poisoned in set_metadata for '{}'", name);
        }
    }

    /// Current runtime description override for `name`, if any.
    pub fn metadata_for(&self, name: &str) -> Option<crate::tools::metadata::ToolDescriptionMeta> {
        self.metadata
            .read()
            .ok()
            .and_then(|map| map.get(name).cloned())
    }

    /// The effective LLM-facing description for a tool: the runtime override
    /// when set, otherwise the tool's static description.
    fn effective_description(&self, name: &str, tool: &SharedTool) -> String {
        self.metadata_for(name)
            .map(|m| m.description)
            .unwrap_or_else(|| tool.description().to_string())
    }

    /// Resolve the effective description for a tool by name, checking the
    /// metadata override, then the static registry, then the dynamic registry.
    ///
    /// Unlike [`ToolRegistry::get`], this covers dynamically-registered tools,
    /// so the structural proposer can read the current description of any
    /// registered tool regardless of where it lives.
    pub fn description_for(&self, name: &str) -> Option<String> {
        if let Some(m) = self.metadata_for(name) {
            return Some(m.description);
        }
        if let Some(tool) = self.get(name) {
            return Some(tool.description().to_string());
        }
        self.dynamic_tools
            .read()
            .ok()
            .and_then(|map| map.get(name).map(|t| t.description().to_string()))
    }

    /// Build a `FunctionDefinition` for a tool, applying any description
    /// override from the metadata store.
    fn definition_for(&self, name: &str, tool: &SharedTool) -> FunctionDefinition {
        let mut def = tool.to_function_definition();
        def.description = self.effective_description(name, tool);
        def
    }

    /// Returns `true` if `name` is registered only in the dynamic registry.
    fn is_dynamic_tool(&self, name: &str) -> bool {
        self.tools
            .read()
            .ok()
            .is_none_or(|map| !map.contains_key(name))
            && self
                .dynamic_tools
                .read()
                .map(|map| map.contains_key(name))
                .unwrap_or(false)
    }

    /// Heuristic: plugin tools often use `__` separators (MCP or plugin
    /// runtime).
    fn is_plugin_like_name(name: &str) -> bool {
        name.contains("__")
    }

    /// Enable caching with the specified TTL
    pub fn enable_cache(&mut self, ttl: Duration) {
        self.cache_enabled = true;
        self.cache_ttl = Some(ttl);
    }

    /// Disable caching
    pub fn disable_cache(&mut self) {
        self.cache_enabled = false;
        // Clear existing cache
        if let Ok(mut cache) = self.cache.lock() {
            cache.clear();
        }
    }

    /// Clear the tool result cache
    pub fn clear_cache(&self) {
        if let Ok(mut cache) = self.cache.lock() {
            cache.clear();
        }
    }

    // ── Unified tool iteration ───────────────────────────────────────────────

    /// Iterate over both static and dynamic registries, yielding
    /// `(name, Arc<dyn Tool>)` for every tool that satisfies `filter`.
    ///
    /// This is the single point of iteration for `list()`, `get_definitions()`,
    /// `get_available()`, and `all_tools_arc()` — they all delegate here rather
    /// than duplicating the two-registry walk.
    fn iter_tools<F>(&self, filter: F) -> Vec<(String, Arc<dyn Tool>)>
    where
        F: Fn(&str) -> bool,
    {
        let mut result = Vec::new();
        if let Ok(map) = self.tools.read() {
            for (name, tool) in map.iter() {
                if filter(name) {
                    result.push((name.clone(), tool.clone()));
                }
            }
        }
        if let Ok(dynamic) = self.dynamic_tools.read() {
            for (name, tool) in dynamic.iter() {
                if filter(name) {
                    result.push((name.clone(), tool.clone()));
                }
            }
        }
        // Deterministic order. Both registries are `HashMap`s, so without this
        // the advertised tool list — and the system prompt that lists tool
        // names — shuffles between processes. That breaks two things worth
        // more than the sort: provider prefix-cache reuse (a byte-stable
        // prompt is the whole point) and the eval record/replay fingerprint
        // (a replayed request must hash the same as the recorded one). Sorted
        // by name is the one order every caller can reproduce.
        result.sort_by(|a, b| a.0.cmp(&b.0));
        result
    }

    /// Generate a cache key from tool name and arguments
    fn cache_key(name: &str, args: &Value) -> String {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};

        let mut hasher = DefaultHasher::new();
        name.hash(&mut hasher);
        // Hash the JSON string representation of args
        args.to_string().hash(&mut hasher);
        format!("{}:{}", name, hasher.finish())
    }

    /// Get cached result if available and not expired
    fn get_cached(&self, key: &str) -> Option<ToolExecutionResult> {
        if !self.cache_enabled {
            return None;
        }

        let cache = match self.cache.lock() {
            Ok(guard) => guard,
            Err(e) => {
                warn!("Cache mutex poisoned in get_cached: {}", e);
                return None;
            }
        };
        let entry = cache.get(key)?;

        // Check if cache entry is expired
        if let Some(ttl) = self.cache_ttl {
            if entry.timestamp.elapsed() > ttl {
                return None;
            }
        }

        Some(entry.result.clone())
    }

    /// Store result in cache
    fn store_cached(&self, key: String, result: ToolExecutionResult) {
        if !self.cache_enabled {
            return;
        }

        if let Ok(mut cache) = self.cache.lock() {
            cache.insert(
                key,
                CacheEntry {
                    result,
                    timestamp: std::time::Instant::now(),
                },
            );
        }
    }

    // ── Hooks and approval queue ──────────────────────────────────────────────

    /// Set the hooks for this registry.
    ///
    /// Hooks allow policy decisions, before/after execution callbacks,
    /// and human-in-the-loop approval for high-risk tools.
    pub fn with_hooks(mut self, hooks: ToolHooks) -> Self {
        self.hooks = hooks;
        self
    }

    /// Set the hooks for this registry through `&self` (interior mutability).
    ///
    /// This allows setting hooks through an `Arc<ToolRegistry>` without
    /// requiring `&mut self`. Used by tests that need to inject policy
    /// hooks at runtime (e.g. auto-approval for device tool calls).
    pub fn set_hooks(&self, hooks: ToolHooks) {
        if let Ok(mut guard) = self.hooks_override.lock() {
            *guard = Some(hooks);
        }
    }

    /// Return the active hooks — the override hooks if set, otherwise the
    /// builder-configured hooks.  Override hooks take precedence so that
    /// `set_hooks()` (called through `Arc<ToolRegistry>`) can inject hooks
    /// at runtime without requiring `&mut self`.
    fn active_hooks(&self) -> ToolHooks {
        self.hooks_override
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
            .unwrap_or_else(|| self.hooks.clone())
    }

    /// Install the shared permission runtime (modes + rules). The gateway
    /// seeds it from `[permissions]` config and keeps it updated on
    /// `config.set` / hot reload.
    pub fn with_permissions(mut self, permissions: Arc<PermissionsRuntime>) -> Self {
        self.permissions = permissions;
        self
    }

    /// Install a second-model reviewer for calls that reach human approval.
    ///
    /// It can only make the outcome stricter: a rejection denies the call, and
    /// anything else leaves the approval exactly as it was. See
    /// [`super::guardian`].
    pub fn with_guardian(mut self, guardian: Arc<super::guardian::Guardian>) -> Self {
        self.guardian = Some(guardian);
        self
    }

    /// The shared permission runtime, for gateway-side updates and reads.
    pub fn permissions(&self) -> &Arc<PermissionsRuntime> {
        &self.permissions
    }

    /// Set the approval queue for human-in-the-loop execution.
    ///
    /// When set, tool calls that return `ToolPolicyDecision::NeedsApproval`
    /// will suspend execution and wait for human approval via the queue.
    pub fn with_approval_queue(mut self, queue: Arc<ApprovalQueue>) -> Self {
        self.approval_queue = Some(queue);
        self
    }

    /// Get a reference to the approval queue if set.
    pub fn approval_queue(&self) -> Option<&Arc<ApprovalQueue>> {
        self.approval_queue.as_ref()
    }

    /// Require approval before the agent writes into the skills directory.
    ///
    /// A skill lands in the system-prompt catalog of every future session, so
    /// an operator can ask to see each one before it takes effect. Off by
    /// default — the write category runs without prompts — and it reuses the
    /// approval queue rather than staging the write anywhere new.
    pub fn with_skills_write_approval(mut self, on: bool) -> Self {
        self.skills_write_approval = on;
        self
    }

    /// Set the ask queue for the `ask_user` clarification tool.
    pub fn with_ask_queue(mut self, queue: Arc<AskQueue>) -> Self {
        self.ask_queue = Some(queue);
        self
    }

    /// Get a reference to the ask queue if set.
    pub fn ask_queue(&self) -> Option<&Arc<AskQueue>> {
        self.ask_queue.as_ref()
    }

    /// Set the content filter for scanning tool outputs.
    pub fn with_content_filter(
        mut self,
        filter: Arc<crate::security::content_filter::ContentFilter>,
    ) -> Self {
        self.content_filter = Some(filter);
        self
    }

    /// Attach session checkpoints, so a file a write is about to replace is kept
    /// while a checkpoint is open (`/snapshot`).
    pub fn with_checkpoints(
        mut self,
        store: Arc<crate::agent::checkpoints::CheckpointStore>,
    ) -> Self {
        self.checkpoints = Some(store);
        self
    }

    /// Set the audit logger for recording security events.
    pub fn with_audit_log(
        mut self,
        audit_log: Arc<dyn crate::security::runtime_audit::AuditLogger>,
    ) -> Self {
        self.audit_log = Some(audit_log);
        self
    }

    /// Get a clone of the configured audit logger, if any.
    pub fn audit_log(&self) -> Option<Arc<dyn crate::security::runtime_audit::AuditLogger>> {
        self.audit_log.clone()
    }

    /// Get a clone of the configured content filter, if any.
    pub fn content_filter(&self) -> Option<Arc<crate::security::content_filter::ContentFilter>> {
        self.content_filter.clone()
    }

    /// Return a snapshot of all dynamically-registered tools.
    pub fn dynamic_tools(&self) -> Vec<(String, std::sync::Arc<dyn Tool>)> {
        match self.dynamic_tools.read() {
            Ok(map) => map.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
            Err(e) => {
                warn!("dynamic_tools lock poisoned: {}", e);
                Vec::new()
            }
        }
    }

    /// Register a tool from a boxed implementation.
    ///
    /// A name that is already registered is replaced — startup registration
    /// order is in-tree and deliberate — but the replacement is logged: two
    /// built-ins under one name is a bug, and the previous silence meant the
    /// loser disappeared without a trace.
    pub fn register(&mut self, tool: BoxedTool) {
        let name = tool.name().to_string();
        let tool: SharedTool = tool.into();
        match self.tools.write() {
            Ok(mut map) => {
                if map.contains_key(&name) {
                    warn!(
                        "Tool '{name}' registered more than once at startup; the last \
                         registration replaces the earlier one"
                    );
                }
                map.insert(name, tool);
            }
            Err(e) => warn!("Tools RwLock poisoned in register: {}", e),
        }
        self.bump_epoch();
    }

    /// Remove a single tool by exact name.
    pub fn remove(&mut self, name: &str) -> Option<SharedTool> {
        let removed = match self.tools.write() {
            Ok(mut map) => map.remove(name),
            Err(e) => {
                warn!("Tools RwLock poisoned in remove: {}", e);
                None
            }
        };
        self.bump_epoch();
        removed
    }

    /// Replace a statically-registered tool by exact name.
    /// Returns the previous tool if one existed.
    pub fn replace(&mut self, name: &str, tool: BoxedTool) -> Option<SharedTool> {
        let new_name = tool.name().to_string();
        if name != new_name {
            warn!("Tool replacement name mismatch: replacing '{}' with '{}'", name, new_name);
        }
        let tool: SharedTool = tool.into();
        let previous = match self.tools.write() {
            Ok(mut map) => map.insert(new_name, tool),
            Err(e) => {
                warn!("Tools RwLock poisoned in replace: {}", e);
                None
            }
        };
        self.bump_epoch();
        previous
    }

    /// Remove all tools whose names start with `prefix`.
    ///
    /// Uses interior mutability so it works through `Arc<ToolRegistry>` —
    /// tools are hidden from all lookup methods immediately. The underlying
    /// map entries are lazily cleaned up (they remain allocated but invisible).
    ///
    /// Used by the MCP subsystem to clean up `mcp__{server}__*` tools when a
    /// server disconnects.
    pub fn deregister_prefix(&self, prefix: &str) {
        if let Ok(mut set) = self.blocked_prefixes.write() {
            set.insert(prefix.to_string());
        }
        // Also remove matching static and dynamic tools immediately so
        // stale entries don't accumulate in memory.
        if let Ok(mut map) = self.tools.write() {
            map.retain(|k, _| !k.starts_with(prefix));
        }
        if let Ok(mut map) = self.dynamic_tools.write() {
            map.retain(|k, _| !k.starts_with(prefix));
        }
        self.bump_epoch();
    }

    /// Dynamically register a tool without requiring `&mut self`.
    ///
    /// This allows tools to be added through an `Arc<ToolRegistry>` — used by
    /// the MCP subsystem to register auto-discovered tools at runtime.
    ///
    /// A name a **static** tool already owns is **rejected**, keeping the
    /// built-in. Execution prefers static tools, so the incoming tool would
    /// have been dead on arrival while still appearing in the advertisement
    /// list — and an external server must not shadow a built-in by naming
    /// collision. Rename the tool on its source (MCP server, plugin) instead.
    ///
    /// A dynamic-vs-dynamic collision **replaces** the earlier instance, as
    /// it always has, with a warning: re-registering a fresh instance is how
    /// a tool is re-wired at runtime (a test swapping in a mock adapter, a
    /// reconnect pointing the name at a new client), and the old instance was
    /// unreachable for execution the moment it was displaced anyway.
    pub fn register_dynamic(&self, tool: std::sync::Arc<dyn Tool>) {
        let name = tool.name().to_string();
        let static_collision = self
            .tools
            .read()
            .map(|map| map.contains_key(&name))
            .unwrap_or(false);
        if static_collision {
            warn!(
                "Refusing dynamic registration of '{name}': a built-in tool already owns that \
                 name. Rename the tool on its source (MCP server, plugin) instead."
            );
            return;
        }
        if let Ok(mut map) = self.dynamic_tools.write() {
            if map.contains_key(&name) {
                warn!(
                    "Tool '{name}' dynamically registered more than once; the last registration \
                     replaces the earlier instance"
                );
            }
            map.insert(name, tool);
        } else {
            warn!("Tools RwLock poisoned in register_dynamic");
        }
        self.bump_epoch();
    }

    /// Remove a single dynamically-registered tool by exact name.
    pub fn deregister_dynamic(&self, name: &str) {
        if let Ok(mut map) = self.dynamic_tools.write() {
            map.remove(name);
        }
        self.bump_epoch();
    }

    /// The monotonic manifest-mutation counter (see [`Self::mutation_epoch`]).
    ///
    /// Bumped on every change that can affect which tools are advertised. A
    /// caller that caches a decision derived from the advertised manifest keys
    /// its cache on this: equal epochs mean the manifest is unchanged.
    pub fn epoch(&self) -> u64 {
        self.mutation_epoch
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// Bump [`Self::epoch`] after a registration/removal change.
    fn bump_epoch(&self) {
        self.mutation_epoch
            .fetch_add(1, std::sync::atomic::Ordering::Release);
    }

    /// Get a tool by name (returns `None` for blocked or degraded tools).
    ///
    /// Only covers statically-registered tools. For dynamic tools use
    /// `execute()` or `execute_call()` which check both registries.
    pub fn get(&self, name: &str) -> Option<SharedTool> {
        if self.is_blocked(name) || self.is_degraded(name) {
            return None;
        }
        self.tools
            .read()
            .ok()
            .and_then(|map| map.get(name).cloned())
    }

    /// List available tool names (excludes blocked and degraded tools).
    /// Includes both statically- and dynamically-registered tools.
    /// List available tool names (excludes blocked and degraded tools).
    /// Includes both statically- and dynamically-registered tools.
    pub fn list(&self) -> Vec<String> {
        self.iter_tools(|name| !self.is_blocked(name) && !self.is_degraded(name))
            .into_iter()
            .map(|(name, _)| name)
            .collect()
    }

    /// Get all dynamically-registered tools as `Arc<dyn Tool>` references.
    ///
    /// Excludes blocked and degraded tools. Static tools registered via
    /// `register(Box<dyn Tool>)` are NOT returned — callers that need
    /// `Arc<dyn Tool>` for static tools should collect `Arc` references
    /// at registration time via `register_arc()`.
    pub fn all_tools_arc(&self) -> Vec<std::sync::Arc<dyn Tool>> {
        let mut result: Vec<std::sync::Arc<dyn Tool>> = Vec::new();

        if let Ok(dynamic) = self.dynamic_tools.read() {
            for (name, tool) in dynamic.iter() {
                if !self.is_blocked(name) && !self.is_degraded(name) {
                    result.push(tool.clone());
                }
            }
        }

        result
    }

    /// Whether the blocked-prefix policy refuses this tool name.
    ///
    /// [`has`](Self::has) and [`list`](Self::list) fold this together with
    /// degradation and registration, which is what availability wants. A caller
    /// that executes a tool the registry does not dispatch — and so cannot run
    /// it through [`execute_call`](Self::execute_call) — still needs to be able
    /// to ask this question on its own.
    pub fn is_name_blocked(&self, name: &str) -> bool {
        self.is_blocked(name)
    }

    /// Check if a tool exists, is not blocked, and is not degraded.
    /// Checks both static and dynamic registries.
    pub fn has(&self, name: &str) -> bool {
        if self.is_blocked(name) || self.is_degraded(name) {
            return false;
        }
        if self
            .tools
            .read()
            .ok()
            .is_some_and(|map| map.contains_key(name))
        {
            return true;
        }
        self.dynamic_tools
            .read()
            .map(|map| map.contains_key(name))
            .unwrap_or(false)
    }

    /// Get all tools as function definitions (excludes blocked and degraded
    /// tools). Includes both statically- and dynamically-registered tools.
    /// Runtime description overrides (§十一) replace static descriptions.
    ///
    /// Tools waiting in a closed capability group are excluded here too: this
    /// is what the goal runner advertises with, and a tier that held only for
    /// [`get_available`](Self::get_available) would be no tier at all.
    pub fn get_definitions(&self) -> Vec<FunctionDefinition> {
        self.iter_tools(|name| {
            !self.is_blocked(name) && !self.is_degraded(name) && !self.tiering.is_dormant(name)
        })
        .into_iter()
        .map(|(name, tool)| self.definition_for(&name, &tool))
        .collect()
    }

    /// Get all available tools for a given context.
    ///
    /// Excludes:
    /// - Blocked-prefix tools (MCP server disconnected)
    /// - Degraded tools (circuit-breaker tripped)
    /// - Privileged tools when `context.skill_trust == Community`
    ///
    /// Includes both statically- and dynamically-registered tools.
    pub fn get_available(&self, context: &ToolContext) -> Vec<FunctionDefinition> {
        self.iter_tools(|name| !self.is_excluded(name, context))
            .into_iter()
            .filter(|(_, tool)| tool.is_available(context))
            .map(|(name, tool)| self.definition_for(&name, &tool))
            .collect()
    }

    /// Serialised size, in bytes, of the tool manifest a request would carry.
    ///
    /// This is the number the `docs/modules/tools.md` tripwire measures: once
    /// it crosses 32 KiB (or 10% of the target window, whichever is smaller),
    /// the request should degrade to an indexed surface. It is computed from
    /// the *advertised* definitions only, so a tool hidden by a closed
    /// capability group does not count — hiding it is exactly what keeps this
    /// number down.
    pub fn manifest_size_bytes(&self, context: &ToolContext) -> usize {
        self.get_available(context)
            .iter()
            .map(|def| serde_json::to_string(def).map(|s| s.len()).unwrap_or(0))
            .sum()
    }

    /// One line describing every tool this context would be offered, for the
    /// `tool_search` catalogue.
    ///
    /// Deliberately name + description only, never the schema: the whole point
    /// of the indexed surface is that the manifest left the context. The same
    /// visibility filter as [`Self::get_available`] applies, so a tool that is
    /// not advertised is not listed either — except that a tool *hidden behind
    /// a closed capability group* is still listed by name with a hint to open
    /// it, because `list_capabilities` is how it becomes visible.
    pub fn catalogue(
        &self,
        context: &ToolContext,
    ) -> Vec<crate::tools::tool_search::ToolCatalogueEntry> {
        self.iter_tools(|name| !self.is_excluded(name, context))
            .into_iter()
            .filter(|(_, tool)| tool.is_available(context))
            .map(|(name, tool)| {
                let description = self.effective_description(&name, &tool);
                crate::tools::tool_search::ToolCatalogueEntry { name, description }
            })
            .collect()
    }

    /// Rank the catalogue against a query and return the best `limit` matches.
    ///
    /// A simple, deterministic scorer: a tool whose name contains a query
    /// token scores highest, then one whose description contains it; ties keep
    /// registration order. No embeddings — the index is there to fit a
    /// manifest, not to be a fuzzy semantic search, and a wrong "did you mean"
    /// is worse than a plain substring match a model can reason about.
    pub fn search_catalogue(
        &self,
        context: &ToolContext,
        query: &str,
        limit: usize,
    ) -> Vec<crate::tools::tool_search::ToolCatalogueEntry> {
        let tokens: Vec<String> = query
            .split_whitespace()
            .map(|t| t.to_lowercase())
            .filter(|t| !t.is_empty())
            .collect();
        if tokens.is_empty() {
            return Vec::new();
        }
        let mut scored: Vec<(u32, crate::tools::tool_search::ToolCatalogueEntry)> = self
            .catalogue(context)
            .into_iter()
            .filter_map(|entry| {
                let name = entry.name.to_lowercase();
                let desc = entry.description.to_lowercase();
                let mut score = 0;
                for token in &tokens {
                    if name.contains(token.as_str()) {
                        score += 3;
                    } else if desc.contains(token.as_str()) {
                        score += 1;
                    }
                }
                (score > 0).then_some((score, entry))
            })
            .collect();
        // Stable: higher score first, then registration order (the sort is
        // stable and the catalogue preserves order). `Reverse` because a
        // higher score sorts first.
        scored.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
        scored
            .into_iter()
            .take(limit)
            .map(|(_, entry)| entry)
            .collect()
    }

    /// The full definition for one tool, when it is available to `context`.
    ///
    /// `tool_describe` returns this so the model can inspect the schema of a
    /// tool `tool_search` named before calling it. Visibility is re-checked
    /// here, so a describe cannot leak a schema the advertisement withheld.
    pub fn describe_for(&self, context: &ToolContext, name: &str) -> Option<FunctionDefinition> {
        if self.is_excluded(name, context) {
            return None;
        }
        self.iter_tools(|candidate| candidate == name)
            .into_iter()
            .next()
            .filter(|(_, tool)| tool.is_available(context))
            .map(|(name, tool)| self.definition_for(&name, &tool))
    }

    /// Keep what this call is about to replace, while a checkpoint is open.
    ///
    /// Every execution path calls this. A checkpoint that covered only one of
    /// them would roll back some of a session's writes and leave the rest,
    /// which is worse than having no checkpoint at all: the files would be in a
    /// state that never existed.
    async fn checkpoint_before_write(&self, name: &str, args: &Value, context: &ToolContext) {
        let Some(store) = &self.checkpoints else {
            return;
        };
        let Some(path) = writes_a_named_file(name, args) else {
            return;
        };
        let resolved = context.resolve_path(&path);
        if let Err(e) = store.capture(&context.conversation_id, &resolved).await {
            // The tool runs either way; the alternative to reporting this is a
            // checkpoint that quietly misses a file.
            warn!("Failed to checkpoint {} before {}: {}", resolved.display(), name, e);
        }
    }

    /// Execute a tool by name with optional caching, hooks, and approval flow.
    /// Checks both static and dynamic registries.
    ///
    /// # Policy and Approval Flow
    ///
    /// Run policy hooks and the built-in `requires_approval` fallback.
    ///
    /// When the tool advertises `requires_approval` and no hook claimed the
    /// call with an authoritative allow, this synthesises a `NeedsApproval`
    /// decision so high-risk tools (device access, etc.) are never executed
    /// silently. With no human present to answer (background contexts), the
    /// fallback fails closed instead: `Deny`, with the `[permissions].allow`
    /// rule pointed out as the pre-approval path.
    async fn evaluate_policy(
        &self,
        name: &str,
        args: &Value,
        ctx: &ToolContext,
    ) -> ToolPolicyDecision {
        self.run_gate(name, args, ctx).await
    }

    /// Validate a call's arguments against the tool's declared schema, before
    /// any policy or execution work.
    ///
    /// Every execution path funnels through here first: the registry advertises
    /// each tool's `parameters_schema` to the model but used to accept
    /// whatever came back, so a hallucinated argument or wrong-typed value
    /// surfaced as the tool body's own error and cost a tool iteration to
    /// discover. The structured error names the property, so the model can
    /// self-correct in the retry.
    ///
    /// Schemas the subset validator cannot enforce (external MCP schemas with
    /// exotic keywords) are skipped — logged once per tool, never a rejection.
    /// An unknown tool name also passes: the gate below produces the proper
    /// "unknown tool" error.
    fn validate_entry_args(&self, name: &str, args: &Value) -> crate::Result<()> {
        let schema = self
            .tools
            .read()
            .ok()
            .and_then(|map| map.get(name).map(|t| t.parameters_schema()))
            .or_else(|| {
                self.dynamic_tools
                    .read()
                    .ok()
                    .and_then(|map| map.get(name).map(|t| t.parameters_schema()))
            });
        let Some(schema) = schema else {
            return Ok(());
        };
        if !super::schema_check::ensure_supported_or_warn(name, &schema) {
            return Ok(());
        }
        super::schema_check::validate_args(&schema, args, name)
            .map_err(crate::error::SyscityError::Validation)
    }

    /// Whether this call is an inner desktop call covered by an approval the
    /// caller already gave.
    ///
    /// Narrow on purpose. The grant must name a desktop tool, and the
    /// conversation must be the one the approval was given in — a grant lifted
    /// from one conversation's turn must not authorise another's. Everything
    /// else is `false`, so a model calling `applescript` directly still gets
    /// the ordinary question.
    fn inherited_desktop_grant(
        &self,
        name: &str,
        ctx: &ToolContext,
    ) -> Option<crate::tools::DesktopGrant> {
        // Two ways a grant reaches an inner call: on the context, when the
        // caller built one for it, or in the task-local scope, when the call
        // came through a shared adapter that has no context to thread. The
        // adapter path is the common one — its inner calls construct a bare
        // default context — so the task-local is what actually carries it.
        let grant = ctx
            .desktop_grant
            .clone()
            .or_else(crate::tools::types::current_desktop_grant);
        let grant = grant?;
        // The check has teeth only when the context says which conversation it
        // is. The adapter's inner calls build a bare default context that names
        // none — there the scope is the whole authority, and it is trustworthy
        // because only this process put it there. A context that *does* name a
        // conversation must match: a grant from one turn must not authorise a
        // call made in another.
        if !ctx.conversation_id.is_empty() && !grant.covers(&ctx.conversation_id) {
            return None;
        }
        DESKTOP_INNER_TOOLS.contains(&name).then_some(grant)
    }

    /// The approval a tool advertising `requires_approval` needs.
    ///
    /// One constructor for both policy paths, so what a caller sees cannot
    /// depend on which of them asked.
    fn approval_fallback(&self, name: &str, args: &Value) -> ToolPolicyDecision {
        let risk_level = self.tool_capabilities(name).risk_level;
        self.needs_approval(name, args, risk_level, format!("Tool '{}' requires approval", name))
    }

    /// A `[permissions].ask` rule matched: route to approval with the rule's
    /// reason and the tool's real risk level.
    fn force_ask(&self, name: &str, args: &Value, reason: String) -> ToolPolicyDecision {
        let risk_level = self.tool_capabilities(name).risk_level;
        self.needs_approval(name, args, risk_level, reason)
    }

    /// The one `NeedsApproval` constructor, so every ask path looks the same
    /// to the approval queue and the audit log.
    fn needs_approval(
        &self,
        name: &str,
        args: &Value,
        risk_level: crate::tools::approval::RiskLevel,
        message: String,
    ) -> ToolPolicyDecision {
        ToolPolicyDecision::NeedsApproval {
            approval_id: format!(
                "fallback-{}-{}",
                name,
                uuid::Uuid::new_v4()
                    .to_string()
                    .split('-')
                    .next()
                    .unwrap_or("0000")
            ),
            tool_name: name.to_string(),
            args: args.clone(),
            risk_level,
            requested_by: "system".to_string(),
            message,
        }
    }

    /// The mode one call runs under: the gateway/session mode, tightened by
    /// the calling agent's own mode when it carries one.
    ///
    /// The one place that composition happens for the registry's two mode
    /// reads (the advertised-toolset filter and the bypass downgrade), so the
    /// two cannot disagree about whether an agent is in plan mode.
    fn mode_for(&self, ctx: &ToolContext) -> PermissionMode {
        let base = self
            .permissions
            .effective_mode(&ctx.identity.conversation_id);
        match ctx.agent_permissions.as_deref().and_then(|a| a.mode) {
            Some(agent_mode) => base.stricter(agent_mode),
            None => base,
        }
    }

    /// The permission engine: rules + mode, evaluated before any hook.
    ///
    /// Reads the true (post-wrapper-fix) capabilities, so plan mode and the
    /// `write` category see what the tool really is.
    fn evaluate_permissions(&self, name: &str, args: &Value, ctx: &ToolContext) -> EngineDecision {
        // A write into the skills directory changes what the agent will load in
        // every future session. Checked here, ahead of the rules, because the
        // rule engine matches the argument as written — and the same file can be
        // named absolutely, relatively or through `~`. Resolving against the
        // context is what makes "the skills directory" mean one thing.
        if self.skills_write_approval && writes_into_skills_dir(name, args, ctx) {
            return EngineDecision::Ask(
                "this writes into the skills directory, which loads in every future session"
                    .to_string(),
            );
        }

        let caps = self.tool_capabilities(name);
        self.permissions.evaluate(
            name,
            args,
            &ctx.identity.conversation_id,
            caps.read_only,
            &caps.categories,
            ctx.agent_permissions.as_deref(),
        )
    }

    /// The one policy gate both execution paths share: permission engine,
    /// then hooks, then the `requires_approval` fallback.
    ///
    /// Order is locked: a `deny` rule blocks before hooks can even speak; a
    /// hook `Deny` beats every pre-approval; a hook `NeedsApproval` is
    /// honoured as explicit configuration except under `bypass`, where it is
    /// downgraded to allow (and audited); an authoritative hook allow
    /// (`AllowByHook` — a hook that matched *this* call) skips the fallback;
    /// an `allow` rule or mode pre-approval skips the fallback; an `ask` rule
    /// forces the fallback with the rule's reason; otherwise the
    /// `requires_approval` fallback asks a present human and fails closed
    /// (deny) when there is nobody to ask.
    async fn run_gate(&self, name: &str, args: &Value, ctx: &ToolContext) -> ToolPolicyDecision {
        // Per-agent allowlist, checked before any other gate: a deny rule for
        // an unrelated agent would otherwise mask the real reason, and the
        // model must not be able to reach a tool it was never given by naming
        // it after the schema was hidden.
        if !ctx.permits_tool(name) {
            return ToolPolicyDecision::Deny {
                reason: format!(
                    "Tool '{name}' is outside this agent's tool allowlist \
                     (see the agent's `allowed_tools`)"
                ),
            };
        }

        let engine = self.evaluate_permissions(name, args, ctx);

        let decision = if let EngineDecision::Deny(reason) = engine {
            // A deny rule blocks before hooks can speak.
            ToolPolicyDecision::Deny { reason }
        } else {
            let hook = self.active_hooks().run_policy(name, args, ctx).await;
            match hook {
                ToolPolicyDecision::Deny { reason } => ToolPolicyDecision::Deny { reason },
                ToolPolicyDecision::NeedsApproval { .. }
                    if engine == EngineDecision::AllowNow
                        && self.mode_for(ctx) == PermissionMode::Bypass =>
                {
                    // bypass skips approval prompts; an explicit hook ask is
                    // downgraded with it and audited below.
                    ToolPolicyDecision::Allow
                }
                other => match (other, engine) {
                    // deny/ask rules are operator overrides: they beat even
                    // an authoritative hook allow.
                    (ToolPolicyDecision::AllowByHook, EngineDecision::Ask(reason)) => {
                        self.force_ask(name, args, reason)
                    }
                    // A hook that matched this call and allowed it is
                    // authoritative — the `requires_approval` fallback yields.
                    (ToolPolicyDecision::AllowByHook, _) => ToolPolicyDecision::Allow,
                    (ToolPolicyDecision::Allow, EngineDecision::Ask(reason)) => {
                        self.force_ask(name, args, reason)
                    }
                    (ToolPolicyDecision::Allow, EngineDecision::AllowNow) => {
                        ToolPolicyDecision::Allow
                    }
                    (ToolPolicyDecision::Allow, EngineDecision::PassThrough) => {
                        // The `requires_approval` fallback. A human answers
                        // when one is present; with nobody to ask (cron,
                        // heartbeat, goals, delegated sub-agents) the call
                        // fails closed instead of running ungated — the
                        // pre-approval path is a `[permissions].allow` rule
                        // (name globs reach MCP tools).
                        if self.get_capabilities(name).requires_approval {
                            if let Some(grant) = self.inherited_desktop_grant(name, ctx) {
                                // The desktop adapter's inner call, covered by
                                // the approval a person already gave for the
                                // outer tool. Asking again would be asking the
                                // same question twice and, worse, failing closed
                                // the second time because the inner context has
                                // no ask queue — which is how one approval
                                // stopped buying anything on macOS.
                                self.audit_inherited_approval(name, ctx, &grant).await;
                                ToolPolicyDecision::Allow
                            } else if crate::tools::ask_user::can_ask_a_human(ctx) {
                                self.approval_fallback(name, args)
                            } else {
                                ToolPolicyDecision::Deny {
                                    reason: format!(
                                        "Tool '{name}' requires approval and no human is present \
                                         to grant it; pre-approve it with a [permissions].allow rule"
                                    ),
                                }
                            }
                        } else {
                            ToolPolicyDecision::Allow
                        }
                    }
                    (other, _) => other,
                },
            }
        };

        // The guardian, where a deployment opted in: a second model looks at
        // whatever reached human approval. It may stop the call or add its
        // reason to the prompt — never wave it through in the human's place.
        let decision = self.guardian_review(name, args, ctx, decision).await;

        self.audit_policy_decision(name, ctx, &decision).await;
        decision
    }

    /// Record that an inner desktop call ran under an approval someone else
    /// already gave.
    ///
    /// The ordinary allow path writes nothing — an allow is unremarkable — but
    /// this one is a permission being *reused* across calls, and the log should
    /// let a reader reconstruct why the adapter could act on a screen nobody was
    /// asked about a second time. Without this line, a run that clicked a
    /// hundred times looks like a hundred ordinary invocations.
    async fn audit_inherited_approval(
        &self,
        name: &str,
        ctx: &ToolContext,
        grant: &crate::tools::DesktopGrant,
    ) {
        let Some(ref audit) = self.audit_log else {
            return;
        };
        audit
            .log_entry(
                crate::security::runtime_audit::AuditEventType::ToolInvocation,
                ctx.user_id.clone(),
                name.to_string(),
                true,
                format!(
                    "Tool '{name}' ran under the approval given to '{}' in conversation '{}'",
                    grant.approved_tool, grant.conversation_id
                ),
                Some(serde_json::json!({
                    "kind": "inherited_approval",
                    "approved_tool": grant.approved_tool,
                    "conversation_id": grant.conversation_id,
                })),
            )
            .await;
    }

    /// A second model's opinion on a call that is about to ask a human.
    ///
    /// Deny-only: a rejection replaces the approval outright, a passing review
    /// only annotates it, and no reviewer (or no opinion) leaves it alone.
    /// Anything else would let a model stand in for the person the gate is
    /// waiting for.
    async fn guardian_review(
        &self,
        name: &str,
        args: &Value,
        ctx: &ToolContext,
        decision: ToolPolicyDecision,
    ) -> ToolPolicyDecision {
        let Some(guardian) = self.guardian.as_ref() else {
            return decision;
        };
        // Only calls a human was going to see anyway: anything already allowed
        // has no queue to annotate and nothing to veto.
        if !matches!(decision, ToolPolicyDecision::NeedsApproval { .. }) {
            return decision;
        }

        match guardian.review(name, args, ctx).await {
            Some(verdict) if !verdict.allow => ToolPolicyDecision::Deny {
                reason: format!(
                    "Tool '{name}' was refused by the guardian ({}): {}",
                    guardian.label(),
                    verdict.reason
                ),
            },
            Some(verdict) => {
                // Passing review: the human still decides, now with a second
                // opinion in front of them.
                match decision {
                    ToolPolicyDecision::NeedsApproval {
                        approval_id,
                        tool_name,
                        args,
                        risk_level,
                        requested_by,
                        message,
                    } => ToolPolicyDecision::NeedsApproval {
                        approval_id,
                        tool_name,
                        args,
                        risk_level,
                        requested_by,
                        message: format!(
                            "{message} [guardian {}: {}]",
                            guardian.label(),
                            verdict.reason
                        ),
                    },
                    other => other,
                }
            }
            None => decision,
        }
    }

    /// Audit a non-allow policy decision as a `ToolDeny` event so a denied or
    /// approval-flagged call forms an auditable pair with any later
    /// `ToolInvocation` entry.
    async fn audit_policy_decision(
        &self,
        name: &str,
        ctx: &ToolContext,
        decision: &ToolPolicyDecision,
    ) {
        if decision.is_allow() {
            return;
        }
        let Some(ref audit) = self.audit_log else {
            return;
        };
        let (kind, description) = match decision {
            ToolPolicyDecision::Deny { reason } => ("deny", reason.clone()),
            ToolPolicyDecision::NeedsApproval { message, .. } => ("ask", message.clone()),
            ToolPolicyDecision::Allow | ToolPolicyDecision::AllowByHook => return,
        };
        let details = serde_json::json!({ "kind": kind });
        audit
            .log_entry(
                crate::security::runtime_audit::AuditEventType::ToolDeny,
                ctx.user_id.clone(),
                name.to_string(),
                false,
                format!("Tool '{}' {} by policy: {}", name, kind, description),
                Some(details),
            )
            .await;
    }

    /// Execute a tool by name with optional caching, hooks, and approval flow.
    /// Checks both static and dynamic registries.
    ///
    /// # Policy and Approval Flow
    ///
    /// 1. Run policy hooks — if any hook returns `Deny`, return error
    ///    immediately
    /// 2. If any hook returns `NeedsApproval` and approval_queue is configured,
    ///    suspend execution and wait for human approval
    /// 3. Run before-hooks
    /// 4. Execute the tool
    /// 5. Run after-hooks
    pub async fn execute(
        &self,
        name: &str,
        args: Value,
        context: &ToolContext,
    ) -> Option<crate::Result<ToolExecutionResult>> {
        if let Err(e) = self.validate_entry_args(name, &args) {
            return Some(Err(e));
        }
        let policy_decision = self.evaluate_policy(name, &args, context).await;

        match policy_decision {
            ToolPolicyDecision::Allow | ToolPolicyDecision::AllowByHook => {
                // Proceed with execution
            }
            ToolPolicyDecision::Deny { reason } => {
                return Some(Err(crate::error::SyscityError::Validation(format!(
                    "Tool '{}' denied: {}",
                    name, reason
                ))));
            }
            ToolPolicyDecision::NeedsApproval {
                approval_id,
                tool_name,
                args: approval_args,
                risk_level,
                requested_by,
                message,
            } => {
                // Check if approval queue is configured
                let approval_queue = match &self.approval_queue {
                    Some(q) => q.clone(),
                    None => {
                        return Some(Err(crate::error::SyscityError::Validation(
                            "Tool requires approval but no approval queue configured".into(),
                        )));
                    }
                };

                // Create oneshot channel for the approval resolution
                let (tx, rx) = tokio::sync::oneshot::channel();

                // Create pending approval
                let approval =
                    PendingApproval::new(&approval_id, &tool_name, approval_args, requested_by)
                        .with_risk_level(risk_level)
                        .with_message(message)
                        .with_session(Some(context.conversation_id.clone()))
                        .with_response_tx(tx);

                // Submit to approval queue
                approval_queue.submit(approval).await;

                // Wait for human decision (with 5-minute timeout)
                const APPROVAL_TIMEOUT: Duration = Duration::from_secs(300);
                match tokio::time::timeout(APPROVAL_TIMEOUT, rx).await {
                    Ok(Ok(ApprovalDecision::Approve)) => {
                        tracing::info!(
                            "Approval {} granted, proceeding with tool execution",
                            approval_id
                        );
                        // Proceed with execution below
                    }
                    Ok(Ok(ApprovalDecision::Deny { reason })) => {
                        return Some(Err(crate::error::SyscityError::Validation(format!(
                            "Tool '{}' denied by user: {}",
                            name, reason
                        ))));
                    }
                    Ok(Err(_)) => {
                        return Some(Err(crate::error::SyscityError::Validation(
                            "Approval channel closed".into(),
                        )));
                    }
                    Err(_) => {
                        return Some(Err(crate::error::SyscityError::Timeout(format!(
                            "Tool '{}' approval request timed out after {:?}",
                            name, APPROVAL_TIMEOUT
                        ))));
                    }
                }
            }
        }

        // Run before-hooks
        self.active_hooks().run_before(name, &args).await;

        // Check cache first
        let cache_key = Self::cache_key(name, &args);
        if let Some(cached_result) = self.get_cached(&cache_key) {
            tracing::debug!("Cache hit for tool: {}", name);
            let result = Ok(cached_result);
            if let Ok(ref exec_result) = result {
                self.active_hooks()
                    .run_after(name, &args, exec_result)
                    .await;
            }
            return self
                .finalize_result(name, &args, context, Some(result))
                .await;
        }

        // After the cache check, because a cache hit writes nothing, and after
        // approval, because a refused call never reaches the file.
        self.checkpoint_before_write(name, &args, context).await;

        // Execute the tool — clone args so the original remains for after-hooks
        let execution_result: Option<crate::Result<ToolExecutionResult>> = {
            // A bridge tool is dispatched only on the indexed surface, which
            // is where it was advertised. Off it, the model never saw the
            // name, so running it would be a call to a tool it was never
            // offered — treat it as unknown rather than execute.
            let bridge_off_surface =
                super::tool_search::is_bridge_tool(name) && !context.indexed_tools();
            // Try static tools first
            if let Some(tool) = self.get(name).filter(|_| !bridge_off_surface) {
                let _t_exec = std::time::Instant::now();
                let result = tool.execute(args.clone(), context).await;
                info!("[Timing] tool.execute({}) returned in {:?}", name, _t_exec.elapsed());
                if let Ok(ref exec_result) = result {
                    self.store_cached(cache_key, exec_result.clone());
                }
                Some(result)
            } else {
                // Try dynamic tools
                let dynamic_tool = self
                    .dynamic_tools
                    .read()
                    .ok()
                    .and_then(|map| map.get(name).cloned());

                if let Some(tool) = dynamic_tool {
                    if !self.is_blocked(name) && !self.is_degraded(name) {
                        let result = tool.execute(args.clone(), context).await;
                        if let Ok(ref exec_result) = result {
                            self.store_cached(cache_key, exec_result.clone());
                        }
                        Some(result)
                    } else {
                        Some(Err(crate::error::SyscityError::Validation(format!(
                            "Tool '{}' is blocked or degraded",
                            name
                        ))))
                    }
                } else {
                    None
                }
            }
        };

        // Run after-hooks
        if let Some(Ok(ref exec_result)) = execution_result {
            let _t_hook = std::time::Instant::now();
            self.active_hooks()
                .run_after(name, &args, exec_result)
                .await;
            info!("[Timing] run_after({}) done in {:?}", name, _t_hook.elapsed());
        }

        let _t_filter = std::time::Instant::now();
        let result = self
            .finalize_result(name, &args, context, execution_result)
            .await;
        info!("[Timing] filter_and_audit({}) done in {:?}", name, _t_filter.elapsed());
        result
    }

    /// Apply content filtering and audit logging to a tool execution result.
    async fn filter_and_audit(
        &self,
        name: &str,
        context: &ToolContext,
        result: Option<crate::Result<ToolExecutionResult>>,
    ) -> Option<crate::Result<ToolExecutionResult>> {
        // ── Audit: tool invocation ─────────────────────────────────────────
        if let Some(ref audit) = self.audit_log {
            let allowed = matches!(result, Some(Ok(_)));
            audit
                .log_entry(
                    crate::security::runtime_audit::AuditEventType::ToolInvocation,
                    context.user_id.clone(),
                    name.to_string(),
                    allowed,
                    format!("Tool '{}' executed", name),
                    None,
                )
                .await;
        }

        // ── Content filtering ──────────────────────────────────────────────
        let result = match result {
            Some(Ok(exec_result)) => {
                // Let the tool itself decide whether content filtering applies
                let skip_filter = self
                    .get(name)
                    .map(|t| t.skip_content_filter())
                    .unwrap_or(false);

                if skip_filter {
                    Some(Ok(exec_result))
                } else if let Some(ref filter) = self.content_filter {
                    let outcome = filter.filter_result(&exec_result);

                    // Audit: content filter action
                    if let Some(ref audit) = self.audit_log {
                        if outcome.action != crate::security::content_filter::FilterAction::Pass {
                            let details = serde_json::json!({
                                "action": format!("{:?}", outcome.action),
                                "pii_findings": outcome.pii_findings.len(),
                                "secret_findings": outcome.secret_findings.len(),
                                "summary": outcome.summary,
                            });
                            audit
                                .log_entry(
                                    crate::security::runtime_audit::AuditEventType::ContentFilter,
                                    context.user_id.clone(),
                                    name.to_string(),
                                    outcome.action
                                        != crate::security::content_filter::FilterAction::Blocked,
                                    outcome.summary.clone(),
                                    Some(details),
                                )
                                .await;
                        }
                    }

                    let filtered = crate::tools::ToolExecutionResult {
                        success: if outcome.action
                            == crate::security::content_filter::FilterAction::Blocked
                        {
                            false
                        } else {
                            outcome.success
                        },
                        output: outcome.output,
                        error: if outcome.action
                            == crate::security::content_filter::FilterAction::Blocked
                        {
                            Some(outcome.summary)
                        } else {
                            exec_result.error
                        },
                        data: outcome.data,
                        execution_time: exec_result.execution_time,
                    };
                    Some(Ok(filtered))
                } else {
                    Some(Ok(exec_result))
                }
            }
            other => other,
        };

        result
    }

    /// Run the post-execute hook chain on a finished result, then apply
    /// content filtering and audit logging.
    ///
    /// This is the single choke point every execution path funnels through
    /// (buffered, streaming, cached, and bare `execute_call`). Post-execute
    /// hooks see the raw result and may replace its output or confiscate it
    /// with corrective feedback; the content filter always has the final
    /// word on whatever the hooks leave behind.
    async fn finalize_result(
        &self,
        name: &str,
        args: &Value,
        context: &ToolContext,
        result: Option<crate::Result<ToolExecutionResult>>,
    ) -> Option<crate::Result<ToolExecutionResult>> {
        let result = match result {
            Some(Ok(exec_result)) if self.active_hooks().has_post_execute_hooks() => {
                let decision = self
                    .active_hooks()
                    .run_post_execute(name, args, &exec_result, context)
                    .await;
                if let PostExecuteDecision::Block(feedback) = &decision {
                    self.audit_post_execute_block(name, context, feedback).await;
                }
                Some(Ok(Self::apply_post_execute(name, exec_result, decision)))
            }
            other => other,
        };
        // Spill bounds whatever the hooks produced; a hook Block yields
        // success=false and is naturally skipped.
        let result = match result {
            Some(Ok(exec_result)) => {
                Some(Ok(self.maybe_spill(name, args, context, exec_result).await))
            }
            other => other,
        };
        self.filter_and_audit(name, context, result).await
    }

    /// Spill an oversized successful output to a workspace file, replacing
    /// the model-facing output with a head/tail preview plus a retrieval
    /// hint. Best-effort: a failed write keeps the original output — a
    /// successful call must never turn into a failure here.
    async fn maybe_spill(
        &self,
        name: &str,
        args: &Value,
        context: &ToolContext,
        result: ToolExecutionResult,
    ) -> ToolExecutionResult {
        let Some(threshold) = self.spill_threshold else {
            return result;
        };
        if !result.success || result.output.len() <= threshold {
            return result;
        }
        // Re-reading a previously spilled artifact is exempt: spilling it
        // again would force the model into a read -> spill -> read loop. Every
        // other oversized output (including `file_read` of a large file)
        // spills, preserving the tail.
        let root = context.workspace_root().clone();
        if super::spill::arg_targets_spilled_file(&root, args) {
            return result;
        }
        let tool_name = name.to_string();
        let output = result.output.clone();
        let spilled = tokio::task::spawn_blocking(move || {
            super::spill::spill_output(&root, &tool_name, &output, threshold)
        })
        .await;

        match spilled {
            Ok(Ok(outcome)) => {
                info!(
                    "Tool '{}' output spilled ({} bytes) to {}",
                    name,
                    outcome.total_bytes,
                    outcome.path.display()
                );
                let mut result = ToolExecutionResult {
                    output: outcome.replacement,
                    ..result
                };
                let spill_meta = serde_json::json!({
                    "path": outcome.rel_path,
                    "total_bytes": outcome.total_bytes,
                });
                result.data = Some(match result.data.take() {
                    Some(mut data) => {
                        data["spill"] = spill_meta;
                        data
                    }
                    None => serde_json::json!({ "spill": spill_meta }),
                });
                result
            }
            Ok(Err(e)) => {
                warn!("Failed to spill tool '{}' output ({}); keeping original", name, e);
                result
            }
            Err(e) => {
                warn!("Spill task failed for tool '{}' ({}); keeping original", name, e);
                result
            }
        }
    }

    /// Apply a post-execute decision to a finished result.
    fn apply_post_execute(
        name: &str,
        result: ToolExecutionResult,
        decision: PostExecuteDecision,
    ) -> ToolExecutionResult {
        match decision {
            PostExecuteDecision::Accept => result,
            PostExecuteDecision::ReplaceOutput(output) => ToolExecutionResult { output, ..result },
            PostExecuteDecision::Block(feedback) => {
                warn!("Tool '{}' result blocked by post-execute policy: {}", name, feedback);
                ToolExecutionResult {
                    success: false,
                    output: String::new(),
                    error: Some(feedback),
                    data: None,
                    execution_time: result.execution_time,
                }
            }
        }
    }

    /// Audit a post-execute block as a `ToolDeny` event — the auditable
    /// counterpart to the tool's own `ToolInvocation` entry.
    async fn audit_post_execute_block(&self, name: &str, ctx: &ToolContext, feedback: &str) {
        let Some(ref audit) = self.audit_log else {
            return;
        };
        let details = serde_json::json!({ "kind": "post_execute_block" });
        audit
            .log_entry(
                crate::security::runtime_audit::AuditEventType::ToolDeny,
                ctx.user_id.clone(),
                name.to_string(),
                false,
                format!("Tool '{}' result blocked by post-execute policy: {}", name, feedback),
                Some(details),
            )
            .await;
    }

    /// Execute a tool by name, skipping the cache layer but still running the
    /// full policy, approval, hooks, and audit pipeline.
    ///
    /// Returns `None` only when the tool name is unknown (not registered).
    /// Blocked, degraded, or policy-denied tools return `Some(Err(...))`
    /// so callers can distinguish "not found" from "rejected".
    ///
    /// This is `pub(crate)` for use by other modules in the crate
    /// (e.g. streaming execution paths) that need to bypass the cache
    /// without sacrificing safety checks, though currently no external
    /// caller exists.
    #[cfg(test)]
    pub(crate) async fn execute_no_cache(
        &self,
        name: &str,
        args: Value,
        context: &ToolContext,
    ) -> Option<crate::Result<ToolExecutionResult>> {
        if let Err(e) = self.validate_entry_args(name, &args) {
            return Some(Err(e));
        }
        // Run policy evaluation (approval, denials, hooks all handled here).
        let policy_decision = self.evaluate_policy(name, &args, context).await;
        match policy_decision {
            ToolPolicyDecision::Allow | ToolPolicyDecision::AllowByHook => { /* proceed */ }
            ToolPolicyDecision::Deny { reason } => {
                return Some(Err(crate::error::SyscityError::Validation(format!(
                    "Tool '{}' denied: {}",
                    name, reason
                ))));
            }
            ToolPolicyDecision::NeedsApproval { .. } => {
                // execute_no_cache does not support the full approval flow;
                // callers should use `execute()` instead.
                return Some(Err(crate::error::SyscityError::Validation(format!(
                    "Tool '{}' requires approval; use execute() instead of execute_no_cache",
                    name,
                ))));
            }
        }

        // Run before-hooks
        self.active_hooks().run_before(name, &args).await;

        // Execute the tool
        let execution_result: Option<crate::Result<ToolExecutionResult>> = {
            // Try static tools first
            if let Some(tool) = self.get(name) {
                Some(tool.execute(args.clone(), context).await)
            } else {
                // Try dynamic tools
                let dynamic_tool = self
                    .dynamic_tools
                    .read()
                    .ok()
                    .and_then(|map| map.get(name).cloned());
                if let Some(tool) = dynamic_tool {
                    if !self.is_blocked(name) && !self.is_degraded(name) {
                        Some(tool.execute(args.clone(), context).await)
                    } else {
                        Some(Err(crate::error::SyscityError::Validation(format!(
                            "Tool '{}' is blocked or degraded",
                            name
                        ))))
                    }
                } else {
                    None
                }
            }
        };

        // Run after-hooks
        if let Some(Ok(ref exec_result)) = execution_result {
            let _t_hook = std::time::Instant::now();
            self.active_hooks()
                .run_after(name, &args, exec_result)
                .await;
            info!("[Timing] run_after({}) done in {:?}", name, _t_hook.elapsed());
        }

        let _t_filter = std::time::Instant::now();
        let result = self
            .finalize_result(name, &args, context, execution_result)
            .await;
        info!("[Timing] filter_and_audit({}) done in {:?}", name, _t_filter.elapsed());
        result
    }

    /// Parse tool call arguments, handling provider-specific edge cases.
    ///
    /// Some providers (DeepSeek) append trailing text after the JSON object
    /// or emit multiple JSON values. This uses a streaming parser that
    /// extracts only the first valid JSON value and ignores trailing content.
    pub(super) fn parse_tool_args(&self, raw: &str, tool_name: &str) -> crate::Result<Value> {
        let s = raw.trim();
        if s.is_empty() {
            return Ok(serde_json::json!({}));
        }

        // Fast path: direct parse works for clean JSON.
        if let Ok(val) = serde_json::from_str::<Value>(s) {
            return Ok(val);
        }

        // Fallback: streaming parser extracts only the first JSON value,
        // ignoring any trailing text or multiple objects.
        let stream = serde_json::Deserializer::from_str(s);
        if let Some(value) = stream.into_iter::<Value>().next() {
            return match value {
                Ok(val) => Ok(val),
                Err(e) => Err(crate::error::SyscityError::Validation(format!(
                    "Invalid arguments for tool {}: {}",
                    tool_name, e
                ))),
            };
        }

        Err(crate::error::SyscityError::Validation(format!(
            "Empty arguments for tool {}",
            tool_name
        )))
    }

    /// Execute a function call from an LLM.
    /// Checks both static and dynamic registries.
    /// Enforces the timeout configured in `ToolContext`.
    pub async fn execute_call(
        &self,
        call: &FunctionCall,
        context: &ToolContext,
    ) -> crate::Result<ToolExecutionResult> {
        // The eval gate's tool half. Recording appends the real outcome to a
        // sidecar; replay serves it and never touches the network or the disk.
        // Keyed by (name, path-normalised args) so the same logical call keys
        // the same across runs — see `tools::replay`.
        let args_for_key = self
            .parse_tool_args(&call.arguments, &call.name)
            .unwrap_or(serde_json::Value::Null);
        if let Some(recorded) = super::replay::replay_lookup(&call.name, &args_for_key) {
            let recorded = recorded?;
            // A recorded *failure* replays as the same `Err` the live dispatch
            // returned, so `run_buffered_call` builds the identical
            // `ToolResult::error("Tool execution failed: …")` the model saw
            // when this was recorded — not a differently-shaped `Ok(error)`.
            if !recorded.success {
                if let Some(err) = recorded.error {
                    return Err(crate::error::SyscityError::ExternalService {
                        source: err,
                        cause: None,
                    });
                }
            }
            let mut r = if recorded.success {
                ToolExecutionResult::success(recorded.output)
            } else {
                ToolExecutionResult::error(recorded.error.unwrap_or_default())
            };
            r.data = recorded.data;
            return Ok(r);
        }
        let result = self.execute_call_live(call, context).await;
        match &result {
            Ok(exec) => super::replay::record_result(
                &call.name,
                &args_for_key,
                &super::replay::RecordedToolResult {
                    success: exec.success,
                    output: exec.output.clone(),
                    error: exec.error.clone(),
                    data: exec.data.clone(),
                },
            ),
            // Record failures too. A tool that fails this run (a `browser` that
            // cannot reach the network, a `web_search` that times out) is
            // exactly the one whose outcome a replay cannot reproduce — so the
            // failure is the thing to freeze. Stored as a failed result, it
            // replays deterministically instead of running live and diverging.
            Err(e) => super::replay::record_result(
                &call.name,
                &args_for_key,
                &super::replay::RecordedToolResult {
                    success: false,
                    output: String::new(),
                    error: Some(e.to_string()),
                    data: None,
                },
            ),
        }
        result
    }

    /// The real dispatch. [`execute_call`] wraps this with eval record/replay.
    async fn execute_call_live(
        &self,
        call: &FunctionCall,
        context: &ToolContext,
    ) -> crate::Result<ToolExecutionResult> {
        let args: Value = self.parse_tool_args(&call.arguments, &call.name)?;
        let tool_name = call.name.clone();
        self.validate_entry_args(&tool_name, &args)?;
        let timeout = context.timeout();

        // Pre-execute gate: policy hooks + the `requires_approval` fallback
        // run for every buffered tool call, same as the streaming path.
        let policy_decision = self.evaluate_policy(&tool_name, &args, context).await;
        match policy_decision {
            ToolPolicyDecision::Allow | ToolPolicyDecision::AllowByHook => {}
            ToolPolicyDecision::Deny { reason } => {
                return Err(crate::error::SyscityError::Validation(format!(
                    "Tool '{}' denied: {}",
                    tool_name, reason
                )));
            }
            ToolPolicyDecision::NeedsApproval { .. } => {
                // Route through the full execute() approval flow so the call
                // suspends for human review (mirrors execute_call_streaming).
                let result = self.execute(&tool_name, args.clone(), context).await;
                return match result {
                    Some(r) => r,
                    None => Err(crate::error::SyscityError::Validation(format!(
                        "Tool '{}' was found but could not be executed",
                        tool_name
                    ))),
                };
            }
        }

        self.checkpoint_before_write(&tool_name, &args, context)
            .await;

        // A bridge tool is dispatched only on the indexed surface (see
        // `execute`). Off it, the name was never advertised — refuse it here
        // too rather than fall through to "unknown tool".
        if super::tool_search::is_bridge_tool(&tool_name) && !context.indexed_tools() {
            return Err(crate::error::SyscityError::Validation(format!(
                "Tool '{}' exists only on the indexed tool surface, which is not active for \
                 this turn",
                tool_name
            )));
        }

        // Try static tools first
        if let Some(tool) = self.get(&tool_name) {
            let exec_start = std::time::Instant::now();
            let exec_future = tool.execute(args.clone(), context);
            let result: crate::Result<ToolExecutionResult> =
                tokio::time::timeout(timeout, exec_future)
                    .await
                    .map_err(|_| {
                        crate::error::SyscityError::Timeout(format!(
                            "Tool '{}' timed out after {:?} (actual execution: {:?}).{}",
                            tool_name,
                            timeout,
                            exec_start.elapsed(),
                            self.uncertainty_note(&tool_name)
                        ))
                    })?;
            info!(
                "execute_call: tool={} completed in {:?} (timeout={:?})",
                tool_name,
                exec_start.elapsed(),
                timeout
            );
            return match self
                .finalize_result(&tool_name, &args, context, Some(result))
                .await
            {
                Some(r) => r,
                None => Err(crate::error::SyscityError::Validation(format!(
                    "Tool '{}' finalization failed",
                    tool_name
                ))),
            };
        }

        // Try dynamic tools
        let dynamic_tool = self
            .dynamic_tools
            .read()
            .ok()
            .and_then(|map| map.get(&tool_name).cloned());

        if let Some(tool) = dynamic_tool {
            if !self.is_blocked(&tool_name) && !self.is_degraded(&tool_name) {
                let exec_start = std::time::Instant::now();
                let exec_future = tool.execute(args.clone(), context);
                let result: crate::Result<ToolExecutionResult> =
                    tokio::time::timeout(timeout, exec_future)
                        .await
                        .map_err(|_| {
                            crate::error::SyscityError::Timeout(format!(
                                "Tool '{}' timed out after {:?} (actual execution: {:?}).{}",
                                tool_name,
                                timeout,
                                exec_start.elapsed(),
                                self.uncertainty_note(&tool_name)
                            ))
                        })?;
                info!(
                    "execute_call: tool={} completed in {:?} (timeout={:?})",
                    tool_name,
                    exec_start.elapsed(),
                    timeout
                );
                return match self
                    .finalize_result(&tool_name, &args, context, Some(result))
                    .await
                {
                    Some(r) => r,
                    None => Err(crate::error::SyscityError::Validation(format!(
                        "Tool '{}' finalization failed",
                        tool_name
                    ))),
                };
            }
        }

        Err(crate::error::SyscityError::Validation(format!(
            "Unknown tool: {}. Available tools: {}",
            tool_name,
            self.list().join(", ")
        )))
    }

    /// Execute a function call from an LLM with streaming output.
    ///
    /// Policy hooks, approval, and before-hooks are run before chunks are
    /// yielded. `on_chunk` is invoked for every [`ToolExecutionChunk`]
    /// produced by the tool. After the stream completes, after-hooks,
    /// content filtering, and audit logging are applied and the final
    /// [`ToolExecutionResult`] is returned.
    ///
    /// This method owns the tool reference internally, so it works for both
    /// static and dynamically-registered tools without lifetime issues.
    pub async fn execute_call_streaming<F, Fut>(
        &self,
        call: &FunctionCall,
        context: &ToolContext,
        mut on_chunk: F,
    ) -> crate::Result<ToolExecutionResult>
    where
        F: FnMut(ToolExecutionChunk) -> Fut + Send,
        Fut: std::future::Future<Output = ()> + Send,
    {
        let args: Value = self.parse_tool_args(&call.arguments, &call.name)?;

        let tool_name = call.name.clone();
        self.validate_entry_args(&tool_name, &args)?;

        let policy_decision = self.evaluate_policy(&tool_name, &args, context).await;
        match policy_decision {
            // Allow → proceed to execution below.
            ToolPolicyDecision::Allow | ToolPolicyDecision::AllowByHook => {}
            ToolPolicyDecision::Deny { reason } => {
                return Err(crate::error::SyscityError::Validation(format!(
                    "Tool '{}' denied: {}",
                    tool_name, reason
                )));
            }
            ToolPolicyDecision::NeedsApproval { .. } => {
                // For streaming tools, fall back to buffered execution so the
                // approval flow can suspend and resume in a single future.
                let result = self.execute(&tool_name, args.clone(), context).await;
                return match result {
                    Some(Ok(exec_result)) => {
                        if !exec_result.output.is_empty() {
                            on_chunk(ToolExecutionChunk::Output(exec_result.output.clone())).await;
                        }
                        if let Some(error) = exec_result.error.clone() {
                            on_chunk(ToolExecutionChunk::Error(error)).await;
                        }
                        if let Some(data) = exec_result.data.clone() {
                            on_chunk(ToolExecutionChunk::Data(data)).await;
                        }
                        Ok(exec_result)
                    }
                    Some(Err(e)) => {
                        on_chunk(ToolExecutionChunk::Error(e.to_string())).await;
                        Err(e)
                    }
                    None => Err(crate::error::SyscityError::Validation(format!(
                        "Tool '{}' was found but could not be executed (may have been \
                         deregistered)",
                        tool_name,
                    ))),
                };
            }
        }

        // Run before-hooks.
        self.active_hooks().run_before(&tool_name, &args).await;

        self.checkpoint_before_write(&tool_name, &args, context)
            .await;

        // Look up the tool and consume its stream.
        let collected = if let Some(tool) = self.get(&tool_name) {
            consume_stream(tool.execute_stream(args.clone(), context), &mut on_chunk).await
        } else {
            let dynamic_tool = self
                .dynamic_tools
                .read()
                .ok()
                .and_then(|map| map.get(&tool_name).cloned());
            if let Some(tool) = dynamic_tool {
                if !self.is_blocked(&tool_name) && !self.is_degraded(&tool_name) {
                    consume_stream(tool.execute_stream(args.clone(), context), &mut on_chunk).await
                } else {
                    return Err(crate::error::SyscityError::Validation(format!(
                        "Tool '{}' is blocked or degraded",
                        tool_name
                    )));
                }
            } else {
                return Err(crate::error::SyscityError::Validation(format!(
                    "Unknown tool: {}. Available tools: {}",
                    tool_name,
                    self.list().join(", ")
                )));
            }
        };

        // Apply after-hooks, content filtering, and audit logging.
        match self
            .finalize_stream_result(&tool_name, &args, context, collected)
            .await
        {
            Some(Ok(result)) => Ok(result),
            Some(Err(e)) => Err(e),
            None => Err(crate::error::SyscityError::Validation(format!(
                "Tool '{}' finalization failed",
                tool_name
            ))),
        }
    }

    /// Apply content filtering and audit logging to a collected streaming
    /// result, and run after-hooks.
    ///
    /// This is the streaming equivalent of the post-processing performed by
    /// [`execute`](ToolRegistry::execute) after a buffered call.
    pub async fn finalize_stream_result(
        &self,
        name: &str,
        args: &Value,
        context: &ToolContext,
        collected: ToolExecutionResult,
    ) -> Option<crate::Result<ToolExecutionResult>> {
        self.active_hooks().run_after(name, args, &collected).await;
        self.finalize_result(name, args, context, Some(Ok(collected)))
            .await
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;
    use crate::tools::sdk::ToolCapabilities;
    use crate::tools::PermissionsConfig;

    /// A tool whose only job is to declare retry semantics.
    struct DeclaredTool {
        name: String,
        caps: ToolCapabilities,
    }

    #[async_trait::async_trait]
    impl Tool for DeclaredTool {
        fn name(&self) -> &str {
            &self.name
        }
        fn description(&self) -> &str {
            "declares retry semantics"
        }
        fn parameters_schema(&self) -> Value {
            serde_json::json!({ "type": "object" })
        }
        fn capabilities(&self) -> ToolCapabilities {
            self.caps.clone()
        }
        async fn execute(
            &self,
            _args: Value,
            _ctx: &ToolContext,
        ) -> crate::Result<ToolExecutionResult> {
            Ok(ToolExecutionResult::success("ok"))
        }
    }

    /// The retry declaration has to be honest in the careful direction, and the
    /// timeout path is where it is quoted: a caller that has just lost a tool to
    /// a timeout is deciding whether to try again.
    #[test]
    fn retry_safety_is_declared_and_quoted_on_timeout() {
        // The default is the careful answer: a tool that says nothing is
        // assumed not to be safely repeatable.
        let default = ToolCapabilities::default();
        assert!(!default.idempotent);
        assert!(default.compensation.is_none());

        let mut registry = ToolRegistry::new();
        registry.register(Box::new(DeclaredTool {
            name: "repeatable".into(),
            caps: ToolCapabilities {
                idempotent: true,
                ..Default::default()
            },
        }));
        registry.register(Box::new(DeclaredTool {
            name: "undoable".into(),
            caps: ToolCapabilities {
                compensation: Some("delete the thing it made"),
                ..Default::default()
            },
        }));
        registry.register(Box::new(DeclaredTool {
            name: "one_way".into(),
            caps: ToolCapabilities::default(),
        }));

        assert!(registry.uncertainty_note("repeatable").contains("safe"));
        let undoable = registry.uncertainty_note("undoable");
        assert!(
            undoable.contains("delete the thing it made"),
            "the compensating action is what the caller needs: {undoable}"
        );
        let one_way = registry.uncertainty_note("one_way");
        assert!(
            one_way.contains("duplicate"),
            "a tool with no way back has to say so: {one_way}"
        );
    }

    /// The tools that act on the world declare it, so the answer does not
    /// depend on a caller's guess.
    #[test]
    fn the_consequential_tools_declare_their_retry_safety() {
        // A read is repeatable.
        assert!(
            crate::tools::grep::GrepTool::new()
                .capabilities()
                .idempotent
        );
        // A command is not, and has nothing to compensate with.
        let shell = crate::tools::shell::ShellTool::default().capabilities();
        assert!(!shell.idempotent);
        assert!(shell.compensation.is_none());
    }

    /// A minimal tool that records whether its body actually ran.
    struct SpyTool {
        name: &'static str,
        ran: Arc<AtomicBool>,
        requires_approval: bool,
    }

    #[async_trait::async_trait]
    impl Tool for SpyTool {
        fn name(&self) -> &str {
            self.name
        }
        fn description(&self) -> &str {
            "spy tool"
        }
        fn parameters_schema(&self) -> Value {
            serde_json::json!({})
        }
        async fn execute(
            &self,
            _args: Value,
            _ctx: &ToolContext,
        ) -> crate::Result<ToolExecutionResult> {
            self.ran.store(true, Ordering::SeqCst);
            Ok(ToolExecutionResult::success(format!("{} ran", self.name)))
        }
        fn capabilities(&self) -> crate::tools::sdk::ToolCapabilities {
            crate::tools::sdk::ToolCapabilities {
                requires_approval: self.requires_approval,
                ..Default::default()
            }
        }
    }

    fn spy(name: &'static str, ran: Arc<AtomicBool>) -> Box<dyn Tool> {
        Box::new(SpyTool {
            name,
            ran,
            requires_approval: false,
        })
    }

    fn approval_spy(name: &'static str, ran: Arc<AtomicBool>) -> Box<dyn Tool> {
        Box::new(SpyTool {
            name,
            ran,
            requires_approval: true,
        })
    }

    fn call(name: &str) -> FunctionCall {
        FunctionCall {
            name: name.to_string(),
            arguments: "{}".to_string(),
        }
    }

    // ── permission gate tests ─────────────────────────────────────────────

    fn shell_call(command: &str) -> FunctionCall {
        FunctionCall {
            name: "spy".to_string(),
            arguments: serde_json::json!({ "command": command }).to_string(),
        }
    }

    fn perms(mode: PermissionMode, allow_bypass: bool) -> Arc<PermissionsRuntime> {
        Arc::new(PermissionsRuntime::from_config(&PermissionsConfig {
            mode,
            allow_bypass,
            ..Default::default()
        }))
    }

    fn read_only_declared(name: &'static str) -> Box<dyn Tool> {
        Box::new(DeclaredTool {
            name: name.to_string(),
            caps: ToolCapabilities {
                read_only: true,
                ..Default::default()
            },
        })
    }

    #[tokio::test]
    async fn a_deny_rule_blocks_before_hooks_and_the_tool_body() {
        let ran = Arc::new(AtomicBool::new(false));
        let mut registry =
            ToolRegistry::new().with_permissions(perms(PermissionMode::Default, false));
        registry.register(spy("spy", ran.clone()));
        registry.permissions().reload(&PermissionsConfig {
            deny: vec!["spy".to_string()],
            ..Default::default()
        });

        // Even a hook that would deny "more loudly" must not matter: the
        // engine blocks first.
        registry.set_hooks(
            ToolHooks::new().policy(|_, _, _| async {
                ToolPolicyDecision::Deny { reason: "hook denial".into() }
            }),
        );

        let err = registry
            .execute_call(&call("spy"), &ToolContext::new("u", "conv1"))
            .await
            .expect_err("deny rule blocks");
        assert!(err.to_string().contains("deny rule"), "got {err}");
        assert!(!ran.load(Ordering::SeqCst), "the tool body must not run");
    }

    #[tokio::test]
    async fn an_allow_rule_suppresses_the_requires_approval_fallback() {
        let ran = Arc::new(AtomicBool::new(false));
        let approval_queue = Arc::new(ApprovalQueue::new());
        let mut registry = ToolRegistry::new()
            .with_approval_queue(approval_queue.clone())
            .with_permissions(perms(PermissionMode::Default, false));
        registry.register(approval_spy("spy", ran.clone()));
        registry.permissions().reload(&PermissionsConfig {
            allow: vec!["spy".to_string()],
            ..Default::default()
        });

        let result = registry
            .execute_call(&call("spy"), &ToolContext::new("u", "conv1"))
            .await
            .expect("allowed call executes without approval");
        assert!(result.success);
        assert!(ran.load(Ordering::SeqCst));
        assert!(
            approval_queue.is_empty().await,
            "an allow rule is the don't-ask-again: nothing submitted"
        );
    }

    #[tokio::test]
    async fn an_ask_rule_routes_to_the_approval_queue() {
        let ran = Arc::new(AtomicBool::new(false));
        let approval_queue = Arc::new(ApprovalQueue::new());
        let queue = approval_queue.clone();
        let mut registry = ToolRegistry::new()
            .with_approval_queue(approval_queue.clone())
            .with_permissions(perms(PermissionMode::Default, false));
        registry.register(spy("spy", ran.clone()));
        registry.permissions().reload(&PermissionsConfig {
            ask: vec!["spy".to_string()],
            ..Default::default()
        });

        let mut rx = approval_queue.event_tx.subscribe();
        let approver = tokio::spawn(async move {
            let event = rx.recv().await.expect("approval event");
            queue
                .resolve(&event.approval_id, ApprovalDecision::Approve)
                .await;
        });

        let result = registry
            .execute_call(&call("spy"), &ToolContext::new("u", "conv1"))
            .await
            .expect("ask rule suspends, then approval releases");
        assert!(result.success);
        assert!(ran.load(Ordering::SeqCst));
        approver.await.expect("approver task");
    }

    /// `[skills] write_approval`: a write into the skills directory suspends for
    /// a human, because a skill loads in every future session. The same call
    /// elsewhere does not, and the toggle is off by default.
    ///
    /// The path is matched *resolved*, not as written — the rule engine matches
    /// the argument, and the same file can be named absolutely, relatively or
    /// through `~`.
    #[tokio::test]
    async fn a_write_into_the_skills_directory_asks_when_enabled() {
        let skills_dir = crate::dirs::skills_dir();
        let inside = skills_dir.join("gated").join("SKILL.md");
        let outside_dir = tempfile::tempdir().expect("temp dir");
        let outside = outside_dir.path().join("notes.md");

        for (enabled, path, expects_ask) in [
            (true, inside.as_path(), true),
            (true, outside.as_path(), false),
            (false, inside.as_path(), false),
        ] {
            let ran = Arc::new(AtomicBool::new(false));
            let approval_queue = Arc::new(ApprovalQueue::new());
            let mut registry = ToolRegistry::new()
                .with_approval_queue(approval_queue.clone())
                .with_skills_write_approval(enabled);
            registry.register(spy("file_write", ran.clone()));

            let call = FunctionCall {
                name: "file_write".to_string(),
                arguments: serde_json::json!({ "path": path.to_string_lossy() }).to_string(),
            };
            let ctx =
                ToolContext::new("u", "conv1").with_workspace_root(path.parent().expect("parent"));

            if !expects_ask {
                let result = registry
                    .execute_call(&call, &ctx)
                    .await
                    .expect("runs without approval");
                assert!(result.success);
                assert!(ran.load(Ordering::SeqCst));
                assert!(approval_queue.is_empty().await, "{} must not be gated", path.display());
                continue;
            }

            let queue = approval_queue.clone();
            let mut rx = approval_queue.event_tx.subscribe();
            let approver = tokio::spawn(async move {
                let event = rx.recv().await.expect("approval event");
                queue
                    .resolve(&event.approval_id, ApprovalDecision::Approve)
                    .await;
            });
            let result = registry
                .execute_call(&call, &ctx)
                .await
                .expect("approved write proceeds");
            assert!(result.success);
            assert!(ran.load(Ordering::SeqCst));
            approver.await.expect("approver task");
        }
    }

    /// A per-agent allowlist hides the unreachable tools from the advertised
    /// set *and* refuses a call that names one anyway. Hiding alone is not
    /// enough: the model can still emit a tool call from its own priors.
    #[tokio::test]
    async fn an_agent_allowlist_hides_and_refuses_everything_else() {
        let ran = Arc::new(AtomicBool::new(false));
        let mut registry = ToolRegistry::new();
        registry.register(spy("file_read", ran.clone()));
        registry.register(spy("shell", ran.clone()));

        let ctx = ToolContext::new("u", "conv1").with_allowed_tools(vec!["file_read".to_string()]);

        let offered: Vec<String> = registry
            .get_available(&ctx)
            .into_iter()
            .map(|d| d.name)
            .collect();
        assert!(offered.contains(&"file_read".to_string()), "got {offered:?}");
        assert!(!offered.contains(&"shell".to_string()), "got {offered:?}");

        let err = registry
            .execute_call(&call("shell"), &ctx)
            .await
            .expect_err("a tool outside the allowlist must not run");
        assert!(err.to_string().contains("tool allowlist"), "got {err}");

        // The allowlisted tool is unaffected.
        let result = registry
            .execute_call(&call("file_read"), &ctx)
            .await
            .expect("an allowlisted tool runs");
        assert!(result.success);
    }

    /// No allowlist means no narrowing — every registered tool stays reachable.
    #[tokio::test]
    async fn no_allowlist_leaves_the_toolset_whole() {
        let ran = Arc::new(AtomicBool::new(false));
        let mut registry = ToolRegistry::new();
        registry.register(spy("shell", ran.clone()));

        let ctx = ToolContext::new("u", "conv1");
        assert!(ctx.permits_tool("shell"));
        let result = registry
            .execute_call(&call("shell"), &ctx)
            .await
            .expect("runs");
        assert!(result.success);
    }

    /// An empty allowlist is an unconfigured field, not a lockout.
    #[test]
    fn an_empty_allowlist_means_not_narrowed() {
        let ctx = ToolContext::new("u", "conv1").with_allowed_tools(vec![]);
        assert!(ctx.allowed_tools.is_none());
        assert!(ctx.permits_tool("anything"));
    }

    #[tokio::test]
    async fn plan_mode_hides_and_refuses_everything_not_read_only() {
        let ran = Arc::new(AtomicBool::new(false));
        let mut registry = ToolRegistry::new().with_permissions(perms(PermissionMode::Plan, false));
        registry.register(spy("mutator", ran.clone()));
        registry.register(read_only_declared("reader"));

        let ctx = ToolContext::new("u", "conv1");

        // Advertisement: the mutator is gone from the offered toolset.
        let offered: Vec<String> = registry
            .get_available(&ctx)
            .into_iter()
            .map(|d| d.name)
            .collect();
        assert!(!offered.contains(&"mutator".to_string()), "got {offered:?}");
        assert!(offered.contains(&"reader".to_string()));

        // Backstop: a call that slips through is denied with the plan message.
        let err = registry
            .execute_call(&call("mutator"), &ctx)
            .await
            .expect_err("plan mode denies a mutating call");
        assert!(err.to_string().contains("plan mode"), "got {err}");
        assert!(!ran.load(Ordering::SeqCst));

        // And the read-only tool still runs.
        let result = registry
            .execute_call(&call("reader"), &ctx)
            .await
            .expect("read-only tools run in plan mode");
        assert!(result.success);
    }

    #[tokio::test]
    async fn accept_edits_pre_approves_write_category_tools() {
        let ran = Arc::new(AtomicBool::new(false));
        let approval_queue = Arc::new(ApprovalQueue::new());
        let mut registry = ToolRegistry::new()
            .with_approval_queue(approval_queue.clone())
            .with_permissions(perms(PermissionMode::AcceptEdits, false));
        registry.register(Box::new(DeclaredTool {
            name: "writer_declared".to_string(),
            caps: ToolCapabilities {
                requires_approval: true,
                categories: vec!["file".to_string(), "write".to_string()],
                ..Default::default()
            },
        }));

        let ctx = ToolContext::new("u", "conv1");
        let result = registry
            .execute_call(&call("writer_declared"), &ctx)
            .await
            .expect("accept_edits pre-approves write-category tools");
        assert!(result.success);
        assert!(approval_queue.is_empty().await, "nothing submitted under accept_edits");
    }

    #[tokio::test]
    async fn bypass_needs_the_config_flag_and_hooks_still_win() {
        let ran = Arc::new(AtomicBool::new(false));
        let approval_queue = Arc::new(ApprovalQueue::new());
        // allow_bypass = false: bypass behaves as default.
        let runtime = Arc::new(PermissionsRuntime::from_config(&PermissionsConfig {
            mode: PermissionMode::Bypass,
            allow_bypass: false,
            ..Default::default()
        }));
        runtime.set_session_mode("conv1", Some(PermissionMode::Bypass));
        let mut registry = ToolRegistry::new()
            .with_approval_queue(approval_queue.clone())
            .with_permissions(runtime);
        registry.register(approval_spy("spy", ran.clone()));
        let ctx = ToolContext::new("u", "conv1")
            .with_ask_queue(Arc::new(crate::tools::ask_user::AskQueue::new()));

        let mut rx = approval_queue.event_tx.subscribe();
        let queue = approval_queue.clone();
        let approver = tokio::spawn(async move {
            let event = rx.recv().await.expect("fallback still asks");
            queue
                .resolve(&event.approval_id, ApprovalDecision::Approve)
                .await;
        });
        let result = registry
            .execute_call(&call("spy"), &ctx)
            .await
            .expect("without allow_bypass, bypass == default: approval flow runs");
        assert!(result.success);
        approver.await.expect("approver task");

        // Flip the flag: now the same call runs without any approval.
        registry.permissions().reload(&PermissionsConfig {
            mode: PermissionMode::Bypass,
            allow_bypass: true,
            ..Default::default()
        });
        let result = registry
            .execute_call(&call("spy"), &ctx)
            .await
            .expect("bypass skips the approval flow once allowed");
        assert!(result.success);
        assert!(approval_queue.is_empty().await, "bypass must not submit approvals");

        // But an explicit hook Deny still blocks under bypass.
        registry.set_hooks(
            ToolHooks::new().policy(|_, _, _| async {
                ToolPolicyDecision::Deny { reason: "hook denial".into() }
            }),
        );
        let err = registry
            .execute_call(&call("spy"), &ctx)
            .await
            .expect_err("hook deny wins under bypass");
        assert!(err.to_string().contains("hook denial"), "got {err}");
    }

    #[tokio::test]
    async fn a_session_mode_override_drives_the_gate() {
        let ran = Arc::new(AtomicBool::new(false));
        // Gateway default plan; this session overridden to default mode.
        let runtime = Arc::new(PermissionsRuntime::from_config(&PermissionsConfig {
            mode: PermissionMode::Plan,
            ..Default::default()
        }));
        runtime.set_session_mode("conv1", Some(PermissionMode::Default));
        let mut registry = ToolRegistry::new().with_permissions(runtime);
        registry.register(spy("mutator", ran.clone()));

        let result = registry
            .execute_call(&call("mutator"), &ToolContext::new("u", "conv1"))
            .await
            .expect("the session override exits plan mode for this session");
        assert!(result.success);
    }

    /// An agent narrowed to `plan` is refused writers even while the gateway
    /// runs `default` — and they are not advertised either, because the
    /// advertised-toolset filter composes the same mode.
    #[tokio::test]
    async fn an_agents_plan_mode_is_composed_into_the_gate_and_the_toolset() {
        let mut registry =
            ToolRegistry::new().with_permissions(perms(PermissionMode::Default, false));
        registry.register(read_only_declared("reader"));
        registry.register(Box::new(DeclaredTool {
            name: "writer".into(),
            caps: ToolCapabilities::default(),
        }));

        let plan = crate::tools::AgentPermissions {
            mode: Some(PermissionMode::Plan),
            deny: Vec::new(),
            ask: Vec::new(),
        };
        let ctx = ToolContext::new("u", "conv1").with_agent_permissions(plan);

        let advertised: Vec<String> = registry
            .get_available(&ctx)
            .into_iter()
            .map(|d| d.name)
            .collect();
        assert!(advertised.contains(&"reader".to_string()));
        assert!(
            !advertised.contains(&"writer".to_string()),
            "an agent in plan mode is not offered writers: {advertised:?}"
        );

        let err = registry
            .execute_call(&call("writer"), &ctx)
            .await
            .expect_err("and naming it anyway is refused");
        assert!(err.to_string().contains("plan mode"), "got {err}");

        // The same agent outside plan mode gets the writer's call through the
        // gate (no approval needed: this registry asks nobody), which proves
        // the refusal above came from the agent's narrowing and not from the
        // tool.
        let plain = ToolContext::new("u", "conv1");
        assert!(registry
            .get_available(&plain)
            .iter()
            .any(|d| d.name == "writer"));
    }

    /// The same tool is advertised to a `default` agent and refused to a
    /// `plan` one on the same registry — the per-agent half is per *context*,
    /// not per process.
    #[tokio::test]
    async fn the_agent_narrowing_does_not_leak_into_another_agent() {
        let registry = ToolRegistry::new().with_permissions(perms(PermissionMode::Default, false));
        // (No tool bodies needed: `get_available` reads the registered set.)
        let mut registry = registry;
        registry.register(Box::new(DeclaredTool {
            name: "writer".into(),
            caps: ToolCapabilities::default(),
        }));

        let plan_ctx = ToolContext::new("alice", "conv-a").with_agent_permissions(
            crate::tools::AgentPermissions {
                mode: Some(PermissionMode::Plan),
                deny: Vec::new(),
                ask: Vec::new(),
            },
        );
        let open_ctx = ToolContext::new("bob", "conv-b");

        let has = |ctx: &ToolContext| {
            registry
                .get_available(ctx)
                .iter()
                .any(|d| d.name == "writer")
        };
        assert!(!has(&plan_ctx), "alice is read-only");
        assert!(has(&open_ctx), "bob is untouched");
    }

    /// A `Deny` from a policy hook must block a buffered `execute_call`
    /// before the tool body runs.
    #[tokio::test]
    async fn test_execute_call_runs_policy_and_blocks() {
        let ran = Arc::new(AtomicBool::new(false));
        let mut registry =
            ToolRegistry::new().with_hooks(ToolHooks::new().policy(|name, _args, _ctx| {
                let name = name.to_string();
                async move {
                    if name == "spy" {
                        ToolPolicyDecision::Deny {
                            reason: "blocked-by-policy".into(),
                        }
                    } else {
                        ToolPolicyDecision::Allow
                    }
                }
            }));
        registry.register(spy("spy", ran.clone()));

        let err = registry
            .execute_call(&call("spy"), &ToolContext::default())
            .await
            .expect_err("should be denied");
        assert!(err.to_string().contains("blocked-by-policy"), "err: {}", err);
        assert!(!ran.load(Ordering::SeqCst), "tool body must not run when denied");
    }

    /// A guardian that rejects a call denies it outright — nobody is asked,
    /// and the body never runs.
    #[tokio::test]
    async fn a_guardian_rejection_denies_without_asking_a_human() {
        let ran = Arc::new(AtomicBool::new(false));
        let approval_queue = Arc::new(ApprovalQueue::new());
        let guardian = Arc::new(crate::tools::guardian::Guardian::new(
            Arc::new(crate::providers::mock::MockProvider::new().with_responses(vec![
                crate::providers::Message::assistant(
                    r#"{"allow": false, "reason": "writes outside the workspace"}"#,
                ),
            ])),
            None,
        ));
        let mut registry = ToolRegistry::new()
            .with_approval_queue(approval_queue.clone())
            .with_guardian(guardian);
        registry.register(approval_spy("spy", ran.clone()));

        let ctx = askable_context();
        let err = registry
            .execute_call(&call("spy"), &ctx)
            .await
            .expect_err("a refused call does not reach the human");
        assert!(err.to_string().contains("refused by the guardian"), "err: {err}");
        assert!(err.to_string().contains("writes outside the workspace"), "the reason travels");
        assert!(!ran.load(Ordering::SeqCst), "the tool body must not run");
        assert!(
            pending_message(&approval_queue).await.is_none(),
            "nobody was asked — the queue stayed empty"
        );
    }

    /// A passing review does not let the call through: the human still
    /// decides, now with the reviewer's reason in front of them.
    #[tokio::test]
    async fn a_passing_review_annotates_the_approval_rather_than_granting_it() {
        let ran = Arc::new(AtomicBool::new(false));
        let approval_queue = Arc::new(ApprovalQueue::new());
        // One canned reply, not two: `execute_call` evaluates the policy twice
        // for a single call, and the guardian's memo is what keeps that from
        // being two model calls — so a second reply would never be asked for.
        let provider = Arc::new(crate::providers::mock::MockProvider::new().with_responses(vec![
            crate::providers::Message::assistant(
                r#"{"allow": true, "reason": "an ordinary read"}"#,
            ),
        ]));
        let guardian = Arc::new(crate::tools::guardian::Guardian::new(provider, None));
        let mut registry = ToolRegistry::new()
            .with_approval_queue(approval_queue.clone())
            .with_guardian(guardian);
        registry.register(approval_spy("spy", ran.clone()));

        let ctx = askable_context();
        // The call suspends on the queue. Answer it from the outside so the
        // test ends; the assertion is about what the human was shown.
        let decider = tokio::spawn({
            let queue = Arc::clone(&approval_queue);
            async move {
                for _ in 0..200 {
                    if let Some(message) = pending_message(&queue).await {
                        assert!(
                            message.contains("guardian"),
                            "the review travels into the prompt: {message}"
                        );
                        assert!(
                            message.contains("an ordinary read"),
                            "with the reviewer's reason: {message}"
                        );
                        return true;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                false
            }
        });

        let _ =
            tokio::time::timeout(Duration::from_secs(5), registry.execute_call(&call("spy"), &ctx))
                .await;
        let saw_it = decider.await.expect("decider task");
        assert!(saw_it, "the approval reached the queue with the review attached");
    }

    /// No opinion — an unreachable provider — leaves the approval exactly as
    /// it would have been. The reviewer failing must not fail the call.
    #[tokio::test]
    async fn a_guardian_that_cannot_answer_leaves_the_approval_alone() {
        let ran = Arc::new(AtomicBool::new(false));
        let approval_queue = Arc::new(ApprovalQueue::new());
        let provider =
            Arc::new(crate::providers::mock::MockProvider::new().with_error_callback(|_| {
                Some(crate::error::SyscityError::Internal("reviewer is down".into()))
            }));
        let guardian = Arc::new(crate::tools::guardian::Guardian::new(provider, None));
        let mut registry = ToolRegistry::new()
            .with_approval_queue(approval_queue.clone())
            .with_guardian(guardian);
        registry.register(approval_spy("spy", ran.clone()));

        let ctx = askable_context();
        let queued = tokio::spawn({
            let queue = Arc::clone(&approval_queue);
            async move {
                for _ in 0..200 {
                    if let Some(message) = pending_message(&queue).await {
                        return message;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                String::new()
            }
        });

        let _ =
            tokio::time::timeout(Duration::from_secs(5), registry.execute_call(&call("spy"), &ctx))
                .await;
        let message = queued.await.expect("queue watcher");
        assert!(!message.is_empty(), "the approval was still queued");
        assert!(!message.contains("guardian"), "and carries no opinion: {message}");
    }

    /// A context where a human is present to answer, so `requires_approval`
    /// routes to the queue rather than failing closed. (`system` as the user
    /// would mark it a cron/heartbeat context with nobody to ask.)
    fn askable_context() -> ToolContext {
        ToolContext::new("user1", "conv-guardian")
            .with_ask_queue(Arc::new(crate::tools::ask_user::AskQueue::new()))
    }

    /// The approval waiting on a queue, if one is.
    async fn pending_message(queue: &ApprovalQueue) -> Option<String> {
        queue
            .list_pending(Default::default())
            .await
            .first()
            .map(|summary| summary.message.clone())
    }

    /// A `requires_approval` tool with no policy hooks and nobody to ask
    /// fails closed through `execute_call`: denied, with the body never run.
    ///
    /// The pre-approval path for unattended work is a `[permissions].allow`
    /// rule — the tool must not silently run just because the question has
    /// no one to put to. The other half is
    /// [`test_execute_call_requires_approval_asks_when_someone_can_answer`].
    #[tokio::test]
    async fn test_execute_call_requires_approval_without_a_human_denies() {
        let ran = Arc::new(AtomicBool::new(false));
        let mut registry = ToolRegistry::new(); // no hooks
        registry.register(approval_spy("spy", ran.clone()));

        let err = registry
            .execute_call(&call("spy"), &ToolContext::default())
            .await
            .expect_err("requires_approval with no human present must fail closed");
        assert!(err.to_string().contains("no human is present"), "err: {err}");
        assert!(
            err.to_string().contains("[permissions].allow"),
            "the deny must name the pre-approval path, err: {err}"
        );
        assert!(!ran.load(Ordering::SeqCst), "the tool body must not run");
    }

    /// The internal-caller shape: a desktop adapter calling another
    /// `requires_approval` tool through `ToolContext::default()`.
    ///
    /// `platform_macos` drives the screen by calling `applescript` and
    /// `macos_desktop_control` through the registry with a default context —
    /// its own approval was already granted one level up, and the inner call is
    /// the adapter's plumbing rather than a fresh request from a model. If that
    /// default context is read as "a background context with nobody to ask",
    /// every `computer.run` step on macOS is denied by the gate it just passed,
    /// and the whole engine silently stops working.
    ///
    /// So the distinction this asserts is real and must not regress: a default
    /// context is *not* a "nobody is present" context. It has no `system` user
    /// and no `cron:`/`goal_` conversation, which is what marks the unattended
    /// shapes.
    #[tokio::test]
    async fn an_internal_adapter_call_is_not_treated_as_unattended() {
        let ctx = ToolContext::default();
        assert!(
            !crate::tools::ask_user::can_ask_a_human(&ctx),
            "a default context has no ask queue — it cannot prompt"
        );
        assert!(
            crate::tools::ask_user::background_context_reason(&ctx).is_none(),
            "but it is not a background context either: nothing about it says nobody is present"
        );
    }

    /// The macOS adapter's own call path, exercised as it really runs.
    ///
    /// `platform_macos` drives the screen by calling `applescript` and
    /// `macos_desktop_control` through the gateway's registry with
    /// `ToolContext::default()`. Both now advertise `requires_approval`, so
    /// whether `computer.run` works at all depends on what that default context
    /// gets back from the gate.
    ///
    /// The answer is a `Deny` naming the pre-approval path — not a prompt, and
    /// not a five-minute wait. `can_ask_a_human` needs an ask queue to put a
    /// question on, and a default context has none, so the fallback fails
    /// closed exactly as it does for cron. (An approval *queue* being present
    /// is not the test: the question has no channel to reach a person.)
    ///
    /// This test exists to pin that shape, because it is the reason a
    /// `computer.run` step cannot be left to inherit the gate: the adapter must
    /// hand its inner calls a context that says where the permission came from,
    /// or every step is refused by the gate the run just passed.
    #[tokio::test]
    async fn an_internal_adapter_call_with_a_default_context_is_denied_today() {
        let ran = Arc::new(AtomicBool::new(false));
        // The gateway's registry does carry an approval queue, so this is the
        // production shape rather than the barest one.
        let mut registry = ToolRegistry::new().with_approval_queue(Arc::new(ApprovalQueue::new()));
        registry.register(approval_spy("applescript", ran.clone()));

        let call = FunctionCall {
            name: "applescript".to_string(),
            arguments:
                serde_json::json!({ "script": "tell application \"Calculator\" to activate" })
                    .to_string(),
        };

        // A short cap: a deny returns at once, while a regression that submitted
        // to the queue would sit on the five-minute timeout and read as a hang.
        let outcome = tokio::time::timeout(
            Duration::from_secs(5),
            registry.execute_call(&call, &ToolContext::default()),
        )
        .await
        .expect("a default context must not wait on an approval it cannot ask for");

        let err = outcome.expect_err("today the adapter's inner call is refused");
        assert!(err.to_string().contains("no human is present"), "err: {err}");
        assert!(!ran.load(Ordering::SeqCst), "the tool body must not have run");
    }

    /// The fix for the adapter path: an inner desktop call inherits the
    /// approval its caller already obtained, instead of being refused by the
    /// gate that caller just passed.
    ///
    /// This is the shape `platform_macos` really uses — a bare
    /// `ToolContext::default()` with no ask queue — so without inheritance
    /// every `computer.run` step on macOS is denied and the engine cannot move
    /// the mouse at all.
    #[tokio::test]
    async fn an_inner_desktop_call_inherits_the_callers_approval() {
        let ran = Arc::new(AtomicBool::new(false));
        let mut registry = ToolRegistry::new().with_approval_queue(Arc::new(ApprovalQueue::new()));
        registry.register(approval_spy("applescript", ran.clone()));

        let call = FunctionCall {
            name: "applescript".to_string(),
            arguments: serde_json::json!({ "script": "return 6*7" }).to_string(),
        };

        // Exactly the adapter's context: default, no queue, no identity.
        let ctx = ToolContext::default();
        let grant = crate::tools::DesktopGrant::new("computer.run", "");

        let outcome = tokio::time::timeout(
            Duration::from_secs(5),
            crate::tools::with_desktop_grant(grant, registry.execute_call(&call, &ctx)),
        )
        .await
        .expect("inheriting an approval must not wait on anything");

        let result = outcome.expect("the inner call must run under the inherited approval");
        assert!(result.success, "the body ran: {:?}", result.output);
        assert!(ran.load(Ordering::SeqCst), "the tool body must actually have run");
    }

    /// An inherited allow is a permission being reused, so it must leave a
    /// trace. Without one, a run that clicked a hundred times reads in the log
    /// as a hundred ordinary invocations and nobody can tell it acted on a
    /// screen without asking.
    #[tokio::test]
    async fn an_inherited_approval_is_recorded_with_its_provenance() {
        let audit = Arc::new(crate::security::runtime_audit::RuntimeAuditLog::with_capacity(100));
        let ran = Arc::new(AtomicBool::new(false));
        let mut registry = ToolRegistry::new()
            .with_approval_queue(Arc::new(ApprovalQueue::new()))
            .with_audit_log(audit.clone());
        registry.register(approval_spy("applescript", ran.clone()));

        let call = FunctionCall {
            name: "applescript".to_string(),
            arguments: "{}".to_string(),
        };
        let outcome = crate::tools::with_desktop_grant(
            crate::tools::DesktopGrant::new("computer.run", "conv-a"),
            registry.execute_call(&call, &ToolContext::default()),
        )
        .await;
        assert!(outcome.is_ok(), "the inner call runs: {outcome:?}");

        let entries = audit.recent(50).await;
        let inherited = entries.iter().find(|e| {
            e.details
                .as_ref()
                .and_then(|d| d.get("kind"))
                .and_then(|k| k.as_str())
                == Some("inherited_approval")
        });
        let entry = inherited.expect("an inherited allow must be in the audit log");
        assert!(
            entry.description.contains("computer.run"),
            "the entry names whose approval it was: {}",
            entry.description
        );
        assert!(
            entry.description.contains("conv-a"),
            "the entry names the conversation it came from: {}",
            entry.description
        );
    }

    /// The grant is a permission for *desktop* calls in *that* conversation —
    /// not a blanket bypass. A model calling a tool directly, or a grant lifted
    /// into another conversation, still gets the ordinary refusal.
    #[tokio::test]
    async fn an_inherited_grant_does_not_cover_other_tools_or_conversations() {
        let mut registry = ToolRegistry::new().with_approval_queue(Arc::new(ApprovalQueue::new()));

        // A tool that is not one the adapter must reach for a screen.
        let ran = Arc::new(AtomicBool::new(false));
        registry.register(approval_spy("not_a_desktop_tool", ran.clone()));

        let call = FunctionCall {
            name: "not_a_desktop_tool".to_string(),
            arguments: "{}".to_string(),
        };
        let ctx = ToolContext::default();
        let grant = crate::tools::DesktopGrant::new("computer.run", "");

        let err =
            crate::tools::with_desktop_grant(grant.clone(), registry.execute_call(&call, &ctx))
                .await
                .expect_err("a grant must not become a bypass for unrelated tools");
        assert!(err.to_string().contains("no human is present"), "err: {err}");
        assert!(!ran.load(Ordering::SeqCst));

        // And a desktop tool, but the grant belongs to another conversation.
        let ran = Arc::new(AtomicBool::new(false));
        let mut registry = ToolRegistry::new().with_approval_queue(Arc::new(ApprovalQueue::new()));
        registry.register(approval_spy("applescript", ran.clone()));
        let call = FunctionCall {
            name: "applescript".to_string(),
            arguments: "{}".to_string(),
        };
        let other_conversation = ToolContext::new("user", "conv-b");
        let err = crate::tools::with_desktop_grant(
            crate::tools::DesktopGrant::new("computer.run", "conv-a"),
            registry.execute_call(&call, &other_conversation),
        )
        .await
        .expect_err("a grant from one conversation must not authorise another");
        assert!(err.to_string().contains("no human is present"), "err: {err}");
    }

    /// The same tool, in a background context (cron/heartbeat/delegation),
    /// fails closed too — fast, not after the five-minute approval timeout —
    /// and submits nothing to the approval queue.
    #[tokio::test]
    async fn test_execute_call_requires_approval_denies_in_a_background_context() {
        let ran = Arc::new(AtomicBool::new(false));
        let approval_queue = Arc::new(ApprovalQueue::new());
        let mut registry = ToolRegistry::new().with_approval_queue(approval_queue.clone());
        registry.register(approval_spy("spy", ran.clone()));

        let ctx = ToolContext::new("system", "cron:job-1")
            .with_ask_queue(Arc::new(crate::tools::ask_user::AskQueue::new()));

        // A five-second cap: the deny returns at once; a regression that
        // submits instead would sit on the five-minute approval timeout and
        // look like a hang.
        let err =
            tokio::time::timeout(Duration::from_secs(5), registry.execute_call(&call("spy"), &ctx))
                .await
                .expect("a background context must not wait on an approval")
                .expect_err("background contexts fail closed for requires_approval tools");

        assert!(err.to_string().contains("no human is present"), "err: {err}");
        assert!(!ran.load(Ordering::SeqCst), "the tool body must not run");
        assert!(
            approval_queue.is_empty().await,
            "no approval should have been submitted for a background context"
        );
    }

    /// With both a question channel and an interactive context, the same tool is
    /// gated: the call reaches the approval queue and only runs once approved.
    #[tokio::test]
    async fn test_execute_call_requires_approval_asks_when_someone_can_answer() {
        let ran = Arc::new(AtomicBool::new(false));
        let approval_queue = Arc::new(ApprovalQueue::new());
        let mut registry = ToolRegistry::new().with_approval_queue(approval_queue.clone());
        registry.register(approval_spy("spy", ran.clone()));

        let ctx = ToolContext::new("user1", "conv1")
            .with_ask_queue(Arc::new(crate::tools::ask_user::AskQueue::new()));

        // Approve the first request the way a UI does.
        let mut rx = approval_queue.event_tx.subscribe();
        let queue = approval_queue.clone();
        let approver = tokio::spawn(async move {
            let event = rx.recv().await.expect("approval event");
            queue
                .resolve(&event.approval_id, ApprovalDecision::Approve)
                .await;
        });

        let result = registry
            .execute_call(&call("spy"), &ctx)
            .await
            .expect("approved call should execute");
        assert!(result.success);
        assert!(ran.load(Ordering::SeqCst), "the tool must run once the approval is given");
        approver.await.expect("approver task");
    }

    /// A policy hook that returns plain `Allow` carries no authority: it did
    /// not claim the call, so the `requires_approval` fallback still gates.
    /// (Before the AllowByHook split, *any* installed policy hook silently
    /// disabled the fallback for *every* tool.)
    #[tokio::test]
    async fn a_plain_allow_hook_does_not_disarm_the_fallback() {
        let ran = Arc::new(AtomicBool::new(false));
        let approval_queue = Arc::new(ApprovalQueue::new());
        let mut registry = ToolRegistry::new()
            .with_approval_queue(approval_queue.clone())
            .with_hooks(ToolHooks::new().policy(|_, _, _| async { ToolPolicyDecision::Allow }));
        registry.register(approval_spy("spy", ran.clone()));
        let ctx = ToolContext::new("user1", "conv1")
            .with_ask_queue(Arc::new(crate::tools::ask_user::AskQueue::new()));

        let mut rx = approval_queue.event_tx.subscribe();
        let queue = approval_queue.clone();
        let approver = tokio::spawn(async move {
            let event = rx.recv().await.expect("the fallback must still ask");
            queue
                .resolve(&event.approval_id, ApprovalDecision::Approve)
                .await;
        });

        let result = registry
            .execute_call(&call("spy"), &ctx)
            .await
            .expect("approved call runs");
        assert!(result.success);
        approver.await.expect("approver task");
    }

    /// A hook that matched the call and explicitly allowed it
    /// (`AllowByHook`) is authoritative: the fallback yields and the tool
    /// runs without an approval round-trip.
    #[tokio::test]
    async fn an_authoritative_hook_allow_disarms_the_fallback() {
        let ran = Arc::new(AtomicBool::new(false));
        let approval_queue = Arc::new(ApprovalQueue::new());
        let mut registry = ToolRegistry::new()
            .with_approval_queue(approval_queue.clone())
            .with_hooks(
                ToolHooks::new().policy(|_, _, _| async { ToolPolicyDecision::AllowByHook }),
            );
        registry.register(approval_spy("spy", ran.clone()));

        let result = registry
            .execute_call(&call("spy"), &ToolContext::new("user1", "conv1"))
            .await
            .expect("an authoritative hook allow runs the tool directly");
        assert!(result.success);
        assert!(ran.load(Ordering::SeqCst));
        assert!(
            approval_queue.is_empty().await,
            "no approval should be requested when a hook claimed the call"
        );
    }

    /// An authoritative hook allow yields to an operator `ask` rule: the
    /// rule is an override, not an opinion.
    #[tokio::test]
    async fn an_ask_rule_beats_an_authoritative_hook_allow() {
        let ran = Arc::new(AtomicBool::new(false));
        let approval_queue = Arc::new(ApprovalQueue::new());
        let mut registry = ToolRegistry::new()
            .with_approval_queue(approval_queue.clone())
            .with_hooks(
                ToolHooks::new().policy(|_, _, _| async { ToolPolicyDecision::AllowByHook }),
            );
        registry.register(approval_spy("spy", ran.clone()));
        registry.permissions().reload(&PermissionsConfig {
            ask: vec!["spy".to_string()],
            ..Default::default()
        });
        let ctx = ToolContext::new("user1", "conv1")
            .with_ask_queue(Arc::new(crate::tools::ask_user::AskQueue::new()));

        let mut rx = approval_queue.event_tx.subscribe();
        let queue = approval_queue.clone();
        let approver = tokio::spawn(async move {
            let event = rx
                .recv()
                .await
                .expect("the ask rule must route to approval");
            assert!(event.message.contains("ask rule"), "got: {}", event.message);
            queue
                .resolve(&event.approval_id, ApprovalDecision::Approve)
                .await;
        });

        let result = registry
            .execute_call(&call("spy"), &ctx)
            .await
            .expect("approved call runs");
        assert!(result.success);
        approver.await.expect("approver task");
    }

    /// `NeedsApproval` from a policy hook must delegate to the full
    /// `execute()` approval flow: a submitted request gets approved and the
    /// tool runs.
    #[tokio::test]
    async fn test_execute_call_needs_approval_delegates_to_approval_queue() {
        let ran = Arc::new(AtomicBool::new(false));
        let approval_queue = Arc::new(ApprovalQueue::new());
        let queue = approval_queue.clone();
        let mut registry = ToolRegistry::new()
            .with_approval_queue(approval_queue.clone())
            .with_hooks(ToolHooks::new().policy(|name, _args, _ctx| {
                let name = name.to_string();
                async move {
                    if name == "spy" {
                        ToolPolicyDecision::NeedsApproval {
                            approval_id: "req-1".into(),
                            tool_name: name,
                            args: serde_json::json!({}),
                            risk_level: crate::tools::approval::RiskLevel::High,
                            requested_by: "user1".into(),
                            message: "needs approval".into(),
                        }
                    } else {
                        ToolPolicyDecision::Allow
                    }
                }
            }));
        registry.register(spy("spy", ran.clone()));

        // Auto-approve the first submitted request.
        let mut rx = approval_queue.event_tx.subscribe();
        let approver = tokio::spawn(async move {
            let event = rx.recv().await.expect("approval event");
            queue
                .resolve(&event.approval_id, ApprovalDecision::Approve)
                .await;
        });

        let result = registry
            .execute_call(&call("spy"), &ToolContext::default())
            .await
            .expect("approved call should execute");
        assert!(result.success);
        assert!(ran.load(Ordering::SeqCst), "tool must run after approval");
        approver.await.expect("approver task");
    }

    // ── capability tiers ──────────────────────────────────────────────────

    fn tiering_registry() -> (ToolRegistry, Arc<crate::tools::tiering::ToolTiering>, Arc<AtomicBool>)
    {
        let ran = Arc::new(AtomicBool::new(false));
        let mut registry = ToolRegistry::new();
        registry.register(spy("core_tool", ran.clone()));
        registry.register(spy("grouped_tool", ran.clone()));
        registry
            .tiering()
            .declare(vec![crate::tools::tiering::ToolGroup {
                set_id: "fake".to_string(),
                id: "fake.group".to_string(),
                about: "the grouped tools".to_string(),
                tools: vec!["grouped_tool".to_string()],
                open: false,
            }]);
        let tiering = registry.tiering();
        (registry, tiering, ran)
    }

    /// A dormant tool is not advertised — that is the whole saving — but it is
    /// still registered and still found by name.
    #[tokio::test]
    async fn a_dormant_tool_is_not_advertised_but_still_runs() {
        let (registry, tiering, ran) = tiering_registry();
        let ctx = ToolContext::default();

        let advertised: Vec<String> = registry
            .get_available(&ctx)
            .into_iter()
            .map(|def| def.name)
            .collect();
        assert!(advertised.contains(&"core_tool".to_string()), "{advertised:?}");
        assert!(!advertised.contains(&"grouped_tool".to_string()), "{advertised:?}");

        assert!(registry.has("grouped_tool"), "hiding a schema is not deregistering");
        let result = registry
            .execute_call(&call("grouped_tool"), &ctx)
            .await
            .expect("a named tool still runs");
        assert!(result.success);
        assert!(ran.load(Ordering::SeqCst));

        // And opening the group puts it back in the advertisement.
        tiering.open("fake.group").expect("group exists");
        let advertised: Vec<String> = registry
            .get_available(&ctx)
            .into_iter()
            .map(|def| def.name)
            .collect();
        assert!(advertised.contains(&"grouped_tool".to_string()), "{advertised:?}");
    }

    /// `declare_tiers` reads the sets, not the registry, so a set that names no
    /// groups must leave its tools visible — otherwise every platform set that
    /// has not opted in would silently disappear.
    fn sets() -> Vec<Box<dyn crate::computer::platform::PlatformToolSet>> {
        vec![
            Box::new(FakeSet {
                id: "plain",
                groups: &[],
                core: &[],
            }),
            Box::new(FakeSet {
                id: "tiered",
                groups: &[crate::computer::platform::ToolGroupSpec {
                    id: "tiered.group",
                    about: "some",
                    tools: &["tiered_b"],
                }],
                core: &["tiered_a"],
            }),
        ]
    }

    struct FakeSet {
        id: &'static str,
        groups: &'static [crate::computer::platform::ToolGroupSpec],
        core: &'static [&'static str],
    }

    impl crate::computer::platform::PlatformToolSet for FakeSet {
        fn id(&self) -> &str {
            self.id
        }
        fn name(&self) -> &str {
            self.id
        }
        fn description(&self) -> &str {
            "fake"
        }
        fn constraints(&self) -> &crate::computer::platform::PlatformConstraints {
            static NONE: std::sync::OnceLock<crate::computer::platform::PlatformConstraints> =
                std::sync::OnceLock::new();
            NONE.get_or_init(Default::default)
        }
        fn tools(&self) -> Vec<BoxedTool> {
            vec![
                spy("plain_a", Arc::new(AtomicBool::new(false))),
                spy("plain_b", Arc::new(AtomicBool::new(false))),
            ]
        }
        fn core_tools(&self) -> &'static [&'static str] {
            self.core
        }
        fn tool_groups(&self) -> &'static [crate::computer::platform::ToolGroupSpec] {
            self.groups
        }
    }

    #[test]
    fn a_set_that_declares_no_groups_hides_nothing() {
        let registry = ToolRegistry::new();
        let sets = sets();
        let borrowed: Vec<&dyn crate::computer::platform::PlatformToolSet> =
            sets.iter().map(|set| set.as_ref()).collect();
        registry.declare_tiers(&borrowed);

        assert!(!registry.tiering().is_dormant("plain_a"));
        assert!(!registry.tiering().is_dormant("plain_b"));
        // The set that did declare: core stays, grouped waits.
        assert!(!registry.tiering().is_dormant("tiered_a"));
        assert!(registry.tiering().is_dormant("tiered_b"));
    }

    /// `NeedsApproval` with no approval queue must surface `execute()`'s
    /// error — proving the call delegated to the full approval flow rather
    /// than the ungated path.
    #[tokio::test]
    async fn test_execute_call_needs_approval_no_queue_errors() {
        let ran = Arc::new(AtomicBool::new(false));
        let mut registry =
            ToolRegistry::new().with_hooks(ToolHooks::new().policy(|_name, _args, _ctx| async {
                ToolPolicyDecision::NeedsApproval {
                    approval_id: "req-1".into(),
                    tool_name: "spy".into(),
                    args: serde_json::json!({}),
                    risk_level: crate::tools::approval::RiskLevel::High,
                    requested_by: "user1".into(),
                    message: "needs approval".into(),
                }
            }));
        registry.register(spy("spy", ran.clone()));

        let err = registry
            .execute_call(&call("spy"), &ToolContext::default())
            .await
            .expect_err("must delegate to execute() which fails without a queue");
        assert!(err.to_string().contains("no approval queue"), "err: {}", err);
        assert!(!ran.load(Ordering::SeqCst), "tool must not run");
    }

    /// A description override must replace the static description in every
    /// emitted `FunctionDefinition` (§十一).
    #[test]
    fn description_override_replaces_static_description() {
        let ran = Arc::new(AtomicBool::new(false));
        let mut registry = ToolRegistry::new();
        registry.register(spy("spy", ran));

        assert_eq!(registry.get_definitions()[0].description, "spy tool");

        registry.set_metadata(
            "spy",
            crate::tools::metadata::ToolDescriptionMeta::new(
                1,
                "renamed: reports what the spy tool does",
            ),
        );
        let def = registry
            .get_definitions()
            .into_iter()
            .find(|d| d.name == "spy")
            .expect("spy tool present");
        assert_eq!(def.description, "renamed: reports what the spy tool does");

        // `get_available` honors the override too.
        let ctx = ToolContext::default();
        let avail = registry
            .get_available(&ctx)
            .into_iter()
            .find(|d| d.name == "spy")
            .expect("spy tool available");
        assert_eq!(avail.description, "renamed: reports what the spy tool does");
    }

    /// The capture hook, end to end through the registry: a `file_write` while
    /// a checkpoint is open leaves the file's previous content recoverable.
    #[tokio::test]
    async fn a_checkpointed_write_keeps_what_it_replaces() {
        let dir = std::env::temp_dir().join(format!("syscity_cp_hook_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let file = dir.join("notes.txt");
        std::fs::write(&file, "original").expect("seed");

        let store = std::sync::Arc::new(crate::agent::checkpoints::CheckpointStore::new(
            dir.join("checkpoints"),
        ));
        // `file_write` normally asks a human first, and this test has none; the
        // allow rule is what a deployment that pre-approves it looks like.
        let mut registry = ToolRegistry::new()
            .with_checkpoints(store.clone())
            .with_permissions(perms(PermissionMode::Default, false));
        registry.permissions().reload(&PermissionsConfig {
            allow: vec!["file_write".to_string()],
            ..Default::default()
        });
        registry.register(Box::new(crate::tools::file::FileWriteTool::new()));
        let ctx = ToolContext::new("u", "conv1").with_workspace_root(&dir);

        // With no checkpoint open, nothing is kept — the feature costs nothing
        // until it is asked for.
        let write = |content: &str| FunctionCall {
            name: "file_write".to_string(),
            arguments: serde_json::json!({ "path": file.to_string_lossy(), "content": content })
                .to_string(),
        };
        registry
            .execute_call(&write("unrecorded"), &ctx)
            .await
            .expect("write");
        assert_eq!(std::fs::read_to_string(&file).expect("read"), "unrecorded");

        let checkpoint = store.begin("conv1", None).await.expect("begin");
        registry
            .execute_call(&write("changed"), &ctx)
            .await
            .expect("write");
        assert_eq!(std::fs::read_to_string(&file).expect("read"), "changed");

        // What the first write left behind is now the pre-image, not the
        // original: a checkpoint records from the moment it is opened.
        store
            .rollback("conv1", &checkpoint.id)
            .await
            .expect("rollback");
        assert_eq!(std::fs::read_to_string(&file).expect("read"), "unrecorded");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The breaker must self-heal. A degraded tool is hidden from `get()` and
    /// `get_available()`, so it can never execute and never record the success
    /// that would clear it. A cooldown makes it half-open again — a failing
    /// tool re-arms, a succeeding one closes the breaker.
    #[tokio::test]
    async fn a_degraded_tool_heals_after_the_cooldown() {
        let ran = Arc::new(AtomicBool::new(false));
        let mut registry = ToolRegistry::new().with_breaker_cooldown(Duration::from_millis(50));
        registry.register(spy("flaky", ran.clone()));
        let ctx = ToolContext::new("u", "conv1");

        for _ in 0..ToolRegistry::CIRCUIT_BREAKER_THRESHOLD {
            registry.record_failure("flaky");
        }
        assert!(registry.is_degraded("flaky"));
        // Hidden while cooling down: the model is no longer offered it.
        assert!(!registry.get_definitions().iter().any(|d| d.name == "flaky"));
        assert!(registry.get("flaky").is_none());

        // Half-open after the cooldown: the tool is advertised again, so a
        // call can actually reach it (this is the call that used to be
        // impossible).
        tokio::time::sleep(Duration::from_millis(70)).await;
        assert!(!registry.is_degraded("flaky"));
        assert!(registry.get("flaky").is_some());
        registry
            .execute_call(
                &FunctionCall {
                    name: "flaky".to_string(),
                    arguments: "{}".to_string(),
                },
                &ctx,
            )
            .await
            .expect("a half-open tool must run again");
        assert!(ran.load(Ordering::SeqCst), "the half-open probe reached the tool");

        // A success closes the breaker for good.
        registry.reset_failure("flaky");
        tokio::time::sleep(Duration::from_millis(70)).await;
        assert!(!registry.is_degraded("flaky"));
        assert!(registry.degraded_tools().is_empty());
    }

    /// A failure during the half-open window re-arms the cooldown rather than
    /// leaving the tool permanently open — one failed probe buys one more
    /// cooldown, not an eternity hidden.
    #[tokio::test]
    async fn a_failed_half_open_probe_re_arms_the_cooldown() {
        let mut registry = ToolRegistry::new().with_breaker_cooldown(Duration::from_millis(50));
        registry.register(spy("flaky", Arc::new(AtomicBool::new(false))));

        for _ in 0..ToolRegistry::CIRCUIT_BREAKER_THRESHOLD {
            registry.record_failure("flaky");
        }
        assert!(registry.is_degraded("flaky"));

        tokio::time::sleep(Duration::from_millis(70)).await;
        assert!(!registry.is_degraded("flaky"), "cooldown elapsed");

        // The probe fails; the tool is hidden again for a fresh window.
        registry.record_failure("flaky");
        assert!(registry.is_degraded("flaky"), "a failed probe re-arms the breaker");

        tokio::time::sleep(Duration::from_millis(70)).await;
        assert!(!registry.is_degraded("flaky"), "and it heals again afterwards");
    }

    // ── argument schema validation ───────────────────────────────────────

    /// A spy whose schema actually constrains its arguments.
    struct SchemaSpy {
        name: &'static str,
        ran: Arc<AtomicBool>,
    }

    #[async_trait::async_trait]
    impl Tool for SchemaSpy {
        fn name(&self) -> &str {
            self.name
        }
        fn description(&self) -> &str {
            "spy with a real schema"
        }
        fn parameters_schema(&self) -> Value {
            crate::tools::util::create_schema(
                "requires a path",
                serde_json::json!({
                    "path": { "type": "string", "description": "target" },
                    "limit": { "type": "integer", "description": "cap" }
                }),
                vec!["path"],
            )
        }
        async fn execute(
            &self,
            _args: Value,
            _ctx: &ToolContext,
        ) -> crate::Result<ToolExecutionResult> {
            self.ran.store(true, Ordering::SeqCst);
            Ok(ToolExecutionResult::success("ran"))
        }
    }

    #[tokio::test]
    async fn invalid_arguments_fail_before_the_tool_runs() {
        let mut registry = ToolRegistry::new();
        let ran = Arc::new(AtomicBool::new(false));
        registry.register(Box::new(SchemaSpy {
            name: "strict",
            ran: ran.clone(),
        }));

        let hallucinated = FunctionCall {
            name: "strict".to_string(),
            arguments: serde_json::json!({ "limit": 1 }).to_string(),
        };
        let err = registry
            .execute_call(&hallucinated, &ToolContext::new("u", "c"))
            .await
            .expect_err("schema violation must reject");
        let msg = err.to_string();
        assert!(msg.contains("missing required property `path`"), "{msg}");
        assert!(msg.contains("'strict'"), "{msg}");
        assert!(!ran.load(Ordering::SeqCst), "the tool body must not have run");
    }

    #[tokio::test]
    async fn valid_arguments_reach_the_tool_unchanged() {
        let mut registry = ToolRegistry::new();
        let ran = Arc::new(AtomicBool::new(false));
        registry.register(Box::new(SchemaSpy {
            name: "strict",
            ran: ran.clone(),
        }));

        let good = FunctionCall {
            name: "strict".to_string(),
            arguments: serde_json::json!({ "path": "a.rs", "limit": 5 }).to_string(),
        };
        let result = registry
            .execute_call(&good, &ToolContext::new("u", "c"))
            .await
            .expect("valid args pass");
        assert!(result.success);
        assert!(ran.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn schemas_the_validator_cannot_enforce_are_skipped_not_rejected() {
        struct ExoticTool;

        #[async_trait::async_trait]
        impl Tool for ExoticTool {
            fn name(&self) -> &str {
                "exotic"
            }
            fn description(&self) -> &str {
                "schema with keywords outside the supported subset"
            }
            fn parameters_schema(&self) -> Value {
                serde_json::json!({
                    "type": "object",
                    "properties": { "a": { "type": "string" } },
                    "oneOf": [{ "required": ["a"] }]
                })
            }
            async fn execute(
                &self,
                _args: Value,
                _ctx: &ToolContext,
            ) -> crate::Result<ToolExecutionResult> {
                Ok(ToolExecutionResult::success("ran"))
            }
        }

        let mut registry = ToolRegistry::new();
        registry.register(Box::new(ExoticTool));
        let call = FunctionCall {
            name: "exotic".to_string(),
            arguments: serde_json::json!({ "anything": true }).to_string(),
        };
        let result = registry
            .execute_call(&call, &ToolContext::new("u", "c"))
            .await
            .expect("unsupported schema is skipped, never a rejection");
        assert!(result.success);
    }

    // ── registration collision semantics ─────────────────────────────────

    #[tokio::test]
    async fn a_dynamic_tool_cannot_shadow_a_builtin() {
        let mut registry = ToolRegistry::new();
        let builtin_ran = Arc::new(AtomicBool::new(false));
        registry.register(spy("shell", builtin_ran.clone()));

        registry.register_dynamic(Arc::new(SpyTool {
            name: "shell",
            ran: Arc::new(AtomicBool::new(false)),
            requires_approval: false,
        }));

        // The built-in stays the one and only owner of the name.
        let available = registry.list();
        assert_eq!(
            available.iter().filter(|n| *n == "shell").count(),
            1,
            "no duplicate advertisement: {available:?}"
        );
        registry
            .execute_call(&call("shell"), &ToolContext::new("u", "c"))
            .await
            .expect("the built-in still runs");
        assert!(builtin_ran.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn a_dynamic_re_registration_replaces_the_earlier_instance() {
        let registry = ToolRegistry::new();
        let first = Arc::new(AtomicBool::new(false));
        let second = Arc::new(AtomicBool::new(false));
        registry.register_dynamic(Arc::new(SpyTool {
            name: "mcp_thing",
            ran: first,
            requires_approval: false,
        }));
        registry.register_dynamic(Arc::new(SpyTool {
            name: "mcp_thing",
            ran: second.clone(),
            requires_approval: false,
        }));

        registry
            .execute_call(&call("mcp_thing"), &ToolContext::new("u", "c"))
            .await
            .expect("replacement serves");
        assert!(second.load(Ordering::SeqCst), "the last registration is the one wired in");
        // And the name is advertised once, not twice.
        let available = registry.list();
        assert_eq!(
            available.iter().filter(|n| *n == "mcp_thing").count(),
            1,
            "no duplicate advertisement: {available:?}"
        );
    }

    #[test]
    fn a_static_duplicate_replaces_and_is_listed_once() {
        let mut registry = ToolRegistry::new();
        let first = Arc::new(AtomicBool::new(false));
        let second = Arc::new(AtomicBool::new(false));
        registry.register(spy("dup", first));
        registry.register(spy("dup", second));

        let available = registry.list();
        assert_eq!(
            available.iter().filter(|n| *n == "dup").count(),
            1,
            "static re-registration replaces, never duplicates: {available:?}"
        );
        assert_eq!(registry.tools.read().unwrap().len(), 1);
        let _ = second;
    }
}
